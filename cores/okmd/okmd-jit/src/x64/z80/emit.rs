//! Compiles the Z80's blocks to x86-64.
//!
//! Registers while compiled code runs:
//!
//! | Host                | Guest                                                        |
//! |---------------------|--------------------------------------------------------------|
//! | `al`                | A                                                            |
//! | `r12d`              | F                                                            |
//! | `ecx`, `edx`, `ebx` | BC, DE, HL                                                   |
//! | `r8d`, `r9d`        | IX, IY                                                       |
//! | `r15d`, `r10d`      | SP, WZ                                                       |
//! | `r13d`              | the time and the opcodes fetched ([`Ctx::clock`])            |
//! | `rbp`               | host address of the RAM ([`Ram`])                            |
//! | `r14`               | [`Ctx`]                                                      |
//! | `ah`                | a byte of memory                                             |
//! | `esi`, `edi`, `r11d`| scratch: `esi` an address, or where to go on                 |
//!
//! All of them hold the guest's with zeros above. B, C, D, E, H and L are the bytes of `ecx`, `edx` and
//! `ebx`, of which an instruction with a REX prefix cannot name the upper ones: so what is used along
//! with them has a register without one.
//!
//! Between any two instructions the registers hold all of the guest's state but what the last
//! instruction leaves to the next alone ([`After`]). So a block can stop before each of its
//! instructions, where the time is up, and code can go on at each ([`Ctx::entries`]). That matters more
//! than what each instruction takes: the Z80 is brought up to the 68000 every 25 instructions, or every
//! 4 while it plays samples, and both ends lie anywhere.
//!
//! The emitter follows the interpreter (`okmd_core::z80`) access by access, for the times at which they
//! come.

#![allow(clippy::useless_conversion, reason = "dynasm converts the numbers of registers")]

use std::mem::offset_of;

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler, align_fused, align_fused_short, align_jump};
use okmd_core::clock::Z80_DIVIDER;
use okmd_core::sub::{LONGEST_LOOP, RAM_SIZE, Ram};
use okmd_core::z80::{A, B, Cpu, D, F, H};

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

const CF: u8 = 0x01;
const NF: u8 = 0x02;
const PF: u8 = 0x04;
const XF: u8 = 0x08;
const HF: u8 = 0x10;
const YF: u8 = 0x20;
const ZF: u8 = 0x40;
const SF: u8 = 0x80;

/// Masks of flags, as bytes that the host extends by their sign: what they are used on has zeros above.
const XY: i8 = mask(XF | YF);
const fn mask(flags: u8) -> i8 {
    flags.cast_signed()
}

/// Numbers of the host's registers,
const EBX: u8 = 3;
const ESI: u8 = 6;
const EDI: u8 = 7;
const WZ: u8 = 10;
const SP: u8 = 15;
/// and of the byte registers that no REX prefix is needed for.
const AL: u8 = 0;
const AH: u8 = 4;

/// The byte registers of B, C, D, E, H, L, none and A, by their numbers in opcodes,
const BYTES: [u8; 8] = [5, 1, 6, 2, 7, 3, AH, AL];
/// and the registers of BC, DE, HL and SP.
const PAIRS: [u8; 4] = [1, 2, EBX, SP];

/// Instructions in a block at most, or twice as many if none of the others leaves nothing to the next.
const LONGEST_BLOCK: usize = 48;
/// The addresses that a block's instructions start before: the longest has 4 bytes.
const LAST: usize = RAM_SIZE - 3;

/// What a run is given at most of master clocks: no more than 255 opcodes are fetched meanwhile
/// ([`Ctx::clock`]), as each takes 4 cycles.
pub const LONGEST_RUN: u64 = 250 * 4 * Z80_DIVIDER;

/// Why compiled code came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Reason {
    /// The time is up, or a byte that code was compiled from has changed.
    Stop,
    /// No code is compiled where it goes on.
    Next,
    /// The next instruction is not compiled, or reached what its code does not do.
    Interpret,
    /// It came to the start of a loop to look at ([`Ctx::retries`]).
    Loop,
}

/// What an instruction leaves to the next one besides the registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum After {
    Nothing,
    /// It set the flags (`Cpu::q`).
    Flags,
    /// It was EI (`Cpu::hold`).
    Ei,
}

const REASONS: [Reason; 4] = [Reason::Stop, Reason::Next, Reason::Interpret, Reason::Loop];
const AFTER: [After; 3] = [After::Nothing, After::Flags, After::Ei];

/// The flags of a byte: S, Z and the unnamed ones,
#[derive(Debug)]
#[repr(C)]
struct Tables {
    sz: [u8; 256],
    /// those with the parity,
    szp: [u8; 256],
    /// and those of INC and DEC with this result but for C.
    counted: [[u8; 256]; 2],
}

impl Tables {
    fn new() -> Self {
        let on = |on: bool, flag: u8| if on { flag } else { 0 };
        let sz = |v: usize| v as u8 & (SF | YF | XF) | on(v == 0, ZF);
        Self {
            sz: std::array::from_fn(sz),
            szp: std::array::from_fn(|v| sz(v) | on(v.count_ones() % 2 == 0, PF)),
            counted: [
                std::array::from_fn(|v| sz(v) | on(v & 0xF == 0, HF) | on(v == 0x80, PF)),
                std::array::from_fn(|v| sz(v) | on(v & 0xF == 0xF, HF) | on(v == 0x7F, PF) | NF),
            ],
        }
    }
}

/// The state that compiled code works on (`r14` points here).
#[derive(Debug)]
#[repr(C)]
pub struct Ctx {
    /// The master clocks from the time to [`Ctx::end`], below 0, times 256, plus the opcodes fetched. An
    /// instruction adds both at once, and none is left where that is 0 or more.
    pub clock: i32,
    scratch: u32,
    pub end: u64,
    /// The [`Cpu`]: while compiled code runs it has the alternate registers, IFF1, IFF2 and IM, and the
    /// host's registers have the others that code works on.
    cpu: u64,
    pub ram: u64,
    pub bus: u64,
    /// Accesses that compiled code had the bus do.
    pub accesses: u64,
    tables: Tables,
    /// For the start of each loop how often a jump back to it goes on before it is looked at.
    pub retries: [u8; RAM_SIZE],
    /// The code at each address, or [`Env::next`].
    pub entries: [u64; RAM_SIZE],
}

impl Ctx {
    pub fn new() -> Box<Self> {
        Box::new(Self {
            clock: 0,
            scratch: 0,
            end: 0,
            cpu: 0,
            ram: 0,
            bus: 0,
            accesses: 0,
            tables: Tables::new(),
            retries: [0; RAM_SIZE],
            entries: [0; RAM_SIZE],
        })
    }
}

/// Why compiled code came back, and what its last instruction leaves, as [`Globals::enter`] returns them.
#[derive(Debug, Clone, Copy)]
#[repr(transparent)]
pub struct Left(u32);

impl Left {
    const fn new(reason: Reason, after: After) -> Self {
        Self(reason as u32 | (after as u32) << 8)
    }

    pub fn reason(self) -> Reason {
        REASONS[(self.0 & 0xFF) as usize]
    }

    pub fn after(self) -> After {
        AFTER[(self.0 >> 8) as usize]
    }
}

mod off {
    use super::*;

    /// Of a field that a displacement of a byte reaches.
    const fn near(offset: usize) -> i8 {
        assert!(offset <= i8::MAX as usize, "a field that compiled code uses, out of a byte's reach");
        offset as i8
    }

    pub const CLOCK: i8 = near(offset_of!(Ctx, clock));
    pub const SCRATCH: i8 = near(offset_of!(Ctx, scratch));
    pub const CPU: i8 = near(offset_of!(Ctx, cpu));
    pub const RAM: i8 = near(offset_of!(Ctx, ram));
    pub const SZ: i8 = near(offset_of!(Ctx, tables.sz));
    pub const SZP: i32 = offset_of!(Ctx, tables.szp) as i32;
    pub const COUNTED: i32 = offset_of!(Ctx, tables.counted) as i32;
    pub const RETRIES: i32 = offset_of!(Ctx, retries) as i32;
    pub const ENTRIES: i32 = offset_of!(Ctx, entries) as i32;
    /// Of the processor: those of the pairs' upper bytes, which are first.
    pub const R: i8 = near(offset_of!(Cpu, r));
    pub const ALT: i8 = near(offset_of!(Cpu, alt));
    pub const IX: i8 = near(offset_of!(Cpu, ix));
    pub const IY: i8 = near(offset_of!(Cpu, iy));
    pub const SP: i8 = near(offset_of!(Cpu, sp));
    pub const PC: i8 = near(offset_of!(Cpu, pc));
    pub const WZ: i8 = near(offset_of!(Cpu, wz));
    pub const IFF1: i8 = near(offset_of!(Cpu, iff1));
    pub const IFF2: i8 = near(offset_of!(Cpu, iff2));
    pub const IM: i8 = near(offset_of!(Cpu, im));
    /// From a byte of [`Ram`] to its mark.
    pub const CODE: i32 = offset_of!(Ram, code) as i32;
}

/// The addresses that compiled code jumps to or calls ([`emit_globals`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Env {
    /// Where each [`Reason`] leaves by what the last instruction leaves, with where to go on in `esi`.
    leave: [[usize; 3]; 4],
    /// Have the bus read a byte at the address in `esi` to `ah`, read two to `r11d`, or write the one in
    /// `edi`: at as many master clocks after the instruction's start as `r11d` has. They change
    /// `esi`, `edi` and `r11d`.
    read: usize,
    read16: usize,
    write: usize,
}

impl Env {
    /// Where code goes on that is not compiled.
    pub fn next(&self) -> usize {
        self.leave[Reason::Next as usize][After::Nothing as usize]
    }
}

/// A byte that compiled code rests on: its address, and whether it is an operand, which can be read as
/// the code runs instead ([`Source::read`]).
#[derive(Debug, Clone, Copy)]
pub struct Rests {
    pub addr: u16,
    pub operand: bool,
}

/// A compiled block. The engine keeps it from one to the next for its buffers.
#[derive(Debug, Default)]
pub struct Emitted {
    pub code: Vec<u8>,
    /// The instructions that code can go on at, with the offsets of theirs.
    pub starts: Vec<(u16, u32)>,
    pub rests: Vec<Rests>,
    ops: Assembler,
    cold: Vec<Cold>,
    labels: Vec<(u16, DynamicLabel)>,
}

/// What blocks are compiled from.
#[derive(Debug, Clone, Copy)]
pub struct Source<'a> {
    pub bytes: &'a [u8; RAM_SIZE],
    /// The operands that the program changes, which compiled code reads as it runs.
    pub read: &'a [bool; RAM_SIZE],
    /// The opcodes that it changes, whose instructions are the interpreter's.
    pub unstable: &'a [bool; RAM_SIZE],
    /// [`Ctx::entries`].
    pub entries: &'a [u64; RAM_SIZE],
}

/// An operand in the code: its value, or where to read it.
#[derive(Debug, Clone, Copy)]
enum Operand<T> {
    Fixed(T),
    At(u16),
}
use Operand::{At, Fixed};

/// An address of the guest: known, or in a register of the host.
#[derive(Debug, Clone, Copy)]
enum Addr {
    Known(u16),
    In(u8),
}
use Addr::{In, Known};

/// A byte to work with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    Reg(u8),
    Imm(u8),
}

/// Two bytes to push.
#[derive(Debug, Clone, Copy)]
enum Pushed {
    Reg(u8),
    Af,
    Known(u16),
}

/// What HL stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Index {
    Hl,
    Ix,
    Iy,
}

impl Index {
    fn host(self) -> u8 {
        match self {
            Index::Hl => EBX,
            Index::Ix => 8,
            Index::Iy => 9,
        }
    }
}

/// How the block goes on after an instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    On,
    /// It went elsewhere.
    Ended,
}

/// Where a condition that holds leads.
#[derive(Debug, Clone, Copy)]
enum Taken {
    Near(Operand<u8>),
    Jump(Addr),
    Call(Addr),
    Return,
}

/// Code that follows the block's: each piece goes back to `back`.
#[derive(Debug, Clone, Copy)]
enum Cold {
    /// The time is up before the instruction at `pc`.
    Stop {
        label: DynamicLabel,
        pc: u16,
        after: After,
    },
    /// The interpreter runs the instruction at `pc`, of which nothing is done.
    Interpret {
        label: DynamicLabel,
        pc: u16,
    },
    /// The condition of the instruction at `pc` holds, whose next one is at `next`.
    Taken {
        label: DynamicLabel,
        pc: u16,
        next: u16,
        cycles: u32,
        fetches: u32,
        taken: Taken,
    },
    /// Accesses of something but RAM, or that change code, `cycles` into the instruction.
    Read {
        label: DynamicLabel,
        back: DynamicLabel,
        addr: u8,
        to: u8,
        cycles: u32,
    },
    Read16 {
        label: DynamicLabel,
        back: DynamicLabel,
        addr: u8,
        to: u8,
        cycles: u32,
    },
    Pop {
        label: DynamicLabel,
        back: DynamicLabel,
        to: u8,
        cycles: u32,
    },
    Write {
        label: DynamicLabel,
        back: DynamicLabel,
        addr: Addr,
        value: u8,
        cycles: u32,
    },
    /// Of two bytes behind the address before the one in WZ.
    Write16 {
        label: DynamicLabel,
        back: DynamicLabel,
        value: u8,
        cycles: u32,
    },
    Push {
        label: DynamicLabel,
        back: DynamicLabel,
        value: u8,
        cycles: u32,
    },
}

/// Whether the instruction of `code` is compiled. SCF and CCF show whether the one before set the flags,
/// which has to be `known`.
fn compiles(code: [u8; 2], known: bool) -> bool {
    let [op, next] = code;
    match op {
        // HALT, DAA, OUT (n),A and IN A,(n)
        0x76 | 0x27 | 0xD3 | 0xDB => false,
        0x37 | 0x3F => known,
        0xED => match next {
            // Loads and arithmetic of pairs, NEG, RETN, RETI and IM
            0x40..=0x7F => matches!(next & 7, 2..=6),
            // LDI, LDD, LDIR and LDDR
            _ => matches!(next, 0xA0 | 0xA8 | 0xB0 | 0xB8),
        },
        // What the prefix changes, but for the halves of IX and IY
        0xDD | 0xFD => match next {
            0x09 | 0x19 | 0x29 | 0x39 | 0x21..=0x23 | 0x2A | 0x2B | 0x34..=0x36 => true,
            0x40..=0x7F => next != 0x76 && (next & 7 == 6 || next >> 3 == 0xE),
            0x80..=0xBF => next & 7 == 6,
            _ => matches!(next, 0xCB | 0xE1 | 0xE3 | 0xE5 | 0xE9 | 0xF9),
        },
        _ => true,
    }
}

struct Gen<'a> {
    ops: Assembler,
    base: usize,
    env: &'a Env,
    source: Source<'a>,
    out: &'a mut Emitted,
    cold: Vec<Cold>,
    /// The instructions so far that code can go on at.
    labels: Vec<(u16, DynamicLabel)>,
    /// The instruction,
    pc: u16,
    /// the next byte of it to take,
    at: u16,
    /// and its cycles and fetches so far.
    cycles: u32,
    fetches: u32,
    /// What the instruction before leaves, and what this one does.
    before: After,
    after: After,
}

/// Compiles the block at `pc` for the host address `base`. It has no [`Emitted::starts`] if its first
/// instruction is the interpreter's.
pub fn emit_block(out: &mut Emitted, source: Source<'_>, pc: u16, base: usize, env: &Env) {
    out.starts.clear();
    out.rests.clear();
    let mut labels = std::mem::take(&mut out.labels);
    labels.clear();
    let (ops, cold) = (std::mem::take(&mut out.ops), std::mem::take(&mut out.cold));
    let mut g = Gen {
        ops,
        base,
        env,
        source,
        out,
        cold,
        labels,
        pc,
        at: pc,
        cycles: 0,
        fetches: 0,
        before: After::Nothing,
        after: After::Nothing,
    };
    g.block();
    g.cold();
    let Gen { mut ops, out, cold, labels, .. } = g;
    ops.finish(&mut out.code);
    (out.ops, out.cold, out.labels) = (ops, cold, labels);
}

/// The rel32 from behind it, at the host address `at`, to `target`.
fn rel32(at: usize, target: usize) -> [u8; 4] {
    (target.wrapping_sub(at + 4) as i32).to_le_bytes()
}

/// [`Gen::ram`].
fn ram(ops: &mut Assembler, prefix: &[u8], opcode: &[u8], reg: u8, addr: Addr, disp: i32) {
    ops.extend(prefix);
    let (index, disp) = match addr {
        Known(a) => (None, disp + i32::from(a)),
        In(r) => (Some(r), disp),
    };
    let rex = reg >> 3 << 2 | index.map_or(0, |i| i >> 3 << 1);
    if rex != 0 {
        ops.push(0x40 | rex);
    }
    ops.extend(opcode);
    let short = i8::try_from(disp).ok();
    let field = if short.is_some() { 0x40 } else { 0x80 } | (reg & 7) << 3;
    match index {
        None => ops.push(field | 5),
        Some(i) => ops.extend([field | 4, (i & 7) << 3 | 5]),
    }
    match short {
        Some(d) => ops.push(d as u8),
        None => ops.extend(disp.to_le_bytes()),
    }
}

impl Gen<'_> {
    fn block(&mut self) {
        for count in 0.. {
            let (pc, at) = (self.at, usize::from(self.at));
            let nothing = self.before == After::Nothing;
            // What an instruction leaves to the next is not seen where code goes on in another block.
            if nothing && at < RAM_SIZE && (count >= LONGEST_BLOCK || count > 0 && self.compiled(pc)) {
                asm!(self.ops ; mov esi, i32::from(pc));
                self.jump_to_entry(pc);
                return;
            }
            if count >= 2 * LONGEST_BLOCK {
                asm!(self.ops ; mov esi, i32::from(pc));
                self.jump(self.env.leave[Reason::Next as usize][self.before as usize]);
                return;
            }
            let code = [self.byte(at), self.byte(at + 1)];
            let unstable = |i: usize| self.source.unstable[at + i];
            let two = matches!(code[0], 0xCB | 0xDD | 0xED | 0xFD);
            let four = matches!(code, [0xDD | 0xFD, 0xCB]);
            if at >= LAST || !compiles(code, count > 0) || unstable(0) || two && unstable(1) || four && unstable(3) {
                if count == 0 {
                    // For another look once it is another.
                    self.out.rests.extend((0..2).map(|i| Rests { addr: pc.wrapping_add(i), operand: false }));
                    self.out.rests.retain(|r| self.source.unstable.get(usize::from(r.addr)) == Some(&false));
                    return;
                }
                asm!(self.ops ; mov esi, i32::from(pc));
                self.jump(self.env.leave[Reason::Interpret as usize][self.before as usize]);
                return;
            }
            if !matches!(code[0], 0x37 | 0x3F) {
                let label = self.ops.new_dynamic_label();
                asm!(self.ops ; =>label);
                self.labels.push((pc, label));
                self.out.starts.push((pc, self.ops.offset().0 as u32));
            }
            (self.pc, self.cycles, self.fetches, self.after) = (pc, 0, 0, After::Nothing);
            let op = self.fetch();
            if self.execute(op, Index::Hl) == Flow::Ended {
                return;
            }
            self.go_on();
            self.before = self.after;
        }
    }

    fn compiled(&self, pc: u16) -> bool {
        self.source.entries[usize::from(pc)] != self.env.next() as u64
    }

    fn byte(&self, at: usize) -> u8 {
        self.source.bytes[at % RAM_SIZE]
    }

    // ---- the instruction's bytes and time

    fn fetch(&mut self) -> u8 {
        self.cycles += 4;
        self.fetches += 1;
        self.opcode()
    }

    fn opcode(&mut self) -> u8 {
        self.out.rests.push(Rests { addr: self.at, operand: false });
        self.at += 1;
        self.byte(usize::from(self.at) - 1)
    }

    fn operand(&mut self) -> Operand<u8> {
        self.cycles += 3;
        let at = self.at;
        self.at += 1;
        if self.source.read[usize::from(at)] {
            return At(at);
        }
        self.out.rests.push(Rests { addr: at, operand: true });
        Fixed(self.byte(at.into()))
    }

    fn operand16(&mut self) -> Operand<u16> {
        let at = self.at;
        match (self.operand(), self.operand()) {
            (Fixed(low), Fixed(high)) => Fixed(u16::from_le_bytes([low, high])),
            _ => At(at),
        }
    }

    fn idle(&mut self, cycles: u32) {
        self.cycles += cycles;
    }

    /// What the instruction so far adds to the clock ([`Ctx::clock`]).
    fn spent(&self) -> i32 {
        spent(self.cycles, self.fetches)
    }

    // ---- the encoder

    /// An instruction on `reg` and the RAM at `addr` plus `disp`, after `prefix`.
    fn ram(&mut self, prefix: &[u8], opcode: &[u8], reg: u8, addr: Addr, disp: i32) {
        ram(&mut self.ops, prefix, opcode, reg, addr, disp);
    }

    /// `to` = the byte of RAM at `addr`. One of a byte register takes no address in `r8` to `r15`.
    fn load(&mut self, to: u8, addr: Addr) {
        debug_assert!(!matches!(addr, In(8..)));
        self.ram(&[], &[0x8A], to, addr, 0);
    }

    fn load16(&mut self, to: u8, addr: Addr) {
        self.ram(&[], &[0x0F, 0xB7], to, addr, 0);
    }

    /// `to`, `esi` or `edi`, = the byte register `from`.
    fn widen(&mut self, to: u8, from: u8) {
        debug_assert!(to < 8);
        self.ops.extend([0x0F, 0xB6, 0xC0 | to << 3 | from]);
    }

    fn mov_byte(&mut self, to: u8, from: u8) {
        if to != from {
            self.ops.extend([0x88, 0xC0 | from << 3 | to]);
        }
    }

    /// The operation of the 8 basic ones that `digit` tells, on a byte register.
    fn arithmetic(&mut self, digit: u8, to: u8, v: Val) {
        match v {
            Val::Reg(from) => self.ops.extend([digit << 3, 0xC0 | from << 3 | to]),
            Val::Imm(n) if to == AL => self.ops.extend([digit << 3 | 4, n]),
            Val::Imm(n) => self.ops.extend([0x80, 0xC0 | digit << 3 | to, n]),
        }
    }

    /// A shift of a byte register by 1, which `digit` tells.
    fn shift(&mut self, digit: u8, r: u8) {
        self.ops.extend([0xD0, 0xC0 | digit << 3 | r]);
    }

    fn jump(&mut self, target: usize) {
        align_jump(&mut self.ops, self.base, 5);
        self.ops.push(0xE9);
        let at = self.base + self.ops.offset().0;
        self.ops.extend(rel32(at, target));
    }

    fn jump_label(&mut self, to: DynamicLabel) {
        align_jump(&mut self.ops, self.base, 5);
        asm!(self.ops ; jmp =>to);
    }

    fn call(&mut self, target: usize, cycles: u32) {
        asm!(self.ops ; mov r11d, (cycles * Z80_DIVIDER as u32) as i32);
        align_jump(&mut self.ops, self.base, 5);
        self.ops.push(0xE8);
        let at = self.base + self.ops.offset().0;
        self.ops.extend(rel32(at, target));
    }

    /// `cmp`, or what else sets the flags, and a jump on condition `cc` of the host to `to`.
    fn branch(&mut self, cmp: impl FnOnce(&mut Assembler), cc: u8, to: DynamicLabel) {
        align_fused(&mut self.ops, self.base, cmp, |ops| match cc {
            0x2 => asm!(ops ; jb =>to),
            0x3 => asm!(ops ; jae =>to),
            0x4 => asm!(ops ; je =>to),
            0x5 => asm!(ops ; jne =>to),
            _ => asm!(ops ; jge =>to),
        });
    }

    /// The same to a host address.
    fn branch_out(&mut self, cmp: impl FnOnce(&mut Assembler), cc: u8, to: usize) {
        let base = self.base;
        align_fused(&mut self.ops, base, cmp, |ops| {
            ops.extend([0x0F, 0x80 | cc]);
            let at = base + ops.offset().0;
            ops.extend(rel32(at, to));
        });
    }

    /// Goes to `to` unless the address in `r` is below `end`.
    fn below(&mut self, r: u8, end: usize, to: DynamicLabel) {
        self.branch(|ops| asm!(ops ; cmp Rd(r), end as i32), 0x3, to);
    }

    /// Goes to `to` if code was compiled from the byte at `addr`, or the two there.
    fn unmarked(&mut self, addr: Addr, two: bool, to: DynamicLabel) {
        let (prefix, opcode): (&[u8], u8) = if two { (&[0x66], 0x83) } else { (&[], 0x80) };
        let cmp = |ops: &mut Assembler| {
            ram(ops, prefix, &[opcode], 7, addr, off::CODE);
            ops.push(0);
        };
        self.branch(cmp, 0x5, to);
    }

    // ---- going on

    /// Goes on with the next instruction unless the time is up.
    fn go_on(&mut self) {
        let label = self.ops.new_dynamic_label();
        self.cold.push(Cold::Stop { label, pc: self.at, after: self.after });
        let n = self.spent();
        self.branch(|ops| asm!(ops ; add r13d, DWORD n), 0xD, label);
    }

    /// Goes on at `target`, which the instruction leaves nothing to.
    fn go_to(&mut self, target: Addr) {
        match target {
            Known(pc) => asm!(self.ops ; mov esi, i32::from(pc)),
            In(r) => asm!(self.ops ; mov esi, Rd(r)),
        }
        let n = self.spent();
        let [stop, next, _, look] = self.env.leave.map(|by| by[After::Nothing as usize]);
        self.branch_out(|ops| asm!(ops ; add r13d, DWORD n), 0xD, stop);
        match target {
            Known(pc) if usize::from(pc) < RAM_SIZE => {
                if self.pc.wrapping_sub(pc) < LONGEST_LOOP {
                    let at = off::RETRIES + i32::from(pc);
                    self.branch_out(|ops| asm!(ops ; sub BYTE [r14 + at], 1), 0x2, look);
                }
                match self.labels.iter().find(|l| l.0 == pc) {
                    Some(&(_, label)) => self.jump_label(label),
                    None => self.jump_to_entry(pc),
                }
            }
            Known(_) => self.jump(next),
            In(_) => {
                self.branch_out(|ops| asm!(ops ; cmp esi, RAM_SIZE as i32), 0x3, next);
                align_jump(&mut self.ops, self.base, 8);
                asm!(self.ops ; jmp QWORD [r14 + rsi * 8 + off::ENTRIES]);
            }
        }
    }

    /// Jumps to the code at `pc`, which `esi` has.
    fn jump_to_entry(&mut self, pc: u16) {
        align_jump(&mut self.ops, self.base, 7);
        asm!(self.ops ; jmp QWORD [r14 + off::ENTRIES + 8 * i32::from(pc)]);
    }

    /// Has the code go where `taken` says if condition `cc` of the host holds after `cmp`.
    fn taken(&mut self, cmp: impl FnOnce(&mut Assembler), cc: u8, taken: Taken) {
        let label = self.ops.new_dynamic_label();
        let (pc, next, cycles, fetches) = (self.pc, self.at, self.cycles, self.fetches);
        self.cold.push(Cold::Taken { label, pc, next, cycles, fetches, taken });
        self.branch(cmp, cc, label);
    }

    /// The same on condition `y` of an opcode: NZ, Z, NC, C, PO, PE, P, M.
    fn condition(&mut self, y: u8, taken: Taken) {
        let flag = mask([ZF, CF, PF, SF][usize::from(y >> 1)]);
        self.taken(|ops| asm!(ops ; test r12b, BYTE flag), if y & 1 != 0 { 0x5 } else { 0x4 }, taken);
    }

    /// The instruction is the interpreter's if the code comes to this label: nothing of it may be done
    /// before.
    fn left(&mut self) -> DynamicLabel {
        let label = self.ops.new_dynamic_label();
        self.cold.push(Cold::Interpret { label, pc: self.pc });
        label
    }

    /// The code after the block's.
    fn cold(&mut self) {
        let mut done = 0;
        while let Some(&cold) = self.cold.get(done) {
            done += 1;
            self.piece(cold);
        }
        self.cold.clear();
    }

    fn piece(&mut self, cold: Cold) {
        match cold {
            Cold::Stop { label, pc, after } => {
                asm!(self.ops ; =>label ; mov esi, i32::from(pc));
                self.jump(self.env.leave[Reason::Stop as usize][after as usize]);
            }
            Cold::Interpret { label, pc } => {
                asm!(self.ops ; =>label ; mov esi, i32::from(pc));
                self.jump(self.env.leave[Reason::Interpret as usize][After::Nothing as usize]);
            }
            Cold::Taken { label, pc, next, cycles, fetches, taken } => {
                asm!(self.ops ; =>label);
                (self.pc, self.at, self.cycles, self.fetches) = (pc, next, cycles, fetches);
                self.take(taken);
            }
            Cold::Read { label, back, addr, to, cycles } => {
                asm!(self.ops ; =>label);
                self.have(ESI, addr);
                self.call(self.env.read, cycles);
                self.mov_byte(to, AH);
                self.jump_label(back);
            }
            Cold::Read16 { label, back, addr, to, cycles } => {
                asm!(self.ops ; =>label);
                self.have(ESI, addr);
                self.call(self.env.read16, cycles);
                self.have(to, 11);
                self.jump_label(back);
            }
            Cold::Pop { label, back, to, cycles } => {
                asm!(self.ops ; =>label ; mov esi, r15d);
                self.call(self.env.read16, cycles);
                self.have(to, 11);
                asm!(self.ops ; add r15d, BYTE 2 ; movzx r15d, r15w);
                self.jump_label(back);
            }
            Cold::Write { label, back, addr, value, cycles } => {
                asm!(self.ops ; =>label);
                self.write_out(addr, value, cycles);
                self.jump_label(back);
            }
            Cold::Write16 { label, back, value, cycles } => {
                asm!(self.ops ; =>label);
                self.write16_out(value, cycles);
                self.jump_label(back);
            }
            Cold::Push { label, back, value, cycles } => {
                asm!(self.ops
                    ; =>label
                    ; mov DWORD [BYTE r14 + off::SCRATCH], Rd(value)
                    ; lea esi, [r15 - 1]
                    ; movzx esi, si
                    ; mov edi, Rd(value)
                    ; shr edi, 8
                );
                self.call(self.env.write, cycles);
                asm!(self.ops
                    ; lea r15d, [r15 - 2]
                    ; movzx r15d, r15w
                    ; mov esi, r15d
                    ; mov edi, DWORD [BYTE r14 + off::SCRATCH]
                );
                self.call(self.env.write, cycles + 3);
                self.jump_label(back);
            }
        }
    }

    /// `to` = `from`, 32 bits.
    fn have(&mut self, to: u8, from: u8) {
        if to != from {
            asm!(self.ops ; mov Rd(to), Rd(from));
        }
    }

    // ---- memory

    /// Reads the byte at `addr` to the byte register `to`. Changes `esi`, `edi`, `r11d` and `ah`.
    fn read(&mut self, addr: Addr, to: u8) {
        self.cycles += 3;
        match addr {
            Known(a) if a < 0x4000 => self.load(to, Known(a % RAM_SIZE as u16)),
            Known(a) => {
                asm!(self.ops ; mov esi, i32::from(a));
                self.call(self.env.read, self.cycles);
                self.mov_byte(to, AH);
            }
            In(r) => {
                let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
                self.below(r, RAM_SIZE, label);
                self.load(to, addr);
                asm!(self.ops ; =>back);
                self.cold.push(Cold::Read { label, back, addr: r, to, cycles: self.cycles });
            }
        }
    }

    /// Reads the two bytes at `addr` to the register `to`, which may be `esi`, `edi` or a guest's.
    fn read16(&mut self, addr: Addr, to: u8) {
        self.cycles += 6;
        let cycles = self.cycles - 3;
        match addr {
            Known(a) if a < 0x4000 && usize::from(a) % RAM_SIZE != RAM_SIZE - 1 => {
                self.load16(to, Known(a % RAM_SIZE as u16));
            }
            Known(a) => {
                asm!(self.ops ; mov esi, i32::from(a));
                self.call(self.env.read16, cycles);
                self.have(to, 11);
            }
            In(r) => {
                let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
                self.below(r, RAM_SIZE - 1, label);
                self.load16(to, addr);
                asm!(self.ops ; =>back);
                self.cold.push(Cold::Read16 { label, back, addr: r, to, cycles });
            }
        }
    }

    /// Writes the byte register `value` to `addr`.
    fn write(&mut self, addr: Addr, value: u8) {
        self.cycles += 3;
        let cycles = self.cycles;
        let within = match addr {
            Known(a) if a < 0x4000 => Known(a % RAM_SIZE as u16),
            Known(_) => return self.write_out(addr, value, cycles),
            In(_) => addr,
        };
        let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        if let In(r) = addr {
            self.below(r, RAM_SIZE, label);
        }
        self.unmarked(within, false, label);
        self.ram(&[], &[0x88], value, within, 0);
        asm!(self.ops ; =>back);
        self.cold.push(Cold::Write { label, back, addr, value, cycles });
    }

    fn write_out(&mut self, addr: Addr, value: u8, cycles: u32) {
        self.widen(EDI, value);
        match addr {
            Known(a) => asm!(self.ops ; mov esi, i32::from(a)),
            In(r) => self.have(ESI, r),
        }
        self.call(self.env.write, cycles);
    }

    /// Writes the register `value` to the two bytes of which WZ has the address of the second: `addr` is
    /// that of the first.
    fn write16(&mut self, addr: Addr, value: u8) {
        self.cycles += 6;
        let cycles = self.cycles - 3;
        let within = match addr {
            Known(a) if a < 0x4000 && usize::from(a) % RAM_SIZE != RAM_SIZE - 1 => Known(a % RAM_SIZE as u16),
            Known(_) => return self.write16_out(value, cycles),
            In(_) => addr,
        };
        let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        if let In(r) = addr {
            self.below(r, RAM_SIZE - 1, label);
        }
        self.unmarked(within, true, label);
        self.ram(&[0x66], &[0x89], value, within, 0);
        asm!(self.ops ; =>back);
        self.cold.push(Cold::Write16 { label, back, value, cycles });
    }

    fn write16_out(&mut self, value: u8, cycles: u32) {
        asm!(self.ops ; lea esi, [r10 - 1] ; movzx esi, si ; mov edi, Rd(value));
        self.call(self.env.write, cycles);
        asm!(self.ops ; mov esi, r10d ; mov edi, Rd(value) ; shr edi, 8);
        self.call(self.env.write, cycles + 3);
    }

    fn push(&mut self, value: Pushed) {
        let value = match value {
            Pushed::Reg(r) => r,
            Pushed::Af => {
                asm!(self.ops ; movzx edi, al ; shl edi, 8 ; or edi, r12d);
                EDI
            }
            Pushed::Known(v) => {
                asm!(self.ops ; mov edi, i32::from(v));
                EDI
            }
        };
        self.cycles += 6;
        let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        asm!(self.ops ; lea esi, [r15 - 2]);
        // One below 0 is far above, too.
        self.below(ESI, RAM_SIZE - 1, label);
        self.unmarked(In(ESI), true, label);
        self.ram(&[0x66], &[0x89], value, In(ESI), 0);
        asm!(self.ops ; mov r15d, esi ; =>back);
        self.cold.push(Cold::Push { label, back, value, cycles: self.cycles - 3 });
    }

    /// Pops to the register `to`.
    fn pop(&mut self, to: u8) {
        self.cycles += 6;
        let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        self.below(SP, RAM_SIZE - 1, label);
        self.load16(to, In(SP));
        asm!(self.ops ; add r15d, BYTE 2 ; =>back);
        self.cold.push(Cold::Pop { label, back, to, cycles: self.cycles - 3 });
    }

    /// The address of (HL), or of (IX+d) with `idle` cycles to add the byte `d`: that is in `esi`, and in
    /// WZ, too.
    fn address(&mut self, index: Index, idle: u32) -> Addr {
        if index == Index::Hl {
            return In(EBX);
        }
        let from = index.host();
        match self.operand() {
            Fixed(d) => asm!(self.ops ; lea esi, [Rq(from) + i32::from(d as i8)]),
            At(a) => {
                self.ram(&[], &[0x0F, 0xBE], ESI, Known(a), 0);
                asm!(self.ops ; add esi, Rd(from));
            }
        }
        self.idle(idle);
        asm!(self.ops ; movzx esi, si ; mov r10d, esi);
        In(ESI)
    }

    /// The same address again, after an access.
    fn again(&mut self, addr: Addr) {
        if let In(ESI) = addr {
            asm!(self.ops ; mov esi, r10d);
        }
    }

    /// WZ = an operand plus `more`. Gives the operand as an address: in `esi`, if it is read.
    fn wz(&mut self, n: Operand<u16>, more: i32) -> Addr {
        match n {
            Fixed(n) => {
                asm!(self.ops ; mov r10d, i32::from(n.wrapping_add(more as u16)));
                Known(n)
            }
            At(a) => {
                self.load16(ESI, Known(a));
                asm!(self.ops ; lea r10d, [rsi + more] ; movzx r10d, r10w);
                In(ESI)
            }
        }
    }

    /// WZ = `r` + 1.
    fn wz_after(&mut self, r: u8) {
        asm!(self.ops ; lea r10d, [Rq(r) + 1] ; movzx r10d, r10w);
    }

    // ---- instructions

    fn execute(&mut self, op: u8, index: Index) -> Flow {
        let (y, z) = (op >> 3 & 7, op & 7);
        let (p, odd) = (y >> 1, y & 1 != 0);
        let wide = if p == 2 { index.host() } else { PAIRS[usize::from(p)] };
        match op >> 6 {
            0 => match z {
                0 => return self.jumps(y),
                1 if !odd => match self.operand16() {
                    Fixed(n) => asm!(self.ops ; mov Rd(wide), i32::from(n)),
                    At(a) => self.load16(wide, Known(a)),
                },
                1 => self.add16(index.host(), wide),
                2 => self.load_accumulator(y, index),
                3 => {
                    self.idle(2);
                    if odd {
                        asm!(self.ops ; dec Rw(wide));
                    } else {
                        asm!(self.ops ; inc Rw(wide));
                    }
                }
                4 | 5 if y == 6 => {
                    let addr = self.address(index, 5);
                    self.read(addr, AH);
                    self.idle(1);
                    self.count(AH, z == 5);
                    self.again(addr);
                    self.write(addr, AH);
                }
                4 | 5 => self.count(BYTES[usize::from(y)], z == 5),
                6 if y == 6 => {
                    // The immediate byte is read while the displacement is added.
                    let addr = self.address(index, 0);
                    let v = self.operand();
                    self.load_operand(AH, v);
                    if index != Index::Hl {
                        self.idle(2);
                    }
                    self.write(addr, AH);
                }
                6 => {
                    let v = self.operand();
                    self.load_operand(BYTES[usize::from(y)], v);
                }
                _ => self.accumulator(y),
            },
            1 if y == 6 => {
                let addr = self.address(index, 5);
                self.write(addr, BYTES[usize::from(z)]);
            }
            1 if z == 6 => {
                let addr = self.address(index, 5);
                self.read(addr, BYTES[usize::from(y)]);
            }
            1 => self.mov_byte(BYTES[usize::from(y)], BYTES[usize::from(z)]),
            2 => {
                if z == 6 {
                    let addr = self.address(index, 5);
                    self.read(addr, AH);
                }
                self.alu(y, Val::Reg(BYTES[usize::from(z)]));
            }
            _ => return self.control(op, index),
        }
        Flow::On
    }

    fn load_operand(&mut self, to: u8, v: Operand<u8>) {
        match v {
            Fixed(n) => self.ops.extend([0xB0 | to, n]),
            At(a) => self.load(to, Known(a)),
        }
    }

    /// NOP, EX AF,AF', DJNZ and JR
    fn jumps(&mut self, y: u8) -> Flow {
        match y {
            0 => {}
            1 => {
                let (a, f) = (off::ALT + A as i8, off::ALT + F as i8);
                asm!(self.ops
                    ; mov rdi, QWORD [BYTE r14 + off::CPU]
                    ; mov esi, r12d
                    ; movzx r12d, BYTE [BYTE rdi + f]
                    ; mov BYTE [BYTE rdi + f], sil
                    ; mov esi, eax
                    ; movzx eax, BYTE [BYTE rdi + a]
                    ; mov BYTE [BYTE rdi + a], sil
                );
            }
            2 => {
                self.idle(1);
                let d = self.operand();
                if matches!(d, Fixed(0xFE)) {
                    self.count_down();
                }
                // sub ch, 1
                self.taken(|ops| ops.extend([0x80, 0xED, 1]), 0x5, Taken::Near(d));
            }
            3 => {
                let d = self.operand();
                self.take(Taken::Near(d));
                return Flow::Ended;
            }
            _ => {
                let d = self.operand();
                self.condition(y - 4, Taken::Near(d));
            }
        }
        Flow::On
    }

    /// DJNZ to itself: those that jump, up to the end of the time, at once.
    fn count_down(&mut self) {
        let stop = self.ops.new_dynamic_label();
        self.cold.push(Cold::Stop { label: stop, pc: self.pc, after: After::Nothing });
        asm!(self.ops
            // As many as leave B at 1,
            ; movzx esi, ch
            ; dec esi
            ; movzx esi, sil
            // or start in the time left.
            ; mov edi, r13d
            ; sar edi, 8
            ; neg edi
            ; add edi, COUNT_CLOCKS as i32 - 1
            ; imul edi, edi, COUNT_FACTOR as i32
            ; shr edi, COUNT_SHIFT as i8
            ; cmp edi, esi
            ; cmovb esi, edi
        );
        align_fused_short(&mut self.ops, self.base, |ops| asm!(ops ; test esi, esi), |ops| asm!(ops ; jz BYTE >one));
        asm!(self.ops
            ; mov edi, esi
            ; shl edi, 8
            ; sub ecx, edi
            ; movzx ecx, cx
            ; mov r10d, i32::from(self.pc)
            ; imul esi, esi, spent(COUNT_CYCLES, 1)
        );
        self.branch(|ops| asm!(ops ; add r13d, esi), 0xD, stop);
        asm!(self.ops ; one:);
    }

    fn take(&mut self, taken: Taken) {
        match taken {
            Taken::Near(d) => {
                self.idle(5);
                match d {
                    Fixed(d) => {
                        let to = self.at.wrapping_add(d as i8 as u16);
                        asm!(self.ops ; mov r10d, i32::from(to));
                        self.go_to(Known(to));
                    }
                    At(a) => {
                        self.ram(&[], &[0x0F, 0xBE], WZ, Known(a), 0);
                        asm!(self.ops ; add r10d, i32::from(self.at) ; movzx r10d, r10w);
                        self.go_to(In(WZ));
                    }
                }
            }
            Taken::Jump(to) => self.go_to(to),
            Taken::Call(to) => {
                self.idle(1);
                self.push(Pushed::Known(self.at));
                self.go_to(to);
            }
            Taken::Return => {
                self.pop(WZ);
                self.go_to(In(WZ));
            }
        }
    }

    /// The opcodes from $C0 on.
    fn control(&mut self, op: u8, index: Index) -> Flow {
        let y = op >> 3 & 7;
        let wide = if y >> 1 == 2 { index.host() } else { PAIRS[usize::from(y >> 1)] };
        match op {
            0xCB if index == Index::Hl => {
                let op = self.fetch();
                let r = BYTES[usize::from(op & 7)];
                if op & 7 != 6 {
                    self.bit_op(op, r, Some(r));
                    return Flow::On;
                }
                self.read(In(EBX), AH);
                self.idle(1);
                if self.bit_op(op, AH, None) {
                    self.write(In(EBX), AH);
                }
            }
            0xCB => {
                let addr = self.address(index, 0);
                self.cycles += 3;
                let op = self.opcode();
                self.idle(2);
                self.read(addr, AH);
                self.idle(1);
                if self.bit_op(op, AH, None) {
                    if op & 7 != 6 {
                        self.mov_byte(BYTES[usize::from(op & 7)], AH);
                    }
                    self.again(addr);
                    self.write(addr, AH);
                }
            }
            0xDD | 0xFD => {
                let next = self.fetch();
                return self.execute(next, if op == 0xDD { Index::Ix } else { Index::Iy });
            }
            0xED => return self.extended(),
            // RET cc
            _ if op & 7 == 0 => {
                self.idle(1);
                self.condition(y, Taken::Return);
            }
            0xC9 => {
                self.take(Taken::Return);
                return Flow::Ended;
            }
            0xD9 => {
                asm!(self.ops ; mov rdi, QWORD [BYTE r14 + off::CPU]);
                for (i, r) in [(B, 1), (D, 2), (H, EBX)] {
                    let at = off::ALT + i as i8;
                    asm!(self.ops
                        ; movzx esi, WORD [BYTE rdi + at]
                        ; rol Rw(r), 8
                        ; mov WORD [BYTE rdi + at], Rw(r)
                        ; rol si, 8
                        ; mov Rd(r), esi
                    );
                }
            }
            0xE9 => {
                self.go_to(In(index.host()));
                return Flow::Ended;
            }
            0xF9 => {
                self.idle(2);
                asm!(self.ops ; mov r15d, Rd(index.host()));
            }
            0xF1 => {
                self.pop(EDI);
                asm!(self.ops ; movzx r12d, dil ; mov eax, edi ; shr eax, 8);
            }
            _ if op & 0xF == 1 => self.pop(wide),
            // JP cc,nn
            _ if op & 7 == 2 => {
                let to = self.target();
                self.condition(y, Taken::Jump(to));
            }
            0xC3 => {
                let to = self.target();
                self.go_to(to);
                return Flow::Ended;
            }
            0xE3 => self.exchange(index.host()),
            0xEB => asm!(self.ops ; mov esi, ebx ; mov ebx, edx ; mov edx, esi),
            0xF3 | 0xFB => {
                let on = i8::from(op == 0xFB);
                asm!(self.ops
                    ; mov rdi, QWORD [BYTE r14 + off::CPU]
                    ; mov BYTE [BYTE rdi + off::IFF1], on
                    ; mov BYTE [BYTE rdi + off::IFF2], on
                );
                if on != 0 {
                    self.after = After::Ei;
                }
            }
            // CALL cc,nn
            _ if op & 7 == 4 => {
                let to = self.target();
                self.condition(y, Taken::Call(to));
            }
            0xCD => {
                let to = self.target();
                self.take(Taken::Call(to));
                return Flow::Ended;
            }
            _ if op & 0xF == 5 => {
                self.idle(1);
                self.push(if op == 0xF5 { Pushed::Af } else { Pushed::Reg(wide) });
            }
            _ if op & 7 == 6 => {
                let v = match self.operand() {
                    Fixed(n) => Val::Imm(n),
                    At(a) => {
                        self.load(AH, Known(a));
                        Val::Reg(AH)
                    }
                };
                self.alu(y, v);
            }
            _ => {
                let to = u16::from(op & 0x38);
                asm!(self.ops ; mov r10d, i32::from(to));
                self.take(Taken::Call(Known(to)));
                return Flow::Ended;
            }
        }
        Flow::On
    }

    /// The address that a jump has in it, which WZ takes.
    fn target(&mut self) -> Addr {
        let n = self.operand16();
        match self.wz(n, 0) {
            In(_) => In(WZ),
            known => known,
        }
    }

    /// EX (SP),HL
    fn exchange(&mut self, r: u8) {
        self.idle(15);
        let left = self.left();
        self.below(SP, RAM_SIZE - 1, left);
        self.unmarked(In(SP), true, left);
        self.load16(WZ, In(SP));
        self.ram(&[0x66], &[0x89], r, In(SP), 0);
        asm!(self.ops ; mov Rd(r), r10d);
    }

    /// LD between A or HL and memory at BC, DE or a 16-bit address.
    fn load_accumulator(&mut self, y: u8, index: Index) {
        let pair = PAIRS[usize::from(y >> 1)];
        match y {
            0 | 2 => {
                self.write(In(pair), AL);
                asm!(self.ops
                    ; lea esi, [Rq(pair) + 1]
                    ; movzx esi, sil
                    ; movzx r10d, al
                    ; shl r10d, 8
                    ; or r10d, esi
                );
            }
            1 | 3 => {
                self.read(In(pair), AL);
                self.wz_after(pair);
            }
            _ => {
                let n = self.operand16();
                let addr = self.wz(n, 1);
                match y {
                    4 => self.write16(addr, index.host()),
                    5 => self.read16(addr, index.host()),
                    6 => {
                        self.write(addr, AL);
                        asm!(self.ops ; movzx r10d, r10b ; movzx esi, al ; shl esi, 8 ; or r10d, esi);
                    }
                    _ => self.read(addr, AL),
                }
            }
        }
    }

    /// RLCA, RRCA, RLA, RRA, CPL, SCF and CCF
    fn accumulator(&mut self, y: u8) {
        self.after = After::Flags;
        // The unnamed flags also come from F where the instruction before did not set it.
        let shown = |ops: &mut Assembler, before| {
            asm!(ops ; mov esi, eax);
            if before != After::Flags {
                asm!(ops ; or esi, r12d);
            }
            asm!(ops ; and esi, BYTE XY);
        };
        let kept = mask(SF | ZF | PF);
        match y {
            0..=3 => {
                asm!(self.ops ; xor edi, edi);
                if y >= 2 {
                    asm!(self.ops ; bt r12d, 0);
                }
                self.shift(y, AL);
                asm!(self.ops
                    ; adc edi, edi
                    ; and r12d, BYTE kept
                    ; mov esi, eax
                    ; and esi, BYTE XY
                    ; or r12d, edi
                    ; or r12d, esi
                );
            }
            5 => asm!(self.ops
                ; xor al, BYTE -1
                ; mov esi, eax
                ; and esi, BYTE XY
                ; and r12d, BYTE kept | mask(CF)
                ; lea r12d, [r12 + rsi + i32::from(HF | NF)]
            ),
            6 => {
                shown(&mut self.ops, self.before);
                asm!(self.ops ; and r12d, BYTE kept ; lea r12d, [r12 + rsi + i32::from(CF)]);
            }
            _ => {
                shown(&mut self.ops, self.before);
                asm!(self.ops
                    // C becomes H, and C is what it was not: 1 without it, or else 16.
                    ; mov edi, r12d
                    ; and edi, BYTE mask(CF)
                    ; and r12d, BYTE kept
                    ; or r12d, esi
                    ; imul edi, edi, i32::from(HF) - 1
                    ; lea r12d, [r12 + rdi + 1]
                );
            }
        }
    }

    /// INC and DEC of a byte register.
    fn count(&mut self, r: u8, down: bool) {
        self.after = After::Flags;
        self.arithmetic(if down { 5 } else { 0 }, r, Val::Imm(1));
        self.widen(ESI, r);
        asm!(self.ops
            ; and r12d, BYTE mask(CF)
            ; or r12b, BYTE [r14 + rsi + off::COUNTED + 256 * i32::from(down)]
        );
    }

    /// ADD, ADC, SUB, SBC, AND, XOR, OR and CP
    fn alu(&mut self, op: u8, v: Val) {
        self.after = After::Flags;
        let itself = v == Val::Reg(AL);
        match op {
            0..=3 => {
                if op & 1 != 0 {
                    asm!(self.ops ; bt r12d, 0);
                }
                self.arithmetic([0, 2, 5, 3][usize::from(op)], AL, v);
                self.flags_of_sum(op >= 2);
            }
            4..=6 => {
                if op == 5 && itself {
                    asm!(self.ops ; xor eax, eax ; mov r12d, i32::from(ZF | PF));
                    return;
                }
                if !itself {
                    self.arithmetic([4, 6, 1][usize::from(op - 4)], AL, v);
                }
                asm!(self.ops ; movzx esi, al ; movzx r12d, BYTE [r14 + rsi + off::SZP]);
                if op == 4 {
                    asm!(self.ops ; or r12d, BYTE mask(HF));
                }
            }
            _ => {
                // The unnamed flags are the operand's.
                let shown = match v {
                    Val::Reg(r) => {
                        self.widen(EDI, r);
                        0
                    }
                    Val::Imm(n) => i32::from(n & (XF | YF)),
                };
                self.arithmetic(7, AL, v);
                asm!(self.ops
                    ; lahf
                    ; seto r12b
                    ; movzx esi, ah
                    ; and esi, BYTE mask(SF | ZF | HF | CF)
                    ; lea r12d, [rsi + r12 * 4 + i32::from(NF) + shown]
                );
                if let Val::Reg(_) = v {
                    asm!(self.ops ; and edi, BYTE XY ; or r12d, edi);
                }
            }
        }
    }

    /// F from the host's flags after an addition to A, or a subtraction.
    fn flags_of_sum(&mut self, subtract: bool) {
        asm!(self.ops
            ; lahf
            ; seto r12b
            ; movzx esi, ah
            ; and esi, BYTE mask(HF | CF)
            ; lea r12d, [rsi + r12 * 4 + if subtract { i32::from(NF) } else { 0 }]
            ; movzx esi, al
            ; or r12b, BYTE [BYTE r14 + rsi + off::SZ]
        );
    }

    /// The rotations, shifts and bit instructions of the CB prefix on the byte register `r`. The unnamed
    /// flags of BIT are those of `shown`, or of WZ's upper byte. Gives whether `r` has a result.
    fn bit_op(&mut self, op: u8, r: u8, shown: Option<u8>) -> bool {
        let y = op >> 3 & 7;
        match op >> 6 {
            0 => {
                self.after = After::Flags;
                if matches!(y, 2 | 3) {
                    asm!(self.ops ; bt r12d, 0);
                }
                self.shift([0, 1, 2, 3, 4, 7, 4, 5][usize::from(y)], r);
                asm!(self.ops ; setc r12b);
                if y == 6 {
                    self.arithmetic(1, r, Val::Imm(1));
                }
                self.widen(ESI, r);
                asm!(self.ops ; or r12b, BYTE [r14 + rsi + off::SZP]);
            }
            1 => {
                self.after = After::Flags;
                match shown {
                    Some(r) => self.widen(EDI, r),
                    None => asm!(self.ops ; mov edi, r10d ; shr edi, 8),
                }
                self.widen(ESI, r);
                asm!(self.ops
                    ; and edi, BYTE XY
                    ; and r12d, BYTE mask(CF)
                    ; and esi, BYTE mask(1 << y)
                    ; lea r12d, [r12 + rdi + i32::from(HF)]
                    // Of one bit alone the flags are S for bit 7, and what is shown of bits 3 and 5; of 0,
                    // Z and P.
                    ; or r12b, BYTE [r14 + rsi + off::SZP]
                );
                if matches!(y, 3 | 5) && shown.is_none() {
                    // They are not of what is shown there.
                    asm!(self.ops ; and r12d, BYTE !XY ; or r12d, edi);
                }
                return false;
            }
            2 => self.arithmetic(4, r, Val::Imm(!(1 << y))),
            _ => self.arithmetic(1, r, Val::Imm(1 << y)),
        }
        true
    }

    /// ADD HL,rr and those of IX and IY
    fn add16(&mut self, to: u8, from: u8) {
        self.after = After::Flags;
        self.idle(7);
        self.wz_after(to);
        asm!(self.ops
            ; mov esi, Rd(to)
            ; xor esi, Rd(from)
            ; add Rd(to), Rd(from)
            ; xor esi, Rd(to)
            ; mov edi, Rd(to)
            ; movzx Rd(to), Rw(to)
            ; shr esi, 8
            ; shr edi, 8
            ; and esi, BYTE mask(HF)
            ; and r12d, BYTE mask(SF | ZF | PF)
            ; or r12d, esi
            ; mov esi, edi
            ; and edi, BYTE XY
            ; shr esi, 8
            ; or r12d, edi
            ; or r12d, esi
        );
    }

    /// ADC HL,rr and SBC HL,rr
    fn add_with_carry(&mut self, subtract: bool, from: u8) {
        self.after = After::Flags;
        self.idle(7);
        self.wz_after(EBX);
        asm!(self.ops ; mov edi, ebx ; xor edi, Rd(from) ; bt r12d, 0);
        if subtract {
            asm!(self.ops ; sbb bx, Rw(from));
        } else {
            asm!(self.ops ; adc bx, Rw(from));
        }
        asm!(self.ops
            ; lahf
            ; seto r12b
            ; xor edi, ebx
            ; shr edi, 8
            ; and edi, BYTE mask(HF)
            ; movzx esi, ah
            ; and esi, BYTE mask(SF | ZF | CF)
            ; or esi, edi
            ; lea r12d, [rsi + r12 * 4 + if subtract { i32::from(NF) } else { 0 }]
            ; movzx esi, bh
            ; and esi, BYTE XY
            ; or r12d, esi
        );
    }

    /// The instructions of the ED prefix.
    fn extended(&mut self) -> Flow {
        let op = self.fetch();
        let (y, z) = (op >> 3 & 7, op & 7);
        let wide = PAIRS[usize::from(y >> 1)];
        match (op >> 6, z) {
            (1, 2) => self.add_with_carry(y & 1 == 0, wide),
            (1, 3) => {
                let n = self.operand16();
                let addr = self.wz(n, 1);
                if y & 1 == 0 {
                    self.write16(addr, wide);
                } else {
                    self.read16(addr, wide);
                }
            }
            (1, 4) => {
                self.after = After::Flags;
                // neg al
                self.ops.extend([0xF6, 0xD8]);
                self.flags_of_sum(true);
            }
            (1, 5) => {
                asm!(self.ops
                    ; mov rdi, QWORD [BYTE r14 + off::CPU]
                    ; movzx esi, BYTE [BYTE rdi + off::IFF2]
                    ; mov BYTE [BYTE rdi + off::IFF1], sil
                );
                self.take(Taken::Return);
                return Flow::Ended;
            }
            (1, _) => {
                let mode = [0, 0, 1, 2][usize::from(y & 3)];
                asm!(self.ops ; mov rdi, QWORD [BYTE r14 + off::CPU] ; mov BYTE [BYTE rdi + off::IM], mode);
            }
            _ => self.copy(y & 1 != 0, y >= 6),
        }
        Flow::On
    }

    /// LDI, going `down` or up, and again until done with `repeat`.
    fn copy(&mut self, down: bool, repeat: bool) {
        self.after = After::Flags;
        self.idle(8);
        let again = self.ops.new_dynamic_label();
        let left = self.left();
        asm!(self.ops ; =>again);
        self.below(EBX, RAM_SIZE, left);
        self.below(2, RAM_SIZE, left);
        self.unmarked(In(2), false, left);
        self.load(AH, In(EBX));
        self.ram(&[], &[0x88], AH, In(2), 0);
        if down {
            asm!(self.ops ; dec bx ; dec dx);
        } else {
            asm!(self.ops ; inc bx ; inc dx);
        }
        asm!(self.ops ; and r12d, BYTE mask(SF | ZF | CF));
        align_fused_short(&mut self.ops, self.base, |ops| asm!(ops ; sub cx, BYTE 1), |ops| asm!(ops ; jz BYTE >last));
        if repeat {
            // The unnamed flags show the program counter's high byte.
            asm!(self.ops
                ; or r12d, BYTE mask(PF) | (self.pc >> 8) as i8 & XY
                ; mov r10d, i32::from(self.pc + 1)
            );
            let stop = self.ops.new_dynamic_label();
            self.cold.push(Cold::Stop { label: stop, pc: self.pc, after: After::Flags });
            let n = spent(self.cycles + 5, self.fetches);
            self.branch(|ops| asm!(ops ; add r13d, DWORD n), 0xD, stop);
            self.jump_label(again);
        } else {
            asm!(self.ops ; or r12d, BYTE mask(PF));
        }
        asm!(self.ops
            ; last:
            ; movzx esi, ah
            ; movzx edi, al
            ; add esi, edi
            ; mov edi, esi
            ; and esi, BYTE mask(XF)
            ; shl edi, 4
            ; and edi, BYTE mask(YF)
            ; or r12d, esi
            ; or r12d, edi
        );
    }
}

/// What `cycles` and `fetches` add to [`Ctx::clock`].
const fn spent(cycles: u32, fetches: u32) -> i32 {
    ((cycles * Z80_DIVIDER as u32) << 8 | fetches) as i32
}

/// A DJNZ that jumps, and the division of up to [`LONGEST_RUN`] plus that by its master clocks.
const COUNT_CYCLES: u32 = 13;
const COUNT_CLOCKS: u32 = COUNT_CYCLES * Z80_DIVIDER as u32;
const COUNT_SHIFT: u32 = 22;
const COUNT_FACTOR: u32 = (1 << COUNT_SHIFT) / COUNT_CLOCKS + 1;

/// The routines that all blocks share.
#[derive(Debug)]
pub struct Globals {
    pub code: Vec<u8>,
    /// The offset of the one that enters compiled code: a function of the context, the code and the
    /// processor, which gives a [`Left`].
    pub enter: usize,
    pub env: Env,
}

/// Compiles them for the host address `base`. `read`, `read16` and `write` are functions of the context,
/// the address, the value, and the master clocks since the instruction's start.
pub fn emit_globals(base: usize, read: usize, read16: usize, write: usize) -> Globals {
    let mut ops = Assembler::new();
    // The processor has the pairs of bytes the other way round.
    let bytes = [(off::R + A as i8, 0), (off::R + F as i8, 12)];
    let pairs = [(off::R + B as i8, 1), (off::R + D as i8, 2), (off::R + H as i8, EBX)];
    let words = [(off::IX, 8), (off::IY, 9), (off::SP, SP), (off::WZ, WZ)];
    let enter = ops.offset().0;
    asm!(ops
        ; push rbx
        ; push rbp
        ; push r12
        ; push r13
        ; push r14
        ; push r15
        ; sub rsp, 8
        ; mov r14, rdi
        ; mov rdi, rdx
        ; mov QWORD [BYTE r14 + off::CPU], rdi
        ; mov rbp, QWORD [BYTE r14 + off::RAM]
        ; mov r13d, DWORD [BYTE r14 + off::CLOCK]
    );
    for (at, host) in bytes {
        asm!(ops ; movzx Rd(host), BYTE [BYTE rdi + at]);
    }
    for (at, host) in pairs {
        asm!(ops ; movzx Rd(host), WORD [BYTE rdi + at] ; rol Rw(host), 8);
    }
    for (at, host) in words {
        asm!(ops ; movzx Rd(host), WORD [BYTE rdi + at]);
    }
    align_jump(&mut ops, base, 2);
    asm!(ops ; jmp rsi);
    let mut env = Env::default();
    let out = ops.new_dynamic_label();
    for reason in REASONS {
        for after in AFTER {
            ops.align(16, 0xCC);
            env.leave[reason as usize][after as usize] = base + ops.offset().0;
            asm!(ops ; mov r11d, Left::new(reason, after).0 as i32);
            align_jump(&mut ops, base, 5);
            asm!(ops ; jmp =>out);
        }
    }
    ops.align(16, 0xCC);
    asm!(ops
        ; =>out
        ; mov DWORD [BYTE r14 + off::CLOCK], r13d
        ; mov rdi, QWORD [BYTE r14 + off::CPU]
        ; mov WORD [BYTE rdi + off::PC], si
    );
    for (at, host) in bytes {
        asm!(ops ; mov BYTE [BYTE rdi + at], Rb(host));
    }
    for (at, host) in pairs {
        asm!(ops ; rol Rw(host), 8 ; mov WORD [BYTE rdi + at], Rw(host));
    }
    for (at, host) in words {
        asm!(ops ; mov WORD [BYTE rdi + at], Rw(host));
    }
    asm!(ops
        ; mov eax, r11d
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
    );
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    let mut access = |function: usize| {
        ops.align(16, 0xCC);
        let at = base + ops.offset().0;
        // With the address to come back to, 8 words: the stack is aligned.
        asm!(ops
            ; push rax
            ; push rcx
            ; push rdx
            ; push r8
            ; push r9
            ; push r10
            ; sub rsp, 8
            ; mov DWORD [BYTE r14 + off::CLOCK], r13d
            ; mov edx, edi
            ; mov ecx, r11d
            ; mov rdi, r14
            ; mov rax, QWORD function as i64
        );
        align_jump(&mut ops, base, 2);
        asm!(ops
            ; call rax
            ; mov r13d, DWORD [BYTE r14 + off::CLOCK]
            ; mov r11d, eax
            ; add rsp, 8
            ; pop r10
            ; pop r9
            ; pop r8
            ; pop rdx
            ; pop rcx
            ; pop rax
        );
        if function == read {
            asm!(ops ; movzx eax, al ; shl r11d, 8 ; or eax, r11d);
        }
        align_jump(&mut ops, base, 1);
        asm!(ops ; ret);
        at
    };
    (env.read, env.read16, env.write) = (access(read), access(read16), access(write));
    Globals { code: ops.finalize(), enter, env }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_divided_by_that_of_a_djnz() {
        for left in 1..=LONGEST_RUN as u32 {
            let n = left + COUNT_CLOCKS - 1;
            assert_eq!((n * COUNT_FACTOR) >> COUNT_SHIFT, left.div_ceil(COUNT_CLOCKS), "{left}");
        }
    }
}
