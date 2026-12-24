//! Disassembly in Motorola's syntax.

use std::fmt::Write;

use super::decode::{Alu, BitOp, Cond, Count, Ea, Op, Shift, Size, Unary, decode};

/// Reads the words of an instruction from its opcode on.
struct Words<'a> {
    read: &'a mut dyn FnMut(u32) -> u16,
    addr: u32,
}

impl Words<'_> {
    fn next(&mut self) -> u16 {
        let word = (self.read)(self.addr);
        self.addr = self.addr.wrapping_add(2);
        word
    }

    fn long(&mut self) -> u32 {
        u32::from(self.next()) << 16 | u32::from(self.next())
    }

    fn immediate(&mut self, sz: Size) -> String {
        match sz {
            Size::B => format!("#${:02X}", self.next() & 0xFF),
            Size::W => format!("#${:04X}", self.next()),
            Size::L => format!("#${:08X}", self.long()),
        }
    }

    fn ea(&mut self, ea: Ea, sz: Size) -> String {
        let here = self.addr;
        let index = |word: u16| {
            let r = word >> 12 & 7;
            let kind = if word & 0x8000 != 0 { 'a' } else { 'd' };
            format!("{kind}{r}{}", if word & 0x800 != 0 { ".l" } else { ".w" })
        };
        match ea {
            Ea::D(r) => format!("d{r}"),
            Ea::A(r) => address_register(r),
            Ea::Ind(r) => format!("({})", address_register(r)),
            Ea::Inc(r) => format!("({})+", address_register(r)),
            Ea::Dec(r) => format!("-({})", address_register(r)),
            Ea::Disp(r) => format!("{}({})", signed(i32::from(self.next() as i16)), address_register(r)),
            Ea::Index(r) => {
                let word = self.next();
                format!("{}({},{})", signed(i32::from(word as i8)), address_register(r), index(word))
            }
            Ea::AbsW => format!("(${:06X}).w", self.next() as i16 as u32 & 0xFF_FFFF),
            Ea::AbsL => format!("(${:06X}).l", self.long()),
            Ea::PcDisp => {
                let offset = Size::W.extend(u32::from(self.next()));
                format!("${:06X}(pc)", here.wrapping_add(offset) & 0xFF_FFFF)
            }
            Ea::PcIndex => {
                let word = self.next();
                let base = here.wrapping_add(Size::B.extend(u32::from(word))) & 0xFF_FFFF;
                format!("${base:06X}(pc,{})", index(word))
            }
            Ea::Imm => self.immediate(sz),
        }
    }
}

fn address_register(r: u8) -> String {
    if r == 7 { "sp".to_owned() } else { format!("a{r}") }
}

fn register(r: u8) -> String {
    if r < 8 { format!("d{r}") } else { address_register(r - 8) }
}

fn signed(v: i32) -> String {
    if v < 0 { format!("-${:X}", -v) } else { format!("${v:X}") }
}

/// The registers of MOVEM: bit 0 for D0, or for A7 with `reversed`.
fn registers(list: u16, reversed: bool) -> String {
    let list = if reversed { list.reverse_bits() } else { list };
    let mut out = String::new();
    for first in [0, 8] {
        let mut r = 0;
        while r < 8 {
            if list >> (first + r) & 1 == 0 {
                r += 1;
                continue;
            }
            let start = r;
            while r < 8 && list >> (first + r) & 1 != 0 {
                r += 1;
            }
            if !out.is_empty() {
                out.push('/');
            }
            let kind = if first == 0 { 'd' } else { 'a' };
            let _ = write!(out, "{kind}{start}");
            if r - start > 1 {
                let _ = write!(out, "-{kind}{}", r - 1);
            }
        }
    }
    if out.is_empty() { "none".to_owned() } else { out }
}

const fn name(op: Alu) -> &'static str {
    match op {
        Alu::Add => "add",
        Alu::Sub => "sub",
        Alu::And => "and",
        Alu::Or => "or",
        Alu::Eor => "eor",
        Alu::Cmp => "cmp",
    }
}

const fn shift(op: Shift) -> &'static str {
    match op {
        Shift::As => "as",
        Shift::Ls => "ls",
        Shift::Rox => "rox",
        Shift::Ro => "ro",
    }
}

/// The instruction at `pc`, whose words `read` gives by address, and its length in bytes.
pub fn disassemble(pc: u32, read: &mut dyn FnMut(u32) -> u16) -> (String, u32) {
    let mut words = Words { read, addr: pc };
    let opcode = words.next();
    let w = &mut words;
    let sign = |s: bool| if s { "s" } else { "u" };
    let side = |left: bool| if left { "l" } else { "r" };
    let text = match decode(opcode) {
        Op::Illegal if opcode == 0x4AFC => "illegal".to_owned(),
        Op::Illegal | Op::LineA | Op::LineF => format!("dc.w ${opcode:04X}"),
        Op::Move { sz, src, dst } => {
            let src = w.ea(src, sz);
            format!("move{} {src},{}", sz.suffix(), w.ea(dst, sz))
        }
        Op::Movea { sz, src, an } => format!("movea{} {},{}", sz.suffix(), w.ea(src, sz), address_register(an)),
        Op::Moveq { dn } => format!("moveq #{},d{dn}", signed(i32::from(opcode as i8))),
        Op::AluReg { op, sz, src, dn } => format!("{}{} {},d{dn}", name(op), sz.suffix(), w.ea(src, sz)),
        Op::AluEa { op, sz, dn, dst } => format!("{}{} d{dn},{}", name(op), sz.suffix(), w.ea(dst, sz)),
        Op::AluAddr { op, sz, src, an } => {
            format!("{}a{} {},{}", name(op), sz.suffix(), w.ea(src, sz), address_register(an))
        }
        Op::AluImm { op, sz, dst } => {
            let n = w.immediate(sz);
            format!("{}i{} {n},{}", name(op), sz.suffix(), w.ea(dst, sz))
        }
        Op::ImmSr { op, sz } => {
            format!("{}i {},{}", name(op), w.immediate(sz), if sz == Size::W { "sr" } else { "ccr" })
        }
        Op::Quick { op, n, sz, dst } => format!("{}q{} #{n},{}", name(op), sz.suffix(), w.ea(dst, sz)),
        Op::Extended { op, sz, mem, x, y } if mem => {
            format!("{}x{} -({}),-({})", name(op), sz.suffix(), address_register(y), address_register(x))
        }
        Op::Extended { op, sz, x, y, .. } => format!("{}x{} d{y},d{x}", name(op), sz.suffix()),
        Op::Cmpm { sz, x, y } => format!("cmpm{} ({})+,({})+", sz.suffix(), address_register(y), address_register(x)),
        Op::Bcd { op, mem, x, y } => {
            let name = if op == Alu::Add { "abcd" } else { "sbcd" };
            if mem {
                format!("{name} -({}),-({})", address_register(y), address_register(x))
            } else {
                format!("{name} d{y},d{x}")
            }
        }
        Op::Nbcd { ea } => format!("nbcd {}", w.ea(ea, Size::B)),
        Op::Unary { op, sz, ea } => {
            let name = match op {
                Unary::Negx => "negx",
                Unary::Clr => "clr",
                Unary::Neg => "neg",
                Unary::Not => "not",
                Unary::Tst => "tst",
            };
            format!("{name}{} {}", sz.suffix(), w.ea(ea, sz))
        }
        Op::Tas { ea } => format!("tas {}", w.ea(ea, Size::B)),
        Op::Scc { cond, ea } => format!("s{} {}", cond.name(), w.ea(ea, Size::B)),
        Op::Dbcc { cond, dn } => {
            let target = w.addr.wrapping_add(Size::W.extend(u32::from(w.next())));
            let name = if cond == Cond::F { "ra" } else { cond.name() };
            format!("db{name} d{dn},${:06X}", target & 0xFF_FFFF)
        }
        op @ (Op::Bcc { .. } | Op::Bsr) => {
            let name = match op {
                Op::Bcc { cond: Cond::T } => "ra",
                Op::Bcc { cond } => cond.name(),
                _ => "sr",
            };
            let base = w.addr;
            let (offset, size) = match opcode as u8 {
                0 => (Size::W.extend(u32::from(w.next())), "w"),
                short => (Size::B.extend(u32::from(short)), "s"),
            };
            format!("b{name}.{size} ${:06X}", base.wrapping_add(offset) & 0xFF_FFFF)
        }
        Op::Jmp { ea } => format!("jmp {}", w.ea(ea, Size::L)),
        Op::Jsr { ea } => format!("jsr {}", w.ea(ea, Size::L)),
        Op::Lea { ea, an } => format!("lea {},{}", w.ea(ea, Size::L), address_register(an)),
        Op::Pea { ea } => format!("pea {}", w.ea(ea, Size::L)),
        Op::Link { an } => format!("link {},#{}", address_register(an), signed(i32::from(w.next() as i16))),
        Op::Unlk { an } => format!("unlk {}", address_register(an)),
        Op::MovemStore { sz, ea } => {
            let list = registers(w.next(), matches!(ea, Ea::Dec(_)));
            format!("movem{} {list},{}", sz.suffix(), w.ea(ea, sz))
        }
        Op::MovemLoad { sz, ea } => {
            let list = registers(w.next(), false);
            format!("movem{} {},{list}", sz.suffix(), w.ea(ea, sz))
        }
        Op::Movep { sz, store, dn, an } => {
            let ea = w.ea(Ea::Disp(an), sz);
            if store { format!("movep{} d{dn},{ea}", sz.suffix()) } else { format!("movep{} {ea},d{dn}", sz.suffix()) }
        }
        Op::Mul { signed, src, dn } => format!("mul{} {},d{dn}", sign(signed), w.ea(src, Size::W)),
        Op::Div { signed, src, dn } => format!("div{} {},d{dn}", sign(signed), w.ea(src, Size::W)),
        Op::Chk { src, dn } => format!("chk {},d{dn}", w.ea(src, Size::W)),
        Op::ShiftReg { op, left, sz, count, dn } => {
            let count = match count {
                Count::Imm(n) => format!("#{n}"),
                Count::D(r) => format!("d{r}"),
            };
            format!("{}{}{} {count},d{dn}", shift(op), side(left), sz.suffix())
        }
        Op::ShiftMem { op, left, ea } => format!("{}{}.w {}", shift(op), side(left), w.ea(ea, Size::W)),
        Op::Bit { op, dn, ea } => {
            let name = match op {
                BitOp::Tst => "btst",
                BitOp::Chg => "bchg",
                BitOp::Clr => "bclr",
                BitOp::Set => "bset",
            };
            let n = match dn {
                Some(r) => format!("d{r}"),
                None => format!("#{}", w.next() & 0xFF),
            };
            format!("{name} {n},{}", w.ea(ea, Size::B))
        }
        Op::Swap { dn } => format!("swap d{dn}"),
        Op::Ext { sz, dn } => format!("ext{} d{dn}", sz.suffix()),
        Op::Exg { x, y } => format!("exg {},{}", register(x), register(y)),
        Op::MoveUsp { store: true, an } => format!("move {},usp", address_register(an)),
        Op::MoveUsp { an, .. } => format!("move usp,{}", address_register(an)),
        Op::MoveFromSr { ea } => format!("move sr,{}", w.ea(ea, Size::W)),
        Op::MoveToCcr { ea } => format!("move {},ccr", w.ea(ea, Size::W)),
        Op::MoveToSr { ea } => format!("move {},sr", w.ea(ea, Size::W)),
        Op::Trap { n } => format!("trap #{n}"),
        Op::Trapv => "trapv".to_owned(),
        Op::Rte => "rte".to_owned(),
        Op::Rtr => "rtr".to_owned(),
        Op::Rts => "rts".to_owned(),
        Op::Nop => "nop".to_owned(),
        Op::Stop => format!("stop {}", w.immediate(Size::W)),
        Op::Reset => "reset".to_owned(),
    };
    (text, words.addr.wrapping_sub(pc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(words: &[u16]) -> String {
        let (text, bytes) = disassemble(0x1000, &mut |addr| words[(addr - 0x1000) as usize / 2]);
        assert_eq!(bytes as usize, words.len() * 2, "{text}");
        text
    }

    #[test]
    fn instructions_read_as_in_motorolas_syntax() {
        assert_eq!(text(&[0x23FC, 0x4000, 0x0000, 0x00C0, 0x0004]), "move.l #$40000000,($C00004).l");
        assert_eq!(text(&[0x48E7, 0xFFFE]), "movem.l d0-d7/a0-a6,-(sp)");
        assert_eq!(text(&[0x4CDF, 0x7FFF]), "movem.l (sp)+,d0-d7/a0-a6");
        assert_eq!(text(&[0x51C8, 0xFFFE]), "dbra d0,$001000");
        assert_eq!(text(&[0x6000, 0x0010]), "bra.w $001012");
        assert_eq!(text(&[0x67FE]), "beq.s $001000");
        assert_eq!(text(&[0x41FA, 0x0006]), "lea $001008(pc),a0");
        assert_eq!(text(&[0x0839, 0x0001, 0x00A1, 0x1100]), "btst #1,($A11100).l");
        assert_eq!(text(&[0x11FC, 0x0001, 0xF600]), "move.b #$01,($FFF600).w");
        assert_eq!(text(&[0x3030, 0x90FE]), "move.w -$2(a0,a1.w),d0");
        assert_eq!(text(&[0xE588]), "lsl.l #2,d0");
    }

    #[test]
    fn lengths_match_the_decoders() {
        for opcode in 0..=0xFFFF_u16 {
            let mut first = true;
            let (_, bytes) = disassemble(0, &mut |_| if std::mem::take(&mut first) { opcode } else { 0 });
            assert_eq!(bytes, decode(opcode).words(opcode) * 2, "{opcode:04X}");
        }
    }
}
