//! The blocks that the JIT compiles: runs of 65816 instructions in ROM or WRAM, in native
//! mode, as the widths of the accumulator and the index registers make them.
//!
//! # What is compiled
//!
//! Compiled code runs an instruction if, in the most time that it may take, none of the
//! console's events comes but those that it does not see
//! ([`oksfc_core::bus::SysBus::pass_events`], [`oksfc_core::bus::SysBus::pass_hdma`]), with no
//! interrupt to take and no DMA or multiplication going on: for it, nothing but the processor
//! changes while it runs, unless by its own accesses. Those to memory go to the fastmem arena.
//! One that reaches anything else (the registers, a chip, open bus) is the bus's, if the
//! instruction only reads or writes its operand and so ends with it, at the master cycle at
//! which it comes, or if it is a block move's, which the bus then runs to its end; if it leaves
//! an interrupt to take, DMA to run, or code mapped otherwise or fetched at another speed,
//! compiled code stops after the instruction. Other accesses leave the instruction, undone, to
//! the interpreter. For the multiplier's and divider's registers at an absolute or long address,
//! it has them run first to the cycle of the access: it knows the cycles of its block, and has
//! them run as far at the exits from it while they may be busy.
//!
//! The instructions that change emulation mode (XCE), change the interrupt flag with others
//! (RTI, REP and SEP of bit 2), interrupt (BRK, COP), stop or wait (STP, WAI), and WDM are left
//! to the interpreter: a block ends before them. A block ends after a jump, a call, a return or a
//! branch, and after a block move (MVN, MVP), which is an instruction for each byte and goes
//! back to itself until the last. It goes on through a REP or SEP that changes the widths,
//! which tells those of the instructions after it: programs do so often, some right after they
//! start the multiplier or divider, and no block is entered while those run. After a PLP, only
//! the byte it pulls tells the widths, and whether the interrupt flag lets an IRQ come: it
//! ends its block, and goes on in the block of the widths, or where it clears the flag, in the
//! dispatcher, which looks for an IRQ that waits. So does a CLI; at a SEI none waits, and its
//! block goes on.
//!
//! A loop that polls one of the S-CPU's registers is not compiled: the dispatcher skips its
//! iterations ([`poll_loop`]).
//!
//! # Code in WRAM
//!
//! The program may change code in WRAM, by its stores or by DMA. Compiled code compares the
//! bytes of a block in WRAM with those it was compiled from whenever it enters it, and a store
//! ends such a block (it may have changed what follows), so that the code after it is compared
//! again first.
//!
//! # The SA-1's code
//!
//! The SA-1's blocks are made alike, of its code in ROM, or in I-RAM and BW-RAM, its RAM
//! ([`decode_sa1_block`]); an instruction whose operand is one of the chip's registers is left
//! to the interpreter, which runs it anyway, but for those that only read or write the
//! arithmetic unit's or write DMA's ([`unit_access`]), and so are one that wraps in its bank, after
//! which the interpreter looks for a polling loop as after a jump back, JSR (abs,X), which has
//! written its return address when it learns whether it jumps back, and PLP, CLI and SEI, which
//! change whether an IRQ may come.

use std::ops::RangeInclusive;

use oksfc_core::Snes;
use oksfc_core::arena::{ATTR_READ, Region};
use oksfc_core::cpu::disasm::{Decoded, Mode as DisasmMode};
use oksfc_core::sa1::{ARITHMETIC_READS, ARITHMETIC_WRITES, DMA_WRITES};

/// Instructions in a block, at most.
pub const MAX_BLOCK_INSNS: usize = 32;

/// What a block was compiled for: its first instruction's 24-bit address, the widths of the
/// accumulator and the index registers, and MEMSEL (which makes ROM at $80:8000 on faster).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockKey {
    pub pc: u32,
    pub m8: bool,
    pub x8: bool,
    pub memsel: bool,
}

impl BlockKey {
    /// The key in a word, never 0.
    pub fn packed(self) -> u32 {
        self.pc | u32::from(self.m8) << 24 | u32::from(self.x8) << 25 | u32::from(self.memsel) << 26 | 1 << 31
    }
}

impl std::hash::Hash for BlockKey {
    /// As one word, which the code cache's hasher mixes in one step: written field by field,
    /// it would take four.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let flags = u64::from(self.m8) | u64::from(self.x8) << 1 | u64::from(self.memsel) << 2;
        state.write_u64(u64::from(self.pc) | flags << 32);
    }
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

/// Where a jump finds the address to go to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pointer {
    /// (abs), in bank 0
    Abs,
    /// [abs], in bank 0, of 24 bits
    AbsLong,
    /// (abs,X), in the program bank
    AbsX,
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
    Cli,
    Sei,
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
    /// JMP and JML through a pointer.
    JmpInd(Pointer),
    Jsr,
    /// JSR (abs,X).
    JsrInd,
    Jsl,
    Rts,
    Rtl,
    /// MVN and MVP.
    Move,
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
    /// The key of a block that starts at this instruction, of a block of `key`.
    pub fn key(&self, key: BlockKey) -> BlockKey {
        BlockKey { pc: self.pc, m8: self.d.m8, x8: self.d.x8, ..key }
    }

    /// The operand bytes as a number.
    pub fn operand(&self) -> u32 {
        self.d.operand()
    }

    /// The access of an instruction that only reads or writes its operand: the operand's mode,
    /// whether it writes, and its bytes.
    pub fn operand_access(&self) -> Option<(Mode, bool, u32)> {
        let (wa, wx) = (2 - u32::from(self.d.m8), 2 - u32::from(self.d.x8));
        Some(match self.kind {
            Kind::Alu(Alu::Sta, Operand::Mem(m)) | Kind::Stz(m) => (m, true, wa),
            Kind::Stx(m) | Kind::Sty(m) => (m, true, wx),
            Kind::Alu(_, Operand::Mem(m)) | Kind::Bit(Operand::Mem(m)) => (m, false, wa),
            Kind::Ldx(Operand::Mem(m))
            | Kind::Ldy(Operand::Mem(m))
            | Kind::Cpx(Operand::Mem(m))
            | Kind::Cpy(Operand::Mem(m)) => (m, false, wx),
            _ => return None,
        })
    }

    /// The address of the next instruction: the program counter wraps in its bank.
    pub fn next_pc(&self) -> u32 {
        self.pc & 0xFF_0000 | (self.pc + u32::from(self.d.len)) & 0xFFFF
    }

    /// Where a branch goes if taken: relative to the next instruction, in the bank.
    pub fn branch_target(&self) -> u32 {
        self.pc & 0xFF_0000 | self.next_pc().wrapping_add(self.operand() as u8 as i8 as u32) & 0xFFFF
    }
}

/// How a block ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockEnd {
    /// Its last instruction jumps, calls, returns, branches or moves a block, or is PLP or CLI.
    Control,
    /// It goes on at this address in another block (it was long enough, or in RAM stored
    /// something).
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
    /// The block's code is in RAM: its bytes, from `key.pc` to the end of its last instruction,
    /// which compiled code compares on entry.
    pub check: Option<Vec<u8>>,
}

/// A byte of code: its value, and whether it is in RAM, where the program may change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeByte {
    pub value: u8,
    pub ram: bool,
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
        "CLI" => Kind::Cli,
        "SEI" => Kind::Sei,
        // Not of the interrupt flag, which programs hardly ever change with them.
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
        "PLP" => Kind::Pull(StackReg::P),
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
        "JMP" if mode == DisasmMode::AbsInd => Kind::JmpInd(Pointer::Abs),
        "JMP" => Kind::JmpInd(Pointer::AbsX),
        "JML" => Kind::JmpInd(Pointer::AbsLong),
        "JSR" if op == 0x20 => Kind::Jsr,
        "JSR" => Kind::JsrInd,
        "JSL" => Kind::Jsl,
        "RTS" => Kind::Rts,
        "RTL" => Kind::Rtl,
        "MVN" | "MVP" => Kind::Move,
        "NOP" => Kind::Nop,
        _ => return None,
    })
}

/// The byte at `addr` as the processor reads it, where it is code that [`decode_block`] takes:
/// in ROM (patched by cheats or not), or in WRAM where compiled code reads it from the fastmem
/// arena (not where a debugger watches it).
pub fn code_byte(snes: &Snes, addr: u32) -> Option<CodeByte> {
    let arena = &snes.bus.arena;
    let ram = match arena.resolve(addr) {
        Some((Region::Rom | Region::Patch, _)) => false,
        Some((Region::Wram, _)) if arena.attr(addr) & ATTR_READ != 0 => true,
        _ => return None,
    };
    Some(CodeByte { value: snes.bus.peek(addr), ram })
}

/// The instruction of `kind` writes memory.
fn stores(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Alu(Alu::Sta, _)
            | Kind::Stx(_)
            | Kind::Sty(_)
            | Kind::Stz(_)
            | Kind::Rmw(_, Some(_))
            | Kind::Push(_)
            | Kind::Pea
            | Kind::Pei
            | Kind::Per
            | Kind::Jsr
            | Kind::JsrInd
            | Kind::Jsl
            | Kind::Move
    )
}

/// The block of `key`: its instructions from `key.pc` on, as long as they are compilable and
/// `code(addr)` gives their bytes (`None` where there is no code to compile), all in ROM or
/// all in RAM.
pub fn decode_block(key: BlockKey, code: impl Fn(u32) -> Option<CodeByte>) -> Block {
    decode(key, code, |_| true)
}

/// The block of the SA-1's code at `key`, whose bytes `code(addr)` gives as
/// [`decode_block`]'s: its instructions up to one whose operand is one of the chip's
/// registers, at $2200-$23FF of the banks that have them ([`register_operand`]), but for those
/// that compiled code reaches ([`unit_access`]), or one whose next instruction is back at the
/// start of its bank, or JSR (abs,X): the finder of polling loops may have the interpreter undo a
/// jump back, but not what compiled code wrote before; or PLP, CLI or SEI, after which the core
/// looks for an interrupt.
pub fn decode_sa1_block(key: BlockKey, code: impl Fn(u32) -> Option<CodeByte>) -> Block {
    let left = |i: &Insn| matches!(i.kind, Kind::JsrInd | Kind::Pull(StackReg::P) | Kind::Cli | Kind::Sei);
    let registers = |i: &Insn| register_operand(i) && unit_access(i).is_none();
    decode(key, code, |i| !registers(i) && i.next_pc() > i.pc && !left(i))
}

/// A unit of the SA-1 whose registers its compiled code reaches, by a routine for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// The arithmetic unit: writes of its operation and operands, and reads of its result.
    Arithmetic,
    /// DMA: writes of its registers.
    Dma,
}

/// The unit whose registers the SA-1's instruction `i` reaches if the bank of its address has
/// registers: by an access of an instruction that only reads or writes its operand, at an
/// absolute or long address.
pub fn unit_access(i: &Insn) -> Option<Unit> {
    let (mode, write, w) = i.operand_access()?;
    let a = i.operand() as u16;
    let within = |r: RangeInclusive<u16>| r.contains(&a) && r.contains(&(a + w as u16 - 1));
    let bank = mode == Mode::Abs || mode == Mode::Long && i.operand() & 0x40_0000 == 0;
    if !bank {
        None
    } else if within(if write { ARITHMETIC_WRITES } else { ARITHMETIC_READS }) {
        Some(Unit::Arithmetic)
    } else {
        (write && within(DMA_WRITES)).then_some(Unit::Dma)
    }
}

/// The instruction `i` reads or writes the SA-1's registers at an absolute address: $2200-$23FF
/// of the data bank (which programs keep in banks $00-$3F and $80-$BF), or of a bank with them.
pub fn register_operand(i: &Insn) -> bool {
    let operand = i.operand();
    let register = |a: u32| (0x2200..0x2400).contains(&(a & 0xFFFF));
    let mode = match i.kind {
        Kind::Alu(_, Operand::Mem(m))
        | Kind::Ldx(Operand::Mem(m))
        | Kind::Ldy(Operand::Mem(m))
        | Kind::Cpx(Operand::Mem(m))
        | Kind::Cpy(Operand::Mem(m))
        | Kind::Bit(Operand::Mem(m))
        | Kind::Stx(m)
        | Kind::Sty(m)
        | Kind::Stz(m)
        | Kind::Rmw(_, Some(m)) => m,
        _ => return false,
    };
    match mode {
        Mode::Abs | Mode::AbsX | Mode::AbsY => register(operand),
        Mode::Long | Mode::LongX => operand & 0x40_0000 == 0 && register(operand),
        _ => false,
    }
}

/// [`decode_block`], ending the block before an instruction that `takes` does not take.
fn decode(key: BlockKey, code: impl Fn(u32) -> Option<CodeByte>, takes: impl Fn(&Insn) -> bool) -> Block {
    let (mut pc, mut m8, mut x8) = (key.pc, key.m8, key.x8);
    let ram = code(pc).is_some_and(|b| b.ram);
    let byte = |a: u32| code(a).filter(|b| b.ram == ram).map(|b| b.value);
    let mut insns = Vec::new();
    let end = loop {
        if insns.len() == MAX_BLOCK_INSNS {
            break BlockEnd::Next(pc);
        }
        // An instruction in code, not wrapping in its bank.
        let Some(op) = byte(pc) else { break BlockEnd::Interpret(pc) };
        let d = Decoded::decode(pc, m8, x8, |a| byte(a).unwrap_or(op));
        let in_code = (1..u32::from(d.len)).all(|i| (pc & 0xFFFF) + i <= 0xFFFF && byte(pc + i).is_some());
        let Some(kind) = classify(&d).filter(|_| in_code) else { break BlockEnd::Interpret(pc) };
        let insn = Insn { pc, d, kind };
        if !takes(&insn) {
            break BlockEnd::Interpret(pc);
        }
        insns.push(insn);
        pc = insn.next_pc();
        // In RAM, the bytes that compiled code compares follow each other in the bank.
        if ram && (stores(kind) || pc & 0xFFFF < insn.pc & 0xFFFF) && !is_control(kind) {
            break BlockEnd::Next(pc);
        }
        if is_control(kind) {
            break BlockEnd::Control;
        }
        // REP and SEP change them.
        (m8, x8) = d.widths_after();
    };
    // Instructions follow each other without a gap, from key.pc on.
    let check = ram.then(|| {
        let len = insns.last().map_or(0, |i| i.next_pc().wrapping_sub(key.pc) & 0xFFFF);
        (0..len).map(|i| byte(key.pc + i).expect("decoded from these bytes")).collect()
    });
    Block { key, insns, end, check }
}

/// A loop that reads a register until its value changes (see [`poll_loop`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollLoop {
    /// Instructions in an iteration, the read first.
    pub insns: u8,
    /// The address read: 24 bits if `long`, an offset in the direct page if `direct`, else 16
    /// in the data bank.
    pub addr: u32,
    pub long: bool,
    pub direct: bool,
    /// The read is of 16 bits: of the byte at the address and of the next.
    pub wide: bool,
    /// The bits of the value read that the iteration uses: those of the immediate of an AND
    /// right after an LDA, all otherwise; for BIT, see [`PollLoop::used`].
    pub mask: u16,
    /// The read is BIT's.
    pub bit: bool,
    /// The iteration reads another byte after this one ([`poll_loop_of_two`]).
    pub two: bool,
}

impl PollLoop {
    /// The 24-bit address read with the data bank `db` and the direct page at `d`, in native
    /// mode.
    pub fn addr(&self, db: u8, d: u16) -> u32 {
        if self.long {
            self.addr
        } else if self.direct {
            u32::from(d.wrapping_add(self.addr as u16))
        } else {
            u32::from(db) << 16 | self.addr
        }
    }

    /// The bits of the value read that the iteration uses with the accumulator `a`: for BIT,
    /// those that A has, which Z takes the AND of, and the top two, which N and V copy.
    pub fn used(&self, a: u16) -> u16 {
        match (self.bit, self.wide) {
            (false, _) => self.mask,
            (true, true) => a | 0xC000,
            (true, false) => a & 0xFF | 0xC0,
        }
    }

    /// The 24-bit addresses of the bytes read with the data bank `db` and the direct page at
    /// `d`; the second of a 16-bit read is in the next bank after $FFFF, but in bank 0 for the
    /// direct page.
    pub fn addrs(&self, db: u8, d: u16) -> impl Iterator<Item = u32> {
        let addr = self.addr(db, d);
        let wrap = if self.direct { 0xFFFF } else { 0xFF_FFFF };
        (0..1 + u32::from(self.wide)).map(move |i| (addr + i) & wrap)
    }
}

/// Instructions in a polling loop, at most.
const MAX_POLL_INSNS: usize = 4;

/// The polling loop that `block` is, if it is one: a read of 8 or 16 bits at an absolute, long
/// or direct-page address (BIT, LDA, LDX, LDY, ORA, AND, EOR, ADC, SBC, CMP, CPX, CPY), then
/// instructions that use only the registers and immediate operands, and a conditional branch
/// back to the read. Programs wait this way for the NMI flag ($4210), for vblank, hblank or the
/// automatic controller read to start or end ($4212), some of them for most of a frame, for
/// the Super FX's GSU to stop ($3030), often from WRAM while the GSU has ROM, for the SA-1 to
/// change SFR ($2300) or a byte of I-RAM, for the S-SMP to answer on a port ($2140-$2143),
/// some of them with the direct page there, and for the Cx4 to be done ($7F5E), from WRAM. A
/// loop in RAM is one as long as its bytes ([`Block::check`]) stay the same.
///
/// Once an iteration has left the processor as it was, the next ones do the same as long as
/// the bits read that they use stay the same and reading them changes nothing: the dispatcher
/// runs such an iteration, then skips those that follow it as far as the bus can tell for each
/// byte ([`oksfc_core::bus::SysBus::poll_steady`], [`oksfc_core::bus::SysBus::gsu_polled`],
/// [`oksfc_core::bus::SysBus::sa1_polled`], [`oksfc_core::bus::SysBus::sa1_memory_polled`],
/// [`oksfc_core::bus::SysBus::apu_polled`], [`oksfc_core::bus::SysBus::cx4_polled`]), or for
/// $4212's hblank flag, as long as they end alike whatever they read there
/// ([`oksfc_core::bus::SysBus::hblank_poll`]).
/// Compiled, the loop would run every iteration.
pub fn poll_loop(block: &Block) -> Option<PollLoop> {
    poll_part(block).filter(|_| block.insns.last().is_some_and(|i| i.branch_target() == block.key.pc))
}

/// The polling loop that the blocks `first` and `next` are, if the code of `next` follows that of
/// `first` and they are one: each reads a byte and goes on as [`poll_loop`]'s does, `first` up to
/// a conditional branch out of the loop and `next` up to one back to `first`; with it, the read
/// of `next`. Super Mario RPG waits this way in WRAM for one of two bytes of I-RAM to change,
/// for most of a frame while the SA-1 works; the dispatcher skips the iterations of a loop that
/// waits so ([`oksfc_core::bus::SysBus::skip_sa1_polling`]).
pub fn poll_loop_of_two(first: &Block, next: &Block) -> Option<(PollLoop, PollLoop)> {
    let (l, second) = (poll_part(first)?, poll_part(next)?);
    let follows = first.insns.last()?.next_pc() == next.key.pc && next.insns.last()?.branch_target() == first.key.pc;
    let insns = l.insns + second.insns;
    let one = follows && !l.wide && !second.wide && usize::from(insns) <= MAX_POLL_INSNS;
    one.then_some((PollLoop { insns, two: true, ..l }, second))
}

/// `block` as a part of a polling loop: a read, then instructions that use only the registers
/// and immediate operands, and a conditional branch, wherever it goes ([`poll_loop`]).
fn poll_part(block: &Block) -> Option<PollLoop> {
    let (first, rest) = block.insns.split_first()?;
    let (last, body) = rest.split_last()?;
    let (mode, byte) = match first.kind {
        Kind::Alu(Alu::Sta, _) => return None,
        Kind::Alu(_, Operand::Mem(mode)) | Kind::Bit(Operand::Mem(mode)) => (mode, block.key.m8),
        Kind::Ldx(Operand::Mem(mode))
        | Kind::Ldy(Operand::Mem(mode))
        | Kind::Cpx(Operand::Mem(mode))
        | Kind::Cpy(Operand::Mem(mode)) => (mode, block.key.x8),
        _ => return None,
    };
    let (long, direct) = match mode {
        Mode::Abs => (false, false),
        Mode::Long => (true, false),
        Mode::Dp => (false, true),
        _ => return None,
    };
    let registers_only = body.iter().all(|i| {
        matches!(
            i.kind,
            Kind::Alu(_, Operand::Imm)
                | Kind::Ldx(Operand::Imm)
                | Kind::Ldy(Operand::Imm)
                | Kind::Cpx(Operand::Imm)
                | Kind::Cpy(Operand::Imm)
                | Kind::Bit(Operand::Imm)
                | Kind::Rmw(_, None)
                | Kind::Inx
                | Kind::Iny
                | Kind::Dex
                | Kind::Dey
                | Kind::Transfer(_)
                | Kind::Xba
                | Kind::Clc
                | Kind::Sec
                | Kind::Cld
                | Kind::Sed
                | Kind::Clv
                | Kind::Nop
        )
    });
    let branch = matches!(last.kind, Kind::Branch(c) if c != Cond::Always);
    // A value loaded and masked at once: the iteration uses only the bits kept.
    let mask = match (first.kind, body.first().map(|i| i.kind)) {
        (Kind::Alu(Alu::Lda, _), Some(Kind::Alu(Alu::And, Operand::Imm))) => body[0].operand() as u16,
        _ => u16::MAX,
    };
    (registers_only && branch && block.insns.len() <= MAX_POLL_INSNS).then(|| PollLoop {
        insns: block.insns.len() as u8,
        addr: first.operand(),
        long,
        direct,
        wide: !byte,
        mask,
        bit: matches!(first.kind, Kind::Bit(_)),
        two: false,
    })
}

/// The instruction of `kind` ends its block, going on elsewhere, or after PLP, with widths that
/// only running it tells, or after CLI, where an IRQ may wait.
fn is_control(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Branch(_)
            | Kind::Brl
            | Kind::Jmp
            | Kind::Jml
            | Kind::JmpInd(_)
            | Kind::Jsr
            | Kind::JsrInd
            | Kind::Jsl
            | Kind::Rts
            | Kind::Rtl
            | Kind::Move
            | Kind::Pull(StackReg::P)
            | Kind::Cli
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(code: &[u8], m8: bool, x8: bool) -> Block {
        let key = BlockKey { pc: 0x80_8000, m8, x8, memsel: false };
        decode_block(key, |a| code.get((a - 0x80_8000) as usize).map(|&value| CodeByte { value, ram: false }))
    }

    /// The block of `code` at $7E:2000 in WRAM.
    fn ram_block(code: &[u8]) -> Block {
        let key = BlockKey { pc: 0x7E_2000, m8: true, x8: true, memsel: false };
        decode_block(key, |a| code.get((a - 0x7E_2000) as usize).map(|&value| CodeByte { value, ram: true }))
    }

    #[test]
    fn blocks_in_ram_end_after_stores_and_keep_their_bytes() {
        // LDA #$12, STA $2005 (into the code that follows), INC A, BRA.
        let code = [0xA9, 0x12, 0x8D, 0x05, 0x20, 0x1A, 0x80, 0xFE];
        let b = ram_block(&code);
        assert_eq!((b.insns.len(), b.end), (2, BlockEnd::Next(0x7E_2005)));
        assert_eq!(b.check.as_deref(), Some(&code[..5]));
        // Without a store, up to the branch.
        let b = ram_block(&code[5..]);
        assert_eq!((b.insns.len(), b.end, b.check.as_deref()), (2, BlockEnd::Control, Some(&code[5..])));
        // A call stores its return address, and ends the block anyway.
        let b = ram_block(&[0xEA, 0x20, 0x00, 0x30]);
        assert_eq!((b.insns.len(), b.end), (2, BlockEnd::Control));
        // ROM blocks keep no bytes and go on after stores.
        let b = block(&code, true, true);
        assert_eq!((b.insns.len(), b.check), (4, None));
    }

    #[test]
    fn blocks_stay_in_rom_or_in_ram() {
        // NOPs in RAM up to $7FFF, then in ROM.
        let key = BlockKey { pc: 0x00_7FFE, m8: true, x8: true, memsel: false };
        let b = decode_block(key, |a| Some(CodeByte { value: 0xEA, ram: a < 0x00_8000 }));
        assert_eq!((b.insns.len(), b.end), (2, BlockEnd::Interpret(0x00_8000)));
        assert_eq!(b.check, Some(vec![0xEA, 0xEA]));
        // And the other way round.
        let b = decode_block(key, |a| Some(CodeByte { value: 0xEA, ram: a >= 0x00_8000 }));
        assert_eq!((b.insns.len(), b.end, b.check), (2, BlockEnd::Interpret(0x00_8000), None));
    }

    #[test]
    fn blocks_end_at_control_and_at_what_the_interpreter_runs() {
        // LDA #$1234 (16-bit A), STA $10, BNE.
        let b = block(&[0xA9, 0x34, 0x12, 0x85, 0x10, 0xD0, 0xFE, 0xEA], false, true);
        assert_eq!(b.insns.len(), 3);
        assert_eq!(b.end, BlockEnd::Control);
        assert_eq!(b.insns[1].kind, Kind::Alu(Alu::Sta, Operand::Mem(Mode::Dp)));
        // SEI, then WDM; CLI.
        let b = block(&[0x78, 0x42, 0x00], true, true);
        assert_eq!((b.insns.len(), b.end), (1, BlockEnd::Interpret(0x80_8001)));
        let b = block(&[0x58, 0xEA], true, true);
        assert_eq!((b.insns.len(), b.end), (1, BlockEnd::Control));
        // REP #$20 / LDA #$0000 / SEP #$30 / LDX #$00 / RTS: each immediate has the width there.
        let b = block(&[0xC2, 0x20, 0xA9, 0x00, 0x00, 0xE2, 0x30, 0xA2, 0x00, 0x60], true, false);
        assert_eq!((b.insns.len(), b.end), (5, BlockEnd::Control));
        let widths: Vec<_> = b.insns.iter().map(|i| i.key(b.key)).map(|k| (k.pc & 0xFF, k.m8, k.x8)).collect();
        let expected = [(0, true, false), (2, false, false), (5, false, false), (7, true, true), (9, true, true)];
        assert_eq!(widths, expected);
        // Code that runs out of ROM.
        let b = block(&[0xA9], false, true);
        assert_eq!((b.insns.len(), b.end), (0, BlockEnd::Interpret(0x80_8000)));
    }

    #[test]
    fn polling_loops_read_and_branch_back() {
        let found = |code: &[u8], m8, x8| poll_loop(&block(code, m8, x8)).map(|l| (l.insns, l.addr, l.long, l.wide));
        // BIT $4210; BPL.
        assert_eq!(found(&[0x2C, 0x10, 0x42, 0x10, 0xFB], true, true), Some((2, 0x4210, false, false)));
        // LDA $004212; LSR; AND #$01; BNE.
        let code = [0xAF, 0x12, 0x42, 0x00, 0x4A, 0x29, 0x01, 0xD0, 0xF7];
        assert_eq!(found(&code, true, false), Some((4, 0x00_4212, true, false)));
        // LDY $4212; CPY #$40; BCC; the immediate is of 16 bits with 16-bit index registers.
        let code = [0xAC, 0x12, 0x42, 0xC0, 0x40, 0x90, 0xF9];
        assert_eq!(found(&code, false, true), Some((3, 0x4212, false, false)));
        let code = [0xAC, 0x12, 0x42, 0xC0, 0x40, 0x00, 0x90, 0xF8];
        assert_eq!(found(&code, true, false), Some((3, 0x4212, false, true)));
        // A 16-bit read, of two registers.
        assert_eq!(found(&[0x2C, 0x10, 0x42, 0x10, 0xFB], false, true), Some((2, 0x4210, false, true)));
        let l = poll_loop(&block(&[0xAF, 0xFF, 0xFF, 0x12, 0xF0, 0xFA], false, true)).unwrap();
        assert_eq!(l.addrs(0, 0).collect::<Vec<_>>(), [0x12_FFFF, 0x13_0000], "across banks");
        // LDA $40; BPL, in the direct page, in bank 0 whatever the data bank, where a 16-bit read
        // wraps.
        let l = poll_loop(&block(&[0xA5, 0x40, 0x10, 0xFC], true, true)).unwrap();
        assert_eq!((l.insns, l.direct), (2, true));
        assert_eq!(l.addrs(0x7E, 0x2100).collect::<Vec<_>>(), [0x00_2140]);
        let l = poll_loop(&block(&[0xA5, 0xFF, 0x10, 0xFC], false, true)).unwrap();
        assert_eq!(l.addrs(0x7E, 0xFF00).collect::<Vec<_>>(), [0x00_FFFF, 0x00_0000]);
        for code in [
            // BRA, a branch elsewhere.
            &[0x2C, 0x10, 0x42, 0x80, 0xFB][..],
            &[0x2C, 0x10, 0x42, 0x10, 0xFC],
            // An indexed read; a store or another read after it; a store first.
            &[0x3C, 0x10, 0x42, 0x10, 0xFB],
            &[0x2C, 0x10, 0x42, 0x85, 0x10, 0x10, 0xF9],
            &[0x2C, 0x10, 0x42, 0xA5, 0x10, 0x10, 0xF9],
            &[0x8D, 0x10, 0x42, 0x10, 0xFB],
            // Five instructions.
            &[0x2C, 0x10, 0x42, 0xEA, 0xEA, 0xEA, 0x10, 0xF8],
        ] {
            assert_eq!(found(code, true, true), None, "{code:02X?}");
        }
        // In RAM, with its bytes to check.
        let b = ram_block(&[0x2C, 0x10, 0x42, 0x10, 0xFB]);
        assert_eq!(poll_loop(&b).map(|l| l.insns), Some(2));
        assert_eq!(b.check.as_deref(), Some(&[0x2C, 0x10, 0x42, 0x10, 0xFB][..]));
        // LDA $3030; AND #$20; BNE uses bit 5 alone; with an instruction between, all bits.
        let mask = |code: &[u8]| poll_loop(&ram_block(code)).map(|l| l.mask);
        assert_eq!(mask(&[0xAD, 0x30, 0x30, 0x29, 0x20, 0xD0, 0xF9]), Some(0x20));
        assert_eq!(mask(&[0xAD, 0x30, 0x30, 0xEA, 0x29, 0x20, 0xD0, 0xF8]), Some(0xFFFF));
        assert_eq!(mask(&[0x2C, 0x30, 0x30, 0x29, 0x20, 0xD0, 0xF9]), Some(0xFFFF));
        // BIT uses the bits of A, and the top two: of a byte, or with 16-bit A, of a word.
        let l = poll_loop(&ram_block(&[0x2C, 0x30, 0x30, 0xD0, 0xFB])).unwrap();
        assert_eq!((l.bit, l.used(0x1220)), (true, 0xE0));
        let l = poll_loop(&block(&[0x2C, 0x30, 0x30, 0xD0, 0xFB], false, true)).unwrap();
        assert_eq!((l.wide, l.used(0x0020)), (true, 0xC020));
        assert_eq!(poll_loop(&ram_block(&[0xAD, 0x30, 0x30, 0x29, 0x20, 0xD0, 0xF9])).map(|l| l.used(0)), Some(0x20));
    }

    #[test]
    fn polling_loops_of_two_bytes_go_on_past_a_branch_out() {
        let found = |code: &[u8], m8| {
            let first = block(code, m8, true);
            let at = first.insns.last()?.next_pc();
            let next = decode_block(BlockKey { pc: at, ..first.key }, |a| {
                code.get((a - 0x80_8000) as usize).map(|&value| CodeByte { value, ram: false })
            });
            assert_eq!(poll_loop(&first), None, "{code:02X?}");
            poll_loop_of_two(&first, &next).map(|(l, second)| (l.insns, l.two, l.addr, second.addr))
        };
        // LDA $01; BNE out; LDA $4D; BEQ back to the first LDA.
        assert_eq!(found(&[0xA5, 0x01, 0xD0, 0x28, 0xA5, 0x4D, 0xF0, 0xF8], true), Some((4, true, 0x01, 0x4D)));
        // LDX $3001; BMI out; LDA $3002; BPL.
        let code = [0xAE, 0x01, 0x30, 0x30, 0x10, 0xAD, 0x02, 0x30, 0x10, 0xF6];
        assert_eq!(found(&code, true), Some((4, true, 0x3001, 0x3002)));
        for (code, m8) in [
            // 16-bit reads.
            (&[0xA5, 0x01, 0xD0, 0x28, 0xA5, 0x4D, 0xF0, 0xF8][..], false),
            // BRA; a branch back to the second LDA; a store in the second part; five instructions.
            (&[0xA5, 0x01, 0xD0, 0x28, 0xA5, 0x4D, 0x80, 0xF8], true),
            (&[0xA5, 0x01, 0xD0, 0x28, 0xA5, 0x4D, 0xF0, 0xFC], true),
            (&[0xA5, 0x01, 0xD0, 0x28, 0x85, 0x4D, 0xF0, 0xF8], true),
            (&[0xA5, 0x01, 0xD0, 0x28, 0xA5, 0x4D, 0xEA, 0xF0, 0xF7], true),
        ] {
            assert_eq!(found(code, m8), None, "{code:02X?}");
        }
    }

    #[test]
    fn what_is_left_to_the_interpreter() {
        let left: Vec<u8> = (0..=255u8)
            .filter(|&op| {
                let d = Decoded::decode(0, false, false, |a| if a == 0 { op } else { 0 });
                classify(&d).is_none()
            })
            .collect();
        assert_eq!(left, [0x00, 0x02, 0x40, 0x42, 0xCB, 0xDB, 0xFB], "BRK COP RTI WDM WAI STP XCE");
        let sep_i = Decoded::decode(0, true, true, |a| [0xE2, 0x04][a as usize]);
        assert_eq!(classify(&sep_i), None);
    }
}
