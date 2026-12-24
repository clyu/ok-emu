//! Disassembly in Zilog's syntax.

/// The 8-bit registers by their number in opcodes.
const R: [&str; 8] = ["b", "c", "d", "e", "h", "l", "(hl)", "a"];
const CC: [&str; 8] = ["nz", "z", "nc", "c", "po", "pe", "p", "m"];
const ALU: [&str; 8] = ["add a,", "adc a,", "sub ", "sbc a,", "and ", "xor ", "or ", "cp "];
const SHIFT: [&str; 8] = ["rlc", "rrc", "rl", "rr", "sla", "sra", "sll", "srl"];

struct Bytes<'a> {
    read: &'a mut dyn FnMut(u16) -> u8,
    addr: u16,
    /// What HL reads as: "hl", "ix" or "iy".
    hl: &'static str,
}

impl Bytes<'_> {
    fn next(&mut self) -> u8 {
        let v = (self.read)(self.addr);
        self.addr = self.addr.wrapping_add(1);
        v
    }

    fn byte(&mut self) -> String {
        format!("${:02X}", self.next())
    }

    fn word(&mut self) -> String {
        let low = self.next();
        format!("${:04X}", u16::from_le_bytes([low, self.next()]))
    }

    fn target(&mut self) -> String {
        let d = self.next();
        format!("${:04X}", self.addr.wrapping_add(d as i8 as u16))
    }

    fn memory(&mut self) -> String {
        if self.hl == "hl" {
            return "(hl)".to_owned();
        }
        let d = self.next() as i8;
        let sign = if d < 0 { '-' } else { '+' };
        format!("({}{sign}${:02X})", self.hl, d.unsigned_abs())
    }

    /// Register `n`; H and L are halves of the index register.
    fn reg(&self, n: u8) -> String {
        match n {
            4 | 5 if self.hl != "hl" => format!("{}{}", self.hl, if n == 4 { 'h' } else { 'l' }),
            _ => R[usize::from(n)].to_owned(),
        }
    }

    fn pair(&self, n: u8, last: &'static str) -> &'static str {
        ["bc", "de", self.hl, last][usize::from(n)]
    }
}

fn bit_op(op: u8, operand: &str) -> String {
    let y = op >> 3 & 7;
    match op >> 6 {
        0 => format!("{} {operand}", SHIFT[usize::from(y)]),
        1 => format!("bit {y},{operand}"),
        2 => format!("res {y},{operand}"),
        _ => format!("set {y},{operand}"),
    }
}

/// The instruction at `pc`, whose bytes `read` gives by address, and its length in bytes.
pub fn disassemble(pc: u16, read: &mut dyn FnMut(u16) -> u8) -> (String, u16) {
    let mut bytes = Bytes { read, addr: pc, hl: "hl" };
    let mut op = bytes.next();
    if matches!(op, 0xDD | 0xFD) {
        let next = (bytes.read)(bytes.addr);
        if matches!(next, 0xDD | 0xFD | 0xED) {
            return (format!("db ${op:02X}"), 1);
        }
        bytes.hl = if op == 0xDD { "ix" } else { "iy" };
        op = bytes.next();
    }
    let text = match op {
        0xCB if bytes.hl == "hl" => {
            let op = bytes.next();
            bit_op(op, R[usize::from(op & 7)])
        }
        0xCB => {
            let operand = bytes.memory();
            let op = bytes.next();
            let copy = if op & 7 == 6 || op >> 6 == 1 { String::new() } else { format!(",{}", R[usize::from(op & 7)]) };
            bit_op(op, &operand) + &copy
        }
        0xED => extended(&mut bytes),
        _ => plain(&mut bytes, op),
    };
    (text, bytes.addr.wrapping_sub(pc))
}

fn plain(b: &mut Bytes<'_>, op: u8) -> String {
    let (y, z) = (op >> 3 & 7, op & 7);
    let (p, odd) = (y >> 1, y & 1 != 0);
    let cc = CC[usize::from(y)];
    match (op >> 6, z) {
        (0, 0) => match y {
            0 => "nop".to_owned(),
            1 => "ex af,af'".to_owned(),
            2 => format!("djnz {}", b.target()),
            3 => format!("jr {}", b.target()),
            _ => format!("jr {},{}", CC[usize::from(y - 4)], b.target()),
        },
        (0, 1) if odd => format!("add {},{}", b.hl, b.pair(p, "sp")),
        (0, 1) => format!("ld {},{}", b.pair(p, "sp"), b.word()),
        (0, 2) => match y {
            0 => "ld (bc),a".to_owned(),
            1 => "ld a,(bc)".to_owned(),
            2 => "ld (de),a".to_owned(),
            3 => "ld a,(de)".to_owned(),
            4 => format!("ld ({}),{}", b.word(), b.hl),
            5 => {
                let hl = b.hl;
                format!("ld {hl},({})", b.word())
            }
            6 => format!("ld ({}),a", b.word()),
            _ => format!("ld a,({})", b.word()),
        },
        (0, 3) => format!("{} {}", if odd { "dec" } else { "inc" }, b.pair(p, "sp")),
        (0, 4 | 5) => {
            let operand = if y == 6 { b.memory() } else { b.reg(y) };
            format!("{} {operand}", if z == 5 { "dec" } else { "inc" })
        }
        (0, 6) => {
            let operand = if y == 6 { b.memory() } else { b.reg(y) };
            format!("ld {operand},{}", b.byte())
        }
        (0, _) => ["rlca", "rrca", "rla", "rra", "daa", "cpl", "scf", "ccf"][usize::from(y)].to_owned(),
        (1, 6) if y == 6 => "halt".to_owned(),
        (1, 6) => format!("ld {},{}", R[usize::from(y)], b.memory()),
        (1, _) if y == 6 => format!("ld {},{}", b.memory(), R[usize::from(z)]),
        (1, _) => format!("ld {},{}", b.reg(y), b.reg(z)),
        (2, _) => {
            let operand = if z == 6 { b.memory() } else { b.reg(z) };
            format!("{}{operand}", ALU[usize::from(y)])
        }
        (_, 0) => format!("ret {cc}"),
        (_, 1) => match op {
            0xC9 => "ret".to_owned(),
            0xD9 => "exx".to_owned(),
            0xE9 => format!("jp ({})", b.hl),
            0xF9 => format!("ld sp,{}", b.hl),
            _ => format!("pop {}", b.pair(p, "af")),
        },
        (_, 2) => format!("jp {cc},{}", b.word()),
        (_, 3) => match y {
            0 => format!("jp {}", b.word()),
            2 => format!("out ({}),a", b.byte()),
            3 => format!("in a,({})", b.byte()),
            4 => format!("ex (sp),{}", b.hl),
            5 => "ex de,hl".to_owned(),
            6 => "di".to_owned(),
            _ => "ei".to_owned(),
        },
        (_, 4) => format!("call {cc},{}", b.word()),
        (_, 5) if op == 0xCD => format!("call {}", b.word()),
        (_, 5) => format!("push {}", b.pair(p, "af")),
        (_, 6) => format!("{}{}", ALU[usize::from(y)], b.byte()),
        _ => format!("rst ${:02X}", op & 0x38),
    }
}

fn extended(b: &mut Bytes<'_>) -> String {
    let op = b.next();
    let (y, z) = (op >> 3 & 7, op & 7);
    let r = R[usize::from(y)];
    let pair = b.pair(y >> 1, "sp");
    match (op >> 6, z) {
        (1, 0) if y == 6 => "in (c)".to_owned(),
        (1, 0) => format!("in {r},(c)"),
        (1, 1) => format!("out (c),{}", if y == 6 { "0" } else { r }),
        (1, 2) => format!("{} hl,{pair}", if y & 1 == 0 { "sbc" } else { "adc" }),
        (1, 3) if y & 1 == 0 => format!("ld ({}),{pair}", b.word()),
        (1, 3) => format!("ld {pair},({})", b.word()),
        (1, 4) => "neg".to_owned(),
        (1, 5) => if y == 1 { "reti" } else { "retn" }.to_owned(),
        (1, 6) => format!("im {}", [0, 0, 1, 2][usize::from(y & 3)]),
        (1, _) if y < 6 => ["ld i,a", "ld r,a", "ld a,i", "ld a,r", "rrd", "rld"][usize::from(y)].to_owned(),
        (2, 0..=3) if y >= 4 => {
            let kind = [
                ["ldi", "cpi", "ini", "outi"],
                ["ldd", "cpd", "ind", "outd"],
                ["ldir", "cpir", "inir", "otir"],
                ["lddr", "cpdr", "indr", "otdr"],
            ];
            kind[usize::from(y - 4)][usize::from(z)].to_owned()
        }
        _ => format!("db $ED,${op:02X}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(bytes: &[u8]) -> String {
        let (text, length) = disassemble(0x100, &mut |addr| bytes[usize::from(addr - 0x100)]);
        assert_eq!(usize::from(length), bytes.len(), "{text}");
        text
    }

    #[test]
    fn instructions_read_as_in_zilogs_syntax() {
        assert_eq!(text(&[0x21, 0x34, 0x12]), "ld hl,$1234");
        assert_eq!(text(&[0xDD, 0x36, 0xFE, 0x55]), "ld (ix-$02),$55");
        assert_eq!(text(&[0xFD, 0xCB, 0x03, 0x46]), "bit 0,(iy+$03)");
        assert_eq!(text(&[0xED, 0xB0]), "ldir");
        assert_eq!(text(&[0x18, 0xFE]), "jr $0100");
        assert_eq!(text(&[0xDD, 0x7C]), "ld a,ixh");
        assert_eq!(text(&[0xDD, 0x66, 0x01]), "ld h,(ix+$01)");
        assert_eq!(text(&[0xED, 0x7B, 0x00, 0x1F]), "ld sp,($1F00)");
        assert_eq!(text(&[0xCB, 0x7E]), "bit 7,(hl)");
    }
}
