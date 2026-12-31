//! What is compiled: code in RAM that goes through the instruction cache, a block of instructions at
//! a time.
//!
//! A block starts wherever a jump leads or the interpreter hands over, and goes on past branches
//! forward, which leave it if they are taken, up to a jump, a branch backward, the start of another
//! block, or an instruction that is the interpreter's: those that change the system coprocessor's registers or raise exceptions,
//! those of the replacement BIOS, and a jump whose delay slot has one of these or another jump.
//! Code that is not cached, or runs from ROM, waits for memory at each instruction for longer than
//! the interpreter takes to run it.

use okps_core::arena::RAM_SIZE;
use okps_core::bus::{Board, is_cached_segment};
use okps_core::system::PlayStation;

/// The most instructions of a block.
pub const MAX_INSNS: usize = 48;

/// An operation of the arithmetic unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alu {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Nor,
    /// 1 if the first is less than the second, else 0: with a sign,
    Slt,
    /// and without.
    Sltu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shift {
    Left,
    Right,
    /// With copies of the sign.
    RightSigned,
}

/// A second operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Reg(u8),
    Imm(u32),
}

/// When a branch is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    Equal,
    NotEqual,
    /// By the first register's value alone.
    Negative,
    NotNegative,
    Positive,
    NotPositive,
}

/// The bytes that an access goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Byte,
    Half,
    Word,
    /// Those of the word around the address that are on its left, for LWL and SWL,
    Left,
    /// or on its right, for LWR and SWR.
    Right,
}

impl Part {
    /// How many bytes the address must be a multiple of.
    pub fn align(self) -> u32 {
        match self {
            Part::Byte | Part::Left | Part::Right => 1,
            Part::Half => 2,
            Part::Word => 4,
        }
    }
}

/// A compiled instruction. Registers are numbered as the processor does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// `overflows`: if the result of [`Alu::Add`] or [`Alu::Sub`] does not fit, that is an exception.
    Alu {
        op: Alu,
        d: u8,
        s: u8,
        t: Operand,
        overflows: bool,
    },
    /// Of `t`, by a number or by a register's lower bits.
    Shift {
        op: Shift,
        d: u8,
        t: u8,
        by: Operand,
    },
    Multiply {
        signed: bool,
        s: u8,
        t: u8,
    },
    Divide {
        signed: bool,
        s: u8,
        t: u8,
    },
    /// MFHI and MFLO,
    FromProduct {
        hi: bool,
        d: u8,
    },
    /// and MTHI and MTLO.
    ToProduct {
        hi: bool,
        s: u8,
    },
    Load {
        part: Part,
        signed: bool,
        t: u8,
        base: u8,
        disp: i16,
    },
    Store {
        part: Part,
        t: u8,
        base: u8,
        disp: i16,
    },
    /// To `to` after the next instruction, if `cond` is true of `s` and `t`; `link`: register 31 gets
    /// the address after that in any case.
    Branch {
        cond: Cond,
        s: u8,
        t: u8,
        to: u32,
        link: bool,
    },
    /// `link`: the register that gets the address after the next instruction, or 0.
    Jump {
        to: u32,
        link: u8,
    },
    JumpRegister {
        s: u8,
        link: u8,
    },
    /// From and to the GTE's registers, of which those from 32 on are the control registers.
    FromGte {
        t: u8,
        n: u8,
    },
    ToGte {
        t: u8,
        n: u8,
    },
    LoadGte {
        n: u8,
        base: u8,
        disp: i16,
    },
    StoreGte {
        n: u8,
        base: u8,
        disp: i16,
    },
    GteCommand(u32),
}

impl Op {
    /// `op` at `pc`, if it is compiled.
    pub fn decode(pc: u32, op: u32) -> Option<Self> {
        let field = |shift: u32| (op >> shift & 31) as u8;
        let (s, t, d, by) = (field(21), field(16), field(11), field(6));
        let imm = op as i16;
        let extended = Operand::Imm(imm as u32);
        let logical = Operand::Imm(op & 0xFFFF);
        let next = pc.wrapping_add(4);
        let near = next.wrapping_add((imm as u32) << 2);
        let far = next & 0xF000_0000 | (op & 0x3FF_FFFF) << 2;
        let alu = |op, d, s, t| Op::Alu { op, d, s, t, overflows: false };
        let checked = |op, d, s, t| Op::Alu { op, d, s, t, overflows: true };
        let shift = |op, by| Op::Shift { op, d, t, by };
        let load = |part, signed| Op::Load { part, signed, t, base: s, disp: imm };
        let store = |part| Op::Store { part, t, base: s, disp: imm };
        let branch = |cond, t, link| Op::Branch { cond, s, t, to: near, link };
        Some(match op >> 26 {
            0x00 => match op & 0x3F {
                0x00 => shift(Shift::Left, Operand::Imm(by.into())),
                0x02 => shift(Shift::Right, Operand::Imm(by.into())),
                0x03 => shift(Shift::RightSigned, Operand::Imm(by.into())),
                0x04 => shift(Shift::Left, Operand::Reg(s)),
                0x06 => shift(Shift::Right, Operand::Reg(s)),
                0x07 => shift(Shift::RightSigned, Operand::Reg(s)),
                0x08 => Op::JumpRegister { s, link: 0 },
                0x09 => Op::JumpRegister { s, link: d },
                0x10 => Op::FromProduct { hi: true, d },
                0x11 => Op::ToProduct { hi: true, s },
                0x12 => Op::FromProduct { hi: false, d },
                0x13 => Op::ToProduct { hi: false, s },
                0x18 => Op::Multiply { signed: true, s, t },
                0x19 => Op::Multiply { signed: false, s, t },
                0x1A => Op::Divide { signed: true, s, t },
                0x1B => Op::Divide { signed: false, s, t },
                0x20 => checked(Alu::Add, d, s, Operand::Reg(t)),
                0x21 => alu(Alu::Add, d, s, Operand::Reg(t)),
                0x22 => checked(Alu::Sub, d, s, Operand::Reg(t)),
                0x23 => alu(Alu::Sub, d, s, Operand::Reg(t)),
                0x24 => alu(Alu::And, d, s, Operand::Reg(t)),
                0x25 => alu(Alu::Or, d, s, Operand::Reg(t)),
                0x26 => alu(Alu::Xor, d, s, Operand::Reg(t)),
                0x27 => alu(Alu::Nor, d, s, Operand::Reg(t)),
                0x2A => alu(Alu::Slt, d, s, Operand::Reg(t)),
                0x2B => alu(Alu::Sltu, d, s, Operand::Reg(t)),
                _ => return None,
            },
            0x01 => {
                let cond = if t & 1 != 0 { Cond::NotNegative } else { Cond::Negative };
                branch(cond, 0, t & 0x1E == 0x10)
            }
            0x02 => Op::Jump { to: far, link: 0 },
            0x03 => Op::Jump { to: far, link: 31 },
            0x04 => branch(Cond::Equal, t, false),
            0x05 => branch(Cond::NotEqual, t, false),
            0x06 => branch(Cond::NotPositive, 0, false),
            0x07 => branch(Cond::Positive, 0, false),
            0x08 => checked(Alu::Add, t, s, extended),
            0x09 => alu(Alu::Add, t, s, extended),
            0x0A => alu(Alu::Slt, t, s, extended),
            0x0B => alu(Alu::Sltu, t, s, extended),
            0x0C => alu(Alu::And, t, s, logical),
            0x0D => alu(Alu::Or, t, s, logical),
            0x0E => alu(Alu::Xor, t, s, logical),
            0x0F => alu(Alu::Or, t, 0, Operand::Imm(op << 16)),
            0x12 => match s {
                0x00 => Op::FromGte { t, n: d },
                0x02 => Op::FromGte { t, n: 32 + d },
                0x04 => Op::ToGte { t, n: d },
                0x06 => Op::ToGte { t, n: 32 + d },
                0x10.. => Op::GteCommand(op & 0x1FF_FFFF),
                _ => return None,
            },
            0x20 => load(Part::Byte, true),
            0x21 => load(Part::Half, true),
            0x22 => load(Part::Left, false),
            0x23 => load(Part::Word, false),
            0x24 => load(Part::Byte, false),
            0x25 => load(Part::Half, false),
            0x26 => load(Part::Right, false),
            0x28 => store(Part::Byte),
            0x29 => store(Part::Half),
            0x2A => store(Part::Left),
            0x2B => store(Part::Word),
            0x2E => store(Part::Right),
            0x32 => Op::LoadGte { n: t, base: s, disp: imm },
            0x3A => Op::StoreGte { n: t, base: s, disp: imm },
            _ => return None,
        })
    }

    /// Whether the instruction after it is in a delay slot.
    pub fn jumps(self) -> bool {
        matches!(self, Op::Branch { .. } | Op::Jump { .. } | Op::JumpRegister { .. })
    }

    /// Whether it takes register `r` as it was before what a load just before it read arrives. LWL and
    /// LWR also have the register that they change as an operand, but with that value.
    pub fn takes(self, r: u8) -> bool {
        let reg = |o: Operand| o == Operand::Reg(r);
        r != 0
            && match self {
                Op::Alu { s, t, .. } => s == r || reg(t),
                Op::Shift { t, by, .. } => t == r || reg(by),
                Op::Multiply { s, t, .. } | Op::Divide { s, t, .. } | Op::Branch { s, t, .. } => s == r || t == r,
                Op::ToProduct { s, .. } | Op::JumpRegister { s, .. } => s == r,
                Op::Store { t, base, .. } => t == r || base == r,
                Op::Load { base, .. } | Op::LoadGte { base, .. } | Op::StoreGte { base, .. } => base == r,
                Op::ToGte { t, .. } => t == r,
                Op::FromProduct { .. } | Op::Jump { .. } | Op::FromGte { .. } | Op::GteCommand(_) => false,
            }
    }

    /// The register that it changes, or 0.
    pub fn changes(self) -> u8 {
        match self {
            Op::Alu { d, .. } | Op::Shift { d, .. } | Op::FromProduct { d, .. } => d,
            Op::Load { t, .. } | Op::FromGte { t, .. } => t,
            Op::Branch { link, .. } => 31 * u8::from(link),
            Op::Jump { link, .. } | Op::JumpRegister { link, .. } => link,
            _ => 0,
        }
    }

    /// Whether what it changes gets the new value only after the next instruction has its operands.
    pub fn is_load(self) -> bool {
        matches!(self, Op::Load { .. } | Op::FromGte { .. })
    }

    /// Whether it needs the GTE.
    pub fn is_gte(self) -> bool {
        matches!(
            self,
            Op::FromGte { .. } | Op::ToGte { .. } | Op::LoadGte { .. } | Op::StoreGte { .. } | Op::GteCommand(_)
        )
    }
}

/// An instruction of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub pc: u32,
    pub word: u32,
    pub op: Op,
}

/// How a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// With its last instruction but one, a jump or branch, and that in its delay slot.
    Jump,
    /// Before the instruction at the address, which is another block's,
    Next(u32),
    /// or the interpreter's.
    Interpret(u32),
}

/// Instructions one after the other, a jump or branch always with its delay slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub pc: u32,
    pub insns: Vec<Insn>,
    pub end: End,
}

/// Whether code at `pc` may be compiled: it is in RAM, not one of its repetitions, and goes through
/// the cache.
#[inline]
pub fn is_compiled_at(pc: u32) -> bool {
    is_cached_segment(pc) && pc & 0x1FFF_FFFF < RAM_SIZE as u32 && pc & 3 == 0
}

impl Block {
    /// It up to an address further on for which `ends` is true, if it comes to one (not in a delay slot).
    pub fn cut(mut self, ends: impl Fn(u32) -> bool) -> Self {
        let mut stays = true;
        let end = |insn: &Insn| !std::mem::replace(&mut stays, insn.op.jumps()) && ends(insn.pc);
        if let Some(n) = self.insns.iter().position(end) {
            self.end = End::Next(self.insns[n].pc);
            self.insns.truncate(n);
        }
        self
    }
}

/// The block at `pc`. Its first instruction may be the interpreter's: then it has none.
pub fn decode_block(bus: &Board, pc: u32) -> Block {
    let decode = |pc: u32| {
        let at = is_compiled_at(pc) && !PlayStation::is_hooked(pc);
        let word = if at { bus.ram_word(pc) } else { 0 };
        at.then(|| Op::decode(pc, word)).flatten().map(|op| Insn { pc, word, op })
    };
    let mut block = Block { pc, insns: Vec::with_capacity(MAX_INSNS), end: End::Next(pc) };
    let mut pc = pc;
    loop {
        let Some(insn) = decode(pc) else {
            block.end = End::Interpret(pc);
            return block;
        };
        let after = pc.wrapping_add(4);
        if !insn.op.jumps() {
            if block.insns.len() == MAX_INSNS {
                block.end = End::Next(pc);
                return block;
            }
            block.insns.push(insn);
            pc = after;
            continue;
        }
        if block.insns.len() + 2 > MAX_INSNS {
            block.end = End::Next(pc);
            return block;
        }
        let Some(slot) = decode(after).filter(|slot| !slot.op.jumps()) else {
            block.end = End::Interpret(pc);
            return block;
        };
        block.insns.extend([insn, slot]);
        // A branch backward is mostly taken, one forward often not.
        let goes_on = matches!(insn.op, Op::Branch { cond, s, t, to, .. }
            if to > pc && !(cond == Cond::Equal && s == t));
        if !goes_on {
            block.end = End::Jump;
            return block;
        }
        pc = after.wrapping_add(4);
    }
}

#[cfg(test)]
mod tests {
    use okps_core::asm::{Asm, reg::*};
    use okps_core::system::Setup;

    use super::*;

    fn block(build: impl FnOnce(&mut Asm)) -> Block {
        let mut console = PlayStation::new(Setup::default()).unwrap();
        let mut a = Asm::new(0x8001_0000);
        build(&mut a);
        for (i, w) in a.finish().0.into_iter().enumerate() {
            console.bus.set_ram_word(0x1_0000 + 4 * i as u32, w);
        }
        decode_block(&console.bus, 0x8001_0000)
    }

    #[test]
    fn a_block_goes_on_past_branches_forward() {
        let b = block(|a| {
            a.addiu(T0, T0, 1).beq(T0, T1, "out").nop().addiu(T2, T2, 1).bne(T0, T2, "in").nop();
            a.label("out").nop().label("in").jr(RA).nop();
        });
        assert_eq!((b.insns.len(), b.end), (9, End::Jump));
        let b = block(|a| _ = a.label("loop").addiu(T0, T0, 1).bne(T0, T1, "loop").nop().nop());
        assert_eq!((b.insns.len(), b.end), (3, End::Jump));
    }

    #[test]
    fn jumps_whose_slot_is_not_compiled_are_the_interpreter_s() {
        let b = block(|a| _ = a.nop().jr(RA).syscall());
        assert_eq!((b.insns.len(), b.end), (1, End::Interpret(0x8001_0004)));
        let b = block(|a| _ = a.label("here").b("here").b("here"));
        assert_eq!((b.insns.len(), b.end), (0, End::Interpret(0x8001_0000)));
    }
}
