//! The 65816's instructions as text, in the syntax of its datasheet (`LDA ($12),Y`,
//! `MVN $7E,$7F`), for traces, the disassembler and the debugger.
//!
//! An instruction's length can depend on the processor's state: immediate operands of the
//! accumulator's and memory's instructions are 2 bytes with M clear, those of the index
//! registers' with X clear.

/// How an instruction finds its operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No operand, or the accumulator's (`ASL A`).
    Implied,
    Accumulator,
    /// `#$12` or `#$1234`, by the M flag, by the X flag, or always a byte.
    ImmM,
    ImmX,
    Imm8,
    Dp,
    DpX,
    DpY,
    DpInd,
    DpXInd,
    DpIndY,
    DpIndLong,
    DpIndLongY,
    Sr,
    SrIndY,
    Abs,
    AbsX,
    AbsY,
    Long,
    LongX,
    AbsInd,
    AbsXInd,
    AbsIndLong,
    Rel8,
    Rel16,
    /// MVN and MVP: the destination bank, then the source bank.
    Block,
}

/// Mnemonic and mode of each opcode.
#[rustfmt::skip]
const OPCODES: [(&str, Mode); 256] = {
    use Mode::*;
    [
        /* $00 */ ("BRK", Imm8), ("ORA", DpXInd), ("COP", Imm8), ("ORA", Sr),
        /* $04 */ ("TSB", Dp), ("ORA", Dp), ("ASL", Dp), ("ORA", DpIndLong),
        /* $08 */ ("PHP", Implied), ("ORA", ImmM), ("ASL", Accumulator), ("PHD", Implied),
        /* $0C */ ("TSB", Abs), ("ORA", Abs), ("ASL", Abs), ("ORA", Long),
        /* $10 */ ("BPL", Rel8), ("ORA", DpIndY), ("ORA", DpInd), ("ORA", SrIndY),
        /* $14 */ ("TRB", Dp), ("ORA", DpX), ("ASL", DpX), ("ORA", DpIndLongY),
        /* $18 */ ("CLC", Implied), ("ORA", AbsY), ("INC", Accumulator), ("TCS", Implied),
        /* $1C */ ("TRB", Abs), ("ORA", AbsX), ("ASL", AbsX), ("ORA", LongX),
        /* $20 */ ("JSR", Abs), ("AND", DpXInd), ("JSL", Long), ("AND", Sr),
        /* $24 */ ("BIT", Dp), ("AND", Dp), ("ROL", Dp), ("AND", DpIndLong),
        /* $28 */ ("PLP", Implied), ("AND", ImmM), ("ROL", Accumulator), ("PLD", Implied),
        /* $2C */ ("BIT", Abs), ("AND", Abs), ("ROL", Abs), ("AND", Long),
        /* $30 */ ("BMI", Rel8), ("AND", DpIndY), ("AND", DpInd), ("AND", SrIndY),
        /* $34 */ ("BIT", DpX), ("AND", DpX), ("ROL", DpX), ("AND", DpIndLongY),
        /* $38 */ ("SEC", Implied), ("AND", AbsY), ("DEC", Accumulator), ("TSC", Implied),
        /* $3C */ ("BIT", AbsX), ("AND", AbsX), ("ROL", AbsX), ("AND", LongX),
        /* $40 */ ("RTI", Implied), ("EOR", DpXInd), ("WDM", Imm8), ("EOR", Sr),
        /* $44 */ ("MVP", Block), ("EOR", Dp), ("LSR", Dp), ("EOR", DpIndLong),
        /* $48 */ ("PHA", Implied), ("EOR", ImmM), ("LSR", Accumulator), ("PHK", Implied),
        /* $4C */ ("JMP", Abs), ("EOR", Abs), ("LSR", Abs), ("EOR", Long),
        /* $50 */ ("BVC", Rel8), ("EOR", DpIndY), ("EOR", DpInd), ("EOR", SrIndY),
        /* $54 */ ("MVN", Block), ("EOR", DpX), ("LSR", DpX), ("EOR", DpIndLongY),
        /* $58 */ ("CLI", Implied), ("EOR", AbsY), ("PHY", Implied), ("TCD", Implied),
        /* $5C */ ("JML", Long), ("EOR", AbsX), ("LSR", AbsX), ("EOR", LongX),
        /* $60 */ ("RTS", Implied), ("ADC", DpXInd), ("PER", Rel16), ("ADC", Sr),
        /* $64 */ ("STZ", Dp), ("ADC", Dp), ("ROR", Dp), ("ADC", DpIndLong),
        /* $68 */ ("PLA", Implied), ("ADC", ImmM), ("ROR", Accumulator), ("RTL", Implied),
        /* $6C */ ("JMP", AbsInd), ("ADC", Abs), ("ROR", Abs), ("ADC", Long),
        /* $70 */ ("BVS", Rel8), ("ADC", DpIndY), ("ADC", DpInd), ("ADC", SrIndY),
        /* $74 */ ("STZ", DpX), ("ADC", DpX), ("ROR", DpX), ("ADC", DpIndLongY),
        /* $78 */ ("SEI", Implied), ("ADC", AbsY), ("PLY", Implied), ("TDC", Implied),
        /* $7C */ ("JMP", AbsXInd), ("ADC", AbsX), ("ROR", AbsX), ("ADC", LongX),
        /* $80 */ ("BRA", Rel8), ("STA", DpXInd), ("BRL", Rel16), ("STA", Sr),
        /* $84 */ ("STY", Dp), ("STA", Dp), ("STX", Dp), ("STA", DpIndLong),
        /* $88 */ ("DEY", Implied), ("BIT", ImmM), ("TXA", Implied), ("PHB", Implied),
        /* $8C */ ("STY", Abs), ("STA", Abs), ("STX", Abs), ("STA", Long),
        /* $90 */ ("BCC", Rel8), ("STA", DpIndY), ("STA", DpInd), ("STA", SrIndY),
        /* $94 */ ("STY", DpX), ("STA", DpX), ("STX", DpY), ("STA", DpIndLongY),
        /* $98 */ ("TYA", Implied), ("STA", AbsY), ("TXS", Implied), ("TXY", Implied),
        /* $9C */ ("STZ", Abs), ("STA", AbsX), ("STZ", AbsX), ("STA", LongX),
        /* $A0 */ ("LDY", ImmX), ("LDA", DpXInd), ("LDX", ImmX), ("LDA", Sr),
        /* $A4 */ ("LDY", Dp), ("LDA", Dp), ("LDX", Dp), ("LDA", DpIndLong),
        /* $A8 */ ("TAY", Implied), ("LDA", ImmM), ("TAX", Implied), ("PLB", Implied),
        /* $AC */ ("LDY", Abs), ("LDA", Abs), ("LDX", Abs), ("LDA", Long),
        /* $B0 */ ("BCS", Rel8), ("LDA", DpIndY), ("LDA", DpInd), ("LDA", SrIndY),
        /* $B4 */ ("LDY", DpX), ("LDA", DpX), ("LDX", DpY), ("LDA", DpIndLongY),
        /* $B8 */ ("CLV", Implied), ("LDA", AbsY), ("TSX", Implied), ("TYX", Implied),
        /* $BC */ ("LDY", AbsX), ("LDA", AbsX), ("LDX", AbsY), ("LDA", LongX),
        /* $C0 */ ("CPY", ImmX), ("CMP", DpXInd), ("REP", Imm8), ("CMP", Sr),
        /* $C4 */ ("CPY", Dp), ("CMP", Dp), ("DEC", Dp), ("CMP", DpIndLong),
        /* $C8 */ ("INY", Implied), ("CMP", ImmM), ("DEX", Implied), ("WAI", Implied),
        /* $CC */ ("CPY", Abs), ("CMP", Abs), ("DEC", Abs), ("CMP", Long),
        /* $D0 */ ("BNE", Rel8), ("CMP", DpIndY), ("CMP", DpInd), ("CMP", SrIndY),
        /* $D4 */ ("PEI", DpInd), ("CMP", DpX), ("DEC", DpX), ("CMP", DpIndLongY),
        /* $D8 */ ("CLD", Implied), ("CMP", AbsY), ("PHX", Implied), ("STP", Implied),
        /* $DC */ ("JML", AbsIndLong), ("CMP", AbsX), ("DEC", AbsX), ("CMP", LongX),
        /* $E0 */ ("CPX", ImmX), ("SBC", DpXInd), ("SEP", Imm8), ("SBC", Sr),
        /* $E4 */ ("CPX", Dp), ("SBC", Dp), ("INC", Dp), ("SBC", DpIndLong),
        /* $E8 */ ("INX", Implied), ("SBC", ImmM), ("NOP", Implied), ("XBA", Implied),
        /* $EC */ ("CPX", Abs), ("SBC", Abs), ("INC", Abs), ("SBC", Long),
        /* $F0 */ ("BEQ", Rel8), ("SBC", DpIndY), ("SBC", DpInd), ("SBC", SrIndY),
        /* $F4 */ ("PEA", Abs), ("SBC", DpX), ("INC", DpX), ("SBC", DpIndLongY),
        /* $F8 */ ("SED", Implied), ("SBC", AbsY), ("PLX", Implied), ("XCE", Implied),
        /* $FC */ ("JSR", AbsXInd), ("SBC", AbsX), ("INC", AbsX), ("SBC", LongX),
    ]
};

/// An instruction: its bytes and the widths that sized its immediate operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    pub bytes: [u8; 4],
    pub len: u8,
    /// The accumulator and the index registers were 8 bits wide.
    pub m8: bool,
    pub x8: bool,
}

impl Decoded {
    /// The instruction at `addr`, with the M and X flags given; `peek` reads the bus.
    /// Operands follow the opcode in its bank, wrapping as the program counter does.
    pub fn decode(addr: u32, m8: bool, x8: bool, peek: impl Fn(u32) -> u8) -> Self {
        let at = |i: u32| addr & 0xFF_0000 | (addr + i) & 0xFFFF;
        let op = peek(addr);
        let len = 1 + operand_len(OPCODES[usize::from(op)].1, m8, x8);
        let mut bytes = [op, 0, 0, 0];
        for i in 1..len {
            bytes[usize::from(i)] = peek(at(u32::from(i)));
        }
        Self { bytes, len, m8, x8 }
    }

    pub fn opcode(&self) -> u8 {
        self.bytes[0]
    }

    pub fn mnemonic(&self) -> &'static str {
        OPCODES[usize::from(self.opcode())].0
    }

    pub fn mode(&self) -> Mode {
        OPCODES[usize::from(self.opcode())].1
    }

    /// The operand as a number: the bytes after the opcode, little-endian.
    pub fn operand(&self) -> u32 {
        u32::from_le_bytes([self.bytes[1], self.bytes[2], self.bytes[3], 0]) & ((1 << (8 * (self.len - 1))) - 1)
    }

    /// The instruction as text, for the instruction at `addr` (branches show their target).
    pub fn text(&self, addr: u32) -> String {
        let v = self.operand();
        let next = addr.wrapping_add(u32::from(self.len)) & 0xFFFF;
        let operand = match self.mode() {
            Mode::Implied => String::new(),
            Mode::Accumulator => "A".into(),
            Mode::ImmM | Mode::ImmX | Mode::Imm8 if self.len == 3 => format!("#${v:04X}"),
            Mode::ImmM | Mode::ImmX | Mode::Imm8 => format!("#${v:02X}"),
            Mode::Dp => format!("${v:02X}"),
            Mode::DpX => format!("${v:02X},X"),
            Mode::DpY => format!("${v:02X},Y"),
            Mode::DpInd => format!("(${v:02X})"),
            Mode::DpXInd => format!("(${v:02X},X)"),
            Mode::DpIndY => format!("(${v:02X}),Y"),
            Mode::DpIndLong => format!("[${v:02X}]"),
            Mode::DpIndLongY => format!("[${v:02X}],Y"),
            Mode::Sr => format!("${v:02X},S"),
            Mode::SrIndY => format!("(${v:02X},S),Y"),
            Mode::Abs => format!("${v:04X}"),
            Mode::AbsX => format!("${v:04X},X"),
            Mode::AbsY => format!("${v:04X},Y"),
            Mode::Long => format!("${v:06X}"),
            Mode::LongX => format!("${v:06X},X"),
            Mode::AbsInd => format!("(${v:04X})"),
            Mode::AbsXInd => format!("(${v:04X},X)"),
            Mode::AbsIndLong => format!("[${v:04X}]"),
            Mode::Rel8 => format!("${:04X}", next.wrapping_add_signed(i32::from(v as u8 as i8)) & 0xFFFF),
            Mode::Rel16 => format!("${:04X}", next.wrapping_add_signed(i32::from(v as u16 as i16)) & 0xFFFF),
            Mode::Block => format!("${:02X},${:02X}", self.bytes[2], self.bytes[1]),
        };
        if operand.is_empty() { self.mnemonic().into() } else { format!("{} {operand}", self.mnemonic()) }
    }

    /// The widths of the accumulator and the index registers after the instruction, as far
    /// as the instruction itself tells (REP and SEP); for disassembling straight-line code.
    pub fn widths_after(&self) -> (bool, bool) {
        let v = self.bytes[1];
        match self.opcode() {
            0xC2 => (self.m8 && v & 0x20 == 0, self.x8 && v & 0x10 == 0),
            0xE2 => (self.m8 || v & 0x20 != 0, self.x8 || v & 0x10 != 0),
            _ => (self.m8, self.x8),
        }
    }
}

/// Bytes of the operand of `mode`.
fn operand_len(mode: Mode, m8: bool, x8: bool) -> u8 {
    match mode {
        Mode::Implied | Mode::Accumulator => 0,
        Mode::ImmM => 2 - u8::from(m8),
        Mode::ImmX => 2 - u8::from(x8),
        Mode::Imm8
        | Mode::Dp
        | Mode::DpX
        | Mode::DpY
        | Mode::DpInd
        | Mode::DpXInd
        | Mode::DpIndY
        | Mode::DpIndLong
        | Mode::DpIndLongY
        | Mode::Sr
        | Mode::SrIndY
        | Mode::Rel8 => 1,
        Mode::Abs
        | Mode::AbsX
        | Mode::AbsY
        | Mode::AbsInd
        | Mode::AbsXInd
        | Mode::AbsIndLong
        | Mode::Rel16
        | Mode::Block => 2,
        Mode::Long | Mode::LongX => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text of `bytes` at `addr`.
    fn text(addr: u32, m8: bool, x8: bool, bytes: &[u8]) -> (String, u8) {
        let d = Decoded::decode(addr, m8, x8, |a| bytes[(a - addr) as usize & 0xFFFF]);
        (d.text(addr), d.len)
    }

    #[test]
    fn instructions_read_as_the_datasheet_writes_them() {
        assert_eq!(text(0x8000, true, true, &[0xA9, 0x12, 0x34]), ("LDA #$12".into(), 2));
        assert_eq!(text(0x8000, false, true, &[0xA9, 0x12, 0x34]), ("LDA #$3412".into(), 3));
        assert_eq!(text(0x8000, false, true, &[0xA2, 0x12, 0x34]), ("LDX #$12".into(), 2));
        assert_eq!(text(0x8000, true, true, &[0xB7, 0x10]), ("LDA [$10],Y".into(), 2));
        assert_eq!(text(0x8000, true, true, &[0x93, 0x03]), ("STA ($03,S),Y".into(), 2));
        assert_eq!(text(0x8000, true, true, &[0x9F, 0x00, 0x20, 0x7E]), ("STA $7E2000,X".into(), 4));
        assert_eq!(text(0x8000, true, true, &[0x54, 0x7F, 0x7E]), ("MVN $7E,$7F".into(), 3));
        assert_eq!(text(0x8000, true, true, &[0xDC, 0x34, 0x12]), ("JML [$1234]".into(), 3));
        assert_eq!(text(0x8000, true, true, &[0x0A]), ("ASL A".into(), 1));
        assert_eq!(text(0x8000, true, true, &[0xC2, 0x30]), ("REP #$30".into(), 2));
    }

    #[test]
    fn branches_show_their_targets_in_the_bank() {
        assert_eq!(text(0x80_8010, true, true, &[0xD0, 0xFE]).0, "BNE $8010");
        assert_eq!(text(0x80_FFF0, true, true, &[0x80, 0x20]).0, "BRA $0012");
        assert_eq!(text(0x80_8000, true, true, &[0x82, 0x00, 0x80]).0, "BRL $0003");
    }

    /// Memory of a byte everywhere.
    struct Flat(u8);

    impl crate::cpu::Bus for Flat {
        fn read(&mut self, _: u32) -> u8 {
            self.0
        }

        fn write(&mut self, _: u32, _: u8) {}

        fn idle(&mut self) {}

        fn interrupt(&mut self) -> Option<crate::cpu::Interrupt> {
            None
        }

        fn peek_interrupt(&self) -> Option<crate::cpu::Interrupt> {
            None
        }
    }

    #[test]
    fn lengths_are_those_the_processor_takes() {
        use crate::cpu::{Cpu, flags};
        let jumps = ["JMP", "JML", "JSR", "JSL", "RTS", "RTL", "RTI", "BRK", "COP", "MVN", "MVP"];
        for op in 0..=255u8 {
            for (m8, x8) in [(true, true), (false, false), (true, false), (false, true)] {
                let d = Decoded::decode(0x8000, m8, x8, |a| if a == 0x8000 { op } else { 0 });
                if jumps.contains(&d.mnemonic()) || (d.mode() == Mode::Rel8 || d.mnemonic() == "BRL") {
                    continue;
                }
                let p = if m8 { flags::M } else { 0 } | if x8 { flags::X } else { 0 };
                let mut cpu = Cpu { e: false, p, pc: 0x8000, ..Cpu::default() };
                // Every byte the opcode: REP and SEP change the widths after their length.
                cpu.step(&mut Flat(op));
                let took = cpu.pc.wrapping_sub(0x8000);
                assert_eq!(took, u16::from(d.len), "${op:02X} ({}) with m8 {m8}, x8 {x8}", d.mnemonic());
            }
        }
    }

    #[test]
    fn rep_and_sep_change_the_widths_that_follow() {
        let d = |bytes: [u8; 2], m8, x8| Decoded::decode(0, m8, x8, |a| bytes[a as usize]).widths_after();
        assert_eq!(d([0xC2, 0x20], true, true), (false, true));
        assert_eq!(d([0xE2, 0x10], false, false), (false, true));
        assert_eq!(d([0xEA, 0x00], false, true), (false, true));
    }
}
