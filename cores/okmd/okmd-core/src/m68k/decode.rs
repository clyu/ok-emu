//! The instructions that opcodes encode: the one table that the interpreter, the disassembler
//! and the JIT read opcodes with.

use std::sync::LazyLock;

/// The size of an operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Size {
    B,
    W,
    L,
}

impl Size {
    /// Bytes.
    pub const fn bytes(self) -> u32 {
        match self {
            Size::B => 1,
            Size::W => 2,
            Size::L => 4,
        }
    }

    /// The bits of a 32-bit register that hold it.
    pub const fn mask(self) -> u32 {
        match self {
            Size::B => 0xFF,
            Size::W => 0xFFFF,
            Size::L => 0xFFFF_FFFF,
        }
    }

    /// Its sign bit.
    pub const fn sign(self) -> u32 {
        match self {
            Size::B => 0x80,
            Size::W => 0x8000,
            Size::L => 0x8000_0000,
        }
    }

    /// `v` of this size, sign-extended.
    pub const fn extend(self, v: u32) -> u32 {
        match self {
            Size::B => v as u8 as i8 as i32 as u32,
            Size::W => v as u16 as i16 as i32 as u32,
            Size::L => v,
        }
    }

    /// The suffix of a mnemonic.
    pub const fn suffix(self) -> &'static str {
        match self {
            Size::B => ".b",
            Size::W => ".w",
            Size::L => ".l",
        }
    }
}

/// An addressing mode with its register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Ea {
    /// Dn
    D(u8),
    /// An
    A(u8),
    /// (An)
    Ind(u8),
    /// (An)+
    Inc(u8),
    /// -(An)
    Dec(u8),
    /// (d16,An)
    Disp(u8),
    /// (d8,An,Xn)
    Index(u8),
    AbsW,
    AbsL,
    /// (d16,PC)
    PcDisp,
    /// (d8,PC,Xn)
    PcIndex,
    Imm,
}

impl Ea {
    fn of(mode: u16, reg: u16) -> Option<Ea> {
        let r = reg as u8;
        Some(match (mode, reg) {
            (0, _) => Ea::D(r),
            (1, _) => Ea::A(r),
            (2, _) => Ea::Ind(r),
            (3, _) => Ea::Inc(r),
            (4, _) => Ea::Dec(r),
            (5, _) => Ea::Disp(r),
            (6, _) => Ea::Index(r),
            (7, 0) => Ea::AbsW,
            (7, 1) => Ea::AbsL,
            (7, 2) => Ea::PcDisp,
            (7, 3) => Ea::PcIndex,
            (7, 4) => Ea::Imm,
            _ => return None,
        })
    }

    /// In memory, rather than in a register or the instruction.
    pub const fn memory(self) -> bool {
        !matches!(self, Ea::D(_) | Ea::A(_) | Ea::Imm)
    }

    const fn data(self) -> bool {
        !matches!(self, Ea::A(_))
    }

    const fn alterable(self) -> bool {
        !matches!(self, Ea::PcDisp | Ea::PcIndex | Ea::Imm)
    }

    const fn control(self) -> bool {
        self.memory() && !matches!(self, Ea::Inc(_) | Ea::Dec(_))
    }

    /// Words of the instruction that it takes, for an operand of `size`.
    pub const fn words(self, size: Size) -> u32 {
        match self {
            Ea::Disp(_) | Ea::Index(_) | Ea::AbsW | Ea::PcDisp | Ea::PcIndex => 1,
            Ea::AbsL => 2,
            Ea::Imm => match size {
                Size::L => 2,
                _ => 1,
            },
            _ => 0,
        }
    }
}

/// The two-operand operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alu {
    Add,
    Sub,
    And,
    Or,
    Eor,
    Cmp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Unary {
    Negx,
    Clr,
    Neg,
    Not,
    Tst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Shift {
    /// Arithmetic.
    As,
    /// Logical.
    Ls,
    /// Rotate through X.
    Rox,
    Ro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitOp {
    Tst,
    Chg,
    Clr,
    Set,
}

/// How far a shift goes, or which bit an instruction takes: a number in the instruction, or a
/// data register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Count {
    Imm(u8),
    D(u8),
}

/// The conditions, numbered as in opcodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Cond {
    T,
    F,
    Hi,
    Ls,
    Cc,
    Cs,
    Ne,
    Eq,
    Vc,
    Vs,
    Pl,
    Mi,
    Ge,
    Lt,
    Gt,
    Le,
}

impl Cond {
    const ALL: [Cond; 16] = [
        Cond::T,
        Cond::F,
        Cond::Hi,
        Cond::Ls,
        Cond::Cc,
        Cond::Cs,
        Cond::Ne,
        Cond::Eq,
        Cond::Vc,
        Cond::Vs,
        Cond::Pl,
        Cond::Mi,
        Cond::Ge,
        Cond::Lt,
        Cond::Gt,
        Cond::Le,
    ];

    pub const fn name(self) -> &'static str {
        ["t", "f", "hi", "ls", "cc", "cs", "ne", "eq", "vc", "vs", "pl", "mi", "ge", "lt", "gt", "le"][self as usize]
    }
}

/// What an opcode does. Registers are numbered; operands that follow the opcode are read as the
/// instruction runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Illegal,
    /// $Axxx and $Fxxx, which take exceptions of their own.
    LineA,
    LineF,
    Move {
        sz: Size,
        src: Ea,
        dst: Ea,
    },
    Movea {
        sz: Size,
        src: Ea,
        an: u8,
    },
    /// The number is the opcode's low byte.
    Moveq {
        dn: u8,
    },
    /// `<ea>,Dn`
    AluReg {
        op: Alu,
        sz: Size,
        src: Ea,
        dn: u8,
    },
    /// `Dn,<ea>`
    AluEa {
        op: Alu,
        sz: Size,
        dn: u8,
        dst: Ea,
    },
    /// ADDA, SUBA, CMPA
    AluAddr {
        op: Alu,
        sz: Size,
        src: Ea,
        an: u8,
    },
    /// `#n,<ea>`
    AluImm {
        op: Alu,
        sz: Size,
        dst: Ea,
    },
    /// ANDI, ORI and EORI to CCR or, as words, to SR.
    ImmSr {
        op: Alu,
        sz: Size,
    },
    /// ADDQ, SUBQ
    Quick {
        op: Alu,
        n: u8,
        sz: Size,
        dst: Ea,
    },
    /// ADDX, SUBX: `Dy,Dx` or `-(Ay),-(Ax)`
    Extended {
        op: Alu,
        sz: Size,
        mem: bool,
        x: u8,
        y: u8,
    },
    Cmpm {
        sz: Size,
        x: u8,
        y: u8,
    },
    /// ABCD (`Add`), SBCD
    Bcd {
        op: Alu,
        mem: bool,
        x: u8,
        y: u8,
    },
    Nbcd {
        ea: Ea,
    },
    Unary {
        op: Unary,
        sz: Size,
        ea: Ea,
    },
    Tas {
        ea: Ea,
    },
    Scc {
        cond: Cond,
        ea: Ea,
    },
    Dbcc {
        cond: Cond,
        dn: u8,
    },
    /// The displacement is the opcode's low byte, or the next word if that is 0.
    Bcc {
        cond: Cond,
    },
    Bsr,
    Jmp {
        ea: Ea,
    },
    Jsr {
        ea: Ea,
    },
    Lea {
        ea: Ea,
        an: u8,
    },
    Pea {
        ea: Ea,
    },
    Link {
        an: u8,
    },
    Unlk {
        an: u8,
    },
    /// Registers to memory, or back.
    MovemStore {
        sz: Size,
        ea: Ea,
    },
    MovemLoad {
        sz: Size,
        ea: Ea,
    },
    Movep {
        sz: Size,
        store: bool,
        dn: u8,
        an: u8,
    },
    Mul {
        signed: bool,
        src: Ea,
        dn: u8,
    },
    Div {
        signed: bool,
        src: Ea,
        dn: u8,
    },
    Chk {
        src: Ea,
        dn: u8,
    },
    ShiftReg {
        op: Shift,
        left: bool,
        sz: Size,
        count: Count,
        dn: u8,
    },
    /// A word in memory by one bit.
    ShiftMem {
        op: Shift,
        left: bool,
        ea: Ea,
    },
    /// The bit's number is in a data register, or in the next word.
    Bit {
        op: BitOp,
        dn: Option<u8>,
        ea: Ea,
    },
    Swap {
        dn: u8,
    },
    /// To the size `sz` from half of it.
    Ext {
        sz: Size,
        dn: u8,
    },
    /// Registers numbered 0-7 for D, 8-15 for A.
    Exg {
        x: u8,
        y: u8,
    },
    MoveUsp {
        store: bool,
        an: u8,
    },
    MoveFromSr {
        ea: Ea,
    },
    MoveToCcr {
        ea: Ea,
    },
    MoveToSr {
        ea: Ea,
    },
    Trap {
        n: u8,
    },
    Trapv,
    Rte,
    Rtr,
    Rts,
    Nop,
    Stop,
    Reset,
}

/// What each opcode does.
static TABLE: LazyLock<Box<[Op]>> =
    LazyLock::new(|| (0..=0xFFFF).map(|op| work_out(op).unwrap_or(Op::Illegal)).collect());

/// The table of [`decode`], for a loop that decodes to keep at hand.
pub fn table() -> &'static [Op] {
    &TABLE
}

/// Has the table ready, which the first instruction would otherwise wait for.
pub fn prepare() {
    LazyLock::force(&TABLE);
}

/// What `opcode` does.
pub fn decode(opcode: u16) -> Op {
    TABLE[usize::from(opcode)]
}

fn work_out(op: u16) -> Option<Op> {
    let mode = op >> 3 & 7;
    let y = (op & 7) as u8;
    let x = (op >> 9 & 7) as u8;
    let ea = Ea::of(mode, op & 7);
    // The size in bits 6-7, which has no 3.
    let sz = [Some(Size::B), Some(Size::W), Some(Size::L), None][usize::from(op >> 6 & 3)];
    let opmode = op >> 6 & 7;
    let readable = |sz: Size| ea.filter(|&e| sz != Size::B || e.data());
    let data = || ea.filter(|e| e.data());
    let alterable = || ea.filter(|e| e.data() && e.alterable());
    let mem_alterable = || ea.filter(|e| e.memory() && e.alterable());
    let control = || ea.filter(|e| e.control());
    Some(match op >> 12 {
        0x0 if op & 0x100 != 0 => {
            if mode == 1 {
                let sz = if op & 0x40 != 0 { Size::L } else { Size::W };
                return Some(Op::Movep { sz, store: op & 0x80 != 0, dn: x, an: y });
            }
            let bit = [BitOp::Tst, BitOp::Chg, BitOp::Clr, BitOp::Set][usize::from(op >> 6 & 3)];
            let ea = if bit == BitOp::Tst { data()? } else { alterable()? };
            Op::Bit { op: bit, dn: Some(x), ea }
        }
        0x0 => {
            if x == 4 {
                let bit = [BitOp::Tst, BitOp::Chg, BitOp::Clr, BitOp::Set][usize::from(op >> 6 & 3)];
                let ea = if bit == BitOp::Tst { data().filter(|&e| e != Ea::Imm)? } else { alterable()? };
                return Some(Op::Bit { op: bit, dn: None, ea });
            }
            let alu = [
                Some(Alu::Or),
                Some(Alu::And),
                Some(Alu::Sub),
                Some(Alu::Add),
                None,
                Some(Alu::Eor),
                Some(Alu::Cmp),
                None,
            ][usize::from(x)]?;
            let sz = sz?;
            if ea == Some(Ea::Imm) && matches!(alu, Alu::Or | Alu::And | Alu::Eor) && sz != Size::L {
                return Some(Op::ImmSr { op: alu, sz });
            }
            Op::AluImm { op: alu, sz, dst: alterable()? }
        }
        0x1..=0x3 => {
            let sz = [Size::B, Size::L, Size::W][usize::from((op >> 12) - 1)];
            let src = readable(sz)?;
            match Ea::of(op >> 6 & 7, op >> 9 & 7)? {
                Ea::A(an) if sz != Size::B => Op::Movea { sz, src, an },
                dst if dst.data() && dst.alterable() => Op::Move { sz, src, dst },
                _ => return None,
            }
        }
        0x4 if op & 0x100 != 0 => match opmode {
            6 => Op::Chk { src: data()?, dn: x },
            7 => Op::Lea { ea: control()?, an: x },
            _ => return None,
        },
        0x4 => match (x, sz) {
            (0, None) => Op::MoveFromSr { ea: alterable()? },
            (2, None) => Op::MoveToCcr { ea: data()? },
            (3, None) => Op::MoveToSr { ea: data()? },
            (0..=3, Some(sz)) => {
                let op = [Unary::Negx, Unary::Clr, Unary::Neg, Unary::Not][usize::from(x)];
                Op::Unary { op, sz, ea: alterable()? }
            }
            (4, Some(Size::B)) => Op::Nbcd { ea: alterable()? },
            (4, Some(Size::W)) if mode == 0 => Op::Swap { dn: y },
            (4, Some(Size::W)) => Op::Pea { ea: control()? },
            (4, _) => {
                let sz = if op & 0x40 != 0 { Size::L } else { Size::W };
                if mode == 0 {
                    return Some(Op::Ext { sz, dn: y });
                }
                let ea = ea.filter(|&e| e.control() && e.alterable() || matches!(e, Ea::Dec(_)))?;
                Op::MovemStore { sz, ea }
            }
            (5, None) => Op::Tas { ea: alterable()? },
            (5, Some(sz)) => Op::Unary { op: Unary::Tst, sz, ea: alterable()? },
            (6, _) if op & 0x80 != 0 => {
                let sz = if op & 0x40 != 0 { Size::L } else { Size::W };
                Op::MovemLoad { sz, ea: ea.filter(|&e| e.control() || matches!(e, Ea::Inc(_)))? }
            }
            (7, Some(Size::L)) => Op::Jsr { ea: control()? },
            (7, None) => Op::Jmp { ea: control()? },
            (7, Some(Size::W)) => match op & 0x3F {
                n @ 0x00..=0x0F => Op::Trap { n: n as u8 },
                0x10..=0x17 => Op::Link { an: y },
                0x18..=0x1F => Op::Unlk { an: y },
                0x20..=0x27 => Op::MoveUsp { store: true, an: y },
                0x28..=0x2F => Op::MoveUsp { store: false, an: y },
                0x30 => Op::Reset,
                0x31 => Op::Nop,
                0x32 => Op::Stop,
                0x33 => Op::Rte,
                0x35 => Op::Rts,
                0x36 => Op::Trapv,
                0x37 => Op::Rtr,
                _ => return None,
            },
            _ => return None,
        },
        0x5 => {
            let Some(sz) = sz else {
                let cond = Cond::ALL[usize::from(op >> 8 & 15)];
                return Some(if mode == 1 { Op::Dbcc { cond, dn: y } } else { Op::Scc { cond, ea: alterable()? } });
            };
            let dst = readable(sz).filter(|e| e.alterable())?;
            let alu = if op & 0x100 != 0 { Alu::Sub } else { Alu::Add };
            Op::Quick { op: alu, n: if x == 0 { 8 } else { x }, sz, dst }
        }
        0x6 => match Cond::ALL[usize::from(op >> 8 & 15)] {
            Cond::F => Op::Bsr,
            cond => Op::Bcc { cond },
        },
        0x7 if op & 0x100 == 0 => Op::Moveq { dn: x },
        0x7 => return None,
        line @ (0x8 | 0x9 | 0xB | 0xC | 0xD) => {
            let logic = matches!(line, 0x8 | 0xC);
            let alu = match line {
                0x8 => Alu::Or,
                0x9 => Alu::Sub,
                0xB => Alu::Cmp,
                0xC => Alu::And,
                _ => Alu::Add,
            };
            match opmode {
                0..=2 => {
                    let sz = sz?;
                    let src = if logic { data()? } else { readable(sz)? };
                    Op::AluReg { op: alu, sz, src, dn: x }
                }
                3 | 7 if logic => {
                    let (signed, src) = (opmode == 7, data()?);
                    if line == 0x8 { Op::Div { signed, src, dn: x } } else { Op::Mul { signed, src, dn: x } }
                }
                3 | 7 => {
                    let sz = if opmode == 7 { Size::L } else { Size::W };
                    Op::AluAddr { op: alu, sz, src: ea?, an: x }
                }
                _ => {
                    let sz = sz?;
                    match (line, mode) {
                        (0xB, 1) => Op::Cmpm { sz, x, y },
                        (0xB, _) => Op::AluEa { op: Alu::Eor, sz, dn: x, dst: alterable()? },
                        (0x8 | 0xC, 0 | 1) if sz == Size::B => {
                            let op = if line == 0x8 { Alu::Sub } else { Alu::Add };
                            Op::Bcd { op, mem: mode == 1, x, y }
                        }
                        (0xC, 0) if sz == Size::W => Op::Exg { x, y },
                        (0xC, 1) if sz == Size::W => Op::Exg { x: x + 8, y: y + 8 },
                        (0xC, 1) => Op::Exg { x, y: y + 8 },
                        (0x9 | 0xD, 0 | 1) => Op::Extended { op: alu, sz, mem: mode == 1, x, y },
                        _ => Op::AluEa { op: alu, sz, dn: x, dst: mem_alterable()? },
                    }
                }
            }
        }
        0xA => Op::LineA,
        0xE => {
            let kinds = [Shift::As, Shift::Ls, Shift::Rox, Shift::Ro];
            let left = op & 0x100 != 0;
            let Some(sz) = sz else {
                if op & 0x800 != 0 {
                    return None;
                }
                return Some(Op::ShiftMem { op: kinds[usize::from(x)], left, ea: mem_alterable()? });
            };
            let count = match op & 0x20 {
                0 => Count::Imm(if x == 0 { 8 } else { x }),
                _ => Count::D(x),
            };
            Op::ShiftReg { op: kinds[usize::from(op >> 3 & 3)], left, sz, count, dn: y }
        }
        _ => Op::LineF,
    })
}

impl Op {
    /// No instruction: the processor takes an exception.
    pub fn unknown(self) -> bool {
        matches!(self, Op::Illegal | Op::LineA | Op::LineF)
    }

    /// An instruction for supervisor mode only.
    pub fn privileged(self) -> bool {
        matches!(
            self,
            Op::ImmSr { sz: Size::W, .. } | Op::MoveToSr { .. } | Op::MoveUsp { .. } | Op::Rte | Op::Reset | Op::Stop
        )
    }

    /// Words of the instruction, its opcode among them. `opcode` tells the size of a branch's
    /// displacement.
    pub fn words(self, opcode: u16) -> u32 {
        1 + match self {
            Op::Move { sz, src, dst } => src.words(sz) + dst.words(sz),
            Op::Movea { sz, src, .. } | Op::AluReg { sz, src, .. } | Op::AluAddr { sz, src, .. } => src.words(sz),
            Op::AluEa { sz, dst, .. } | Op::Quick { sz, dst, .. } => dst.words(sz),
            Op::AluImm { sz, dst, .. } => Ea::Imm.words(sz) + dst.words(sz),
            Op::ImmSr { .. } | Op::Dbcc { .. } | Op::Link { .. } | Op::Movep { .. } | Op::Stop => 1,
            Op::Unary { sz, ea, .. } => ea.words(sz),
            Op::MovemStore { sz, ea } | Op::MovemLoad { sz, ea } => 1 + ea.words(sz),
            Op::Bit { dn, ea, .. } => u32::from(dn.is_none()) + ea.words(Size::B),
            Op::Nbcd { ea }
            | Op::Tas { ea }
            | Op::Scc { ea, .. }
            | Op::Jmp { ea }
            | Op::Jsr { ea }
            | Op::Lea { ea, .. }
            | Op::Pea { ea }
            | Op::ShiftMem { ea, .. }
            | Op::MoveFromSr { ea }
            | Op::MoveToCcr { ea }
            | Op::MoveToSr { ea } => ea.words(Size::W),
            Op::Mul { src, .. } | Op::Div { src, .. } | Op::Chk { src, .. } => src.words(Size::W),
            Op::Bcc { .. } | Op::Bsr => u32::from(opcode & 0xFF == 0),
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcodes_decode() {
        assert_eq!(decode(0x4E71), Op::Nop);
        assert_eq!(decode(0x3A8E), Op::Move { sz: Size::W, src: Ea::A(6), dst: Ea::Ind(5) });
        assert_eq!(decode(0x7001), Op::Moveq { dn: 0 });
        assert_eq!(decode(0xE3AE), Op::ShiftReg { op: Shift::Ls, left: true, sz: Size::L, count: Count::D(1), dn: 6 });
        assert_eq!(decode(0x4AFC), Op::Illegal);
        assert_eq!(decode(0x1009), Op::Illegal, "no byte of an address register");
        assert_eq!(decode(0xC188), Op::Exg { x: 0, y: 8 });
        assert_eq!(decode(0x023C), Op::ImmSr { op: Alu::And, sz: Size::B });
        assert_eq!(decode(0x0A3C + 0x80), Op::Illegal, "EORI.L to the status register");
    }

    #[test]
    fn instructions_have_their_words() {
        let words = |op: u16| decode(op).words(op);
        assert_eq!(words(0x23FC), 5, "MOVE.L #n,abs.L");
        assert_eq!(words(0x6000), 2, "BRA.W");
        assert_eq!(words(0x6004), 1, "BRA.S");
        assert_eq!(words(0x0839), 4, "BTST #n,abs.L");
        assert_eq!(words(0x4CDF), 2, "MOVEM.L (SP)+");
    }
}
