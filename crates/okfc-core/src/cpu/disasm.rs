//! 6502 disassembler and Nintendulator/nestest-compatible trace formatter.

use std::fmt::Write as _;

use super::Cpu;
use super::opcodes::{AddrMode, Mnemonic, OPCODES, OpInfo};

/// One decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    pub pc: u16,
    pub info: OpInfo,
    /// Raw bytes; only the first `info.size()` are meaningful.
    pub bytes: [u8; 3],
}

impl Decoded {
    /// Decode the instruction at `pc` using a side-effect-free memory reader.
    pub fn decode(pc: u16, peek: impl Fn(u16) -> u8) -> Self {
        let op = peek(pc);
        let info = OPCODES[usize::from(op)];
        let mut bytes = [op, 0, 0];
        for (i, b) in bytes.iter_mut().enumerate().take(usize::from(info.size())).skip(1) {
            *b = peek(pc.wrapping_add(i as u16));
        }
        Self { pc, info, bytes }
    }

    /// Instruction length in bytes.
    pub fn size(&self) -> u8 {
        self.info.size()
    }

    /// 8-bit operand.
    pub fn op8(&self) -> u8 {
        self.bytes[1]
    }

    /// 16-bit operand.
    pub fn op16(&self) -> u16 {
        u16::from_le_bytes([self.bytes[1], self.bytes[2]])
    }

    /// Branch target for relative instructions.
    pub fn branch_target(&self) -> u16 {
        self.pc.wrapping_add(2).wrapping_add_signed(i16::from(self.op8() as i8))
    }

    /// Plain operand text, e.g. `$0300,X` (no effective-address annotations).
    pub fn operand_text(&self) -> String {
        match self.info.mode {
            AddrMode::Imp => String::new(),
            AddrMode::Acc => "A".to_string(),
            AddrMode::Imm => format!("#${:02X}", self.op8()),
            AddrMode::Zp => format!("${:02X}", self.op8()),
            AddrMode::Zpx => format!("${:02X},X", self.op8()),
            AddrMode::Zpy => format!("${:02X},Y", self.op8()),
            AddrMode::Abs => format!("${:04X}", self.op16()),
            AddrMode::Abx => format!("${:04X},X", self.op16()),
            AddrMode::Aby => format!("${:04X},Y", self.op16()),
            AddrMode::Izx => format!("(${:02X},X)", self.op8()),
            AddrMode::Izy => format!("(${:02X}),Y", self.op8()),
            AddrMode::Ind => format!("(${:04X})", self.op16()),
            AddrMode::Rel => format!("${:04X}", self.branch_target()),
        }
    }

    /// Plain disassembly text, e.g. `LDA $0300,X`.
    pub fn text(&self) -> String {
        let operand = self.operand_text();
        if operand.is_empty() {
            self.info.mnemonic.as_str().to_string()
        } else {
            format!("{} {}", self.info.mnemonic.as_str(), operand)
        }
    }

    /// Disassembly annotated with effective addresses and memory contents in the
    /// Nintendulator style used by nestest.log (e.g. `LDA ($89),Y = 0300 @ 0300 = 89`).
    pub fn annotated_text(&self, cpu: &Cpu, peek: impl Fn(u16) -> u8) -> String {
        let m = self.info.mnemonic;
        let mut s = self.text();
        let zp_word = |zp: u8| u16::from_le_bytes([peek(u16::from(zp)), peek(u16::from(zp.wrapping_add(1)))]);
        match self.info.mode {
            AddrMode::Zp => {
                let _ = write!(s, " = {:02X}", peek(u16::from(self.op8())));
            }
            AddrMode::Zpx | AddrMode::Zpy => {
                let idx = if self.info.mode == AddrMode::Zpx { cpu.x } else { cpu.y };
                let a = self.op8().wrapping_add(idx);
                let _ = write!(s, " @ {:02X} = {:02X}", a, peek(u16::from(a)));
            }
            AddrMode::Abs if !matches!(m, Mnemonic::JMP | Mnemonic::JSR) => {
                let _ = write!(s, " = {:02X}", peek(self.op16()));
            }
            AddrMode::Abx | AddrMode::Aby => {
                let idx = if self.info.mode == AddrMode::Abx { cpu.x } else { cpu.y };
                let a = self.op16().wrapping_add(u16::from(idx));
                let _ = write!(s, " @ {:04X} = {:02X}", a, peek(a));
            }
            AddrMode::Izx => {
                let zp = self.op8().wrapping_add(cpu.x);
                let a = zp_word(zp);
                let _ = write!(s, " @ {:02X} = {:04X} = {:02X}", zp, a, peek(a));
            }
            AddrMode::Izy => {
                let base = zp_word(self.op8());
                let a = base.wrapping_add(u16::from(cpu.y));
                let _ = write!(s, " = {:04X} @ {:04X} = {:02X}", base, a, peek(a));
            }
            AddrMode::Ind => {
                let ptr = self.op16();
                let lo = peek(ptr);
                let hi = peek((ptr & 0xFF00) | (ptr.wrapping_add(1) & 0x00FF));
                let _ = write!(s, " = {:04X}", u16::from_le_bytes([lo, hi]));
            }
            _ => {}
        }
        s
    }
}

/// Format one nestest.log line for the instruction at `cpu.pc`, as seen *before* it executes.
///
/// `ppu` is `(scanline, dot)` and `cycles` the CPU cycle counter.
pub fn nestest_line(cpu: &Cpu, peek: impl Fn(u16) -> u8, ppu: (u32, u32), cycles: u64) -> String {
    let d = Decoded::decode(cpu.pc, &peek);
    let mut bytes = String::with_capacity(8);
    for (i, b) in d.bytes[..usize::from(d.size())].iter().enumerate() {
        if i > 0 {
            bytes.push(' ');
        }
        let _ = write!(bytes, "{b:02X}");
    }
    let star = if d.info.official { ' ' } else { '*' };
    let text = d.annotated_text(cpu, &peek);
    format!(
        "{:04X}  {:<8} {}{:<32}A:{:02X} X:{:02X} Y:{:02X} P:{:02X} SP:{:02X} PPU:{:>3},{:>3} CYC:{}",
        cpu.pc, bytes, star, text, cpu.a, cpu.x, cpu.y, cpu.p, cpu.s, ppu.0, ppu.1, cycles
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text() {
        let mem = [0xBD, 0x00, 0x03];
        let d = Decoded::decode(0, |a| mem[usize::from(a) % 3]);
        assert_eq!(d.text(), "LDA $0300,X");
        let mem = [0xD0, 0xFE];
        let d = Decoded::decode(0x8000, |a| mem[usize::from(a - 0x8000)]);
        assert_eq!(d.text(), "BNE $8000");
    }

    #[test]
    fn nestest_format_first_line() {
        let mem = [0x4C, 0xF5, 0xC5];
        let cpu = Cpu { pc: 0xC000, s: 0xFD, p: 0x24, ..Cpu::new() };
        let line = nestest_line(&cpu, |a| mem[usize::from(a.wrapping_sub(0xC000)) % 3], (0, 21), 7);
        assert_eq!(line, "C000  4C F5 C5  JMP $C5F5                       A:00 X:00 Y:00 P:24 SP:FD PPU:  0, 21 CYC:7");
    }
}
