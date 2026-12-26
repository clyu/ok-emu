//! Architecture-independent frontend: decodes 6502 basic blocks into [`BlockIr`].
//!
//! # What the JIT compiles
//!
//! Compiled code itself only touches memory that has no side effects: RAM, PRG-RAM and
//! PRG-ROM. For the accesses that may reach something else by their static address, it calls the
//! console's bus ([`MemClass::Io`]):
//!
//! * reads and writes in $2000–$5FFF (PPU/APU/IO/expansion), and writes to PRG-ROM (mapper
//!   registers), of the absolute and the absolute indexed modes (for those of $2002, see below),
//! * those of an indexed mode whose dummy read could land in $2000–$5FFF.
//!
//! The rest is handed to the cycle-exact interpreter:
//!
//! * read-modify-write instructions on such addresses,
//! * instructions that change the I flag or take interrupts (CLI, SEI, PLP, RTI, BRK),
//!   JAM, and the unstable unofficial opcodes,
//! * JSR whose target's high byte lies in the stack page (or a RAM mirror of it), where the
//!   return address that JSR pushes may replace that byte before JSR reads it.
//!
//! Dynamic addresses (indexed / indirect) are compiled as host-mapped fastmem accesses. If one
//! of them turns out to hit a protected page (MMIO, ROM write, read-protected cheat page), the
//! hardware fault is caught, the access site is backpatched to a thunk, and the instruction is
//! re-executed by the interpreter.
//!
//! No scheduled event can fall inside a block (see [`BlockIr::max_cycles`]), and an access
//! through the bus, which may move the next event or raise an interrupt line, ends its block:
//! interrupt lines are constant while compiled code runs, but for such an access. The CPU
//! samples them there as the interpreter does, and compiled code stops for what it then sees,
//! which keeps the interrupt timing exact.
//!
//! Loops that only wait for a $2002 flag, or for a board's CPU-cycle counter, are not compiled:
//! once they settle, their iterations change nothing but the time, and the dispatcher skips
//! those up to the next possible change of the value read (see [`poll_loop`]).
//!
//! Loops that wait for an interrupt, reading nothing but memory and at most counting or adding up
//! a number meanwhile, are compiled, and pass the time of all the iterations before the next event
//! at once (see [`BlockIr::waits`]).
//!
//! Loops that write one value to $2007 over and over, counting in X or Y, are compiled, and the
//! bus access of their write does the writes of the iterations after it as well, up to the next
//! event (see [`Fill`]).
//!
//! Loops that do more while they poll $2002, such as counting down a timeout in RAM, are not
//! skipped, but their reads of $2002 settle too: once a read has changed nothing, the reads
//! after it see the same value and change nothing either, until the flags may change. Compiled
//! code then takes that value from the context ([`MemClass::Status`]) instead of calling the bus
//! for every read.
//!
//! Code in writable memory is compared on every entry with the bytes it was compiled from, and
//! compiled again if they differ. The exception is the target of a JMP there, which compiled code
//! reads as it runs ([`MemClass::Operand`]): games store new targets into a JMP in RAM as they
//! would into a vector. Teenage Mutant Ninja Turtles does so with the one at $0050 three to four
//! times a frame, which made 9703 of the 12656 blocks compiled in 3000 frames, and took 4% of its
//! time.

use okfc_core::arena::{Arena, GUEST_PAGE_SHIFT, PagePeek, Region};
use okfc_core::cpu::disasm::Decoded;
use okfc_core::cpu::opcodes::{Access, AddrMode, Mnemonic};

/// Maximum number of instructions per block.
pub const MAX_BLOCK_INSNS: usize = 48;

/// Physical location of code: backing region and offset, plus the guest PC it was compiled
/// for (mirrored code at different PCs gets different blocks because branch targets and
/// pushed return addresses depend on the PC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockKey {
    pub pc: u16,
    pub region: Region,
    pub offset: u32,
}

/// How an instruction reaches its data operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemClass {
    /// No data memory access (implied, immediate, accumulator, branches).
    None,
    /// The address is always in internal RAM ($0000–$1FFF): plain host access, never faults.
    Ram,
    /// May hit a protected page: emitted as a backpatchable fastmem site.
    Fastmem,
    /// An absolute-mode read of a $2002 mirror. Compiled code takes its value from the
    /// context, which has it after a read that changed nothing, if it comes before the flags
    /// may change; otherwise it has the bus do the read. The block goes on after it: the read
    /// leaves the next event where it is, and may lower the NMI line but raise none.
    Status,
    /// An access of an absolute or absolute indexed mode that may reach something but memory:
    /// compiled code has the bus do it. It ends the block, as it may move the next event, raise
    /// an interrupt or switch banks.
    Io,
    /// The operand of a `JMP abs` in writable memory, which compiled code reads as the jump runs.
    Operand,
}

/// One decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Insn {
    pub d: Decoded,
    pub mem: MemClass,
}

impl Insn {
    pub fn pc(&self) -> u16 {
        self.d.pc
    }
    pub fn mnemonic(&self) -> Mnemonic {
        self.d.info.mnemonic
    }
    pub fn mode(&self) -> AddrMode {
        self.d.info.mode
    }
    pub fn next_pc(&self) -> u16 {
        self.d.pc.wrapping_add(u16::from(self.d.size()))
    }
    /// The address that a zero-page or absolute operand names (see [`unmirrored`]).
    fn address(&self) -> Option<u16> {
        match self.mode() {
            AddrMode::Zp => Some(u16::from(self.d.op8())),
            AddrMode::Abs => Some(unmirrored(self.d.op16())),
            _ => None,
        }
    }
    /// The address of the byte in internal RAM that an `INC` or `DEC` without an index counts in,
    /// and what it adds to it.
    pub fn counter(&self) -> Option<(u16, i8)> {
        let step = match self.mnemonic() {
            Mnemonic::INC => 1,
            Mnemonic::DEC => -1,
            _ => return None,
        };
        self.address().filter(|_| self.mem == MemClass::Ram).map(|at| (at, step))
    }
}

/// What a loop adds up in internal RAM while it waits (see [`sum`]), leaving the result in A too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sum {
    /// The address of the sum.
    pub at: u16,
    /// The address of what every iteration adds to it, another one.
    pub term: u16,
    /// Every iteration adds the carry of the one before it as well.
    pub chained: bool,
}

/// A loop that writes one value to $2007 and does nothing else but count down or up to 0, such as
/// `STA $2007` `DEY` `BNE`: compiled code has the bus do as many of its iterations at once as fit
/// before the next event.
///
/// Games clear VRAM with it while rendering is off: over 1500 frames from power-on, 29% of the writes
/// to $2007 of 79 games were those of such loops, and of the 736 frames with more than 1000 writes,
/// 562 spent most of theirs on them. In High Speed, whose frames had up to 3300, writing one by one
/// took three quarters of the time of such a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fill {
    /// `INX`, `DEX`, `INY` or `DEY`, on a register other than the one written.
    pub count: Mnemonic,
    /// The branch back crosses a page: an iteration takes 10 cycles instead of 9.
    pub crosses: bool,
}

/// How a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// Continue at a statically known PC (block split, `JMP abs`, `JSR`).
    Static(u16),
    /// Conditional branch (the last instruction).
    Branch { taken: u16, not_taken: u16, taken_cycles: u8 },
    /// Target computed at run time (`RTS`, `JMP (ind)`, `JMP abs` in writable memory).
    Indirect,
    /// The next instruction (at this PC) must be executed by the interpreter.
    Interpret(u16),
}

/// A decoded basic block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockIr {
    pub key: BlockKey,
    pub insns: Vec<Insn>,
    pub end: BlockEnd,
    /// Worst-case cycle count (page-cross penalties and taken branches included). A block is
    /// only entered when this many cycles fit before the next scheduled event.
    pub max_cycles: u32,
    /// The block is a loop that waits for an interrupt: having gone back to its start once, it
    /// does so every time, and changes nothing but the time, the bytes that it counts in
    /// ([`Insn::counter`]) and what it adds up ([`sum`]), until an interrupt handler changes what it
    /// reads or does not return to it. Compiled code passes the time of all the iterations that end
    /// before the next event at once, and has the counters and the sum pass them too.
    ///
    /// Games end their frame's work with a JMP to itself or, more often, with a loop such as `LDA
    /// $1D` `BEQ`, until the NMI handler has set a flag. Over 3000 frames from power-on, 47 of 79
    /// games passed 3 to 93% of their time in such loops. Running every iteration took those games
    /// 5% more cycles, and up to 10%. Another 9 games passed 63 to 94% of it in loops that count
    /// meanwhile, such as `INC $08` `JMP`, whose every iteration took them 6% more, and up to 10%,
    /// and 7 passed 22 to 80% of it in loops that add up a number, which took them 2.5% more, and up to
    /// 4.5%.
    pub waits: bool,
    /// The write that ends the block is that of a loop that fills VRAM, wherever the block starts.
    pub fill: Option<Fill>,
    /// The code lives in writable memory and must be revalidated on entry.
    pub self_check: bool,
    /// Guest code bytes, for self-modifying-code checks: all but the operand of a jump that reads
    /// it as it runs ([`MemClass::Operand`]). Empty without `self_check`.
    pub bytes: Vec<u8>,
}

/// Static address classes.
fn is_status(addr: u16) -> bool {
    (0x2000..0x4000).contains(&addr) && addr & 7 == 2
}

fn is_io(addr: u16) -> bool {
    (0x2000..0x6000).contains(&addr)
}

fn range_is_ram(first: u16, last: u16) -> bool {
    first <= last && last < 0x2000
}

fn range_is_io(first: u16, last: u16) -> bool {
    first <= last && is_io(first) && is_io(last)
}

/// Classify the data access of an instruction, or `None` if the JIT must not compile it.
/// Read-modify-write instructions on registers are left to the interpreter: 79 games ran 0.2 of
/// them a frame, over 3000 frames from power-on.
fn classify(d: &Decoded) -> Option<MemClass> {
    use Mnemonic::*;
    let m = d.info.mnemonic;
    if matches!(m, BRK | RTI | CLI | SEI | PLP | JAM | SHA | SHX | SHY | TAS | XAA | LXA) {
        return None;
    }
    let write = matches!(d.info.access, Access::Write | Access::Rmw);
    let io = (d.info.access != Access::Rmw).then_some(MemClass::Io);
    match d.info.mode {
        AddrMode::Imp | AddrMode::Acc | AddrMode::Imm | AddrMode::Rel => Some(MemClass::None),
        AddrMode::Zp | AddrMode::Zpx | AddrMode::Zpy => Some(MemClass::Ram),
        AddrMode::Abs => {
            if matches!(m, JMP | JSR) {
                // JSR reads the high byte of its target last, after pushing the return
                // address, whereas compiled code jumps to the target decoded beforehand. In
                // the stack page (of any RAM mirror) the push may have replaced that byte.
                let high = d.pc.wrapping_add(2);
                if m == JSR && high < 0x2000 && high & 0x0700 == 0x0100 {
                    return None;
                }
                return Some(MemClass::None);
            }
            let a = d.op16();
            if a < 0x2000 {
                Some(MemClass::Ram)
            } else if is_status(a) && d.info.access == Access::Read {
                Some(MemClass::Status)
            } else if is_io(a) || (write && a >= 0x8000) {
                io
            } else {
                Some(MemClass::Fastmem)
            }
        }
        AddrMode::Abx | AddrMode::Aby => {
            let base = d.op16();
            // The dummy read (on page crossing, always for writes) hits base's page.
            if is_io(base & 0xFF00) || is_io((base & 0xFF00) | 0x00FF) {
                return io;
            }
            let last = base.wrapping_add(0xFF);
            if base <= last && range_is_ram(base, last) {
                Some(MemClass::Ram)
            } else if range_is_io(base, last) || (write && base >= 0x8000 && base <= last) {
                io
            } else {
                Some(MemClass::Fastmem)
            }
        }
        AddrMode::Izx | AddrMode::Izy => Some(MemClass::Fastmem),
        AddrMode::Ind => {
            let p = d.op16();
            let p2 = (p & 0xFF00) | (p.wrapping_add(1) & 0x00FF);
            if is_io(p) || is_io(p2) {
                None
            } else if p < 0x2000 {
                Some(MemClass::Ram)
            } else {
                Some(MemClass::Fastmem)
            }
        }
    }
}

/// Worst-case cycles of one instruction (excluding the branch outcome).
fn worst_cycles(d: &Decoded) -> u32 {
    u32::from(d.info.cycles) + u32::from(d.info.page_penalty)
}

/// Decode the block starting at `pc`. Returns `None` if the first instruction cannot be
/// compiled (the caller must interpret it).
pub fn build_block(arena: &Arena, pc: u16) -> Option<BlockIr> {
    build_block_in(arena, pc, &mut Buffers::default())
}

/// The buffers of a block that is done with, for the next one.
#[derive(Debug, Default)]
pub struct Buffers {
    insns: Vec<Insn>,
    bytes: Vec<u8>,
}

impl From<BlockIr> for Buffers {
    fn from(ir: BlockIr) -> Self {
        Self { insns: ir.insns, bytes: ir.bytes }
    }
}

/// [`build_block`] in `buffers`, which it takes if it returns a block.
pub fn build_block_in(arena: &Arena, pc: u16, buffers: &mut Buffers) -> Option<BlockIr> {
    let (region, offset) = arena.resolve(pc)?;
    // An instruction that goes on in the next page is not compiled, whatever its operand.
    let code = arena.peek_page(pc)?;
    let page = pc >> GUEST_PAGE_SHIFT;
    let self_check = region != Region::PrgRom;

    let insns = &mut buffers.insns;
    insns.clear();
    insns.reserve(MAX_BLOCK_INSNS);
    let mut max_cycles = 0u32;
    let mut cur = pc;
    let mut end = loop {
        let d = Decoded::decode(cur, |a| code.read(a));
        let last_byte = cur.wrapping_add(u16::from(d.size()) - 1);
        // Instructions must lie entirely inside the block's guest page (one mapping).
        if last_byte >> GUEST_PAGE_SHIFT != page || last_byte < cur {
            break BlockEnd::Interpret(cur);
        }
        let Some(mut mem) = classify(&d) else {
            break BlockEnd::Interpret(cur);
        };
        if self_check && d.info.mnemonic == Mnemonic::JMP && d.info.mode == AddrMode::Abs {
            mem = MemClass::Operand;
        }
        let insn = Insn { d, mem };
        let next = insn.next_pc();
        // Implied/accumulator instructions and branches dummy-read the byte after them; if
        // that byte is in another page (possibly I/O), leave the instruction to the interpreter.
        let reads_next = matches!(insn.mode(), AddrMode::Imp | AddrMode::Acc) || insn.mnemonic().is_branch();
        if reads_next && (next >> GUEST_PAGE_SHIFT != page || next < cur) {
            break BlockEnd::Interpret(cur);
        }
        max_cycles += worst_cycles(&insn.d);
        let m = insn.mnemonic();
        let mode = insn.mode();

        let end = if m.is_branch() {
            let taken = insn.d.branch_target();
            let crossed = (next & 0xFF00) != (taken & 0xFF00);
            let taken_cycles = 1 + u8::from(crossed);
            max_cycles += u32::from(taken_cycles);
            Some(BlockEnd::Branch { taken, not_taken: next, taken_cycles })
        } else if m == Mnemonic::RTS || m == Mnemonic::JMP && (mode == AddrMode::Ind || mem == MemClass::Operand) {
            Some(BlockEnd::Indirect)
        } else if m == Mnemonic::JMP || m == Mnemonic::JSR {
            Some(BlockEnd::Static(insn.d.op16()))
        } else if mem == MemClass::Io
            || next >> GUEST_PAGE_SHIFT != page
            || next < cur
            || insns.len() + 1 >= MAX_BLOCK_INSNS
        {
            Some(BlockEnd::Static(next))
        } else {
            None
        };
        insns.push(insn);
        if let Some(e) = end {
            break e;
        }
        cur = next;
    };
    if insns.is_empty() {
        return None;
    }
    // Self-modifying code: compiled code keeps running the bytes it was compiled from, so a
    // store that may hit the block's own code ends the block. The code after it is then
    // validated again on entry. Stores into instructions already executed matter as well:
    // the block may branch back to itself.
    if self_check {
        let block_end = insns.last().map_or(pc, Insn::next_pc);
        if let Some(i) = insns.iter().position(|insn| stores_into(insn, pc, block_end))
            && i + 1 < insns.len()
        {
            insns.truncate(i + 1);
            end = BlockEnd::Static(insns[i].next_pc());
            max_cycles = insns.iter().map(|insn| worst_cycles(&insn.d)).sum();
        }
    }
    let Buffers { insns, mut bytes } = std::mem::take(buffers);
    let waits = waits(&insns, pc, end);
    let fill = if self_check { None } else { insns.last().and_then(|store| fill(store, code)) };
    bytes.clear();
    if self_check {
        // Of a jump that reads its operand as it runs, only the opcode has to stay.
        let fixed = |insn: &Insn| if insn.mem == MemClass::Operand { 1 } else { u16::from(insn.d.size()) };
        let len = insns.iter().map(fixed).sum();
        bytes.extend((0..len).map(|i| code.read(pc.wrapping_add(i))));
    }
    let key = BlockKey { pc, region, offset: offset as u32 };
    Some(BlockIr { key, insns, end, max_cycles, waits, fill, self_check, bytes })
}

/// The loop that `store`, in the page of `code`, begins, if it fills VRAM ([`Fill`]).
fn fill(store: &Insn, code: PagePeek<'_>) -> Option<Fill> {
    use Mnemonic::*;
    let (pc, next) = (store.pc(), store.next_pc());
    if store.mode() != AddrMode::Abs || store.d.op16() & 0xE007 != 0x2007 {
        return None;
    }
    // The block goes for this page alone, and the branch dummy-reads the byte after it.
    if next.checked_add(3)? >> GUEST_PAGE_SHIFT != pc >> GUEST_PAGE_SHIFT {
        return None;
    }
    let [count, back] = [next, next + 1].map(|at| Decoded::decode(at, |a| code.read(a)));
    let constant = match count.info.mnemonic {
        INX | DEX => matches!(store.mnemonic(), STA | STY),
        INY | DEY => matches!(store.mnemonic(), STA | STX),
        _ => false,
    };
    let crosses = (next + 3) & 0xFF00 != pc & 0xFF00;
    (constant && back.info.mnemonic == BNE && back.branch_target() == pc)
        .then_some(Fill { count: count.info.mnemonic, crosses })
}

/// Is a block at `pc` a loop that waits for an interrupt ([`BlockIr::waits`])?
///
/// It has to read nothing but memory, and to write nothing but registers, flags and counters. If it
/// uses no register that it writes before it has written it, and does nothing with its counters but
/// count, each iteration does what the one before it did: the flags are only for the branch at its
/// end. The other loops that wait add up a number ([`sum`]). Every iteration takes
/// [`BlockIr::max_cycles`], as instructions that take longer at some addresses are left out.
fn waits(insns: &[Insn], pc: u16, end: BlockEnd) -> bool {
    use Mnemonic::*;
    if !matches!(end, BlockEnd::Static(target) | BlockEnd::Branch { taken: target, .. } if target == pc) {
        return false;
    }
    if sum(insns).is_some() {
        return true;
    }
    const A: u8 = 1;
    const X: u8 = 2;
    const Y: u8 = 4;
    // The registers that the loop writes, and those that it uses before it has written them.
    let (mut written, mut kept) = (0, 0);
    for insn in insns {
        // Other accesses of registers of the console end their block.
        if insn.mem == MemClass::Status || insn.d.info.page_penalty {
            return false;
        }
        let (uses, writes) = match insn.mnemonic() {
            LDA => (0, A),
            LDX => (0, X),
            LDY => (0, Y),
            AND | ORA | EOR => (A, A),
            BIT | CMP => (A, 0),
            CPX => (X, 0),
            CPY => (Y, 0),
            JMP => (0, 0),
            m if m.is_branch() || insn.counter().is_some() => (0, 0),
            _ => return false,
        };
        let index = match insn.mode() {
            AddrMode::Zpx | AddrMode::Izx => X,
            AddrMode::Zpy => Y,
            _ => 0,
        };
        kept |= (uses | index) & !written;
        written |= writes;
    }
    kept & written == 0 && !uses_counters(insns)
}

/// What a loop of these instructions adds up, if it does nothing else but count ([`Insn::counter`]),
/// which it may also do in the sum if the additions do not take each other's carry.
///
/// Games of Konami wait this way: Contra with `LDA $1A` `ADC $34` `STA $34` `JMP`, and Akumajou
/// Densetsu with `INC $20` `CLC` `LDA $20` `ADC $1B` `STA $20` `JMP`.
pub fn sum(insns: &[Insn]) -> Option<Sum> {
    use Mnemonic::*;
    let (before, [add, store, jump]) = insns.split_last_chunk()?;
    if (add.mnemonic(), store.mnemonic(), jump.mnemonic()) != (ADC, STA, JMP) {
        return None;
    }
    let (mut load, mut chained) = (None, true);
    for insn in before {
        match insn.mnemonic() {
            CLC => chained = false,
            LDA if load.is_none() => load = Some(insn),
            INC | DEC if load.is_none() && insn.counter().is_some() => {}
            _ => return None,
        }
    }
    let in_ram = |insn: &Insn| insn.address().filter(|_| insn.mem == MemClass::Ram);
    let (loaded, added, at) = (in_ram(load?)?, in_ram(add)?, in_ram(store)?);
    let term = if at == loaded { added } else { loaded };
    let counts = |address| before.iter().filter_map(Insn::counter).any(|(counter, _)| counter == address);
    let sums = (at == loaded) != (at == added) && !counts(term) && !(chained && counts(at));
    sums.then_some(Sum { at, term, chained })
}

/// Does a loop use what it counts ([`Insn::counter`]), which every iteration changes? It does if it
/// may read a counter, or if its branch takes N or Z from one.
fn uses_counters(insns: &[Insn]) -> bool {
    use Mnemonic::*;
    let may_read = |insn: &Insn, counter| {
        insn.d.info.access == Access::Read
            && insn.mode() != AddrMode::Imm
            && insn.address().is_none_or(|address| address == counter)
    };
    let mut counters = insns.iter().filter_map(Insn::counter);
    counters.any(|(counter, _)| insns.iter().any(|insn| may_read(insn, counter)))
        || matches!(insns, [.., last, branch]
            if last.counter().is_some() && matches!(branch.mnemonic(), BPL | BMI | BNE | BEQ))
}

/// A loop that does nothing but poll $2002 or a board register (see [`poll_loop`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollLoop {
    /// Instructions in one iteration, a read first. An iteration may also go back to the start, or
    /// leave the loop, at a branch before the last.
    pub insns: u8,
    /// Length of those instructions in bytes.
    pub len: u8,
    /// Which of them are the reads: bit n is that of instruction n, counted from 0.
    pub reads: u8,
    /// Worst-case cycles of one iteration.
    pub max_cycles: u8,
    /// The address it reads first: a $2002 mirror, or a board register in $4020-$5FFF, which it
    /// then reads only once.
    pub addr: u16,
}

/// Longest polling loop recognised, in instructions.
const MAX_POLL_INSNS: u8 = 6;

/// CPU cycle of an absolute-mode read instruction (counted from 0) in which it reads its
/// operand: the last. The reads of a [`PollLoop`] are such, and those of [`MemClass::Status`].
pub const STATUS_READ_CYCLE: u64 = 3;

/// Recognise a loop at `pc` in PRG-ROM that does nothing but poll $2002 or a board register:
/// an absolute-mode read of a $2002 mirror or of $4020-$5FFF, then instructions that only use
/// registers, immediate operands and zero-page or absolute reads of internal RAM, and a
/// conditional branch back to `pc`, all in one guest page. Games wait for vblank or a sprite 0
/// hit this way, often for thousands of cycles, and some for a board's CPU-cycle counter to
/// pass a value (Kaijuu Monogatari waits for the Namco 163's to reach $46F0 for its split,
/// over a third of each frame).
///
/// A loop that polls $2002 may read it again, and have other branches before the last, back to
/// `pc` or out of the loop. Sansuu 1 Nen waits for vblank with `LDA $2002` `BMI` `LDA $2002` `BPL`,
/// both back to the first read, which goes round 2290 times in each of the frames that it waits
/// through: they took five times as long as others when the dispatcher ran every iteration. Contra
/// waits for a sprite 0 hit with two reads, the first of which leaves the loop if it sees one.
/// Such a loop must not count, as those do that give up after a time: they never settle, and
/// run faster compiled.
///
/// Once an iteration leaves the registers as they were and its read changes nothing, the
/// following iterations do exactly the same until the value read may change, so the
/// dispatcher skips them. That only needs the loop to read nothing else with side effects and
/// to write nothing; the dispatcher checks the rest, and only takes the loops whose reads the
/// console can forecast ([`okfc_core::system::SysBus::forecasts_reads`]). Such a loop is not
/// compiled: compiled code would run every iteration.
pub fn poll_loop(arena: &Arena, pc: u16) -> Option<PollLoop> {
    use Mnemonic::*;
    if arena.resolve(pc)?.0 != Region::PrgRom {
        return None;
    }
    // A loop that goes on in the next page is none, whatever its operands.
    let code = arena.peek_page(pc)?;
    let page = pc >> GUEST_PAGE_SHIFT;
    let mut cur = pc;
    let mut max_cycles = 0;
    let mut addr = 0;
    let mut status_reads = 0;
    let (mut branches, mut counts) = (false, false);
    // The nearest target of the branches forward.
    let mut out = u16::MAX;
    // The loop up to the last branch back to `pc` so far.
    let mut found = None;
    for n in 0..MAX_POLL_INSNS {
        let d = Decoded::decode(cur, |a| code.read(a));
        let next = cur.wrapping_add(u16::from(d.size()));
        // Branches dummy-read the byte after them, which must be in the page too.
        if next >> GUEST_PAGE_SHIFT != page || next <= cur {
            break;
        }
        max_cycles += worst_cycles(&d);
        let m = d.info.mnemonic;
        let reads = d.info.access == Access::Read;
        let status = classify(&d) == Some(MemClass::Status);
        status_reads |= u8::from(status) << n;
        counts |= matches!(m, INX | INY | DEX | DEY | ADC | SBC);
        let ok = match d.info.mode {
            AddrMode::Abs if n == 0 => {
                addr = d.op16();
                status || reads && (0x4020..0x6000).contains(&addr)
            }
            _ if n == 0 => false,
            AddrMode::Rel => {
                let target = d.branch_target();
                let several = std::mem::replace(&mut branches, true);
                if several && (counts || !is_status(addr)) {
                    break;
                }
                if target == pc {
                    // The branches forward leave the loop: none skips a part of it.
                    if out < next {
                        break;
                    }
                    found = Some(PollLoop {
                        insns: n + 1,
                        len: (next - pc) as u8,
                        reads: status_reads | 1,
                        max_cycles: (max_cycles + 2) as u8,
                        addr,
                    });
                } else if target > cur {
                    out = out.min(target);
                }
                // Not back into the loop, where it would go round without the first read.
                target <= pc || target > cur
            }
            AddrMode::Imp => matches!(
                m,
                TAX | TXA | TAY | TYA | TSX | TXS | INX | INY | DEX | DEY | CLC | SEC | CLD | SED | CLV | NOP
            ),
            AddrMode::Acc => true,
            AddrMode::Imm => reads && classify(&d).is_some(),
            AddrMode::Zp => reads,
            AddrMode::Abs => reads && (d.op16() < 0x2000 || status && is_status(addr)),
            _ => false,
        };
        if !ok {
            break;
        }
        cur = next;
    }
    found
}

/// The address of the same byte in the first of the RAM's mirrors, for any other the address itself.
fn unmirrored(address: u16) -> u16 {
    if address < 0x2000 { address & 0x07FF } else { address }
}

/// May this instruction write into the code range `[start, end)` (one guest page)?
fn stores_into(insn: &Insn, start: u16, end: u16) -> bool {
    let (first, last) = (unmirrored(start), unmirrored(end.wrapping_sub(1)));
    if matches!(insn.mnemonic(), Mnemonic::PHA | Mnemonic::PHP) {
        // Pushes write somewhere in the stack page.
        return start < 0x2000 && first <= 0x01FF && last >= 0x0100;
    }
    if !matches!(insn.d.info.access, Access::Write | Access::Rmw) {
        return false;
    }
    match insn.address() {
        Some(target) => (first..=last).contains(&target),
        // Indexed/indirect stores may alias too; be conservative.
        None => insn.mode() != AddrMode::Acc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use okfc_core::arena::{Access as PageAccess, ArenaLayout};

    fn arena_with(code_at: u16, code: &[u8]) -> Arena {
        let mut a = Arena::new(ArenaLayout { ram: 0x800, prg_ram: 0x2000, prg_rom: 0x8000, board_view: 0 }).unwrap();
        for p in 0..4 {
            a.map(p, 1, Region::Ram, 0, PageAccess::ReadWrite).unwrap();
        }
        a.map(12, 4, Region::PrgRam, 0, PageAccess::ReadWrite).unwrap();
        a.map(16, 16, Region::PrgRom, 0, PageAccess::Read).unwrap();
        for (i, &b) in code.iter().enumerate() {
            assert!(a.poke(code_at + i as u16, b));
        }
        a
    }

    #[test]
    fn ends_after_io_access() {
        // LDA #1; STA $2000; INC $2000; NOP
        let a = arena_with(0x8000, &[0xA9, 0x01, 0x8D, 0x00, 0x20, 0xEE, 0x00, 0x20, 0xEA]);
        let b = build_block(&a, 0x8000).unwrap();
        assert_eq!(b.insns.len(), 2);
        assert_eq!(b.insns[1].mem, MemClass::Io);
        assert_eq!(b.end, BlockEnd::Static(0x8005));
        assert_eq!(b.max_cycles, 2 + 4);
        assert!(!b.self_check);
        // A read-modify-write is the interpreter's.
        assert!(build_block(&a, 0x8005).is_none());
    }

    #[test]
    fn branch_end_and_cycles() {
        // loop: DEX; BNE loop
        let a = arena_with(0x80FD, &[0xCA, 0xD0, 0xFD]);
        let b = build_block(&a, 0x80FD).unwrap();
        assert_eq!(b.end, BlockEnd::Branch { taken: 0x80FD, not_taken: 0x8100, taken_cycles: 2 });
        assert_eq!(b.max_cycles, 2 + 2 + 2);
    }

    #[test]
    fn classifies_memory_operands() {
        let cases: &[(&[u8], Option<MemClass>)] = &[
            (&[0xA5, 0x10], Some(MemClass::Ram)),           // LDA zp
            (&[0xAD, 0x00, 0x03], Some(MemClass::Ram)),     // LDA $0300
            (&[0xAD, 0x02, 0x20], Some(MemClass::Status)),  // LDA $2002
            (&[0x2C, 0x0A, 0x3F], Some(MemClass::Status)),  // BIT $3F0A (a mirror)
            (&[0xAD, 0x07, 0x20], Some(MemClass::Io)),      // LDA $2007
            (&[0x8D, 0x02, 0x20], Some(MemClass::Io)),      // STA $2002
            (&[0xEE, 0x02, 0x20], None),                    // INC $2002 writes
            (&[0xAD, 0x00, 0x80], Some(MemClass::Fastmem)), // LDA $8000
            (&[0x8D, 0x00, 0x80], Some(MemClass::Io)),      // STA $8000 (mapper)
            (&[0xEE, 0x00, 0x80], None),                    // INC $8000
            (&[0x9D, 0x00, 0x80], Some(MemClass::Io)),      // STA $8000,X
            (&[0xDE, 0x00, 0x80], None),                    // DEC $8000,X
            (&[0xBD, 0x00, 0x80], Some(MemClass::Fastmem)), // LDA $8000,X
            (&[0x8D, 0x00, 0x60], Some(MemClass::Fastmem)), // STA $6000
            (&[0xBD, 0x00, 0x03], Some(MemClass::Ram)),     // LDA $0300,X
            (&[0xBD, 0xF0, 0x1F], Some(MemClass::Fastmem)), // LDA $1FF0,X may reach $20xx
            (&[0xBD, 0x00, 0x20], Some(MemClass::Io)),      // LDA $2000,X
            (&[0xB9, 0xFF, 0x5F], Some(MemClass::Io)),      // LDA $5FFF,Y may read $5Fxx first
            (&[0xFE, 0x00, 0x20], None),                    // INC $2000,X
            (&[0xB1, 0x10], Some(MemClass::Fastmem)),       // LDA ($10),Y
            (&[0x78], None),                                // SEI
            (&[0x6C, 0x00, 0x03], Some(MemClass::Ram)),     // JMP ($0300)
        ];
        for (code, want) in cases {
            let d = Decoded::decode(0, |a| code.get(usize::from(a)).copied().unwrap_or(0));
            assert_eq!(classify(&d), *want, "{:02X?}", code);
        }
    }

    #[test]
    fn recognises_polling_loops() {
        let cases: &[(&[u8], Option<u8>)] = &[
            (&[0xAD, 0x02, 0x20, 0x29, 0x40, 0xF0, 0xF9], Some(3)), // LDA $2002; AND #$40; BEQ
            (&[0x2C, 0x02, 0x20, 0x10, 0xFB], Some(2)),             // BIT $2002; BPL
            (&[0xAE, 0xFA, 0x3F, 0x10, 0xFB], Some(2)),             // LDX $3FFA (a mirror); BPL
            (&[0xAD, 0x02, 0x20, 0xC5, 0x10, 0xC8, 0xD0, 0xF8], Some(4)), // ... CMP $10; INY; BNE
            (&[0xAD, 0x00, 0x20, 0x10, 0xFB], None),                // $2000
            (&[0xBD, 0x02, 0x20, 0x10, 0xFB], None),                // LDA $2002,X
            (&[0xAD, 0x02, 0x20, 0xE6, 0x10, 0x10, 0xF9], None),    // INC $10 writes
            (&[0xAD, 0x02, 0x20, 0x48, 0x10, 0xFA], None),          // PHA writes
            (&[0xAD, 0x02, 0x20, 0x0D, 0x16, 0x40, 0x10, 0xF8], None), // ORA $4016 reads I/O
            (&[0xAD, 0x02, 0x20, 0x10, 0xFC], None),                // branches past the read
            (&[0xA5, 0x10, 0xAD, 0x02, 0x20, 0x10, 0xF9], None),    // the read is not first
            // LDA $5800; AND #$7F; CMP #$46; BCC: a board's counter (Kaijuu Monogatari)
            (&[0xAD, 0x00, 0x58, 0x29, 0x7F, 0xC9, 0x46, 0x90, 0xF7], Some(4)),
            (&[0xAD, 0x16, 0x40, 0x29, 0x01, 0xF0, 0xF9], None), // $4016 is no board's
            (&[0x8D, 0x00, 0x58, 0x10, 0xFB], None),             // STA $5800 writes
            // BIT $2002; BVS to the start; BIT $3FFA; BVC to the start
            (&[0x2C, 0x02, 0x20, 0x70, 0xFB, 0x2C, 0xFA, 0x3F, 0x50, 0xF6], Some(4)),
            // LDA $2002; BMI out, after the loop or before it; LDA $10; BEQ
            (&[0xAD, 0x02, 0x20, 0x30, 0x04, 0xA5, 0x10, 0xF0, 0xF7], Some(4)),
            (&[0xAD, 0x02, 0x20, 0x30, 0xF0, 0xA5, 0x10, 0xF0, 0xF7], Some(4)),
            // LDA $2002; BMI past the second read, within the loop; LDA $2002; BPL
            (&[0xAD, 0x02, 0x20, 0x30, 0x03, 0xAD, 0x02, 0x20, 0x10, 0xF6], None),
            // LDA $2002; BMI to the start; LDA $2002; BPL to the second read: a loop of its own
            (&[0xAD, 0x02, 0x20, 0x30, 0xFB, 0xAD, 0x02, 0x20, 0x10, 0xFB], Some(2)),
            // LDA $2002; BPL to the start; BIT $2002; BVC to the second read; BMI to the start
            (&[0xAD, 0x02, 0x20, 0x10, 0xFB, 0x2C, 0x02, 0x20, 0x50, 0xFB, 0x30, 0xF4], Some(2)),
            // LDA $2002; BMI to the start; LDA $4016; BPL to the start
            (&[0xAD, 0x02, 0x20, 0x30, 0xFB, 0xAD, 0x16, 0x40, 0x10, 0xF6], Some(2)),
            // Timeouts: LDA $2002; BMI out or to the start; DEX; BNE
            (&[0xAD, 0x02, 0x20, 0x30, 0x03, 0xCA, 0xD0, 0xF8], None),
            (&[0xAD, 0x02, 0x20, 0x30, 0xFB, 0xCA, 0xD0, 0xF8], Some(2)),
            // BIT $2002; BMI out; SEC; SBC #1; BNE
            (&[0x2C, 0x02, 0x20, 0x30, 0x05, 0x38, 0xE9, 0x01, 0xD0, 0xF6], None),
            // LDA $5800; LDA $2002; BPL
            (&[0xAD, 0x00, 0x58, 0xAD, 0x02, 0x20, 0x10, 0xF8], None),
            // LDA $5800; BMI out; LDA $5800 or $10; BPL: two reads may see two values of a counter
            (&[0xAD, 0x00, 0x58, 0x30, 0x05, 0xAD, 0x00, 0x58, 0x10, 0xF6], None),
            (&[0xAD, 0x00, 0x58, 0x30, 0x04, 0xA5, 0x10, 0x10, 0xF7], None),
        ];
        for (code, want) in cases {
            let a = arena_with(0x8100, code);
            assert_eq!(poll_loop(&a, 0x8100).map(|l| l.insns), *want, "{code:02X?}");
        }
        // LDA $2002; BMI to the start; LDA $2002; BPL to the start (Sansuu 1 Nen)
        let a = arena_with(0x8100, &[0xAD, 0x02, 0x20, 0x30, 0xFB, 0xAD, 0x02, 0x20, 0x10, 0xF6]);
        let want = PollLoop { insns: 4, len: 10, reads: 0b101, max_cycles: 14, addr: 0x2002 };
        assert_eq!(poll_loop(&a, 0x8100), Some(want));
        // LDA $2002; ASL A; BMI out; LDA $2002; ASL A; BPL to the start (Contra)
        let a = arena_with(0x8100, &[0xAD, 0x02, 0x20, 0x0A, 0x30, 0x06, 0xAD, 0x02, 0x20, 0x0A, 0x10, 0xF4]);
        let want = PollLoop { insns: 6, len: 12, reads: 0b1001, max_cycles: 18, addr: 0x2002 };
        assert_eq!(poll_loop(&a, 0x8100), Some(want));
        // Code in RAM may change under the loop.
        assert_eq!(poll_loop(&arena_with(0x0200, cases[0].0), 0x0200), None);
    }

    #[test]
    fn recognises_loops_that_fill_vram() {
        use Mnemonic::*;
        let cases: &[(&[u8], Option<Mnemonic>)] = &[
            (&[0x8D, 0x07, 0x20, 0x88, 0xD0, 0xFA], Some(DEY)), // STA $2007; DEY; BNE
            (&[0x8D, 0x07, 0x20, 0xCA, 0xD0, 0xFA], Some(DEX)),
            (&[0x8D, 0xFF, 0x3F, 0xC8, 0xD0, 0xFA], Some(INY)), // STA $3FFF, a mirror
            (&[0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA], Some(INX)),
            (&[0x8E, 0x07, 0x20, 0x88, 0xD0, 0xFA], Some(DEY)), // STX $2007
            (&[0x8E, 0x07, 0x20, 0xC8, 0xD0, 0xFA], Some(INY)),
            (&[0x8C, 0x07, 0x20, 0xCA, 0xD0, 0xFA], Some(DEX)), // STY $2007
            (&[0x8C, 0x07, 0x20, 0xE8, 0xD0, 0xFA], Some(INX)),
            (&[0x8E, 0x07, 0x20, 0xCA, 0xD0, 0xFA], None), // STX $2007; DEX: not one value
            (&[0x8E, 0x07, 0x20, 0xE8, 0xD0, 0xFA], None),
            (&[0x8C, 0x07, 0x20, 0x88, 0xD0, 0xFA], None),
            (&[0x8C, 0x07, 0x20, 0xC8, 0xD0, 0xFA], None),
            (&[0x8F, 0x07, 0x20, 0x88, 0xD0, 0xFA], None), // SAX $2007: A & X
            (&[0x8D, 0x06, 0x20, 0x88, 0xD0, 0xFA], None), // STA $2006
            (&[0x8D, 0x07, 0x40, 0x88, 0xD0, 0xFA], None), // STA $4007
            (&[0x8D, 0x07, 0x80, 0x88, 0xD0, 0xFA], None), // STA $8007
            (&[0x9D, 0x07, 0x20, 0x88, 0xD0, 0xFA], None), // STA $2007,X
            (&[0xAD, 0x07, 0x20, 0x88, 0xD0, 0xFA], None), // LDA $2007
            (&[0x8D, 0x07, 0x20, 0x88, 0x10, 0xFA], None), // BPL
            (&[0x8D, 0x07, 0x20, 0x88, 0xF0, 0xFA], None), // BEQ
            (&[0x8D, 0x07, 0x20, 0x88, 0xD0, 0xF9], None), // BNE to before the write
            (&[0x8D, 0x07, 0x20, 0x88, 0xD0, 0xFD], None), // BNE to the DEY
            (&[0x8D, 0x07, 0x20, 0x0A, 0xD0, 0xFA], None), // ASL A
            (&[0x8D, 0x07, 0x20, 0xD0, 0xFB, 0x88], None), // BNE without a count
            (&[0x8D, 0x07, 0x20, 0x88, 0xEA, 0xD0, 0xF9], None), // NOP
        ];
        let fill = |at: u16, code: &[u8]| build_block(&arena_with(at, code), at).unwrap().fill;
        for (code, count) in cases {
            assert_eq!(fill(0x8100, code), count.map(|count| Fill { count, crosses: false }), "{code:02X?}");
        }
        // Behind the instructions that set it up: LDA #0; TAY; STA $2007; DEY; BNE.
        let long = [0xA9, 0x00, 0xA8, 0x8D, 0x07, 0x20, 0x88, 0xD0, 0xFA];
        assert_eq!(fill(0x8100, &long), Some(Fill { count: DEY, crosses: false }));
        // The branch goes from the page of the address after it to the loop's: it takes a cycle more
        // if those differ, wherever its own bytes are.
        let code = cases[0].0;
        for (at, crosses) in [(0x81F9, false), (0x81FA, true), (0x81FC, true), (0x81FF, true), (0x8200, false)] {
            assert_eq!(fill(at, code), Some(Fill { count: DEY, crosses }), "at ${at:04X}");
        }
        // The loop and the byte after it, which the branch reads, have to lie in the block's page.
        assert_eq!(fill(0x8FF9, code), Some(Fill { count: DEY, crosses: false }));
        for at in 0x8FFA..=0x8FFC {
            assert_eq!(fill(at, code), None, "at ${at:04X}");
        }
        assert_eq!(fill(0xFFFA, code), None);
        // In RAM, the code may change.
        assert_eq!(fill(0x0200, code), None);
    }

    #[test]
    fn recognises_loops_that_wait() {
        let cases: &[(&[u8], bool)] = &[
            (&[0x4C, 0x00, 0x81], true),                               // JMP to itself
            (&[0xA5, 0x1D, 0xF0, 0xFC], true),                         // LDA $1D; BEQ
            (&[0xC5, 0x16, 0xF0, 0xFC], true),                         // CMP $16; BEQ, A stays
            (&[0x24, 0x0E, 0x50, 0xFC], true),                         // BIT $0E; BVC, A stays
            (&[0xA5, 0x3C, 0x29, 0x80, 0xF0, 0xFA], true),             // LDA $3C; AND #$80; BEQ
            (&[0xA5, 0x3C, 0x4C, 0x00, 0x81], true),                   // LDA $3C; JMP
            (&[0xA6, 0xB3, 0xB5, 0xB5, 0xD0, 0xFA], true),             // LDX $B3; LDA $B5,X; BNE
            (&[0xB5, 0xB5, 0xD0, 0xFC], true),                         // LDA $B5,X; BNE, X stays
            (&[0xAD, 0x05, 0x61, 0xC9, 0x01, 0x90, 0xF9], true),       // LDA $6105; CMP #1; BCC
            (&[0xF0, 0xFE], true),                                     // BEQ to itself
            (&[0xEA, 0x4C, 0x01, 0x81], false),                        // JMP past the start
            (&[0xA5, 0x1D, 0xF0, 0xFB], false),                        // BEQ to before the start
            (&[0x29, 0x80, 0xF0, 0xFC], false),                        // AND #$80; BEQ writes A
            (&[0xB4, 0x10, 0xB6, 0x20, 0xD0, 0xFA], false),            // LDY $10,X; LDX $20,Y; BNE
            (&[0xA1, 0x10, 0xA6, 0x11, 0xD0, 0xFA], false),            // LDA ($10,X); LDX $11; BNE
            (&[0xB6, 0x10, 0xA4, 0x11, 0xD0, 0xFA], false),            // LDX $10,Y; LDY $11; BNE
            (&[0xC5, 0x16, 0xA5, 0x17, 0xF0, 0xFA], false),            // CMP $16; LDA $17; BEQ
            (&[0x24, 0x16, 0xA5, 0x17, 0x50, 0xFA], false),            // BIT $16; LDA $17; BVC
            (&[0xE4, 0x16, 0xA6, 0x17, 0xF0, 0xFA], false),            // CPX $16; LDX $17; BEQ
            (&[0xC4, 0x16, 0xA4, 0x17, 0xF0, 0xFA], false),            // CPY $16; LDY $17; BEQ
            (&[0xC5, 0x16, 0x65, 0x17, 0xF0, 0xFA], false),            // CMP $16; ADC $17; BEQ
            (&[0xA5, 0x16, 0xE4, 0x17, 0xC4, 0x18, 0xF0, 0xF8], true), // LDA $16; CPX $17; CPY $18; BEQ
            (&[0xCA, 0xD0, 0xFD], false),                              // DEX; BNE
            (&[0x20, 0x00, 0x81], false),                              // JSR to itself
            (&[0xBD, 0x80, 0x02, 0xD0, 0xFB], false),                  // LDA $0280,X; BNE: 7 or 8 cycles
            (&[0xB1, 0x10, 0xD0, 0xFC], false),                        // LDA ($10),Y; BNE: 8 or 9 cycles
            (&[0xA5, 0x10, 0x2C, 0x02, 0x20, 0x10, 0xF9], false),      // LDA $10; BIT $2002; BPL
            (&[0xAD, 0x16, 0x40, 0xD0, 0xFB], false),                  // LDA $4016; BNE
        ];
        for (code, want) in cases {
            let block = build_block(&arena_with(0x8100, code), 0x8100).unwrap();
            assert_eq!(block.waits, *want, "{code:02X?}");
        }
        // Across a page, the branch takes 4 cycles: with those 3 of LDA, 7.
        let block = build_block(&arena_with(0x80FD, &[0xA5, 0x1D, 0xF0, 0xFC]), 0x80FD).unwrap();
        assert_eq!((block.waits, block.max_cycles), (true, 7));
        // In RAM too, but for JMP, whose target is read as it runs.
        assert!(build_block(&arena_with(0x0200, &[0xA5, 0x1D, 0xF0, 0xFC]), 0x0200).unwrap().waits);
        assert!(!build_block(&arena_with(0x0200, &[0x4C, 0x00, 0x02]), 0x0200).unwrap().waits);
    }

    #[test]
    fn recognises_loops_that_count_while_they_wait() {
        let cases: &[(&[u8], bool)] = &[
            (&[0xE6, 0x08, 0x4C, 0x00, 0x81], true),                          // INC $08; JMP
            (&[0xE6, 0x08, 0xCE, 0x08, 0x08, 0x4C, 0x00, 0x81], true),        // INC $08; DEC $0808; JMP
            (&[0xE6, 0x3C, 0xC5, 0x3A, 0xF0, 0xFA], true),                    // INC $3C; CMP $3A; BEQ
            (&[0xE6, 0xFB, 0x2C, 0x45, 0x03, 0x50, 0xF9], true),              // INC $FB; BIT $0345; BVC
            (&[0xC5, 0x3A, 0xE6, 0x3C, 0x90, 0xFA], true),                    // CMP $3A; INC $3C; BCC
            (&[0xE6, 0x08, 0xAD, 0x08, 0x60, 0xF0, 0xF9], true),              // INC $08; LDA $6008; BEQ
            (&[0xA9, 0x08, 0xE6, 0x08, 0x4C, 0x00, 0x81], true),              // LDA #$08; INC $08; JMP
            (&[0xE6, 0x1C, 0xD0, 0xFC], false),                               // INC $1C; BNE
            (&[0xE6, 0x1C, 0xF0, 0xFC], false),                               // INC $1C; BEQ
            (&[0xC6, 0x1C, 0x10, 0xFC], false),                               // DEC $1C; BPL
            (&[0xC6, 0x1C, 0x30, 0xFC], false),                               // DEC $1C; BMI
            (&[0xE6, 0x08, 0xA5, 0x08, 0xF0, 0xFA], false),                   // INC $08; LDA $08; BEQ
            (&[0xA5, 0x08, 0xEE, 0x08, 0x08, 0x4C, 0x00, 0x81], false),       // LDA $08; INC $0808; JMP
            (&[0xE6, 0x07, 0xE6, 0x08, 0xAD, 0x08, 0x10, 0xF0, 0xF7], false), // INC $07; INC $08; LDA $1008; BEQ
            (&[0xE6, 0x08, 0xB5, 0x10, 0xF0, 0xFA], false),                   // INC $08; LDA $10,X; BEQ
            (&[0xE6, 0x08, 0xA1, 0x10, 0xF0, 0xFA], false),                   // INC $08; LDA ($10,X); BEQ
            (&[0xF6, 0x08, 0x4C, 0x00, 0x81], false),                         // INC $08,X; JMP
            (&[0xEE, 0x08, 0x60, 0x4C, 0x00, 0x81], false),                   // INC $6008; JMP
            (&[0x06, 0x08, 0x4C, 0x00, 0x81], false),                         // ASL $08; JMP
        ];
        for (code, want) in cases {
            let block = build_block(&arena_with(0x8100, code), 0x8100).unwrap();
            assert_eq!(block.waits, *want, "{code:02X?}");
        }
    }

    #[test]
    fn recognises_loops_that_add_up_while_they_wait() {
        let sums = |at, term, chained| Some(Sum { at, term, chained });
        // None for loops that do not wait.
        let cases: &[(&[u8], Option<Sum>)] = &[
            // LDA $1A; ADC $34; STA $34 (Contra)
            (&[0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], sums(0x34, 0x1A, true)),
            // LDA $34; ADC $1A; STA $34
            (&[0xA5, 0x34, 0x65, 0x1A, 0x85, 0x34], sums(0x34, 0x1A, true)),
            // LDA $1A; CLC; ADC $2D; STA $2D (Salamander)
            (&[0xA5, 0x1A, 0x18, 0x65, 0x2D, 0x85, 0x2D], sums(0x2D, 0x1A, false)),
            // INC $20; CLC; LDA $20; ADC $1B; STA $20 (Akumajou Densetsu)
            (&[0xE6, 0x20, 0x18, 0xA5, 0x20, 0x65, 0x1B, 0x85, 0x20], sums(0x20, 0x1B, false)),
            // DEC $08; LDA $1A; ADC $34; STA $34
            (&[0xC6, 0x08, 0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], sums(0x34, 0x1A, true)),
            // LDA $081A; ADC $34; STA $1034: mirrors
            (&[0xAD, 0x1A, 0x08, 0x65, 0x34, 0x8D, 0x34, 0x10], sums(0x34, 0x1A, true)),
            // The sum of what it counts: INC $1A; CLC; LDA $1A; ADC $34; STA $34, and with a mirror
            (&[0xE6, 0x1A, 0x18, 0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], None),
            (&[0xEE, 0x1A, 0x08, 0x18, 0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], None),
            // The count wraps without a carry: INC $34; LDA $34; ADC $1A; STA $34
            (&[0xE6, 0x34, 0xA5, 0x34, 0x65, 0x1A, 0x85, 0x34], None),
            // Doubled: LDA $34; ADC $34; STA $34
            (&[0xA5, 0x34, 0x65, 0x34, 0x85, 0x34], None),
            // Not added up: LDA $1A; ADC $34; STA $35
            (&[0xA5, 0x1A, 0x65, 0x34, 0x85, 0x35], None),
            // Counted between: LDA $34; INC $34; CLC; ADC $1A; STA $34, and after: ...; STA $34; INC $08
            (&[0xA5, 0x34, 0xE6, 0x34, 0x18, 0x65, 0x1A, 0x85, 0x34], None),
            (&[0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34, 0xE6, 0x08], None),
            // INC $08,X; LDA $1A; ADC $34; STA $34, and with INC $6008
            (&[0xF6, 0x08, 0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], None),
            (&[0xEE, 0x08, 0x60, 0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], None),
            // SEC; LDA $1A; ADC $34; STA $34
            (&[0x38, 0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34], None),
            // No LDA, or two: ADC $34; STA $34 and LDA $1A; LDA $1B; ADC $34; STA $34
            (&[0x65, 0x34, 0x85, 0x34], None),
            (&[0xA5, 0x1A, 0xA5, 0x1B, 0x65, 0x34, 0x85, 0x34], None),
            // LDA $1A; SBC $34; STA $34 and LDA $1A; ADC $34; STX $34
            (&[0xA5, 0x1A, 0xE5, 0x34, 0x85, 0x34], None),
            (&[0xA5, 0x1A, 0x65, 0x34, 0x86, 0x34], None),
            // LDA #$34; ADC $34; STA $34 and LDA $1A,X; ADC $34; STA $34
            (&[0xA9, 0x34, 0x65, 0x34, 0x85, 0x34], None),
            (&[0xB5, 0x1A, 0x65, 0x34, 0x85, 0x34], None),
            // Out of internal RAM: LDA $601A; ADC $34; STA $34 and LDA $1A; ADC $6034; STA $6034
            (&[0xAD, 0x1A, 0x60, 0x65, 0x34, 0x85, 0x34], None),
            (&[0xA5, 0x1A, 0x6D, 0x34, 0x60, 0x8D, 0x34, 0x60], None),
        ];
        let block = |code: &[u8]| build_block(&arena_with(0x8100, code), 0x8100).unwrap();
        for (code, want) in cases {
            let b = block(&[code, &[0x4C, 0x00, 0x81][..]].concat());
            assert_eq!((sum(&b.insns), b.waits), (*want, want.is_some()), "{code:02X?}");
        }
        // Not back to the start: LDA $1A; ADC $34; STA $34; JMP $8102. With a branch: ...; BNE $8100.
        assert!(!block(&[0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34, 0x4C, 0x02, 0x81]).waits);
        assert!(!block(&[0xA5, 0x1A, 0x65, 0x34, 0x85, 0x34, 0xD0, 0xF8]).waits);
    }

    #[test]
    fn ram_blocks_self_check_and_stop_after_self_store() {
        // $0200: LDA #0; STA $0203 (stores into the block itself); NOP
        let a = arena_with(0x0200, &[0xA9, 0x00, 0x8D, 0x03, 0x02, 0xEA]);
        let b = build_block(&a, 0x0200).unwrap();
        assert!(b.self_check);
        assert_eq!(b.insns.len(), 2);
        assert_eq!(b.end, BlockEnd::Static(0x0205));
        assert_eq!(b.bytes, vec![0xA9, 0x00, 0x8D, 0x03, 0x02]);
    }

    #[test]
    fn ram_blocks_stop_after_stores_into_later_code() {
        // $0200: STA $0204 (the INX after the NOP); NOP; INX; NOP
        let a = arena_with(0x0200, &[0x8D, 0x04, 0x02, 0xEA, 0xE8, 0xEA]);
        let b = build_block(&a, 0x0200).unwrap();
        assert_eq!(b.insns.len(), 1);
        assert_eq!(b.end, BlockEnd::Static(0x0203));
        assert_eq!(b.max_cycles, 4);
        // Stores elsewhere in RAM do not split the block.
        let a = arena_with(0x0200, &[0x8D, 0x00, 0x03, 0xEA, 0xE8, 0xEA, 0x4C, 0x00, 0x02]);
        assert_eq!(build_block(&a, 0x0200).unwrap().insns.len(), 5);
    }

    #[test]
    fn jumps_in_writable_memory_read_their_target_as_they_run() {
        // INX; JMP $0300
        let code = [0xE8, 0x4C, 0x00, 0x03];
        for at in [0x0200, 0x0A00, 0x6000] {
            let b = build_block(&arena_with(at, &code), at).unwrap();
            assert_eq!((b.insns[1].mem, b.end), (MemClass::Operand, BlockEnd::Indirect), "${at:04X}");
            assert_eq!(b.bytes, [0xE8, 0x4C], "${at:04X}: the block holds for any target");
            assert_eq!(b.max_cycles, 2 + 3);
        }
        let b = build_block(&arena_with(0x8000, &code), 0x8000).unwrap();
        assert_eq!((b.insns[1].mem, b.end), (MemClass::None, BlockEnd::Static(0x0300)), "ROM keeps its target");
        // JSR and JMP (ind) keep their operands: LDA $10; JSR $0300 and JMP ($0300).
        for (code, end) in
            [(&[0xA5, 0x10, 0x20, 0x00, 0x03][..], BlockEnd::Static(0x0300)), (&[0x6C, 0x00, 0x03], BlockEnd::Indirect)]
        {
            let b = build_block(&arena_with(0x0200, code), 0x0200).unwrap();
            assert_eq!((b.end, &b.bytes[..]), (end, code));
        }
        // STA $0204; JMP $0300: the store into the operand ends the block, all of whose bytes count.
        let b = build_block(&arena_with(0x0200, &[0x8D, 0x04, 0x02, 0x4C, 0x00, 0x03]), 0x0200).unwrap();
        assert_eq!((b.end, &b.bytes[..]), (BlockEnd::Static(0x0203), &[0x8D, 0x04, 0x02][..]));
    }

    #[test]
    fn pushes_end_blocks_in_the_stack_page() {
        // PHP; NOP; NOP; JMP: in the stack page the push may overwrite the NOPs.
        let code = [0x08, 0xEA, 0xEA, 0x4C, 0x00, 0x02];
        let b = build_block(&arena_with(0x0180, &code), 0x0180).unwrap();
        assert_eq!((b.insns.len(), b.end), (1, BlockEnd::Static(0x0181)));
        let b = build_block(&arena_with(0x0980, &code), 0x0980).unwrap();
        assert_eq!(b.insns.len(), 1, "stack page mirror");
        let b = build_block(&arena_with(0x0280, &code), 0x0280).unwrap();
        assert_eq!(b.insns.len(), 4);
    }
}
