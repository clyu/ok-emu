//! The blocks that the JIT compiles: runs of 65816 instructions in ROM, in native mode, as the
//! widths of the accumulator and the index registers make them.
//!
//! # What is compiled
//!
//! Compiled code runs only between the console's events (the bus's next event is further than
//! the block's longest time), with no interrupt to take and no DMA or multiplication going on,
//! so that nothing but the processor changes while it runs. Its accesses to memory go to the
//! fastmem arena; one that reaches anything else (the registers, open bus, a page that a
//! debugger watches) leaves the instruction, undone, to the interpreter.
//!
//! The instructions that change the interrupt flag or emulation mode (SEI, CLI, PLP, RTI,
//! XCE, REP and SEP of bit 2), interrupt (BRK, COP), stop or wait (STP, WAI), move blocks
//! (MVN, MVP), jump through a pointer, and WDM are left to the interpreter: a block ends
//! before them. A block ends after a jump, a call, a return or a branch, and after a REP or
//! SEP that changes the widths, whose blocks are other blocks.

use oksfc_core::Snes;
use oksfc_core::arena::Region;
use oksfc_core::cpu::disasm::{Decoded, Mode as DisasmMode};

/// Instructions in a block, at most.
pub const MAX_BLOCK_INSNS: usize = 32;

/// What a block was compiled for: its first instruction's 24-bit address, the widths of the
/// accumulator and the index registers, and MEMSEL (which makes ROM at $80:8000 on faster).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockKey {
    pub pc: u32,
    pub m8: bool,
    pub x8: bool,
    pub memsel: bool,
}

/// How an instruction finds its operand in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Dp,
    DpX,
    DpY,
    /// (dp)
    DpInd,
    /// (dp,X)
    DpXInd,
    /// (dp),Y
    DpIndY,
    /// [dp]
    DpIndLong,
    /// [dp],Y
    DpIndLongY,
    /// sr,S
    Sr,
    /// (sr,S),Y
    SrIndY,
    Abs,
    AbsX,
    AbsY,
    Long,
    LongX,
}

/// An operand: immediate, or in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Imm,
    Mem(Mode),
}

/// The ALU instructions of the opcodes' bits 5-7.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alu {
    Ora,
    And,
    Eor,
    Adc,
    Sta,
    Lda,
    Cmp,
    Sbc,
}

/// Read-modify-write operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rmw {
    Asl,
    Lsr,
    Rol,
    Ror,
    Inc,
    Dec,
    Tsb,
    Trb,
}

/// Registers that move to others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    Tax,
    Tay,
    Txa,
    Tya,
    Txy,
    Tyx,
    Tsx,
    Txs,
    Tcd,
    Tdc,
    Tcs,
    Tsc,
}

/// Registers pushed and pulled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackReg {
    A,
    X,
    Y,
    P,
    Db,
    D,
    Pb,
}

/// The conditions of branches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    Always,
    Pl,
    Mi,
    Vc,
    Vs,
    Cc,
    Cs,
    Ne,
    Eq,
}

/// What an instruction does, for the compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Alu(Alu, Operand),
    Ldx(Operand),
    Ldy(Operand),
    Stx(Mode),
    Sty(Mode),
    Stz(Mode),
    Cpx(Operand),
    Cpy(Operand),
    Bit(Operand),
    /// On the accumulator (`None`) or memory.
    Rmw(Rmw, Option<Mode>),
    Inx,
    Iny,
    Dex,
    Dey,
    Transfer(Transfer),
    Xba,
    Clc,
    Sec,
    Cld,
    Sed,
    Clv,
    Rep,
    Sep,
    Push(StackReg),
    Pull(StackReg),
    Pea,
    Pei,
    Per,
    Branch(Cond),
    Brl,
    Jmp,
    Jml,
    Jsr,
    Jsl,
    Rts,
    Rtl,
    Nop,
}

/// An instruction of a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    /// Its 24-bit address.
    pub pc: u32,
    pub d: Decoded,
    pub kind: Kind,
}

impl Insn {
    /// The operand bytes as a number.
    pub fn operand(&self) -> u32 {
        self.d.operand()
    }

    /// The address of the next instruction: the program counter wraps in its bank.
    pub fn next_pc(&self) -> u32 {
        self.pc & 0xFF_0000 | (self.pc + u32::from(self.d.len)) & 0xFFFF
    }
}

/// How a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// Its last instruction jumps, calls, returns or branches.
    Control,
    /// It goes on at this address in another block (its widths changed, or it was long
    /// enough).
    Next(u32),
    /// The instruction at this address is the interpreter's.
    Interpret(u32),
}

/// A block of instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub key: BlockKey,
    pub insns: Vec<Insn>,
    pub end: BlockEnd,
}

fn mem_mode(mode: DisasmMode) -> Option<Mode> {
    Some(match mode {
        DisasmMode::Dp => Mode::Dp,
        DisasmMode::DpX => Mode::DpX,
        DisasmMode::DpY => Mode::DpY,
        DisasmMode::DpInd => Mode::DpInd,
        DisasmMode::DpXInd => Mode::DpXInd,
        DisasmMode::DpIndY => Mode::DpIndY,
        DisasmMode::DpIndLong => Mode::DpIndLong,
        DisasmMode::DpIndLongY => Mode::DpIndLongY,
        DisasmMode::Sr => Mode::Sr,
        DisasmMode::SrIndY => Mode::SrIndY,
        DisasmMode::Abs => Mode::Abs,
        DisasmMode::AbsX => Mode::AbsX,
        DisasmMode::AbsY => Mode::AbsY,
        DisasmMode::Long => Mode::Long,
        DisasmMode::LongX => Mode::LongX,
        _ => return None,
    })
}

/// What the instruction `d` does, if the compiler takes it.
pub fn classify(d: &Decoded) -> Option<Kind> {
    let op = d.opcode();
    let mode = d.mode();
    let operand = match mode {
        DisasmMode::ImmM | DisasmMode::ImmX => Some(Operand::Imm),
        m => mem_mode(m).map(Operand::Mem),
    };
    let mem = mem_mode(mode);
    Some(match d.mnemonic() {
        "ORA" => Kind::Alu(Alu::Ora, operand?),
        "AND" => Kind::Alu(Alu::And, operand?),
        "EOR" => Kind::Alu(Alu::Eor, operand?),
        "ADC" => Kind::Alu(Alu::Adc, operand?),
        "STA" => Kind::Alu(Alu::Sta, operand?),
        "LDA" => Kind::Alu(Alu::Lda, operand?),
        "CMP" => Kind::Alu(Alu::Cmp, operand?),
        "SBC" => Kind::Alu(Alu::Sbc, operand?),
        "LDX" => Kind::Ldx(operand?),
        "LDY" => Kind::Ldy(operand?),
        "STX" => Kind::Stx(mem?),
        "STY" => Kind::Sty(mem?),
        "STZ" => Kind::Stz(mem?),
        "CPX" => Kind::Cpx(operand?),
        "CPY" => Kind::Cpy(operand?),
        "BIT" => Kind::Bit(operand?),
        "ASL" | "LSR" | "ROL" | "ROR" | "INC" | "DEC" | "TSB" | "TRB" => {
            let rmw = match d.mnemonic() {
                "ASL" => Rmw::Asl,
                "LSR" => Rmw::Lsr,
                "ROL" => Rmw::Rol,
                "ROR" => Rmw::Ror,
                "INC" => Rmw::Inc,
                "DEC" => Rmw::Dec,
                "TSB" => Rmw::Tsb,
                _ => Rmw::Trb,
            };
            if mode == DisasmMode::Accumulator { Kind::Rmw(rmw, None) } else { Kind::Rmw(rmw, Some(mem?)) }
        }
        "INX" => Kind::Inx,
        "INY" => Kind::Iny,
        "DEX" => Kind::Dex,
        "DEY" => Kind::Dey,
        "TAX" => Kind::Transfer(Transfer::Tax),
        "TAY" => Kind::Transfer(Transfer::Tay),
        "TXA" => Kind::Transfer(Transfer::Txa),
        "TYA" => Kind::Transfer(Transfer::Tya),
        "TXY" => Kind::Transfer(Transfer::Txy),
        "TYX" => Kind::Transfer(Transfer::Tyx),
        "TSX" => Kind::Transfer(Transfer::Tsx),
        "TXS" => Kind::Transfer(Transfer::Txs),
        "TCD" => Kind::Transfer(Transfer::Tcd),
        "TDC" => Kind::Transfer(Transfer::Tdc),
        "TCS" => Kind::Transfer(Transfer::Tcs),
        "TSC" => Kind::Transfer(Transfer::Tsc),
        "XBA" => Kind::Xba,
        "CLC" => Kind::Clc,
        "SEC" => Kind::Sec,
        "CLD" => Kind::Cld,
        "SED" => Kind::Sed,
        "CLV" => Kind::Clv,
        // Not of the interrupt flag.
        "REP" if d.bytes[1] & 0x04 == 0 => Kind::Rep,
        "SEP" if d.bytes[1] & 0x04 == 0 => Kind::Sep,
        "PHA" => Kind::Push(StackReg::A),
        "PHX" => Kind::Push(StackReg::X),
        "PHY" => Kind::Push(StackReg::Y),
        "PHP" => Kind::Push(StackReg::P),
        "PHB" => Kind::Push(StackReg::Db),
        "PHD" => Kind::Push(StackReg::D),
        "PHK" => Kind::Push(StackReg::Pb),
        "PLA" => Kind::Pull(StackReg::A),
        "PLX" => Kind::Pull(StackReg::X),
        "PLY" => Kind::Pull(StackReg::Y),
        "PLB" => Kind::Pull(StackReg::Db),
        "PLD" => Kind::Pull(StackReg::D),
        "PEA" => Kind::Pea,
        "PEI" => Kind::Pei,
        "PER" => Kind::Per,
        "BRA" => Kind::Branch(Cond::Always),
        "BPL" => Kind::Branch(Cond::Pl),
        "BMI" => Kind::Branch(Cond::Mi),
        "BVC" => Kind::Branch(Cond::Vc),
        "BVS" => Kind::Branch(Cond::Vs),
        "BCC" => Kind::Branch(Cond::Cc),
        "BCS" => Kind::Branch(Cond::Cs),
        "BNE" => Kind::Branch(Cond::Ne),
        "BEQ" => Kind::Branch(Cond::Eq),
        "BRL" => Kind::Brl,
        "JMP" if op == 0x4C => Kind::Jmp,
        "JML" if op == 0x5C => Kind::Jml,
        "JSR" if op == 0x20 => Kind::Jsr,
        "JSL" => Kind::Jsl,
        "RTS" => Kind::Rts,
        "RTL" => Kind::Rtl,
        "NOP" => Kind::Nop,
        _ => return None,
    })
}

/// The byte at `addr` as the processor reads it, where it is ROM (patched by cheats or not):
/// the code that [`decode_block`] takes.
pub fn code_byte(snes: &Snes, addr: u32) -> Option<u8> {
    match snes.bus.arena.resolve(addr) {
        Some((Region::Rom | Region::Patch, _)) => Some(snes.bus.peek(addr)),
        _ => None,
    }
}

/// The block of `key`: its instructions from `key.pc` on, as long as they are compilable and
/// `rom(addr)` gives their bytes (the bytes of ROM, `None` elsewhere).
pub fn decode_block(key: BlockKey, rom: impl Fn(u32) -> Option<u8>) -> Block {
    let (mut pc, mut m8, mut x8) = (key.pc, key.m8, key.x8);
    let mut insns = Vec::new();
    let end = loop {
        if insns.len() == MAX_BLOCK_INSNS {
            break BlockEnd::Next(pc);
        }
        // An instruction in ROM, not wrapping in its bank.
        let Some(op) = rom(pc) else { break BlockEnd::Interpret(pc) };
        let d = Decoded::decode(pc, m8, x8, |a| rom(a).unwrap_or(op));
        let in_rom = (1..u32::from(d.len)).all(|i| (pc & 0xFFFF) + i <= 0xFFFF && rom(pc + i).is_some());
        let Some(kind) = classify(&d).filter(|_| in_rom) else { break BlockEnd::Interpret(pc) };
        let insn = Insn { pc, d, kind };
        insns.push(insn);
        pc = insn.next_pc();
        match kind {
            Kind::Branch(_) | Kind::Brl | Kind::Jmp | Kind::Jml | Kind::Jsr | Kind::Jsl | Kind::Rts | Kind::Rtl => {
                break BlockEnd::Control;
            }
            Kind::Rep | Kind::Sep => {
                let widths = d.widths_after();
                if widths != (m8, x8) {
                    break BlockEnd::Next(pc);
                }
                (m8, x8) = widths;
            }
            _ => {}
        }
    };
    Block { key, insns, end }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(code: &[u8], m8: bool, x8: bool) -> Block {
        let key = BlockKey { pc: 0x80_8000, m8, x8, memsel: false };
        decode_block(key, |a| code.get((a - 0x80_8000) as usize).copied())
    }

    #[test]
    fn blocks_end_at_control_and_at_what_the_interpreter_runs() {
        // LDA #$1234 (16-bit A), STA $10, BNE.
        let b = block(&[0xA9, 0x34, 0x12, 0x85, 0x10, 0xD0, 0xFE, 0xEA], false, true);
        assert_eq!(b.insns.len(), 3);
        assert_eq!(b.end, BlockEnd::Control);
        assert_eq!(b.insns[1].kind, Kind::Alu(Alu::Sta, Operand::Mem(Mode::Dp)));
        // NOP, then SEI.
        let b = block(&[0xEA, 0x78], true, true);
        assert_eq!((b.insns.len(), b.end), (1, BlockEnd::Interpret(0x80_8001)));
        // REP #$20 changes the accumulator's width: another block goes on.
        let b = block(&[0xC2, 0x20, 0xA9, 0x00, 0x00], true, true);
        assert_eq!((b.insns.len(), b.end), (1, BlockEnd::Next(0x80_8002)));
        // REP #$30 with both 16 bits already changes nothing.
        let b = block(&[0xC2, 0x30, 0xA9, 0x00, 0x00, 0x60], false, false);
        assert_eq!((b.insns.len(), b.end), (3, BlockEnd::Control));
        // Code that runs out of ROM.
        let b = block(&[0xA9], false, true);
        assert_eq!((b.insns.len(), b.end), (0, BlockEnd::Interpret(0x80_8000)));
    }

    #[test]
    fn what_is_left_to_the_interpreter() {
        let left: Vec<u8> = (0..=255u8)
            .filter(|&op| {
                let d = Decoded::decode(0, false, false, |a| if a == 0 { op } else { 0 });
                classify(&d).is_none()
            })
            .collect();
        assert_eq!(
            left,
            [0x00, 0x02, 0x28, 0x40, 0x42, 0x44, 0x54, 0x58, 0x6C, 0x78, 0x7C, 0xCB, 0xDB, 0xDC, 0xFB, 0xFC],
            "BRK COP PLP RTI WDM MVP MVN CLI JMP() SEI JMP(,X) WAI STP JML[] XCE JSR(,X)"
        );
        let sep_i = Decoded::decode(0, true, true, |a| [0xE2, 0x04][a as usize]);
        assert_eq!(classify(&sep_i), None);
    }
}
