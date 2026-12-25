//! What the JIT compiles: blocks of the 68000's instructions, decoded with the core's table, with
//! the cycles that the interpreter takes for each.
//!
//! A block starts anywhere and goes on past branches that are not taken, up to an instruction
//! that always goes elsewhere, one that is left to the interpreter ([`compiles`]) or a limit.
//! Compiled code reaches ROM and RAM only. An instruction that finds something else at an address
//! is run by the interpreter, before any of it was done.

use okmd_core::arena::{ATTR_READ, ATTR_WRITE, Arena, PAGE_SHIFT, RAM_START};
use okmd_core::m68k::alu::holds;
use okmd_core::m68k::decode::{Alu, BitOp, Cond, Count, Ea, Op, Shift, Size, Unary, decode};
use okmd_core::m68k::{self, Bus, Cpu};

/// Instructions in a block at most.
const MOST: usize = 32;
/// Cycles that a block may take, at most, up to the start of its last instruction. The longer it
/// is, the earlier before an event it cannot be entered any more.
const LONGEST: u32 = 200;
/// Words of the longest instruction.
const WORDS: usize = 5;

/// A decoded instruction.
#[derive(Debug, Clone, Copy)]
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
    /// It is in RAM: its code compares its bytes on entry.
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

/// An instruction that the JIT compiles. The interpreter runs those that are rare, those that
/// change the status register's upper byte or cause exceptions, and those whose timing depends on
/// data in ways not worth compiling.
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
        Op::Bsr | Op::Jmp { .. } | Op::Jsr { .. } | Op::Rts | Op::Dbcc { .. } => true,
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
        // Only Z changes.
        Op::Bit { ea, .. } => Flags { reads: true, may_leave: ea.memory(), ..f },
        Op::Scc { ea, .. } => Flags { reads: true, may_leave: ea.memory(), ..f },
        // What is left reaches memory, or goes elsewhere.
        _ => Flags { reads: true, reads_x: true, may_leave: true, ..f },
    }
}

/// A bus of one instruction, to find out the cycles that it takes in the interpreter: its own
/// words, and zeros everywhere else.
struct Probe<'a> {
    pc: u32,
    words: &'a [u16],
    cycles: u32,
}

impl Bus for Probe<'_> {
    fn idle(&mut self, cycles: u32) {
        self.cycles += cycles;
    }

    fn read16(&mut self, _: u32) -> u16 {
        self.cycles += 4;
        0
    }

    fn read8(&mut self, _: u32) -> u8 {
        self.cycles += 4;
        0
    }

    fn write16(&mut self, _: u32, _: u16) {
        self.cycles += 4;
    }

    fn write8(&mut self, _: u32, _: u8) {
        self.cycles += 4;
    }

    fn fetch(&mut self, addr: u32) -> u16 {
        self.cycles += 4;
        self.words.get((addr.wrapping_sub(self.pc) / 2) as usize).copied().unwrap_or(0)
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

/// The cycles of an instruction in the interpreter with the condition codes `ccr`, all registers
/// 0 but for `count` in the data registers.
fn cycles(pc: u32, words: &[u16], ccr: u8, count: u32) -> u32 {
    // An even address that branches do not wrap from.
    let pc = pc & 0xFF_FFFE | 0x100_0000;
    let mut cpu = Cpu { regs: m68k::Regs { d: [count; 8], pc, ccr, system: 0x27, ..m68k::Regs::default() } };
    cpu.regs.ir = words[0];
    cpu.regs.irc = words.get(1).copied().unwrap_or(0);
    let mut bus = Probe { pc, words, cycles: 0 };
    cpu.step(&mut bus);
    bus.cycles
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
        | Op::Bit { op: BitOp::Tst, ea, .. } => [Some((ea, true, false)), None],
        Op::AluEa { dst: ea, .. }
        | Op::AluImm { dst: ea, .. }
        | Op::Quick { dst: ea, .. }
        | Op::Unary { ea, .. }
        | Op::Bit { ea, .. }
        | Op::Scc { ea, .. }
        | Op::ShiftMem { ea, .. } => [Some((ea, true, true)), None],
        _ => [None, None],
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

/// Whether what the instruction reaches at addresses that it has in itself is there for compiled
/// code: memory for its operands, and code where it goes.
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
            if odd
                || last < addr & 0xFF_FFFF
                || [addr, last].iter().any(|a| arena.attr(a & 0xFF_FFFF) & wanted != wanted)
            {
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

fn decode_insn(arena: &Arena, pc: u32) -> Option<Insn> {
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
    // For the cycles, with even addresses, and a factor that takes no more than any.
    let mut probed = words;
    match op {
        Op::Mul { src: Ea::Imm, .. } => probed[1] = 0,
        Op::MovemStore { .. } | Op::MovemLoad { .. } => probed[2] &= !1,
        _ => probed[1..].iter_mut().for_each(|w| *w &= !1),
    }
    let used = &probed[..count as usize];
    let (mut not, mut taken) = (cycles(pc, used, 0, 0), 0);
    let mut more = 0;
    match op {
        Op::Bcc { cond } => {
            taken = cycles(pc, used, ccr_for(cond, true)?, 0);
            if let Some(ccr) = ccr_for(cond, false) {
                not = cycles(pc, used, ccr, 0);
            }
        }
        Op::Dbcc { cond, .. } => {
            // With the condition not met: the count is over, or not.
            if let Some(ccr) = ccr_for(cond, false) {
                (not, taken) = (cycles(pc, used, ccr, 0), cycles(pc, used, ccr, 1));
            }
        }
        Op::Scc { cond, ea: Ea::D(_) } => {
            not = ccr_for(cond, false).map_or(6, |ccr| cycles(pc, used, ccr, 0));
            more = if cond == Cond::T { 0 } else { 2 };
        }
        Op::Mul { .. } => more = 32,
        Op::ShiftReg { count: Count::D(_), .. } => more = 62,
        Op::Bit { op, dn: Some(_), ea: Ea::D(_) } if op != BitOp::Tst => more = 2,
        _ => {}
    }
    let insn = Insn { pc, op, words, count, cycles: not, taken, more, flags_seen: true, x_seen: true };
    reaches(arena, &insn).then_some(insn)
}

/// The block at `pc`.
pub fn decode_block(arena: &Arena, pc: u32) -> Block {
    let in_ram = pc & 0xFF_FFFF >= RAM_START;
    let mut insns: Vec<Insn> = Vec::new();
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
pub const MAX_POLL_INSNS: usize = 8;

/// A loop that waits for something in memory to change, or for an interrupt ([`poll_loop`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollLoop {
    /// The address after its last instruction.
    pub end: u32,
    pub reads: Vec<PolledRead>,
}

/// A read of a polling loop: `bytes` of them at `offset`, from an address register if `base` names
/// one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolledRead {
    base: Option<u8>,
    offset: u32,
    bytes: u32,
}

impl PolledRead {
    /// What it reads with the address registers `a`, if it is all in memory that can be read with
    /// a plain load.
    pub fn value(&self, arena: &Arena, a: &[u32; 8]) -> Option<u32> {
        let addr = self.base.map_or(0, |r| a[usize::from(r)]).wrapping_add(self.offset);
        (0..self.bytes).try_fold(0, |v, i| Some(v << 8 | u32::from(arena.read(addr.wrapping_add(i) & 0xFF_FFFF)?)))
    }
}

/// Whether a word within a polling loop's length from `pc` on may be a branch back to it: without
/// one there is no loop to decode.
pub fn branches_back(arena: &Arena, pc: u32) -> bool {
    (0..(MAX_POLL_INSNS * WORDS) as u32).any(|i| {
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

/// The polling loop in ROM that `block` starts with, if it does: instructions that only read
/// memory at the same addresses each time, test and compare it or load it into data registers,
/// and a branch back to the first. Games wait so for the vertical interrupt's routine to change a
/// byte of RAM, for most of a frame.
///
/// What such an iteration leaves in the registers is made of what it read and of constants: soon
/// it leaves them as they were, and those after it do the same in the same time, until an
/// interrupt comes or the Z80 writes to what they read, both of which only
/// [`okmd_core::bus::Bus::events`] brings. The dispatcher skips them up to there.
pub fn poll_loop(block: &Block) -> Option<PollLoop> {
    if block.in_ram {
        return None;
    }
    let back = |i: &Insn| matches!(i.op, Op::Bcc { .. }) && i.target() == block.pc;
    let last = block.insns.iter().take(MAX_POLL_INSNS).position(back)?;
    let mut reads = Vec::new();
    for insn in &block.insns[..last] {
        match insn.op {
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
    Some(PollLoop { end: block.insns[last].next_pc(), reads })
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
    use okmd_core::arena::{self, Region};

    use super::*;

    /// An arena with `words` in ROM at 0.
    fn arena(words: &[u16]) -> Arena {
        let mut arena = arena::new(0x1000).unwrap();
        for (i, w) in words.iter().enumerate() {
            arena.region_mut(Region::Rom)[2 * i..2 * i + 2].copy_from_slice(&w.to_be_bytes());
        }
        arena.map(0, Some((Region::Rom, 0)), false).unwrap();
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
        let polls = |words: &[u16]| {
            let l = poll_loop(&block(words));
            assert!(l.is_none() || branches_back(&arena(words), 0), "{words:X?}");
            l
        };
        let at = |base, offset, bytes| PolledRead { base, offset, bytes };
        // tst.b ($F62A).w; bne.s to it; nop; illegal
        let l = polls(&[0x4A38, 0xF62A, 0x66FA, 0x4E71, 0x4AFC]).unwrap();
        assert_eq!(l, PollLoop { end: 6, reads: vec![at(None, 0xFFFF_F62A, 1)] });
        // move.w (4,a5),d0; andi.w #3,d0; beq.s out; cmp.l (a0),d1; bne.s to the first
        let l = polls(&[0x302D, 4, 0x0240, 3, 0x6704, 0xB290, 0x66F2, 0x4AFC]).unwrap();
        assert_eq!(l, PollLoop { end: 14, reads: vec![at(Some(5), 4, 2), at(Some(0), 0, 4)] });
        // btst #3,($FF1000).l; beq.s to it
        let l = polls(&[0x0839, 3, 0x00FF, 0x1000, 0x67F6]).unwrap();
        assert_eq!(l.reads, [at(None, 0xFF_1000, 1)]);
        // bra.s to itself
        assert_eq!(polls(&[0x60FE]).unwrap().reads, []);
        for (what, words) in [
            ("counts: addq.w #1,d0; tst.b ($F62A).w; bne.s", &[0x5240, 0x4A38, 0xF62A, 0x66F8][..]),
            ("writes: clr.b ($F62A).w; bra.s", &[0x4238, 0xF62A, 0x60FA]),
            ("reads on: tst.b (a0)+; bne.s", &[0x4A18, 0x66FC]),
            ("goes elsewhere: tst.b ($F62A).w; bne.s to its second word", &[0x4A38, 0xF62A, 0x66FC]),
        ] {
            assert_eq!(polls(words), None, "{what}");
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
