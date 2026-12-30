//! What the JIT compiles: blocks of the 68000's instructions, decoded with the core's table, with
//! the cycles that the interpreter takes for each.
//!
//! A block starts anywhere and goes on past branches that are not taken, up to an instruction
//! that always goes elsewhere, one that is left to the interpreter ([`compiles`]) or a limit.
//! Compiled code reaches ROM and RAM itself, and has the bus reach a device for the instructions
//! that do nothing before that ([`DeviceAccess`]). Any other that finds no memory at an address is
//! run by the interpreter, before any of it was done.

use okmd_core::arena::{ATTR_READ, ATTR_WRITE, Arena, PAGE_SHIFT, PAGE_SIZE, RAM_START};
use okmd_core::bus::{Bus as Console, DataLoop, is_data_port, is_device, is_vdp_status};
use okmd_core::m68k::alu::{N, X, Z, holds};
use okmd_core::m68k::decode::{Alu, BitOp, Cond, Count, Ea, Op, Shift, Size, Unary, decode};
use okmd_core::m68k::{self, Bus, Cpu, Regs};

/// Instructions in a block at most.
const MOST: usize = 32;
/// Cycles that a block may take, at most, up to the start of its last instruction. The longer it
/// is, the earlier before an event it cannot be entered any more.
const LONGEST: u32 = 200;
/// Words of the longest instruction.
const WORDS: usize = 5;

/// A decoded instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub pc: u32,
    pub op: Op,
    /// Its words, `count` of them.
    pub words: [u16; WORDS],
    pub count: u32,
    /// The cycles it takes, without those that depend on data. A conditional branch, or DBcc,
    /// takes these when it goes on with the next instruction,
    pub cycles: u32,
    /// and these when it goes elsewhere.
    pub taken: u32,
    /// The most cycles that data can add.
    pub more: u32,
    /// Something after it may see the flags N, Z, V and C that it leaves, and X.
    pub flags_seen: bool,
    pub x_seen: bool,
    /// Its last access, if that may reach a device from compiled code.
    pub device: Option<DeviceAccess>,
    /// The words, a bit for each, that the code reads as it runs: displacements in RAM
    /// ([`displacements`]) that the program changes.
    pub varying: u8,
}

/// The last access of an instruction that has done nothing before it but read memory, and writes no
/// more after it: a device's side effects then come once, whatever the instruction finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceAccess {
    pub write: bool,
    /// The cycles from the start of the instruction to it.
    pub before: u32,
    /// The address of the word that the processor has fetched last before it.
    pub fetched: u32,
}

impl Insn {
    pub fn next_pc(&self) -> u32 {
        self.pc.wrapping_add(2 * self.count)
    }

    /// Where a branch goes.
    pub fn target(&self) -> u32 {
        let short = self.words[0] as u8;
        let long = matches!(self.op, Op::Dbcc { .. }) || short == 0;
        let offset = if long { self.words[1] as i16 as u32 } else { short as i8 as u32 };
        self.pc.wrapping_add(2).wrapping_add(offset)
    }
}

/// Where a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// With an instruction that goes elsewhere.
    Control,
    /// At an instruction in another block.
    Next(u32),
    /// At one that the interpreter runs.
    Interpret(u32),
}

#[derive(Debug, Clone)]
pub struct Block {
    pub pc: u32,
    pub insns: Vec<Insn>,
    pub end: BlockEnd,
    /// It is in RAM: its code compares its words on entry, but those that vary ([`Insn::varying`]).
    pub in_ram: bool,
    /// Cycles, at most, up to the start of the last instruction.
    pub lead: u32,
}

impl Block {
    /// The address after the last instruction.
    pub fn end_pc(&self) -> u32 {
        self.insns.last().map_or(self.pc, Insn::next_pc)
    }
}

/// The word at an even address, if it is in memory that can be read with a plain load.
pub fn code_word(arena: &Arena, pc: u32) -> Option<u16> {
    let addr = pc & 0xFF_FFFE;
    (arena.attr(addr) & ATTR_READ != 0)
        // SAFETY: the page is mapped readable, and holds both bytes, as the address is even.
        .then(|| u16::from_be_bytes(unsafe { arena.base().add(addr as usize).cast::<[u8; 2]>().read() }))
}

/// Whether code can be entered at `pc`: the words that the processor prefetches there are in
/// memory.
pub fn enterable(arena: &Arena, pc: u32) -> bool {
    pc & 1 == 0 && code_word(arena, pc).is_some() && code_word(arena, pc.wrapping_add(2)).is_some()
}

/// An instruction that the JIT compiles. The interpreter runs those that are rare, those that cause
/// exceptions, and those whose timing depends on data in ways not worth compiling. It also has those
/// that change the mode of the processor as they run, by the status register's upper byte.
pub fn compiles(op: Op) -> bool {
    match op {
        Op::Move { .. }
        | Op::Movea { .. }
        | Op::Moveq { .. }
        | Op::AluReg { .. }
        | Op::AluEa { .. }
        | Op::AluAddr { .. }
        | Op::AluImm { .. }
        | Op::Quick { .. }
        | Op::Scc { .. }
        | Op::Dbcc { .. }
        | Op::Bcc { .. }
        | Op::Bsr
        | Op::Jmp { .. }
        | Op::Jsr { .. }
        | Op::Lea { .. }
        | Op::Pea { .. }
        | Op::MovemStore { .. }
        | Op::MovemLoad { .. }
        | Op::Mul { .. }
        | Op::Swap { .. }
        | Op::Ext { .. }
        | Op::Exg { .. }
        | Op::MoveToCcr { .. }
        | Op::MoveToSr { .. }
        | Op::MoveFromSr { .. }
        | Op::ImmSr { .. }
        | Op::Rte
        | Op::Rts
        | Op::Nop => true,
        Op::Unary { op, ea, .. } => op != Unary::Negx || !ea.memory(),
        Op::Extended { mem, .. } => !mem,
        Op::Cmpm { x, y, .. } => x != y,
        Op::Link { an } | Op::Unlk { an } => an != 7,
        Op::Bit { ea, .. } => ea != Ea::Imm,
        Op::ShiftReg { op, sz, count, .. } => match (op, count) {
            (_, Count::Imm(n)) => u32::from(n) < 8 * sz.bytes(),
            (Shift::Rox, Count::D(_)) => false,
            (_, Count::D(_)) => true,
        },
        Op::ShiftMem { op, .. } => matches!(op, Shift::As | Shift::Ls),
        _ => false,
    }
}

/// It always goes elsewhere.
fn leaves(op: Op) -> bool {
    match op {
        Op::Bcc { cond } => cond == Cond::T,
        Op::Bsr | Op::Jmp { .. } | Op::Jsr { .. } | Op::Rts | Op::Rte | Op::Dbcc { .. } => true,
        _ => false,
    }
}

/// How an instruction treats N, Z, V and C, and X.
#[derive(Debug, Clone, Copy, Default)]
struct Flags {
    reads: bool,
    /// Sets all four.
    writes: bool,
    reads_x: bool,
    writes_x: bool,
    /// It may leave the block before it is done: at an access that finds no memory, or a branch.
    may_leave: bool,
}

fn flags(op: Op) -> Flags {
    let f = Flags::default();
    let all = |leave: bool| Flags { writes: true, may_leave: leave, ..f };
    let arithmetic = |op: Alu, leave: bool| Flags { writes_x: matches!(op, Alu::Add | Alu::Sub), ..all(leave) };
    match op {
        Op::Move { src, dst, .. } => all(src.memory() || dst.memory()),
        Op::Moveq { .. } | Op::Swap { .. } | Op::Ext { .. } => all(false),
        Op::Mul { src, .. } => all(src.memory()),
        Op::AluReg { op, src, .. } => arithmetic(op, src.memory()),
        Op::AluEa { op, dst, .. } | Op::AluImm { op, dst, .. } => arithmetic(op, dst.memory()),
        Op::Quick { dst: Ea::A(_), .. } | Op::Exg { .. } | Op::Lea { .. } | Op::Nop => f,
        Op::Quick { op, dst, .. } => arithmetic(op, dst.memory()),
        Op::AluAddr { op: Alu::Cmp, src, .. } => all(src.memory()),
        Op::Movea { src, .. } | Op::AluAddr { src, .. } => Flags { may_leave: src.memory(), ..f },
        Op::Unary { op, ea, .. } => Flags {
            writes_x: matches!(op, Unary::Neg | Unary::Negx),
            reads_x: op == Unary::Negx,
            // Z stays when the result is 0.
            reads: op == Unary::Negx,
            ..all(ea.memory())
        },
        Op::Extended { .. } => Flags { reads: true, reads_x: true, writes_x: true, ..all(false) },
        Op::Cmpm { .. } => all(true),
        Op::ShiftReg { op, count, .. } => Flags {
            writes_x: op != Shift::Ro,
            // A shift by 0 leaves X, and one by more than 31 is left to the interpreter.
            reads_x: op == Shift::Rox || matches!(count, Count::D(_)),
            ..all(matches!(count, Count::D(_)))
        },
        Op::ShiftMem { op, .. } => Flags { writes_x: op != Shift::Ro, ..all(true) },
        Op::MoveToCcr { ea } => Flags { writes_x: true, ..all(ea.memory()) },
        // Only Z changes.
        Op::Bit { ea, .. } => Flags { reads: true, may_leave: ea.memory(), ..f },
        Op::Scc { ea, .. } => Flags { reads: true, may_leave: ea.memory(), ..f },
        // What is left reaches memory, goes elsewhere, or is about the status register.
        _ => Flags { reads: true, reads_x: true, may_leave: true, ..f },
    }
}

/// A bus of one instruction, to find out the cycles that it takes in the interpreter: its own
/// words, and zeros everywhere else.
struct Probe<'a> {
    pc: u32,
    words: &'a [u16],
    cycles: u32,
    /// The cycles up to the end of the last read that is not one of its words, and of the last write.
    read: u32,
    write: u32,
    /// How far from its first word the word is that was fetched last before either.
    fetched: u32,
    fetch: u32,
}

impl Probe<'_> {
    fn access(&mut self) -> u32 {
        self.cycles += 4;
        self.fetched = self.fetch;
        self.cycles
    }
}

impl Bus for Probe<'_> {
    fn idle(&mut self, cycles: u32) {
        self.cycles += cycles;
    }

    fn read16(&mut self, _: u32) -> u16 {
        self.read = self.access();
        0
    }

    fn read8(&mut self, _: u32) -> u8 {
        self.read = self.access();
        0
    }

    fn write16(&mut self, _: u32, _: u16) {
        self.write = self.access();
    }

    fn write8(&mut self, _: u32, _: u8) {
        self.write = self.access();
    }

    fn fetch(&mut self, addr: u32) -> u16 {
        self.cycles += 4;
        self.fetch = addr.wrapping_sub(self.pc);
        self.words.get((self.fetch / 2) as usize).copied().unwrap_or(0)
    }

    fn read_modify_write(&mut self, _: u32) -> u8 {
        self.cycles += 10;
        0
    }

    fn reset_devices(&mut self) {}

    fn acknowledge(&mut self, _: u8) -> u8 {
        0
    }
}

/// Runs an instruction in the interpreter with the condition codes `ccr`, all registers 0 but for
/// `count` in the data registers.
fn probe(pc: u32, words: &[u16], ccr: u8, count: u32) -> Probe<'_> {
    // An even address that branches do not wrap from.
    let pc = pc & 0xFF_FFFE | 0x100_0000;
    let mut cpu = Cpu { regs: m68k::Regs { d: [count; 8], pc, ccr, system: 0x27, ..m68k::Regs::default() } };
    cpu.regs.ir = words[0];
    cpu.regs.irc = words.get(1).copied().unwrap_or(0);
    // It has fetched its second word, whether that is one of its own or not.
    let mut bus = Probe { pc, words, cycles: 0, read: 0, write: 0, fetched: 2, fetch: 2 };
    cpu.step(&mut bus);
    bus
}

/// The words of an instruction to [`probe`] it with: with even addresses, and a factor that takes
/// no more than any.
fn probed(op: Op, words: &[u16; WORDS]) -> [u16; WORDS] {
    let mut probed = *words;
    match op {
        Op::Mul { src: Ea::Imm, .. } => probed[1] = 0,
        Op::MovemStore { .. } | Op::MovemLoad { .. } => probed[2] &= !1,
        _ => probed[1..].iter_mut().for_each(|w| *w &= !1),
    }
    probed
}

/// The condition codes that a condition holds with, or does not.
fn ccr_for(cond: Cond, holds_it: bool) -> Option<u8> {
    (0..16).find(|&ccr| holds(cond, ccr) == holds_it)
}

/// The operands of an instruction that are in memory: whether the instruction reads each, and
/// writes it. What a jump and LEA work out are none.
fn accesses(op: Op) -> [Option<(Ea, bool, bool)>; 2] {
    match op {
        Op::Move { src, dst, .. } => [Some((src, true, false)), Some((dst, false, true))],
        Op::Movea { src, .. } | Op::AluReg { src, .. } | Op::AluAddr { src, .. } | Op::Mul { src, .. } => {
            [Some((src, true, false)), None]
        }
        Op::AluImm { op: Alu::Cmp, dst: ea, .. }
        | Op::Unary { op: Unary::Tst, ea, .. }
        | Op::MoveToCcr { ea }
        | Op::MoveToSr { ea }
        | Op::Bit { op: BitOp::Tst, ea, .. } => [Some((ea, true, false)), None],
        Op::AluEa { dst: ea, .. }
        | Op::AluImm { dst: ea, .. }
        | Op::Quick { dst: ea, .. }
        | Op::Unary { ea, .. }
        | Op::Bit { ea, .. }
        | Op::Scc { ea, .. }
        | Op::MoveFromSr { ea }
        | Op::ShiftMem { ea, .. } => [Some((ea, true, true)), None],
        _ => [None, None],
    }
}

/// Whether the last access of an instruction may be a device's ([`DeviceAccess`]), and if so, whether
/// it is a write. MOVE to the status register is not among them, as what it reads may show that it is
/// the interpreter's.
fn reaches_device(op: Op) -> Option<bool> {
    match op {
        // -(An) has the low word of a long go first.
        Op::Move { sz: Size::L, dst: Ea::Dec(_), .. } => None,
        Op::Move { dst, .. } if dst.memory() => Some(true),
        Op::Move { src: ea, .. }
        | Op::Movea { src: ea, .. }
        | Op::AluReg { src: ea, .. }
        | Op::AluAddr { src: ea, .. }
        | Op::Mul { src: ea, .. }
        | Op::AluImm { op: Alu::Cmp, dst: ea, .. }
        | Op::Unary { op: Unary::Tst, ea, .. }
        | Op::MoveToCcr { ea }
        | Op::Bit { op: BitOp::Tst, ea, .. } => ea.memory().then_some(false),
        _ => None,
    }
}

/// The size of an instruction's operands in memory.
fn size(op: Op) -> Size {
    match op {
        Op::Move { sz, .. }
        | Op::Movea { sz, .. }
        | Op::AluReg { sz, .. }
        | Op::AluEa { sz, .. }
        | Op::AluAddr { sz, .. }
        | Op::AluImm { sz, .. }
        | Op::Quick { sz, .. }
        | Op::Unary { sz, .. } => sz,
        Op::Bit { .. } | Op::Scc { .. } => Size::B,
        _ => Size::W,
    }
}

/// An address that is in the instruction: `at` is that of the operand's first word, `words` its
/// words.
pub fn constant(ea: Ea, at: u32, words: &[u16]) -> Option<u32> {
    Some(match ea {
        Ea::AbsW => words[0] as i16 as u32,
        Ea::AbsL => u32::from(words[0]) << 16 | u32::from(words[1]),
        Ea::PcDisp => at.wrapping_add(words[0] as i16 as u32),
        _ => return None,
    })
}

/// Which of an instruction's words is the first of its operands in memory ([`accesses`]).
fn operand_word(op: Op) -> usize {
    match op {
        Op::AluImm { sz, .. } => 1 + Ea::Imm.words(sz) as usize,
        Op::Bit { dn: None, .. } => 2,
        _ => 1,
    }
}

/// The words of an instruction, a bit for each, that are displacements of its operands in memory from
/// an address register. Neither its cycles nor how it is compiled go by them.
pub fn displacements(insn: &Insn) -> u8 {
    let (mut word, mut found) = (operand_word(insn.op), 0);
    for (ea, ..) in accesses(insn.op).into_iter().flatten() {
        found |= u8::from(matches!(ea, Ea::Disp(_))) << word;
        word += ea.words(size(insn.op)) as usize;
    }
    found
}

/// Whether what the instruction reaches at addresses that it has in itself is there for compiled
/// code: memory for its operands, or a device for the one that may be a device's, and code where it
/// goes.
fn reaches(arena: &Arena, insn: &Insn) -> bool {
    match insn.op {
        Op::Bcc { .. } | Op::Dbcc { .. } | Op::Bsr => return enterable(arena, insn.target()),
        Op::Jmp { ea } | Op::Jsr { ea } => {
            return constant(ea, insn.pc.wrapping_add(2), &insn.words[1..]).is_none_or(|a| enterable(arena, a));
        }
        _ => {}
    }
    let sz = size(insn.op);
    let mut word = operand_word(insn.op);
    let mut moved = None;
    for (ea, reads, writes) in accesses(insn.op).into_iter().flatten() {
        let words = &insn.words[word..];
        if let Some(addr) = constant(ea, insn.pc.wrapping_add(2 * word as u32), words) {
            let odd = addr & 1 != 0 && sz != Size::B;
            let last = addr.wrapping_add(sz.bytes() - 1) & 0xFF_FFFF;
            let wanted = if reads { ATTR_READ } else { 0 } | if writes { ATTR_WRITE } else { 0 };
            let memory = |a: u32| arena.attr(a & 0xFF_FFFF) & wanted == wanted;
            let device = |a: u32| insn.device.is_some_and(|d| d.write == writes) && is_device(a);
            if odd || last < addr & 0xFF_FFFF || ![addr, last].iter().all(|&a| memory(a) || device(a)) {
                return false;
            }
        }
        // An index of 16 bits that the other operand has moved.
        if matches!(ea, Ea::Index(_))
            && moved.is_some_and(|r| words[0] >> 12 == 8 + u16::from(r) && words[0] & 0x800 == 0)
        {
            return false;
        }
        moved = match ea {
            Ea::Inc(r) | Ea::Dec(r) => Some(r),
            _ => None,
        };
        word += ea.words(sz) as usize;
    }
    true
}

/// The instruction at `pc`, if the JIT compiles it and can do so there.
fn decode_insn(arena: &Arena, pc: u32) -> Option<Insn> {
    read_insn(arena, pc).filter(|insn| reaches(arena, insn))
}

/// The same whatever it reaches.
fn read_insn(arena: &Arena, pc: u32) -> Option<Insn> {
    let read = |a: u32| code_word(arena, a);
    let opcode = read(pc)?;
    let op = decode(opcode);
    if !compiles(op) {
        return None;
    }
    let count = op.words(opcode);
    if (pc & 0xFF_FFFF) + 2 * (count + 2) > 0x100_0000 {
        return None;
    }
    let mut words = [0; WORDS];
    // The processor also has the two words after it when it is done.
    for i in 0..count + 2 {
        let word = read(pc.wrapping_add(2 * i))?;
        if i < count {
            words[i as usize] = word;
        }
    }
    let probed = probed(op, &words);
    let probed = &probed[..count as usize];
    let cycles = |ccr: u8, count_in_d: u32| probe(pc, probed, ccr, count_in_d).cycles;
    let any = probe(pc, probed, 0, 0);
    let (mut not, mut taken) = (any.cycles, 0);
    let mut more = 0;
    match op {
        Op::Bcc { cond } => {
            taken = cycles(ccr_for(cond, true)?, 0);
            if let Some(ccr) = ccr_for(cond, false) {
                not = cycles(ccr, 0);
            }
        }
        Op::Dbcc { cond, .. } => {
            // With the condition not met: the count is over, or not.
            if let Some(ccr) = ccr_for(cond, false) {
                (not, taken) = (cycles(ccr, 0), cycles(ccr, 1));
            }
        }
        Op::Scc { cond, ea: Ea::D(_) } => {
            not = ccr_for(cond, false).map_or(6, |ccr| cycles(ccr, 0));
            more = if cond == Cond::T { 0 } else { 2 };
        }
        Op::Mul { .. } => more = 32,
        Op::ShiftReg { count: Count::D(_), .. } => more = 62,
        Op::Bit { op, dn: Some(_), ea: Ea::D(_) } if op != BitOp::Tst => more = 2,
        _ => {}
    }
    let device = reaches_device(op).map(|write| {
        let end = if write { any.write } else { any.read };
        // The two accesses of a long follow each other.
        let before = end - 4 * size(op).bytes().div_ceil(2);
        DeviceAccess { write, before, fetched: pc.wrapping_add(any.fetched) }
    });
    Some(Insn { pc, op, words, count, cycles: not, taken, more, flags_seen: true, x_seen: true, device, varying: 0 })
}

/// The block at `pc`.
pub fn decode_block(arena: &Arena, pc: u32) -> Block {
    let in_ram = pc & 0xFF_FFFF >= RAM_START;
    let mut insns: Vec<Insn> = Vec::with_capacity(MOST);
    let (mut at, mut lead, mut spent) = (pc, 0, 0);
    let end = loop {
        if insns.len() == MOST || spent > LONGEST {
            break BlockEnd::Next(at);
        }
        let Some(insn) = decode_insn(arena, at) else { break BlockEnd::Interpret(at) };
        lead = spent;
        spent += insn.cycles + insn.more;
        at = insn.next_pc();
        insns.push(insn);
        if leaves(insn.op) {
            break BlockEnd::Control;
        }
    };
    let mut block = Block { pc, insns, end, in_ram, lead };
    see_flags(&mut block);
    block
}

/// Instructions in a polling loop, at most.
pub const MAX_POLL_INSNS: usize = okmd_core::sub::ahead::MOST_POLLING;

/// A loop that waits for something in memory or of a device to change, or for an interrupt
/// ([`poll_loop`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollLoop {
    /// The address after its last instruction.
    pub end: u32,
    pub reads: Vec<PolledRead>,
    /// What it does with what a device gives, if its first instruction is the only one to read, a
    /// byte or a word.
    pub device: Option<PolledDevice>,
}

/// A read of a polling loop: `bytes` of them at `offset`, from an address register if `base` names
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolledRead {
    base: Option<u8>,
    offset: u32,
    bytes: u32,
}

/// Iterations of a polling loop whose first instruction reads a device. All that they leave in the
/// registers is made of constants and of what that read gave last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolledDevice {
    /// The bits of it that decide where the loop's branches go.
    pub tested: u16,
    /// The cycles of each instruction of an iteration that goes through all of them,
    pub cycles: Vec<u32>,
    /// and those up to the end of the read.
    pub read: u32,
}

/// The bus of a polling loop that is in memory and reads the VDP's status, whose bits that are connected
/// are `status`, for [`Cpu::step`] to do again what the loop does with them.
struct StatusBus<'a> {
    arena: &'a Arena,
    status: u16,
    /// The word fetched last, which has the others.
    open: u16,
}

impl Bus for StatusBus<'_> {
    fn idle(&mut self, _: u32) {}

    fn read16(&mut self, _: u32) -> u16 {
        self.status | self.open & 0xFC00
    }

    fn read8(&mut self, addr: u32) -> u8 {
        self.read16(addr).to_be_bytes()[(addr & 1) as usize]
    }

    fn write16(&mut self, _: u32, _: u16) {}

    fn write8(&mut self, _: u32, _: u8) {}

    fn fetch(&mut self, addr: u32) -> u16 {
        self.open = code_word(self.arena, addr).unwrap_or(self.open);
        self.open
    }

    fn read_modify_write(&mut self, addr: u32) -> u8 {
        self.read8(addr)
    }

    fn reset_devices(&mut self) {}

    fn acknowledge(&mut self, _: u8) -> u8 {
        0
    }
}

impl PolledDevice {
    /// Has `cpu`, which is at the start of the loop, be where it is `at` instructions into an iteration,
    /// or at the start of the next one for 0, if the last read of the VDP's status gave `status`. What
    /// earlier ones gave is seen no more then.
    pub fn go_on(&self, cpu: &mut Cpu, arena: &Arena, status: u16, at: usize) {
        let mut bus = StatusBus { arena, status, open: cpu.regs.irc };
        for _ in 0..if at == 0 { self.cycles.len() } else { at } {
            cpu.step(&mut bus);
        }
    }
}

impl PolledRead {
    /// Where it reads with the address registers `a`.
    fn address(&self, a: &[u32; 8]) -> u32 {
        self.base.map_or(0, |r| a[usize::from(r)]).wrapping_add(self.offset)
    }

    /// What it reads with the address registers `a`, if it is all in memory that can be read with
    /// a plain load.
    pub fn value(&self, arena: &Arena, a: &[u32; 8]) -> Option<u32> {
        let addr = self.address(a);
        (0..self.bytes).try_fold(0, |v, i| Some(v << 8 | u32::from(arena.read(addr.wrapping_add(i) & 0xFF_FFFF)?)))
    }

    /// Which bits of the VDP's status are the bits `tested` of what it reads, if it reads that.
    pub fn status_bits(&self, tested: u16, a: &[u32; 8]) -> Option<u16> {
        let addr = self.address(a);
        match (self.bytes, addr & 1) {
            _ if !is_vdp_status(addr) => None,
            (1, 0) => Some(tested << 8),
            (1, _) | (2, 0) => Some(tested),
            _ => None,
        }
    }
}

/// Words of a polling loop, at most.
const MAX_POLL_WORDS: usize = MAX_POLL_INSNS * WORDS;

/// Whether a word within a polling loop's length from `pc` on may be a branch back to it: without
/// one there is no loop to decode.
fn branches_back(arena: &Arena, pc: u32) -> bool {
    // The words and the one after them, 0 where there are none to read: that is no branch, nor the
    // offset of one that goes back. They take one look at each page that they are in.
    let mut bytes = [0; 2 * MAX_POLL_WORDS + 2];
    let (mut at, mut rest) = (pc & 0xFF_FFFE, &mut bytes[..]);
    while !rest.is_empty() {
        let len = rest.len().min(PAGE_SIZE - at as usize % PAGE_SIZE);
        let (now, later) = rest.split_at_mut(len);
        if let Some(page) = arena.read_page_from(at) {
            now.copy_from_slice(&page[..len]);
        }
        (at, rest) = (at.wrapping_add(len as u32) & 0xFF_FFFF, later);
    }
    let words: [u16; MAX_POLL_WORDS + 1] =
        std::array::from_fn(|i| u16::from_be_bytes([bytes[2 * i], bytes[2 * i + 1]]));
    // Without a branch for each: the compiler has many compared at once.
    words.iter().zip(&words[1..]).zip(1..).fold(false, |any, ((&word, &next), i)| {
        let back = (-2 * i) as u16;
        any | (word >> 12 == 6) & ((word as u8 == back as u8) | (word as u8 == 0) & (next == back))
    })
}

/// The polling loop in ROM at `pc`, if there is one: instructions that only read at the same
/// addresses each time, test and compare it or load it into data registers, and a branch back to
/// the first. Games wait so for the vertical interrupt's routine to change a byte of RAM, for most
/// of a frame, or for the VDP to be done with DMA.
///
/// What such an iteration leaves in the registers is made of what it read and of constants. If
/// that is memory, it soon leaves them as they were, and those after it do the same in the same
/// time, until an interrupt comes or the Z80 writes to what they read, both of which only
/// [`okmd_core::bus::Bus::events`] brings: the dispatcher skips them up to there. If it is the
/// VDP's status, it skips those that find it alike in the bits that matter ([`PolledDevice`]).
pub fn poll_loop(arena: &Arena, pc: u32) -> Option<PollLoop> {
    if pc & 0xFF_FFFF >= RAM_START || !branches_back(arena, pc) {
        return None;
    }
    let mut insns: Vec<Insn> = Vec::new();
    let mut reads = Vec::new();
    loop {
        // What it reads need not be memory.
        let insn = read_insn(arena, insns.last().map_or(pc, Insn::next_pc))?;
        insns.push(insn);
        match insn.op {
            Op::Bcc { .. } if insn.target() == pc => break,
            _ if insns.len() == MAX_POLL_INSNS || leaves(insn.op) => return None,
            Op::Bcc { .. } | Op::Moveq { .. } | Op::Nop => continue,
            Op::AluImm { op: Alu::And | Alu::Or, dst: Ea::D(_), .. } => continue,
            Op::Move { src, dst: Ea::D(_), .. } if src.memory() || src == Ea::Imm => {}
            Op::Unary { op: Unary::Tst, .. }
            | Op::Bit { op: BitOp::Tst, .. }
            | Op::AluImm { op: Alu::Cmp, .. }
            | Op::AluReg { op: Alu::Cmp, .. }
            | Op::AluAddr { op: Alu::Cmp, .. } => {}
            _ => return None,
        }
        let (Some((ea, ..)), sz) = (accesses(insn.op)[0], size(insn.op)) else { return None };
        if !ea.memory() {
            continue;
        }
        let word = operand_word(insn.op);
        let words = &insn.words[word..];
        let (base, offset) = match ea {
            Ea::Ind(r) => (Some(r), 0),
            Ea::Disp(r) => (Some(r), words[0] as i16 as u32),
            _ => (None, constant(ea, insn.pc.wrapping_add(2 * word as u32), words)?),
        };
        reads.push(PolledRead { base, offset, bytes: sz.bytes() });
    }
    let last = insns[insns.len() - 1];
    Some(PollLoop { end: last.next_pc(), device: if reads.len() == 1 { polled_device(&insns) } else { None }, reads })
}

/// How the polling loop `insns`, which reads once, treats what it reads, if its first instruction
/// does and it is no long word.
fn polled_device(insns: &[Insn]) -> Option<PolledDevice> {
    let (first, rest) = insns.split_first()?;
    accesses(first.op)[0].filter(|(ea, ..)| ea.memory())?;
    let all = u16::try_from(size(first.op).mask()).ok()?;
    // The register that it is loaded into, and the bits that are still there.
    let (loaded, mut held) = match first.op {
        Op::Move { dst: Ea::D(r), .. } => (Some(r), all),
        _ => (None, 0),
    };
    // Those that Z and the other flags are made of. The number of a bit in a register is not looked
    // at. A test of a bit leaves the other flags as the last iteration did.
    let mut zero = match first.op {
        Op::Bit { dn: None, .. } => 1 << (first.words[1] & 7),
        _ => all,
    };
    let mut others = all;
    let mut tested = 0;
    for insn in rest {
        let in_loaded = |ea: Ea| loaded.is_some_and(|r| ea == Ea::D(r));
        let immediate = |sz: Size| match sz {
            Size::L => insn.words[2],
            _ => insn.words[1],
        };
        match insn.op {
            Op::Nop => continue,
            Op::Bcc { cond: Cond::T } => continue,
            Op::Bcc { cond } => {
                tested |= if matches!(cond, Cond::Eq | Cond::Ne) { zero } else { zero | others };
                continue;
            }
            Op::Bit { dn, ea, .. } => {
                zero = match dn {
                    _ if !in_loaded(ea) => 0,
                    None => held & 1_u32.wrapping_shl(insn.words[1].into()) as u16,
                    Some(_) => held,
                };
                continue;
            }
            Op::Moveq { dn } if loaded == Some(dn) => held = 0,
            Op::Move { sz, dst, .. } if in_loaded(dst) => held &= !(sz.mask() as u16),
            Op::AluImm { op: Alu::And, sz, dst } if in_loaded(dst) => held &= immediate(sz) | !(sz.mask() as u16),
            Op::AluImm { op: Alu::Or, sz, dst } if in_loaded(dst) => held &= !(immediate(sz) & sz.mask() as u16),
            _ => {}
        }
        // The flags are those of a number of `sz`, or of a comparison, which may be with the register.
        (zero, others) = match insn.op {
            Op::Unary { sz, ea: dst, .. } | Op::AluImm { sz, dst, .. } if in_loaded(dst) => {
                (held & sz.mask() as u16, held & sz.mask() as u16)
            }
            Op::AluReg { .. } | Op::AluAddr { .. } => (held, held),
            _ => (0, 0),
        };
    }
    let (back, before) = insns.split_last()?;
    Some(PolledDevice {
        tested,
        cycles: before.iter().map(|i| i.cycles).chain([back.taken]).collect(),
        read: probe(first.pc, &probed(first.op, &first.words)[..first.count as usize], 0, 0).read,
    })
}

/// Writes in an iteration of a [`FillLoop`], at most.
const MAX_FILL_WRITES: u32 = 32;

/// What is in a register, by its number, or in the instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    Register(u8),
    Constant(u32),
}

impl Held {
    /// The number, with `regs` the registers of its kind.
    fn value(self, regs: &[u32; 8]) -> u32 {
        match self {
            Held::Register(r) => regs[usize::from(r)],
            Held::Constant(v) => v,
        }
    }
}

/// A loop that writes one value to the VDP's data port over and over ([`fill_loop`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FillLoop {
    /// The address after its last instruction.
    pub end: u32,
    /// The data register whose lower half counts.
    count: u8,
    /// What it writes, from another one, and where to, from an address register.
    value: Held,
    port: Held,
    /// The write, `writes` of which make an iteration with the branch.
    write: Insn,
    writes: u32,
    branch: Insn,
}

impl FillLoop {
    /// The loop from its first instruction on with the registers `regs`, if it writes to the data port
    /// then and nothing is to see each write.
    pub fn start(&self, regs: &Regs, bus: &Console) -> Option<DataLoop> {
        let bytes = size(self.write.op).bytes();
        let before = self.write.device?.before;
        (is_data_port(self.port.value(&regs.a), bytes) && !bus.watched()).then(|| DataLoop {
            value: self.value.value(&regs.d),
            bytes,
            before,
            after: self.write.cycles - before - 2 * bytes,
            writes: self.writes,
            back: self.branch.taken,
            over: self.branch.cycles,
            at: 0,
            left: (regs.d[usize::from(self.count)] & 0xFFFF) + 1,
            done: 0,
        })
    }

    /// Puts into `regs`, those at the start of the loop, what they are where `l` is. It has written.
    pub fn stop(&self, l: &DataLoop, regs: &mut Regs) {
        let count = &mut regs.d[usize::from(self.count)];
        *count = *count & 0xFFFF_0000 | l.left.wrapping_sub(1) & 0xFFFF;
        let sign = l.value >> (8 * l.bytes - 1) & 1 != 0;
        let zero = l.value << (32 - 8 * l.bytes) == 0;
        regs.ccr = regs.ccr & X | if sign { N } else { 0 } | if zero { Z } else { 0 };
        let to = if l.left == 0 { self.end.wrapping_sub(self.write.pc) } else { 2 * self.write.count * l.at };
        regs.pc = regs.pc.wrapping_add(to);
    }
}

/// The loop in ROM at `pc` that does nothing but write a register, or a constant, to the VDP's data
/// port, once or several times, and count down with DBRA, if there is one. `a` are the address
/// registers, one of which may have the port's address.
///
/// The dispatcher has the bus run such loops ([`Console::run_data_loop`]).
pub fn fill_loop(arena: &Arena, pc: u32, a: &[u32; 8]) -> Option<FillLoop> {
    if pc & 0xFF_FFFF >= RAM_START {
        return None;
    }
    // Most code begins otherwise, which is seen before the instruction is decoded.
    let op = decode(code_word(arena, pc)?);
    let Op::Move { sz: sz @ (Size::W | Size::L), src: src @ (Ea::D(_) | Ea::Imm), dst } = op else {
        return None;
    };
    if matches!(dst, Ea::Ind(r) if !is_data_port(a[usize::from(r)], sz.bytes())) {
        return None;
    }
    let write = read_insn(arena, pc)?;
    let value = match (src, sz) {
        (Ea::D(r), _) => Held::Register(r),
        (_, Size::L) => Held::Constant(u32::from(write.words[1]) << 16 | u32::from(write.words[2])),
        _ => Held::Constant(write.words[1].into()),
    };
    let port = match dst {
        Ea::Ind(r) => Held::Register(r),
        _ => Held::Constant(constant(dst, pc, &write.words[1 + src.words(sz) as usize..])?),
    };
    if !is_data_port(port.value(a), sz.bytes()) {
        return None;
    }
    let (mut writes, mut at) = (0, pc);
    let branch = loop {
        let insn = read_insn(arena, at)?;
        if insn.words != write.words {
            break insn;
        }
        (writes, at) = (writes + 1, insn.next_pc());
        if writes > MAX_FILL_WRITES {
            return None;
        }
    };
    let Op::Dbcc { cond: Cond::F, dn: count } = branch.op else { return None };
    (branch.target() == pc && value != Held::Register(count)).then_some(FillLoop {
        end: branch.next_pc(),
        count,
        value,
        port,
        write,
        writes,
        branch,
    })
}

/// Finds out which flags something sees.
fn see_flags(block: &mut Block) {
    // What comes after the block may see all.
    let (mut seen, mut x_seen) = (true, true);
    for insn in block.insns.iter_mut().rev() {
        let f = flags(insn.op);
        (insn.flags_seen, insn.x_seen) = (seen, x_seen);
        seen = f.reads || f.may_leave || seen && !f.writes;
        x_seen = f.reads_x || f.may_leave || x_seen && !f.writes_x;
    }
}

/// The page of an address.
pub fn page(addr: u32) -> usize {
    ((addr & 0xFF_FFFF) >> PAGE_SHIFT) as usize
}

#[cfg(test)]
mod tests {
    use okmd_core::arena;
    use okmd_core::arena::Region as Memory;
    use okmd_core::cart::{Cartridge, Region};
    use okmd_core::io::Pad;

    use super::*;

    /// An arena with `words` in ROM at 0.
    fn arena(words: &[u16]) -> Arena {
        let mut arena = arena::new(0x1000).unwrap();
        for (i, w) in words.iter().enumerate() {
            arena.region_mut(Memory::Rom)[2 * i..2 * i + 2].copy_from_slice(&w.to_be_bytes());
        }
        arena.map(0, Some((Memory::Rom, 0)), false).unwrap();
        arena
    }

    fn block(words: &[u16]) -> Block {
        decode_block(&arena(words), 0)
    }

    #[test]
    fn blocks_go_on_past_branches_not_taken() {
        // moveq #1,d0; beq.s *+4; add.l d0,d1; dbra d1,0; illegal
        let b = block(&[0x7001, 0x6702, 0xD280, 0x51C9, 0xFFF8, 0x4AFC]);
        assert_eq!(
            b.insns.iter().map(|i| (i.cycles, i.taken)).collect::<Vec<_>>(),
            [(4, 0), (8, 10), (8, 0), (14, 10)]
        );
        assert_eq!((b.end, b.lead), (BlockEnd::Control, 20));
        assert_eq!((b.insns[1].target(), b.insns[3].target()), (6, 0));
        assert!(b.insns[0].flags_seen, "by the branch");
    }

    #[test]
    fn polling_loops_only_read_and_branch_back() {
        let polls = |words: &[u16]| poll_loop(&arena(words), 0).map(|l| (l.end, l.reads));
        let at = |base, offset, bytes| PolledRead { base, offset, bytes };
        // tst.b ($F62A).w; bne.s to it; nop; illegal
        let l = polls(&[0x4A38, 0xF62A, 0x66FA, 0x4E71, 0x4AFC]).unwrap();
        assert_eq!(l, (6, vec![at(None, 0xFFFF_F62A, 1)]));
        // move.w (4,a5),d0; andi.w #3,d0; beq.s out; cmp.l (a0),d1; bne.s to the first
        let l = polls(&[0x302D, 4, 0x0240, 3, 0x6704, 0xB290, 0x66F2, 0x4AFC]).unwrap();
        assert_eq!(l, (14, vec![at(Some(5), 4, 2), at(Some(0), 0, 4)]));
        // btst #3,($FF1000).l; beq.s to it
        let l = polls(&[0x0839, 3, 0x00FF, 0x1000, 0x67F6]).unwrap();
        assert_eq!(l.1, [at(None, 0xFF_1000, 1)]);
        // bra.s to itself
        assert_eq!(polls(&[0x60FE]).unwrap().1, []);
        for (what, words) in [
            ("counts: addq.w #1,d0; tst.b ($F62A).w; bne.s", &[0x5240, 0x4A38, 0xF62A, 0x66F8][..]),
            ("writes: clr.b ($F62A).w; bra.s", &[0x4238, 0xF62A, 0x60FA]),
            ("reads on: tst.b (a0)+; bne.s", &[0x4A18, 0x66FC]),
            ("goes elsewhere: tst.b ($F62A).w; bne.s to its second word", &[0x4A38, 0xF62A, 0x66FC]),
        ] {
            assert_eq!(polls(words), None, "{what}");
        }
    }

    /// [`branches_back`] with a look at the words one by one.
    fn branches_back_word_by_word(arena: &Arena, pc: u32) -> bool {
        (0..MAX_POLL_WORDS as u32).any(|i| {
            let at = pc.wrapping_add(2 * i);
            code_word(arena, at).is_some_and(|word| {
                let to = |offset: u32| at.wrapping_add(2).wrapping_add(offset) == pc;
                word >> 12 == 6
                    && match word as u8 {
                        0 => code_word(arena, at.wrapping_add(2)).is_some_and(|w| to(w as i16 as u32)),
                        short => to(short as i8 as u32),
                    }
            })
        })
    }

    #[test]
    fn branches_back_are_found_as_word_by_word() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        // Two pages, and none after them.
        let page = PAGE_SIZE as u32;
        let mut arena = arena::new(2 * PAGE_SIZE).unwrap();
        for p in 0..2 {
            arena.map(p, Some((Memory::Rom, p * PAGE_SIZE)), false).unwrap();
        }
        let mut found = [0; 2];
        for round in 0..20_000 {
            let end = [page / 2, page, 2 * page][random(3) as usize];
            let pc = end - 2 * random(MAX_POLL_WORDS as u32 + 2).max(1);
            let mut put = |at: u32, word: u32| {
                if at < 2 * page {
                    arena.region_mut(Memory::Rom)[at as usize..][..2].copy_from_slice(&(word as u16).to_be_bytes());
                }
            };
            for i in 0..=MAX_POLL_WORDS as u32 + 1 {
                put(pc + 2 * i, [random(0x1_0000), 0x6000 | random(0x1000)][random(2) as usize]);
            }
            // One that goes back to the first word, or near it, from within or just behind.
            let from = random(MAX_POLL_WORDS as u32 + 2);
            let back = (2 * random(3)).wrapping_sub(2 * from + 4);
            let kind = [0x6000, 0x6700, 0x5100][random(3) as usize];
            if random(2) == 0 {
                put(pc + 2 * from, kind | back & 0xFF);
            } else {
                put(pc + 2 * from, kind);
                put(pc + 2 * from + 2, back);
            }
            let back = branches_back_word_by_word(&arena, pc);
            assert_eq!(branches_back(&arena, pc), back, "round {round}, {pc:06X}");
            found[usize::from(back)] += 1;
        }
        assert!(found.iter().all(|&n| n > 1000), "none and one found: {found:?}");
    }

    #[test]
    fn loops_that_fill_vram_write_one_value_to_the_data_port() {
        // a0 has the port's address, a1 its second one, a2 that of the control port, a3 that of RAM.
        let a = [0xC0_0000, 0xFFC0_0002, 0xC0_0004, 0xFF_0000, 0, 0, 0, 0];
        let regs = Regs { d: [0x1234_5678, 0x9ABC_FFFF, 0, 0, 0, 0, 0, 0], a, ..Regs::default() };
        let start = |words: &[u16]| {
            let arena = arena(words);
            let l = fill_loop(&arena, 0, &a)?;
            let cart = Cartridge::parse(&[0; 0x200]).unwrap();
            let bus = Console::new(&cart, Region::Japan, [Pad::None; 2]).unwrap();
            let l = l.start(&regs, &bus).unwrap();
            Some((l.value, [l.bytes, l.writes, l.before, l.after, l.back, l.over], l.left))
        };
        for (what, words, value, numbers) in [
            ("move.l d0,(a0) twice", &[0x2080, 0x2080, 0x51C9, 0xFFFA][..], 0x1234_5678, [4, 2, 0, 4, 10, 14]),
            ("move.w d0,(a1)", &[0x3280, 0x51C9, 0xFFFC], 0x1234_5678, [2, 1, 0, 4, 10, 14]),
            ("move.w #1,(a0)", &[0x30BC, 1, 0x51C9, 0xFFFA], 1, [2, 1, 4, 4, 10, 14]),
            ("move.l #$10002,(a0)", &[0x20BC, 1, 2, 0x51C9, 0xFFF8], 0x1_0002, [4, 1, 8, 4, 10, 14]),
            ("move.w d0,($C00000).l", &[0x33C0, 0xC0, 0, 0x51C9, 0xFFF8], 0x1234_5678, [2, 1, 8, 4, 10, 14]),
            ("move.w #3,($C00002).l", &[0x33FC, 3, 0xC0, 2, 0x51C9, 0xFFF6], 3, [2, 1, 12, 4, 10, 14]),
        ] {
            assert_eq!(start(words), Some((value, numbers, 0x1_0000)), "{what}");
        }
        for (what, words) in [
            ("the control port: move.w d0,(a2)", &[0x3480, 0x51C9, 0xFFFC][..]),
            ("RAM: move.w d0,(a3)", &[0x3680, 0x51C9, 0xFFFC]),
            ("the control port behind the data port: move.l d0,(a1)", &[0x2280, 0x51C9, 0xFFFC]),
            ("a byte: move.b d0,(a0)", &[0x1080, 0x51C9, 0xFFFC]),
            ("the count: move.w d1,(a0)", &[0x3081, 0x51C9, 0xFFFC]),
            ("another value each time: move.w (a3)+,(a0)", &[0x309B, 0x51C9, 0xFFFC]),
            ("two values: move.w d0,(a0); move.w d2,(a0)", &[0x3080, 0x3082, 0x51C9, 0xFFFA]),
            ("a condition: dbeq", &[0x3080, 0x57C9, 0xFFFC]),
            ("back to the second write", &[0x3080, 0x3080, 0x51C9, 0xFFFC]),
            ("no branch", &[0x3080, 0x4E71, 0x51C9, 0xFFFA]),
        ] {
            assert_eq!(start(words), None, "{what}");
        }
        // Code in RAM may change.
        let mut arena = arena(&[]);
        for (i, w) in [0x3080_u16, 0x51C9, 0xFFFC].iter().enumerate() {
            arena.region_mut(Memory::Ram)[2 * i..2 * i + 2].copy_from_slice(&w.to_be_bytes());
        }
        assert!(read_insn(&arena, 0xFF_0000).is_some());
        assert_eq!(fill_loop(&arena, 0xFF_0000, &a), None);
    }

    #[test]
    fn the_bits_that_a_loop_waits_for_are_known() {
        let device = |words: &[u16]| poll_loop(&arena(words), 0).and_then(|l| l.device);
        // move.w (a5),d1; btst #1,d1; bne.s to it: 28 cycles, 4 of them up to the end of the read.
        let wait = device(&[0x3215, 0x0801, 1, 0x66F8]).unwrap();
        assert_eq!(wait, PolledDevice { tested: 1 << 1, cycles: vec![8, 10, 10], read: 4 });
        // move.w ($C00004).l,d1; andi.w #$108,d1; beq.s to it
        let wait = device(&[0x3239, 0x00C0, 4, 0x0241, 0x0108, 0x67F4]).unwrap();
        assert_eq!(wait, PolledDevice { tested: 0x108, cycles: vec![16, 8, 10], read: 12 });
        // The status is read at $C00004-$C00007, and nothing of it elsewhere.
        let bits = |words: &[u16], a5: u32| {
            let l = poll_loop(&arena(words), 0).unwrap();
            l.reads[0].status_bits(l.device.unwrap().tested, &[0, 0, 0, 0, 0, a5, 0, 0])
        };
        // btst #3,(a5); bne.s to it
        let byte = &[0x0815, 3, 0x66FA];
        assert_eq!(
            [0xC0_0003, 0xC0_0004, 0xC0_0005, 0xC0_0008].map(|a| bits(byte, a)),
            [None, Some(8 << 8), Some(8), None]
        );
        for (what, words, tested) in [
            ("tst.b (a5); bmi.s: all, as of any number", &[0x4A15, 0x6BFC][..], Some(0xFF)),
            ("move.b (a5),d0; tst.w d0; bne.s", &[0x1015, 0x4A40, 0x66FA], Some(0xFF)),
            ("btst #3,(a5); bmi.s: N is of before", &[0x0815, 3, 0x6BFA], Some(0xFF)),
            ("move.w (a5),d0; cmp.w d0,d1; bne.s", &[0x3015, 0xB240, 0x66FA], Some(0xFFFF)),
            ("move.w (a5),d0; ori.w #$FFFE,d0; addq", &[0x3015, 0x0040, 0xFFFE, 0x5240, 0x66F6], None),
            ("move.w (a5),d0; ori.w #$FFFE,d0; bne.s", &[0x3015, 0x0040, 0xFFFE, 0x66F8], Some(1)),
            ("move.w (a5),d0; moveq #1,d0; bne.s", &[0x3015, 0x7001, 0x66FA], Some(0)),
            ("move.w (a5),d0; btst d1,d0; beq.s", &[0x3015, 0x0300, 0x67FA], Some(0xFFFF)),
            ("move.w (a5),d0; btst #17,d0; beq.s", &[0x3015, 0x0800, 17, 0x67F8], Some(0)),
            ("move.l (a5),d0; beq.s: two reads", &[0x2015, 0x67FC], None),
            ("nop; tst.b (a5); beq.s", &[0x4E71, 0x4A15, 0x67FA], None),
            ("tst.b (a5); beq.s out; tst.b (a4); beq.s", &[0x4A15, 0x6704, 0x4A14, 0x67F8], None),
        ] {
            assert_eq!(device(words).map(|d| d.tested), tested, "{what}");
        }
    }

    #[test]
    fn the_access_that_may_be_a_device_s_is_known() {
        let first = |words: &[u16]| read_insn(&arena(words), 0).unwrap().device;
        let read = |before, fetched| Some(DeviceAccess { write: false, before, fetched });
        let write = |before| Some(DeviceAccess { write: true, before, fetched: 2 });
        for (what, words, device) in [
            ("move.w (a5),d0", &[0x3015][..], read(0, 2)),
            ("move.l 4(a5),d0: two accesses, the word after it fetched", &[0x202D, 4], read(4, 4)),
            ("move.w ($C00004).l,d0", &[0x3039, 0x00C0, 4], read(8, 6)),
            ("btst #1,1(a5)", &[0x082D, 1, 1], read(8, 6)),
            ("cmpi.w #2,(a5)", &[0x0C55, 2], read(4, 4)),
            ("mulu.w (a5),d0", &[0xC0D5], read(0, 2)),
            ("move.w d0,(a5)", &[0x3A80], write(0)),
            ("move.l d0,(a5)+", &[0x2AC0], write(0)),
            ("move.w d0,-(a5), after the next word", &[0x3B00], Some(DeviceAccess { fetched: 4, ..write(4).unwrap() })),
            ("move.l d0,-(a5): its low word first", &[0x2B00], None),
            ("move.w (a0),(a5): the write", &[0x3A90], write(4)),
            ("clr.w (a5): read, too", &[0x4255], None),
            ("addq.w #1,(a5)", &[0x5255], None),
            ("move.w d1,d0", &[0x3001], None),
        ] {
            assert_eq!(first(words), device, "{what}");
        }
    }

    #[test]
    fn blocks_go_on_past_accesses_of_devices() {
        for (what, words, end) in [
            ("move.w d0,($C00000).l; illegal", &[0x33C0, 0x00C0, 0, 0x4AFC][..], 6),
            ("move.l ($C00004).l,d0; illegal", &[0x2039, 0x00C0, 4, 0x4AFC], 6),
            ("move.w ($C00004).l,(a0): not its last access", &[0x30B9, 0x00C0, 4, 0x4AFC], 0),
            ("move.w ($C00001).l,d0: odd", &[0x3039, 0x00C0, 1, 0x4AFC], 0),
            ("move.w ($800000).l,d0: nothing is there", &[0x3039, 0x0080, 0, 0x4AFC], 0),
            ("clr.w ($C00000).l", &[0x4279, 0x00C0, 0, 0x4AFC], 0),
            ("move.w ($C00004).l,sr", &[0x46F9, 0x00C0, 4, 0x4AFC], 0),
            ("move.w sr,($C00000).l: read, too", &[0x40F9, 0x00C0, 0, 0x4AFC], 0),
        ] {
            assert_eq!(block(words).end, BlockEnd::Interpret(end), "{what}");
        }
    }

    #[test]
    fn flags_that_nothing_sees_are_known() {
        // add.w d0,d1; move.w d1,d2; add.w d0,d1; move.w (a0),d0; illegal
        let b = block(&[0xD240, 0x3401, 0xD240, 0x3010, 0x4AFC]);
        assert_eq!(b.insns.iter().map(|i| i.flags_seen).collect::<Vec<_>>(), [false, false, true, true]);
        assert!(!b.insns[0].x_seen);
        assert_eq!(b.end, BlockEnd::Interpret(8));
    }
}
