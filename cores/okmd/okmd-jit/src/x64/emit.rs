//! Compiles blocks to x86-64.
//!
//! Registers while compiled code runs:
//!
//! | Host        | Guest                                                               |
//! |-------------|---------------------------------------------------------------------|
//! | `r15`       | host address of guest address 0 (fastmem)                           |
//! | `r14`       | [`JitCtx`](crate::ctx::JitCtx), which holds the registers without one of the host's |
//! | `r13d`      | cycles left before the next event, as the block was entered         |
//! | `r12d`      | N, Z, V and C as LAHF and SETO AL leave them                         |
//! | see [`HOST`] | D0-D3, A0-A2, A7                                                   |
//! | `edx`       | data                                                                |
//! | `ecx`       | an address                                                          |
//! | `eax`       | scratch                                                             |
//!
//! The host's flags after an operation are the guest's. They stay where they are ([`Pending`])
//! until an instruction needs EFLAGS for its own, and go to `r12d` only then: moves and address
//! arithmetic use instructions that leave them alone. What nothing sees is not kept at all
//! ([`Insn::flags_seen`](crate::frontend::Insn::flags_seen)).
//!
//! A block looks once, as it is entered, whether its last instruction starts before the next event,
//! and does not begin otherwise. One that so often did not is compiled a second time, with a look
//! before each instruction ([`Stops::Between`]), and goes on in that code then.
//!
//! Where an event is due, the code has the bus run it ([`Env::events`]) and goes on. Code in RAM leaves
//! if the Z80, which runs up to there with it, wrote to the 68000's memory: that may have changed the
//! rest of the block, and words of it that the 68000 has fetched already.
//!
//! Code in RAM compares its words as it is entered, but not the displacements that the program changes
//! ([`Insn::varying`]). It reads those as it gets to them, which still have what the 68000 has fetched
//! then: where a store changes what comes after it, the code leaves ([`Gen::guard`]).
//!
//! An access is a plain load or store at `r15` plus the register's 32 bits (a *site*). One that
//! finds no memory there faults, and so does one of a word or long at an odd address, as the
//! address goes through a rotation to the right that makes it more than 4 GiB then. The fault
//! handler sends the site to its thunk from then on, which looks at the address: it makes the
//! access if only the unused upper byte of the address was in the way, or leaves the instruction
//! to the interpreter. Nothing of an instruction is done before the last access that may leave.
//!
//! A fault takes some 4 µs, and a new scene had up to 18 of them in a frame. So a site that goes by
//! the address registers' values as its block was compiled ([`Gen::held`]) to where there is no
//! memory goes to its thunk from the start.
//!
//! An access that by these values, or by an address in the instruction, goes to a device is a call
//! instead ([`Gen::device`]), if it may be one ([`DeviceAccess`](crate::frontend::DeviceAccess)). It
//! may bring the next event, or bring it nearer: the block looks for it again after the instruction.

#![allow(clippy::useless_conversion, reason = "dynasm converts the numbers of registers")]

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler, align_fused, align_fused_short, align_jump};
use okmd_core::arena::{ATTR_READ, ATTR_WRITE, Arena, PAGE_SHIFT, RAM_START};
use okmd_core::bus::is_device;
use okmd_core::m68k::decode::{Alu, BitOp, Cond, Count, Ea, Op, Shift, Size, Unary};

use crate::ctx::{DECLINED, ExitReason, HOW_BYTES, HOW_IN_RAM, HOW_WRITE, MASK, TARGET_BITS, TARGET_SHIFT, off};
use crate::frontend::{Block, BlockEnd, DeviceAccess, Insn, constant};

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

const EAX: u8 = 0;
const ECX: u8 = 1;
const EDX: u8 = 2;
const LEFT: u8 = 13;
const CTX: u8 = 14;
const BASE: u8 = 15;

/// The host's registers for D0-D7 and A0-A7; the others are in the context. Those of the data
/// registers have a byte register with a REX prefix.
const HOST: [Option<u8>; 16] = [
    Some(3),
    Some(5),
    Some(6),
    Some(7),
    None,
    None,
    None,
    None,
    Some(8),
    Some(9),
    Some(10),
    None,
    None,
    None,
    None,
    Some(11),
];

/// Bits of the flags in `r12d`.
const F_V: i32 = 1;
const F_C: i32 = 0x100;
const F_Z: i32 = 0x4000;
const F_N: i32 = 0x8000;
/// Bits of the status register: trace and supervisor. Compiled code runs without the first.
const TRACE: u32 = 0x8000;
const SUPERVISOR: u32 = 0x2000;
/// What the mask is at least where it holds back all that the VDP requests.
const ALL_MASKED: u32 = 0x600;

/// How much further up than in the guest's condition codes Z and N are, and C.
const ZN_UP: i8 = 12;
const C_UP: i8 = 8;

/// The addresses that compiled blocks jump to or call ([`emit_globals`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Env {
    /// Where each [`ExitReason`] leaves, with where to go on in `ecx`.
    pub exits: [usize; 5],
    /// Whether the page of an address in `ecx` can be read, or written, by a byte, a word and a
    /// long: carry if not, or if the address is odd; else the address without its upper byte in
    /// `ecx`. They change `eax`.
    pub checks: [[usize; 3]; 2],
    /// Has the bus do an access at the address in `ecx`, of the value in `edx` if it is a write, as
    /// the context says: carry if the interpreter is to do it, or else what was read in `eax`.
    pub device: usize,
    /// Has the bus run the events before the instruction whose address is in `ecx`, if they are due by
    /// `r13d`, which has the cycles left as of there. Comes back if the code can go on, with those up
    /// to the next event. The flags are saved.
    pub events: usize,
}

/// An exit that may be linked: the offset of its jump's rel32, and where it leads.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub rel32: usize,
    pub target: u32,
}

/// A compiled block or entry. The dispatcher keeps it from one to the next, for the buffers that they
/// are assembled in: with buffers of their own, blocks spent a third of their compilation growing
/// them.
#[derive(Debug, Default)]
pub struct Emitted {
    pub code: Vec<u8>,
    /// The offsets of the sites and of their thunks.
    pub sites: Vec<(usize, usize)>,
    pub links: Vec<Link>,
    /// The instructions after the first at which the block can be entered too.
    pub inner: Vec<Inner>,
    /// The instructions of a block compiled with [`Stops::Between`].
    pub starts: Vec<Start>,
    /// Of others and of entries, where an event is too near for them: the offset of the rel32 of a
    /// jump that may be made to go to their [`Start`].
    pub near: usize,
    ops: Assembler,
    /// Those of [`Gen`], empty between two blocks.
    cold: Vec<Cold>,
    leaves: Vec<(Pending, DynamicLabel)>,
}

/// An instruction inside a block, where [`emit_entry`] can compile an entry: what the code from
/// there on takes from the instructions before.
#[derive(Debug, Clone, Copy)]
pub struct Inner {
    pub pc: u32,
    /// The offset of its code in the block's.
    start: u32,
    /// The cycles from the block's entry to it,
    spent: u32,
    /// and those from it, at most, to the start of the block's last instruction.
    lead: u32,
    /// The address registers known to be even.
    even: u8,
    /// The flags that EFLAGS has.
    pending: Pending,
}

/// An instruction of a block that can stop before each, which starts with nothing but what the
/// registers hold.
#[derive(Debug, Clone, Copy)]
pub struct Start {
    pub pc: u32,
    /// The offset of its code.
    pub start: u32,
    /// The cycles from the block's entry to it: its code takes those left as counted from there.
    pub spent: u32,
}

/// Where a block stops for the next event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stops {
    /// Nowhere: it does not begin unless its last instruction does before the event.
    Before,
    /// Before the first instruction that the event comes before.
    Between,
}

/// Flags of the guest in EFLAGS that `r12d` does not have yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    /// N, Z, V and C are the host's.
    All,
    /// N, Z and C are, and V is 0.
    NoV,
    /// Only Z changed, to the reverse of the host's carry.
    BitC,
}

/// Where an operand of an x86 instruction is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rm {
    Reg(u8),
    Mem { base: u8, index: Option<(u8, u8)>, disp: i32 },
}

const fn ctx(disp: i32) -> Rm {
    Rm::Mem { base: CTX, index: None, disp }
}

/// The operand of a guest register, 0-15.
fn loc(r: u8) -> Rm {
    match HOST[usize::from(r)] {
        Some(host) => Rm::Reg(host),
        None => ctx(i32::from(off::D) + 4 * i32::from(r)),
    }
}

fn an(r: u8) -> u8 {
    8 + r
}

/// A value to compute with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    Reg(u8),
    Imm(u32),
}

/// The address of an access.
#[derive(Debug, Clone, Copy)]
struct Addr {
    /// A register of the host with 32 bits of the address, or half of it (the 1), and what to
    /// add to it.
    index: Option<(u8, u8)>,
    disp: i32,
    /// The address register that an access of a word shows to be even.
    proves: Option<u8>,
    /// The address that it is taken to be ([`Gen::held`]).
    taken: Option<u32>,
}

impl Addr {
    fn rm(self) -> Rm {
        Rm::Mem { base: BASE, index: self.index, disp: self.disp }
    }
}

/// An operand to change.
#[derive(Debug, Clone, Copy)]
enum Place {
    /// A data register.
    D(Rm),
    /// Memory, read to `edx`.
    Mem(Addr),
}

impl Place {
    fn rm(self) -> Rm {
        match self {
            Place::D(rm) => rm,
            Place::Mem(_) => Rm::Reg(EDX),
        }
    }
}

/// Prefixes and kinds of operands ([`Gen::rm`]).
const P66: u8 = 1;
const REXW: u8 = 2;
/// The operand in the ModRM byte's `reg`, or in its `rm`, is a byte.
const REG8: u8 = 4;
const RM8: u8 = 8;
/// The instruction has 5 bytes or more, for the fault handler.
const SITE: u8 = 16;

fn width(sz: Size) -> u8 {
    match sz {
        Size::B => REG8 | RM8,
        Size::W => P66,
        Size::L => 0,
    }
}

/// Code that follows the block's.
#[derive(Debug)]
enum Cold {
    /// Leaves the instruction at `pc` to the interpreter, `spent` cycles into the block.
    Leave {
        label: DynamicLabel,
        pc: u32,
        spent: u32,
        save: Pending,
    },
    /// Goes to the block at `target`.
    Exit {
        label: DynamicLabel,
        target: u32,
        spent: u32,
        save: Pending,
    },
    /// Stops for the next event before the instruction at `pc`, whose flags are saved, or goes on at
    /// `again` if it has run.
    Stop {
        label: DynamicLabel,
        again: DynamicLabel,
        pc: u32,
        spent: u32,
    },
    /// Leaves for the interrupt that comes before the instruction at `pc`, or if that is none at the
    /// one that the context has. The flags are saved.
    Interrupt {
        label: DynamicLabel,
        pc: Option<u32>,
        spent: u32,
    },
    Thunk(Thunk),
    Elsewhere(Elsewhere),
}

/// An access that was taken to be a device's, of some kind, and goes by `ecx` to something else: it
/// is done if that is memory.
#[derive(Debug)]
struct Elsewhere {
    label: DynamicLabel,
    /// Where the bus is called for what is no memory either,
    call: DynamicLabel,
    /// and where the code goes on after the access.
    back: DynamicLabel,
    sz: Size,
    load: Option<u8>,
    store: Option<Val>,
}

#[derive(Debug)]
struct Thunk {
    /// The offset of the site,
    site: usize,
    /// and whether that goes to the thunk already.
    gone: bool,
    back: DynamicLabel,
    leave: DynamicLabel,
    /// EFLAGS holds something that goes on being needed.
    flags: bool,
    sz: Size,
    addr: Addr,
    /// The register to load, or the value to store.
    load: Option<u8>,
    store: Option<Val>,
}

struct Gen<'a> {
    ops: Assembler,
    base: usize,
    env: &'a Env,
    arena: &'a Arena,
    block: &'a Block,
    out: &'a mut Emitted,
    cold: Vec<Cold>,
    pending: Pending,
    /// The address registers known to be even.
    even: u8,
    /// What the address registers hold if the block runs with what they held as it was compiled.
    /// How an access is compiled may rest on it, but not what it does.
    held: [Option<u32>; 8],
    /// Cycles from the block's entry to the start of the instruction.
    spent: u32,
    insn: Insn,
    /// How far the instruction has moved each address register, which changes at its end.
    moved: [i32; 8],
    /// Where the instruction leaves, with these flags to save.
    leaves: Vec<(Pending, DynamicLabel)>,
    /// It has the bus do an access ([`Gen::device`]).
    called: bool,
    /// The words of the instruction that the code reads, of [`Insn::varying`].
    read: u8,
}

/// Compiles `block` for the host address `base`. The address registers are taken to hold `a`
/// ([`Gen::held`]).
pub fn emit_block(out: &mut Emitted, block: &Block, stops: Stops, base: usize, env: &Env, arena: &Arena, a: &[u32; 8]) {
    out.sites.clear();
    out.links.clear();
    out.inner.clear();
    out.starts.clear();
    let mut ops = std::mem::take(&mut out.ops);
    let [modified, budget, again] = [(); 3].map(|()| ops.new_dynamic_label());
    let (cold, leaves) = (std::mem::take(&mut out.cold), std::mem::take(&mut out.leaves));
    let mut g = Gen {
        ops,
        base,
        env,
        arena,
        block,
        out,
        cold,
        pending: Pending::None,
        even: 0,
        held: a.map(Some),
        spent: 0,
        insn: block.insns[0],
        moved: [0; 8],
        leaves,
        called: false,
        read: 0,
    };
    asm!(g.ops ; =>again);
    if stops == Stops::Before {
        g.enter(budget);
    }
    g.compare(modified);
    let mut lead = block.lead;
    for (i, insn) in block.insns.iter().enumerate() {
        g.insn = *insn;
        if stops == Stops::Between {
            g.start(i == 0);
        }
        // Not in RAM, where the block's start compares all of its code, nor where V is taken to
        // be 0: it is after the instruction before, but need not be after a jump from elsewhere.
        if i > 0 && stops == Stops::Before && !block.in_ram && g.pending != Pending::NoV {
            let start = g.ops.offset().0 as u32;
            g.out.inner.push(Inner { pc: insn.pc, start, spent: g.spent, lead, even: g.even, pending: g.pending });
        }
        lead = lead.saturating_sub(insn.cycles + insn.more);
        g.moved = [0; 8];
        g.leaves.clear();
        g.called = false;
        g.read = 0;
        g.instruction();
        debug_assert_eq!(g.read, insn.varying, "{insn:?} has words that are neither compared nor read");
        g.spent += insn.cycles;
        if g.called && stops == Stops::Before && i + 1 < block.insns.len() {
            g.save();
            g.stop(insn.next_pc(), lead);
        }
    }
    match block.end {
        BlockEnd::Control => {}
        BlockEnd::Next(pc) => g.exit(pc, g.spent),
        BlockEnd::Interpret(pc) => {
            g.save();
            g.leave_at(pc, g.spent);
        }
    }
    g.cold();
    asm!(g.ops ; =>budget);
    if stops == Stops::Before {
        g.out.near = open_jump(&mut g.ops, base);
        g.stop_at(block.pc, 0, again);
    }
    if block.in_ram {
        asm!(g.ops ; =>modified ; mov ecx, block.pc as i32);
        g.jump_to(env.exits[ExitReason::Modified as usize]);
    } else {
        asm!(g.ops ; =>modified);
    }
    let Gen { mut ops, out, cold, mut leaves, .. } = g;
    ops.finish(&mut out.code);
    leaves.clear();
    (out.ops, out.cold, out.leaves) = (ops, cold, leaves);
}

/// Compiles an entry at the instruction `at` inside the block whose code is at the host address
/// `block`: a few instructions that have ready what the code takes from those before, and a jump
/// to it.
pub fn emit_entry(out: &mut Emitted, at: &Inner, block: usize, base: usize, env: &Env) {
    out.sites.clear();
    out.links.clear();
    out.inner.clear();
    let mut ops = std::mem::take(&mut out.ops);
    let [budget, leave, again] = [(); 3].map(|()| ops.new_dynamic_label());
    asm!(ops ; =>again);
    align_fused(&mut ops, base, |ops| alu_imm(ops, Alu::Cmp, LEFT, at.lead as i32), |ops| asm!(ops ; jle =>budget));
    if at.even != 0 {
        asm!(ops ; xor eax, eax);
        for r in (0..8).filter(|r| at.even >> r & 1 != 0) {
            match loc(an(r)) {
                Rm::Reg(host) => asm!(ops ; or eax, Rd(host)),
                Rm::Mem { disp, .. } => asm!(ops ; or eax, [BYTE r14 + disp as i8]),
            }
        }
        align_fused(&mut ops, base, |ops| asm!(ops ; test al, 1), |ops| asm!(ops ; jnz =>leave));
    }
    // The exits take the cycles from the block's entry on.
    alu_imm(&mut ops, Alu::Add, LEFT, at.spent as i32);
    match at.pending {
        Pending::None => {}
        // The addition overflows if V is 1.
        Pending::All => asm!(ops ; mov eax, r12d ; add al, 0x7F ; sahf),
        Pending::BitC => asm!(ops ; bt r12d, F_Z.trailing_zeros() as i8 ; cmc),
        Pending::NoV => unreachable!("there is no entry where V is taken to be 0"),
    }
    jump_to(&mut ops, base, block + at.start as usize);
    asm!(ops ; =>budget);
    alu_imm(&mut ops, Alu::Add, LEFT, at.spent as i32);
    out.near = open_jump(&mut ops, base);
    alu_imm(&mut ops, Alu::Sub, LEFT, at.spent as i32);
    asm!(ops ; mov ecx, at.pc as i32);
    call_to(&mut ops, base, env.events);
    asm!(ops ; jmp =>again ; =>leave ; mov ecx, at.pc as i32);
    jump_to(&mut ops, base, env.exits[ExitReason::Interpret as usize]);
    ops.finish(&mut out.code);
    out.ops = ops;
}

/// `reg op= n` (or a comparison) of 32 bits, by an immediate of a byte if that holds it: `asm!` takes
/// four bytes for any that is not a literal.
fn alu_imm(ops: &mut Assembler, op: Alu, reg: u8, n: i32) {
    if reg >= 8 {
        ops.push(0x41);
    }
    let operand = 0xC0 | digit(op) << 3 | reg & 7;
    if let Ok(n) = i8::try_from(n) {
        ops.extend([0x83, operand, n as u8]);
    } else {
        ops.extend([0x81, operand]);
        ops.extend(n.to_le_bytes());
    }
}

/// A jump that goes on behind it until its rel32 is another, whose offset this gives.
fn open_jump(ops: &mut Assembler, base: usize) -> usize {
    align_jump(ops, base, 5);
    ops.extend([0xE9, 0, 0, 0, 0]);
    ops.offset().0 - 4
}

/// A jump to the host address `target`, in code for the address `base`.
fn jump_to(ops: &mut Assembler, base: usize, target: usize) {
    align_jump(ops, base, 5);
    let next = base + ops.offset().0 + 5;
    ops.push(0xE9);
    ops.extend((target.wrapping_sub(next) as i32).to_le_bytes());
}

/// The same with a call.
fn call_to(ops: &mut Assembler, base: usize, target: usize) {
    let next = base + ops.offset().0 + 5;
    ops.push(0xE8);
    ops.extend((target.wrapping_sub(next) as i32).to_le_bytes());
}

impl Gen<'_> {
    // ---- the encoder

    /// An instruction with a ModRM byte: `flags` as [`P66`] and the others, `reg` the register or
    /// the digit of the opcode in the byte's `reg`.
    fn rm(&mut self, flags: u8, opcode: &[u8], reg: u8, rm: Rm) {
        if flags & P66 != 0 {
            self.ops.push(0x66);
        }
        let mut rex = u8::from(flags & REXW != 0) << 3 | reg >> 3 << 2;
        let mut needed = flags & REG8 != 0 && (4..8).contains(&reg);
        match rm {
            Rm::Reg(r) => {
                rex |= r >> 3;
                needed |= flags & RM8 != 0 && (4..8).contains(&r);
            }
            Rm::Mem { base, index, .. } => rex |= base >> 3 | index.map_or(0, |(i, _)| i >> 3 << 1),
        }
        if rex != 0 || needed {
            self.ops.push(0x40 | rex);
        }
        self.ops.extend(opcode);
        let reg = (reg & 7) << 3;
        match rm {
            Rm::Reg(r) => self.ops.push(0xC0 | reg | r & 7),
            Rm::Mem { base, index, disp } => {
                let short = i8::try_from(disp).is_ok();
                let none = disp == 0 && base & 7 != 5 && flags & SITE == 0;
                let mode = if none {
                    0
                } else if short {
                    0x40
                } else {
                    0x80
                };
                if index.is_some() || base & 7 == 4 {
                    let (i, scale) = index.unwrap_or((4, 0));
                    self.ops.push(mode | reg | 4);
                    self.ops.push(scale << 6 | (i & 7) << 3 | base & 7);
                } else {
                    self.ops.push(mode | reg | base & 7);
                }
                if mode == 0x40 {
                    self.ops.push(disp as u8);
                } else if mode == 0x80 {
                    self.ops.extend(disp.to_le_bytes());
                }
            }
        }
    }

    /// The same for an opcode of which the byte and the larger form differ in bit 0.
    fn sized(&mut self, sz: Size, opcode: u8, reg: u8, rm: Rm) {
        self.rm(width(sz), &[opcode | u8::from(sz != Size::B)], reg, rm);
    }

    /// `rm op= reg` (or a comparison).
    fn alu_reg(&mut self, op: Alu, sz: Size, rm: Rm, reg: u8) {
        self.sized(sz, digit(op) << 3, reg, rm);
    }

    fn alu(&mut self, op: Alu, sz: Size, rm: Rm, v: Val) {
        match v {
            Val::Reg(r) => self.alu_reg(op, sz, rm, r),
            Val::Imm(n) => {
                let n = sz.extend(n) as i32;
                if sz == Size::B {
                    self.rm(RM8, &[0x80], digit(op), rm);
                    self.ops.push(n as u8);
                } else if let Ok(n) = i8::try_from(n) {
                    self.rm(width(sz), &[0x83], digit(op), rm);
                    self.ops.push(n as u8);
                } else if sz == Size::L {
                    self.rm(0, &[0x81], digit(op), rm);
                    self.ops.extend(n.to_le_bytes());
                } else {
                    // An immediate of 16 bits is slow to decode.
                    asm!(self.ops ; mov eax, n);
                    self.alu_reg(op, sz, rm, EAX);
                }
            }
        }
    }

    /// Moves without a change of the flags, like the ones that follow.
    fn mov(&mut self, sz: Size, to: Rm, from: u8) {
        if to != Rm::Reg(from) {
            self.sized(sz, 0x88, from, to);
        }
    }

    fn mov_imm(&mut self, to: Rm, v: u32) {
        match to {
            Rm::Reg(r) => {
                if r >= 8 {
                    self.ops.push(0x41);
                }
                self.ops.push(0xB8 | r & 7);
            }
            Rm::Mem { .. } => self.rm(0, &[0xC7], 0, to),
        }
        self.ops.extend(v.to_le_bytes());
    }

    fn get(&mut self, reg: u8, from: Rm) {
        if from != Rm::Reg(reg) {
            self.rm(0, &[0x8B], reg, from);
        }
    }

    /// `reg` = `from`, extended by its sign, or by zeros.
    fn extend(&mut self, reg: u8, from: Rm, sz: Size, signed: bool) {
        match sz {
            Size::B => self.rm(RM8, &[0x0F, if signed { 0xBE } else { 0xB6 }], reg, from),
            Size::W => self.rm(0, &[0x0F, if signed { 0xBF } else { 0xB7 }], reg, from),
            Size::L => self.get(reg, from),
        }
    }

    /// `reg` = what `mem` adds up to, 32 bits of it.
    fn lea(&mut self, reg: u8, base: u8, index: Option<(u8, u8)>, disp: i32) {
        self.rm(0, &[0x8D], reg, Rm::Mem { base, index, disp });
    }

    /// `reg` = `from`, a register of the host or one in the context, rotated to the right.
    fn rorx(&mut self, reg: u8, from: Rm, n: u8) {
        // VEX.LZ.F2.0F3A.W0 F0 /r ib
        let (x, b, base, index, disp) = match from {
            Rm::Reg(r) => (0, r >> 3, r, None, 0),
            Rm::Mem { base, index, disp } => (0, base >> 3, base, index, disp),
        };
        debug_assert!(index.is_none() && base & 7 != 4);
        self.ops.extend([0xC4, (!(reg >> 3) & 1) << 7 | (!x & 1) << 6 | (!b & 1) << 5 | 3, 0x7B, 0xF0]);
        let field = (reg & 7) << 3;
        match from {
            Rm::Reg(_) => self.ops.push(0xC0 | field | base & 7),
            Rm::Mem { .. } => {
                let disp = i8::try_from(disp).expect("a register in the context");
                self.ops.extend([0x40 | field | base & 7, disp as u8]);
            }
        }
        self.ops.push(n);
    }

    /// Compares `rm` with 0: N and Z of it, V and C 0.
    fn test(&mut self, sz: Size, rm: Rm) {
        match rm {
            Rm::Reg(r) => self.sized(sz, 0x84, r, rm),
            Rm::Mem { .. } => self.alu(Alu::Cmp, sz, rm, Val::Imm(0)),
        }
    }

    /// A shift by `n`, which `digit` tells.
    fn shift_imm(&mut self, sz: Size, digit: u8, rm: Rm, n: u8) {
        if n == 1 {
            self.sized(sz, 0xD0, digit, rm);
        } else {
            self.sized(sz, 0xC0, digit, rm);
            self.ops.push(n);
        }
    }

    /// Sets the carry to the bit 0 of the flag X.
    fn carry_from_x(&mut self) {
        asm!(self.ops ; bt DWORD [BYTE r14 + off::X], 0);
    }

    fn jump_to(&mut self, target: usize) {
        jump_to(&mut self.ops, self.base, target);
    }

    fn jcc(&mut self, cc: u8, to: DynamicLabel) {
        align_jump(&mut self.ops, self.base, 6);
        self.jcc_unaligned(cc, to);
    }

    /// The jump of a condition of the host, as numbered in its opcodes.
    fn jcc_unaligned(&mut self, cc: u8, to: DynamicLabel) {
        let ops = &mut self.ops;
        match cc {
            0x0 => asm!(ops ; jo =>to),
            0x1 => asm!(ops ; jno =>to),
            0x2 => asm!(ops ; jb =>to),
            0x3 => asm!(ops ; jae =>to),
            0x4 => asm!(ops ; je =>to),
            0x5 => asm!(ops ; jne =>to),
            0x6 => asm!(ops ; jbe =>to),
            0x7 => asm!(ops ; ja =>to),
            0x8 => asm!(ops ; js =>to),
            0x9 => asm!(ops ; jns =>to),
            0xC => asm!(ops ; jl =>to),
            0xD => asm!(ops ; jge =>to),
            0xE => asm!(ops ; jle =>to),
            0xF => asm!(ops ; jg =>to),
            _ => unreachable!("no condition of the guest is parity"),
        }
    }

    // ---- flags

    /// Has `r12d` hold the guest's flags; EFLAGS no longer needs to. Changes `eax`.
    fn save(&mut self) {
        let pending = std::mem::replace(&mut self.pending, Pending::None);
        self.save_these(pending);
    }

    fn save_these(&mut self, pending: Pending) {
        match pending {
            Pending::None => {}
            Pending::All => asm!(self.ops ; lahf ; seto al ; mov r12d, eax),
            Pending::NoV => asm!(self.ops ; lahf ; mov al, 0 ; mov r12d, eax),
            Pending::BitC => asm!(self.ops
                ; setae al
                ; movzx eax, al
                ; shl eax, 14
                ; and r12d, !F_Z
                ; or r12d, eax
            ),
        }
    }

    /// What EFLAGS holds of the guest's flags is replaced.
    fn kill(&mut self) {
        self.pending = Pending::None;
    }

    /// The instruction left its flags in EFLAGS.
    fn flags(&mut self, pending: Pending) {
        self.pending = if self.insn.flags_seen { pending } else { Pending::None };
    }

    /// Keeps X, which is the carry.
    fn keep_x(&mut self) {
        if self.insn.x_seen {
            asm!(self.ops ; setc BYTE [BYTE r14 + off::X]);
        }
    }

    /// Puts the flags in `r12d`: N and Z of the last operation, C from the byte `cl`, and V from
    /// `ch` if `v`, or else 0.
    fn flags_with_carry(&mut self, v: bool) {
        self.pending = Pending::None;
        if self.insn.flags_seen {
            asm!(self.ops ; lahf ; or ah, cl);
            if v {
                asm!(self.ops ; mov al, ch);
            } else {
                asm!(self.ops ; mov al, 0);
            }
            asm!(self.ops ; mov r12d, eax);
        }
    }

    /// Jumps to `to` if `cond` holds. The pending flags stay so where they decide it.
    fn jump_if(&mut self, cond: Cond, to: DynamicLabel) {
        if let Some(cc) = self.host_condition(cond) {
            return self.jcc(cc, to);
        }
        self.save();
        let cc = self.saved_condition(cond);
        self.jcc(cc, to);
    }

    /// The condition of the host that tells `cond` from the pending flags, if one does.
    fn host_condition(&self, cond: Cond) -> Option<u8> {
        let all = match cond {
            Cond::T | Cond::F => return None,
            Cond::Hi => 0x7,
            Cond::Ls => 0x6,
            Cond::Cc => 0x3,
            Cond::Cs => 0x2,
            Cond::Ne => 0x5,
            Cond::Eq => 0x4,
            Cond::Vc => 0x1,
            Cond::Vs => 0x0,
            Cond::Pl => 0x9,
            Cond::Mi => 0x8,
            Cond::Ge => 0xD,
            Cond::Lt => 0xC,
            Cond::Gt => 0xF,
            Cond::Le => 0xE,
        };
        match self.pending {
            Pending::None => None,
            Pending::All => Some(all),
            Pending::NoV => match cond {
                Cond::Ge => Some(0x9),
                Cond::Lt => Some(0x8),
                Cond::Vc | Cond::Vs | Cond::Gt | Cond::Le => None,
                _ => Some(all),
            },
            Pending::BitC => match cond {
                Cond::Eq => Some(0x3),
                Cond::Ne => Some(0x2),
                _ => None,
            },
        }
    }

    /// Tests the flags in `r12d` for `cond`: gives the condition of the host that tells it.
    fn saved_condition(&mut self, cond: Cond) -> u8 {
        let mut test = |mask: i32, set: bool| {
            asm!(self.ops ; test r12d, mask);
            if set { 0x5 } else { 0x4 }
        };
        match cond {
            Cond::T | Cond::F => unreachable!("they need no test"),
            Cond::Hi => test(F_C | F_Z, false),
            Cond::Ls => test(F_C | F_Z, true),
            Cond::Cc => test(F_C, false),
            Cond::Cs => test(F_C, true),
            Cond::Ne => test(F_Z, false),
            Cond::Eq => test(F_Z, true),
            Cond::Vc => test(F_V, false),
            Cond::Vs => test(F_V, true),
            Cond::Pl => test(F_N, false),
            Cond::Mi => test(F_N, true),
            Cond::Ge | Cond::Lt | Cond::Gt | Cond::Le => {
                // The addition overflows if V is 1.
                asm!(self.ops ; mov eax, r12d ; add al, 0x7F ; sahf);
                match cond {
                    Cond::Ge => 0xD,
                    Cond::Lt => 0xC,
                    Cond::Gt => 0xF,
                    _ => 0xE,
                }
            }
        }
    }

    // ---- leaving

    /// Where the instruction leaves for the interpreter, with `save` still to be saved.
    fn leave(&mut self, save: Pending) -> DynamicLabel {
        if let Some(&(_, label)) = self.leaves.iter().find(|l| l.0 == save) {
            return label;
        }
        let label = self.ops.new_dynamic_label();
        self.leaves.push((save, label));
        self.cold.push(Cold::Leave { label, pc: self.insn.pc, spent: self.spent, save });
        label
    }

    /// Takes `n` cycles from those left, without a change of the flags.
    fn spend(&mut self, n: u32) {
        if n != 0 {
            self.lea(LEFT, LEFT, None, -(n as i32));
        }
    }

    /// Leaves the instruction at `pc` to the interpreter. The flags are saved.
    fn leave_at(&mut self, pc: u32, spent: u32) {
        self.spend(spent);
        asm!(self.ops ; mov ecx, pc as i32);
        self.jump_to(self.env.exits[ExitReason::Interpret as usize]);
    }

    /// Stops for the next event before the instruction at `pc`, `spent` cycles after the entry of the
    /// block. If it is due and has run, goes on at `again`.
    fn stop_at(&mut self, pc: u32, spent: u32, again: DynamicLabel) {
        self.spend(spent);
        asm!(self.ops ; mov ecx, pc as i32);
        self.call_to(self.env.events);
        if spent != 0 {
            alu_imm(&mut self.ops, Alu::Add, LEFT, spent as i32);
        }
        asm!(self.ops ; jmp =>again);
    }

    /// Goes to the block at `target`, `spent` cycles after the entry of this one.
    fn exit(&mut self, target: u32, spent: u32) {
        self.save();
        self.spend(spent);
        let rel32 = open_jump(&mut self.ops, self.base);
        self.out.links.push(Link { rel32, target });
        asm!(self.ops ; mov ecx, target as i32);
        self.jump_to(self.env.exits[ExitReason::Next as usize]);
    }

    /// The code after the block's.
    fn cold(&mut self) {
        let mut all = std::mem::take(&mut self.cold);
        for cold in all.drain(..) {
            match cold {
                Cold::Leave { label, pc, spent, save } => {
                    asm!(self.ops ; =>label);
                    self.save_these(save);
                    self.leave_at(pc, spent);
                }
                Cold::Exit { label, target, spent, save } => {
                    asm!(self.ops ; =>label);
                    self.pending = save;
                    self.exit(target, spent);
                }
                Cold::Stop { label, again, pc, spent } => {
                    asm!(self.ops ; =>label);
                    self.stop_at(pc, spent, again);
                }
                Cold::Interrupt { label, pc, spent } => {
                    asm!(self.ops ; =>label);
                    self.spend(spent);
                    match pc {
                        Some(pc) => asm!(self.ops ; mov ecx, pc as i32),
                        None => asm!(self.ops ; mov ecx, DWORD [BYTE r14 + off::PC]),
                    }
                    self.jump_to(self.env.exits[ExitReason::Event as usize]);
                }
                Cold::Thunk(t) => self.thunk(&t),
                Cold::Elsewhere(e) => self.elsewhere(&e),
            }
        }
        self.cold = all;
    }

    // ---- memory

    /// How far an operand of `sz` moves the address register `r`.
    fn stride(r: u8, sz: Size) -> i32 {
        if r == 7 && sz == Size::B { 2 } else { sz.bytes() as i32 }
    }

    fn is_even(&self, r: u8) -> bool {
        self.even >> r & 1 != 0
    }

    fn set_even(&mut self, r: u8, even: bool) {
        self.even = self.even & !(1 << r) | u8::from(even) << r;
    }

    /// The address register `r` has changed, to `v` if that is known ([`Gen::held`]).
    fn set_held(&mut self, r: u8, even: bool, v: Option<u32>) {
        self.set_even(r, even);
        self.held[usize::from(r)] = v;
    }

    /// The address of an operand of `sz`, whose words start at `word` of the instruction; takes
    /// them. May change `ecx` and `eax`, and leaves the flags alone.
    fn address(&mut self, ea: Ea, sz: Size, word: &mut usize) -> Addr {
        let at = self.insn.pc.wrapping_add(2 * *word as u32);
        let ext = self.insn.words[*word..].first().copied().unwrap_or(0);
        let varies = self.insn.varying & 1 << *word;
        if let Some(addr) = constant(ea, at, &self.insn.words[*word..]) {
            *word += ea.words(sz) as usize;
            return Addr { index: None, disp: (addr & 0xFF_FFFF) as i32, proves: None, taken: None };
        }
        *word += ea.words(sz) as usize;
        match ea {
            Ea::Ind(r) => self.based(r, 0, sz),
            Ea::Inc(r) => {
                let addr = self.based(r, 0, sz);
                self.moved[usize::from(r)] += Self::stride(r, sz);
                addr
            }
            Ea::Dec(r) => {
                self.moved[usize::from(r)] -= Self::stride(r, sz);
                self.based(r, 0, sz)
            }
            Ea::Disp(r) if varies != 0 => {
                self.read |= varies;
                self.based_by_word(r, at, ext, sz)
            }
            Ea::Disp(r) => self.based(r, i32::from(ext as i16), sz),
            _ => {
                self.indexed(ECX, ea, at, ext);
                self.halved(sz, None, None)
            }
        }
    }

    /// The address in `ecx`, halved for a word or a long.
    fn halved(&mut self, sz: Size, proves: Option<u8>, taken: Option<u32>) -> Addr {
        if sz == Size::B {
            return Addr { index: Some((ECX, 0)), disp: 0, proves: None, taken };
        }
        self.rorx(ECX, Rm::Reg(ECX), 1);
        Addr { index: Some((ECX, 1)), disp: 0, proves, taken }
    }

    /// The address `disp` from where the address register `r` is now.
    fn based(&mut self, r: u8, disp: i32, sz: Size) -> Addr {
        let disp = disp + self.moved[usize::from(r)];
        let taken = self.held[usize::from(r)].map(|v| v.wrapping_add_signed(disp));
        let from = loc(an(r));
        if sz == Size::B || disp & 1 == 0 && self.is_even(r) {
            let host = match from {
                Rm::Reg(host) => host,
                Rm::Mem { .. } => {
                    self.get(ECX, from);
                    ECX
                }
            };
            return Addr { index: Some((host, 0)), disp, proves: None, taken };
        }
        let proves = (disp & 1 == 0).then_some(r);
        // From an odd address a negative displacement would go back below 4 GiB.
        if disp & 1 == 0 && disp >= 0 {
            self.rorx(ECX, from, 1);
            return Addr { index: Some((ECX, 1)), disp, proves, taken };
        }
        let base = match from {
            Rm::Reg(host) => host,
            Rm::Mem { .. } => {
                self.get(ECX, from);
                ECX
            }
        };
        self.lea(ECX, base, None, disp);
        self.halved(sz, proves, taken)
    }

    /// The same for the displacement that is in the word at `at` as the code runs, and is `now` as it is
    /// compiled.
    fn based_by_word(&mut self, r: u8, at: u32, now: u16, sz: Size) -> Addr {
        let moved = self.moved[usize::from(r)];
        let taken = self.held[usize::from(r)].map(|v| v.wrapping_add_signed(i32::from(now as i16) + moved));
        let word = Rm::Mem { base: BASE, index: None, disp: (at & 0xFF_FFFF) as i32 };
        self.reach(0, Size::W, word, Some(ECX), None);
        self.extend(ECX, Rm::Reg(ECX), Size::W, true);
        let base = match loc(an(r)) {
            Rm::Reg(host) => host,
            from => {
                self.get(EAX, from);
                EAX
            }
        };
        self.lea(ECX, base, Some((ECX, 0)), moved);
        self.halved(sz, None, taken)
    }

    /// `reg` (not `eax`) = the address of an operand with an index, whose word is `ext` at `at`.
    fn indexed(&mut self, reg: u8, ea: Ea, at: u32, ext: u16) {
        let x = (ext >> 12) as u8;
        let (long, d8) = (ext & 0x800 != 0, i32::from(ext as i8));
        if long {
            self.get(reg, loc(x));
        } else {
            self.extend(reg, loc(x), Size::W, true);
        }
        let mut disp = d8;
        if long && x >= 8 {
            disp += self.moved[usize::from(x - 8)];
        }
        match ea {
            Ea::Index(r) => {
                disp += self.moved[usize::from(r)];
                let base = match loc(an(r)) {
                    Rm::Reg(host) => host,
                    from => {
                        self.get(EAX, from);
                        EAX
                    }
                };
                self.lea(reg, base, Some((reg, 0)), disp);
            }
            _ => self.lea(reg, reg, None, disp.wrapping_add(at as i32)),
        }
    }

    /// `reg` = the address that LEA, PEA and jumps take from `ea`.
    fn effective(&mut self, reg: u8, ea: Ea) {
        let at = self.insn.pc.wrapping_add(2);
        let ext = self.insn.words[1];
        match ea {
            Ea::Ind(r) => self.get(reg, loc(an(r))),
            Ea::Disp(r) => {
                let base = match loc(an(r)) {
                    Rm::Reg(host) => host,
                    from => {
                        self.get(reg, from);
                        reg
                    }
                };
                self.lea(reg, base, None, i32::from(ext as i16));
            }
            Ea::Index(_) | Ea::PcIndex => self.indexed(reg, ea, at, ext),
            _ => {
                let addr = constant(ea, at, &self.insn.words[1..]).expect("what is left has its address in it");
                self.mov_imm(Rm::Reg(reg), addr);
            }
        }
    }

    /// An access of the instruction with what the fault handler needs. With `fresh`, EFLAGS has
    /// the instruction's own flags, which are none yet if it leaves.
    fn access(&mut self, sz: Size, addr: Addr, load: Option<u8>, store: Option<Val>, fresh: bool) {
        let to = if addr.index.is_none() { Some(addr.disp as u32) } else { addr.taken };
        if let Some(d) = self.insn.device
            && d.write == store.is_some()
            && let Some(to) = to.filter(|&to| is_device(to))
        {
            return self.device(d, sz, addr, to, load, store);
        }
        let save = if fresh { Pending::None } else { self.pending };
        let leave = self.leave(save);
        let back = self.ops.new_dynamic_label();
        let site = self.ops.offset().0;
        let attr = if store.is_some() { ATTR_WRITE } else { ATTR_READ };
        let gone = addr.taken.is_some_and(|a| self.arena.attr(a & 0xFF_FFFF) & attr == 0);
        self.reach(SITE, sz, addr.rm(), load, store);
        asm!(self.ops ; =>back);
        let flags = fresh || save != Pending::None;
        self.cold.push(Cold::Thunk(Thunk { site, gone, back, leave, flags, sz, addr, load, store }));
        if let Some(r) = addr.proves
            && sz != Size::B
        {
            self.set_even(r, true);
        }
    }

    /// The access `d` of the instruction, which goes to a device if its address is what it is taken to
    /// be, `to`: the bus does it. The pending flags are saved.
    fn device(&mut self, d: DeviceAccess, sz: Size, addr: Addr, to: u32, load: Option<u8>, store: Option<Val>) {
        self.save();
        self.called = true;
        // The block may stop after the instruction, where anything may look at them.
        (self.insn.flags_seen, self.insn.x_seen) = (true, true);
        let leave = self.leave(Pending::None);
        let (call, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        self.address_to_ecx(addr);
        if let Some(Val::Reg(from)) = store {
            self.get(EDX, Rm::Reg(from));
        }
        if addr.index.is_some() {
            // The VDP's addresses, or those of the Z80's side and the rest.
            let (mask, kind) =
                if to & 0xE0_0000 == 0xC0_0000 { (0xE0_0000, 0xC0_0000) } else { (0xFE_0000, 0xA0_0000) };
            let label = self.ops.new_dynamic_label();
            asm!(self.ops ; mov eax, ecx ; and eax, mask);
            align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp eax, kind), |ops| asm!(ops ; jne =>label));
            self.cold.push(Cold::Elsewhere(Elsewhere { label, call, back, sz, load, store }));
        }
        let how = (self.spent + d.before)
            | (sz.bytes() << HOW_BYTES)
            | if d.write { HOW_WRITE } else { 0 }
            | if self.block.in_ram { HOW_IN_RAM } else { 0 };
        asm!(self.ops ; =>call ; mov DWORD [BYTE r14 + off::HOW], how as i32);
        if !d.write {
            asm!(self.ops ; mov DWORD [BYTE r14 + off::FETCHED], d.fetched as i32);
        }
        self.call_to(self.env.device);
        self.jcc(0x2, leave);
        if let Some(reg) = load {
            self.mov(sz, Rm::Reg(reg), EAX);
        }
        asm!(self.ops ; =>back);
        if let Some(r) = addr.proves {
            self.set_even(r, true);
        }
    }

    /// The code of an access whose address is not of the kind that it was taken to be.
    fn elsewhere(&mut self, e: &Elsewhere) {
        asm!(self.ops ; =>e.label);
        self.call_to(self.env.checks[usize::from(e.store.is_some())][e.sz as usize]);
        self.jcc(0x2, e.call);
        let at = Rm::Mem { base: BASE, index: Some((ECX, 0)), disp: 0 };
        self.reach(0, e.sz, at, e.load, e.store);
        asm!(self.ops ; jmp =>e.back);
    }

    /// `ecx` = the address of an access, which may have its upper byte.
    fn address_to_ecx(&mut self, addr: Addr) {
        match addr.index {
            None => asm!(self.ops ; mov ecx, addr.disp),
            Some((r, 0)) => self.lea(ECX, r, None, addr.disp),
            Some(_) => {
                asm!(self.ops ; rol ecx, 1);
                self.lea(ECX, ECX, None, addr.disp);
            }
        }
    }

    fn call_to(&mut self, target: usize) {
        call_to(&mut self.ops, self.base, target);
    }

    /// The load or store of an access.
    fn reach(&mut self, flags: u8, sz: Size, at: Rm, load: Option<u8>, store: Option<Val>) {
        let wide = if sz == Size::W { P66 } else { 0 };
        match (sz, load, store) {
            (Size::B, Some(r), _) => self.rm(flags | REG8, &[0x8A], r, at),
            (_, Some(r), _) => self.rm(flags | wide, &[0x0F, 0x38, 0xF0], r, at),
            (Size::B, _, Some(Val::Reg(r))) => self.rm(flags | REG8, &[0x88], r, at),
            (_, _, Some(Val::Reg(r))) => self.rm(flags | wide, &[0x0F, 0x38, 0xF1], r, at),
            (Size::L, _, Some(Val::Imm(n))) => {
                self.rm(flags, &[0xC7], 0, at);
                self.ops.extend(n.to_be_bytes());
            }
            _ => unreachable!("other immediates go through a register"),
        }
    }

    /// Reads an operand to `reg`, which is neither `eax` nor `ecx`: only its `sz` changes.
    fn load(&mut self, sz: Size, reg: u8, addr: Addr) {
        self.access(sz, addr, Some(reg), None, false);
    }

    /// The code that a site goes to once it faulted.
    fn thunk(&mut self, t: &Thunk) {
        let thunk = self.ops.offset().0;
        if t.gone {
            // As the fault handler would have it.
            self.ops.set_u8(t.site, 0xE9);
            self.ops.set_u32(t.site + 1, (thunk - (t.site + 5)) as u32);
        } else {
            self.out.sites.push((t.site, thunk));
        }
        if t.flags {
            asm!(self.ops ; pushfq);
        }
        asm!(self.ops ; push rax ; push rcx);
        self.address_to_ecx(t.addr);
        self.call_to(self.env.checks[usize::from(t.store.is_some())][t.sz as usize]);
        asm!(self.ops ; jc BYTE >gone);
        let at = Rm::Mem { base: BASE, index: Some((ECX, 0)), disp: 0 };
        self.reach(0, t.sz, at, t.load, t.store);
        asm!(self.ops ; pop rcx ; pop rax);
        if t.flags {
            asm!(self.ops ; popfq);
        }
        asm!(self.ops ; jmp =>t.back ; gone: ; pop rcx ; pop rax);
        if t.flags {
            asm!(self.ops ; popfq);
        }
        asm!(self.ops ; jmp =>t.leave);
    }

    /// Before a store of `sz` in code that is in RAM: leaves if it changes the words from the next
    /// instruction to the block's end and the two after it, which the processor may have fetched
    /// already. Changes EFLAGS and `eax`, after it saved them.
    fn guard(&mut self, bytes: u32, addr: Addr) {
        if !self.block.in_ram {
            return;
        }
        self.save();
        let first = self.insn.next_pc().wrapping_sub(bytes - 1);
        let length = self.block.end_pc().wrapping_add(4).wrapping_sub(first);
        let leave = self.leave(Pending::None);
        match addr.index {
            None => {
                let addr = addr.disp as u32;
                if addr >= RAM_START && addr.wrapping_sub(first) & 0xFFFF < length {
                    asm!(self.ops ; jmp =>leave);
                }
                return;
            }
            Some((r, 0)) => self.lea(EAX, r, None, addr.disp.wrapping_sub(first as i32)),
            Some((r, _)) => self.lea(EAX, r, Some((r, 0)), addr.disp.wrapping_sub(first as i32)),
        }
        asm!(self.ops ; movzx eax, ax);
        align_fused(
            &mut self.ops,
            self.base,
            |ops| alu_imm(ops, Alu::Cmp, EAX, length as i32),
            |ops| asm!(ops ; jb =>leave),
        );
    }

    /// Moves the address registers as the instruction does.
    fn commit(&mut self) {
        for r in 0..8 {
            let by = std::mem::take(&mut self.moved[usize::from(r)]);
            self.move_an(r, by);
        }
    }

    fn move_an(&mut self, r: u8, by: i32) {
        if by == 0 {
            return;
        }
        match loc(an(r)) {
            Rm::Reg(host) => self.lea(host, host, None, by),
            at => {
                self.get(EAX, at);
                self.lea(EAX, EAX, None, by);
                self.mov(Size::L, at, EAX);
            }
        }
        let held = self.held[usize::from(r)].map(|v| v.wrapping_add_signed(by));
        self.set_held(r, self.is_even(r) && by & 1 == 0, held);
    }

    /// An operand to compute with: a register of the host that holds it in its low bits, `edx`
    /// if it was in memory, or an immediate.
    fn operand(&mut self, ea: Ea, sz: Size, word: &mut usize) -> Val {
        match ea {
            Ea::D(r) => self.register(r),
            Ea::A(r) => self.register(an(r)),
            Ea::Imm => Val::Imm(self.immediate(sz, word)),
            _ => {
                let addr = self.address(ea, sz, word);
                self.load(sz, EDX, addr);
                Val::Reg(EDX)
            }
        }
    }

    fn register(&mut self, r: u8) -> Val {
        match loc(r) {
            Rm::Reg(host) => Val::Reg(host),
            from => {
                self.get(EDX, from);
                Val::Reg(EDX)
            }
        }
    }

    fn immediate(&mut self, sz: Size, word: &mut usize) -> u32 {
        let words = &self.insn.words[*word..];
        let v = match sz {
            Size::B => u32::from(words[0]) & 0xFF,
            Size::W => u32::from(words[0]),
            Size::L => u32::from(words[0]) << 16 | u32::from(words[1]),
        };
        *word += Ea::Imm.words(sz) as usize;
        v
    }

    /// An operand to change, whose old value the code that follows gets from [`Place::rm`]. The
    /// pending flags are saved if they are still seen.
    fn change(&mut self, ea: Ea, sz: Size, word: &mut usize) -> Place {
        if let Ea::D(r) = ea {
            self.save();
            return Place::D(loc(r));
        }
        let addr = self.address(ea, sz, word);
        self.load(sz, EDX, addr);
        self.guard(sz.bytes(), addr);
        self.save();
        Place::Mem(addr)
    }

    /// Writes the changed operand, and moves the address registers. EFLAGS stays.
    fn changed(&mut self, place: Place, sz: Size) {
        if let Place::Mem(addr) = place {
            self.access(sz, addr, None, Some(Val::Reg(EDX)), true);
        }
        self.commit();
    }

    /// Writes a guest register, all of it. `even` tells whether the value is known to be, which
    /// matters for an address register.
    fn set(&mut self, r: u8, from: u8, even: bool) {
        self.mov(Size::L, loc(r), from);
        if r >= 8 {
            self.set_held(r - 8, even, None);
        }
    }

    // ---- instructions

    fn instruction(&mut self) {
        let mut word = 1;
        let insn = self.insn;
        match insn.op {
            Op::Move { sz, src, dst } => self.move_to(sz, src, dst),
            Op::Movea { sz, src, an: r } => {
                if let Ea::Imm = src {
                    let v = sz.extend(self.immediate(sz, &mut word));
                    self.mov_imm(loc(an(r)), v);
                    self.set_held(r, v & 1 == 0, Some(v));
                    return;
                }
                let v = self.operand(src, sz, &mut word);
                self.commit();
                let Val::Reg(from) = v else { unreachable!("it is no immediate") };
                let even = matches!(src, Ea::A(s) if self.is_even(s));
                if sz == Size::L {
                    let held = if let Ea::A(s) = src { self.held[usize::from(s)] } else { None };
                    self.set(an(r), from, even);
                    self.set_held(r, even, held);
                } else {
                    self.extend(EDX, Rm::Reg(from), sz, true);
                    self.set(an(r), EDX, even);
                }
            }
            Op::Moveq { dn } => {
                let v = Size::B.extend(u32::from(insn.words[0]));
                self.mov_imm(loc(dn), v);
                self.nz(Size::L, loc(dn));
            }
            Op::AluReg { op, sz, src, dn } => {
                let v = self.operand(src, sz, &mut word);
                self.commit();
                self.kill();
                self.alu(op, sz, loc(dn), v);
                self.after_alu(op);
            }
            Op::AluEa { op, sz, dn, dst } => {
                let place = self.change(dst, sz, &mut word);
                match (loc(dn), place.rm()) {
                    (Rm::Reg(s), to) => self.alu_reg(op, sz, to, s),
                    (from, Rm::Reg(to)) => {
                        self.rm(width(sz), &[digit(op) << 3 | 2 | u8::from(sz != Size::B)], to, from);
                    }
                    (from, to) => {
                        self.get(EDX, from);
                        self.alu_reg(op, sz, to, EDX);
                    }
                }
                self.changed(place, sz);
                self.after_alu(op);
            }
            Op::AluImm { op, sz, dst } => {
                let v = Val::Imm(self.immediate(sz, &mut word));
                if op == Alu::Cmp {
                    let to = self.read_place(dst, sz, &mut word);
                    self.commit();
                    self.kill();
                    self.alu(op, sz, to, v);
                } else {
                    let place = self.change(dst, sz, &mut word);
                    self.alu(op, sz, place.rm(), v);
                    self.changed(place, sz);
                }
                self.after_alu(op);
            }
            Op::Quick { op, n, dst: Ea::A(r), .. } => {
                self.move_an(r, if op == Alu::Add { i32::from(n) } else { -i32::from(n) });
            }
            Op::Quick { op, n, sz, dst } => {
                let place = self.change(dst, sz, &mut word);
                self.alu(op, sz, place.rm(), Val::Imm(n.into()));
                self.changed(place, sz);
                self.after_alu(op);
            }
            Op::AluAddr { op, sz, src, an: r } => self.alu_address(op, sz, src, r, &mut word),
            Op::Extended { op, sz, x, y, .. } => {
                let Val::Reg(s) = self.register(y) else { unreachable!("a register is no immediate") };
                self.save();
                self.carry_from_x();
                self.sized(sz, if op == Alu::Add { 0x10 } else { 0x18 }, s, loc(x));
                self.after_extended();
            }
            Op::Cmpm { sz, x, y } => {
                let from = self.address(Ea::Inc(y), sz, &mut word);
                self.load(sz, EDX, from);
                let to = self.address(Ea::Inc(x), sz, &mut word);
                asm!(self.ops ; mov eax, edx);
                self.load(sz, EDX, to);
                self.kill();
                self.alu_reg(Alu::Cmp, sz, Rm::Reg(EDX), EAX);
                self.flags(Pending::All);
                self.commit();
            }
            Op::Unary { op, sz, ea } => self.unary(op, sz, ea, &mut word),
            Op::Scc { cond, ea } => self.set_on(cond, ea, &mut word),
            Op::Dbcc { cond, dn } => self.count_down(cond, dn),
            Op::Bcc { cond: Cond::T } => self.exit(insn.target(), self.spent + insn.taken),
            Op::Bcc { cond } => {
                let label = self.ops.new_dynamic_label();
                self.jump_if(cond, label);
                let save = self.pending;
                self.cold.push(Cold::Exit { label, target: insn.target(), spent: self.spent + insn.taken, save });
            }
            Op::Bsr => self.call(insn.target(), false),
            Op::Jmp { ea } | Op::Jsr { ea } => {
                let link = matches!(insn.op, Op::Jsr { .. });
                match constant(ea, insn.pc.wrapping_add(2), &insn.words[1..]) {
                    Some(target) if link => self.call(target, true),
                    Some(target) => self.exit(target, self.spent + insn.cycles),
                    None => {
                        self.effective(EDX, ea);
                        self.jump_dynamic(link);
                    }
                }
            }
            Op::Rts => {
                let addr = self.address(Ea::Inc(7), Size::L, &mut word);
                self.load(Size::L, EDX, addr);
                self.jump_dynamic(false);
            }
            Op::Lea { ea, an: r } => {
                let off = |s: u8, by: i16| {
                    (
                        self.is_even(s) && by & 1 == 0,
                        self.held[usize::from(s)].map(|v| v.wrapping_add_signed(by.into())),
                    )
                };
                let (even, held) = match ea {
                    Ea::Ind(s) => off(s, 0),
                    Ea::Disp(s) => off(s, insn.words[1] as i16),
                    _ => {
                        let to = constant(ea, insn.pc.wrapping_add(2), &insn.words[1..]);
                        (to.is_some_and(|a| a & 1 == 0), to)
                    }
                };
                match loc(an(r)) {
                    // Not where the register is the base as well as what the index goes to.
                    Rm::Reg(host) if !matches!(ea, Ea::Index(_)) => self.effective(host, ea),
                    to => {
                        self.effective(EDX, ea);
                        self.mov(Size::L, to, EDX);
                    }
                }
                self.set_held(r, even, held);
            }
            Op::Pea { ea } => {
                self.effective(EDX, ea);
                self.push(Val::Reg(EDX));
                self.commit();
            }
            Op::Link { an: r } => {
                let Val::Reg(v) = self.register(an(r)) else { unreachable!("a register is no immediate") };
                self.push(Val::Reg(v));
                self.commit();
                let sp = HOST[15].expect("A7 has a register");
                self.mov(Size::L, loc(an(r)), sp);
                self.set_held(r, true, self.held[7]);
                self.move_an(7, i32::from(insn.words[1] as i16));
            }
            Op::Unlk { an: r } => {
                let addr = self.address(Ea::Ind(r), Size::L, &mut word);
                self.load(Size::L, EDX, addr);
                let sp = HOST[15].expect("A7 has a register");
                self.get(sp, loc(an(r)));
                self.lea(sp, sp, None, 4);
                self.set_held(7, true, self.held[usize::from(r)].map(|v| v.wrapping_add(4)));
                self.set(an(r), EDX, false);
            }
            Op::MovemStore { sz, ea } => self.movem(sz, ea, true),
            Op::MovemLoad { sz, ea } => self.movem(sz, ea, false),
            Op::Mul { signed, src, dn } => self.multiply(signed, src, dn, &mut word),
            Op::ShiftReg { op, left, sz, count: Count::Imm(n), dn } => self.shift(op, left, sz, n, dn),
            Op::ShiftReg { op, left, sz, count: Count::D(n), dn } => self.shift_by(op, left, sz, n, dn),
            Op::ShiftMem { op, left, ea } => {
                let place = self.change(ea, Size::W, &mut word);
                self.shift_imm(Size::W, shift_digit(op, left), place.rm(), 1);
                self.changed(place, Size::W);
                self.keep_x();
                self.flags(if op == Shift::As { Pending::All } else { Pending::NoV });
            }
            Op::Bit { op, dn, ea } => self.bit(op, dn, ea, &mut word),
            Op::Swap { dn } => {
                let from = loc(dn);
                match from {
                    Rm::Reg(host) => self.rorx(host, from, 16),
                    Rm::Mem { .. } => {
                        self.rorx(EDX, from, 16);
                        self.mov(Size::L, from, EDX);
                    }
                }
                self.nz(Size::L, from);
            }
            Op::Ext { sz, dn } => {
                let from = if sz == Size::L { Size::W } else { Size::B };
                self.extend(EDX, loc(dn), from, true);
                self.mov(sz, loc(dn), EDX);
                self.nz(sz, Rm::Reg(EDX));
            }
            Op::Exg { x, y } => {
                self.get(EAX, loc(x));
                self.get(EDX, loc(y));
                let even = |r: u8| r >= 8 && self.is_even(r - 8);
                let (a, b) = (even(x), even(y));
                self.set(x, EDX, b);
                self.set(y, EAX, a);
            }
            Op::MoveFromSr { ea } => {
                // Memory is read before it is written.
                let place = self.change(ea, Size::W, &mut word);
                self.status();
                match place {
                    Place::D(rm) => self.mov(Size::W, rm, EDX),
                    Place::Mem(_) => self.changed(place, Size::W),
                }
            }
            Op::MoveToCcr { ea } => {
                self.operand_to_edx(ea, &mut word);
                self.commit();
                self.kill();
                self.set_ccr();
            }
            Op::MoveToSr { ea } => {
                let v = self.operand_to_edx(ea, &mut word);
                self.save();
                self.same_mode(v.is_some_and(|v| v & (TRACE | SUPERVISOR) == SUPERVISOR));
                self.commit();
                self.set_status(v.is_none_or(|v| v & MASK < ALL_MASKED), Some(insn.next_pc()));
            }
            Op::ImmSr { op, sz } => {
                self.save();
                self.status();
                let n = u32::from(insn.words[1]);
                if sz == Size::B {
                    self.alu(op, Size::B, Rm::Reg(EDX), Val::Imm(n));
                    self.set_ccr();
                } else {
                    self.alu(op, Size::L, Rm::Reg(EDX), Val::Imm(n));
                    // Trace is off, and stays so where it is not switched on.
                    let (same_mode, lower) = match op {
                        Alu::And => (n & SUPERVISOR != 0, n & MASK != MASK),
                        Alu::Or => (n & TRACE == 0, false),
                        _ => (n & (TRACE | SUPERVISOR) == 0, n & MASK != 0),
                    };
                    self.same_mode(same_mode);
                    self.set_status(lower, Some(insn.next_pc()));
                }
            }
            Op::Rte => {
                let status = self.based(7, 0, Size::W);
                self.load(Size::W, EDX, status);
                self.save();
                self.same_mode(false);
                asm!(self.ops ; mov DWORD [BYTE r14 + off::SCRATCH], edx);
                let pc = self.based(7, 2, Size::L);
                self.load(Size::L, EDX, pc);
                self.find_target();
                asm!(self.ops
                    ; mov rcx, QWORD [BYTE rax + off::TARGET_ENTRY]
                    ; mov DWORD [BYTE r14 + off::PC], edx
                    ; mov edx, DWORD [BYTE r14 + off::SCRATCH]
                );
                self.moved[7] = 6;
                self.commit();
                self.set_status(true, None);
                self.spend(self.spent + insn.cycles);
                align_jump(&mut self.ops, self.base, 2);
                asm!(self.ops ; jmp rcx);
            }
            Op::Nop => {}
            op => unreachable!("{op:?} is left to the interpreter"),
        }
    }

    // ---- the status register

    /// `edx` = the status register. The flags are saved. Changes `eax`.
    fn status(&mut self) {
        // V is bit 1 there, X bit 4.
        asm!(self.ops
            ; mov edx, r12d
            ; shr edx, ZN_UP
            ; and edx, 0xC
            ; movzx eax, r12b
            ; lea edx, [rdx + 2 * rax]
            ; bt r12d, C_UP
            ; adc edx, [BYTE r14 + off::SYSTEM]
            ; mov eax, [BYTE r14 + off::X]
            ; shl eax, 4
            ; or edx, eax
        );
    }

    /// `edx` = an operand of a word, whose value this gives if it is in the instruction.
    fn operand_to_edx(&mut self, ea: Ea, word: &mut usize) -> Option<u32> {
        match self.operand(ea, Size::W, word) {
            Val::Reg(from) => {
                self.get(EDX, Rm::Reg(from));
                None
            }
            Val::Imm(v) => {
                self.mov_imm(Rm::Reg(EDX), v);
                Some(v)
            }
        }
    }

    /// Takes N, Z, V, C and X from the status register's lower byte in `edx`. Changes `eax`.
    fn set_ccr(&mut self) {
        if self.insn.x_seen {
            asm!(self.ops ; bt edx, 4 ; setc BYTE [BYTE r14 + off::X]);
        }
        if self.insn.flags_seen {
            asm!(self.ops
                ; mov r12d, edx
                ; and r12d, 0xC
                ; shl r12d, ZN_UP
                ; mov eax, edx
                ; and eax, 1
                ; shl eax, C_UP
                ; or r12d, eax
                ; bt edx, 1
                ; adc r12d, 0
            );
        }
    }

    /// Leaves an instruction that is to put `edx` into the status register to the interpreter if the
    /// program may not do that, which is an exception, or if the processor's mode changes by it:
    /// `same` if that does not. The flags are saved. Changes `eax`.
    fn same_mode(&mut self, same: bool) {
        let leave = self.leave(Pending::None);
        align_fused(
            &mut self.ops,
            self.base,
            |ops| asm!(ops ; test DWORD [BYTE r14 + off::SYSTEM], SUPERVISOR as i32),
            |ops| asm!(ops ; jz =>leave),
        );
        if !same {
            asm!(self.ops ; mov eax, edx ; and eax, (TRACE | SUPERVISOR) as i32);
            align_fused(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; cmp eax, SUPERVISOR as i32),
                |ops| asm!(ops ; jne =>leave),
            );
        }
    }

    /// Puts `edx` into the status register, which leaves the processor's mode as it is. If the mask
    /// may be `lower` then, leaves for an interrupt that it held back, before the instruction at `pc`
    /// or, with none, at the context's. Changes `eax`.
    fn set_status(&mut self, lower: bool, pc: Option<u32>) {
        // The interrupt puts them on the stack.
        (self.insn.flags_seen, self.insn.x_seen) = (true, true);
        self.set_ccr();
        asm!(self.ops
            ; mov eax, edx
            ; and eax, (SUPERVISOR | MASK) as i32
            ; mov DWORD [BYTE r14 + off::SYSTEM], eax
        );
        if lower {
            let label = self.ops.new_dynamic_label();
            asm!(self.ops ; and eax, MASK as i32);
            align_fused(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; cmp eax, DWORD [BYTE r14 + off::IRQ]),
                |ops| asm!(ops ; jb =>label),
            );
            self.cold.push(Cold::Interrupt { label, pc, spent: self.spent + self.insn.cycles });
        }
    }

    /// The flags of a value, with V and C 0.
    fn nz(&mut self, sz: Size, rm: Rm) {
        self.kill();
        if self.insn.flags_seen {
            self.test(sz, rm);
            self.flags(Pending::All);
        }
    }

    fn after_alu(&mut self, op: Alu) {
        if matches!(op, Alu::Add | Alu::Sub) {
            self.keep_x();
        }
        self.flags(Pending::All);
    }

    /// After an operation with X: Z stays 0 if it was.
    fn after_extended(&mut self) {
        self.keep_x();
        self.pending = Pending::None;
        if self.insn.flags_seen {
            asm!(self.ops
                ; lahf
                ; seto al
                ; or r12d, !F_Z
                ; and r12d, eax
            );
        }
    }

    /// An operand to look at only: a register's own place, or `edx` for memory.
    fn read_place(&mut self, ea: Ea, sz: Size, word: &mut usize) -> Rm {
        if let Ea::D(r) = ea {
            return loc(r);
        }
        let addr = self.address(ea, sz, word);
        self.load(sz, EDX, addr);
        Rm::Reg(EDX)
    }

    fn move_to(&mut self, sz: Size, src: Ea, dst: Ea) {
        let mut word = 1;
        if let Ea::D(r) = dst {
            let to = loc(r);
            match (to, src) {
                (_, Ea::Imm) => {
                    let v = self.immediate(sz, &mut word);
                    if sz == Size::L {
                        self.mov_imm(to, v);
                    } else {
                        asm!(self.ops ; mov edx, v as i32);
                        self.mov(sz, to, EDX);
                    }
                }
                (Rm::Reg(host), _) if src.memory() => {
                    let addr = self.address(src, sz, &mut word);
                    self.load(sz, host, addr);
                }
                _ => {
                    let Val::Reg(from) = self.operand(src, sz, &mut word) else { unreachable!("it is no immediate") };
                    self.mov(sz, to, from);
                }
            }
            self.commit();
            return self.nz(sz, to);
        }
        let from = match self.operand(src, sz, &mut word) {
            Val::Reg(r) => r,
            Val::Imm(v) => {
                asm!(self.ops ; mov edx, v as i32);
                EDX
            }
        };
        let addr = self.address(dst, sz, &mut word);
        self.guard(sz.bytes(), addr);
        self.access(sz, addr, None, Some(Val::Reg(from)), false);
        // Before the register that was the source moves.
        self.nz(sz, Rm::Reg(from));
        self.commit();
    }

    fn alu_address(&mut self, op: Alu, sz: Size, src: Ea, r: u8, word: &mut usize) {
        let mut v = self.operand(src, sz, word);
        self.commit();
        if sz == Size::W {
            v = match v {
                Val::Reg(from) => {
                    self.extend(EDX, Rm::Reg(from), Size::W, true);
                    Val::Reg(EDX)
                }
                Val::Imm(n) => Val::Imm(sz.extend(n)),
            };
        }
        let to = loc(an(r));
        if op == Alu::Cmp {
            self.kill();
            self.alu(op, Size::L, to, v);
            return self.flags(Pending::All);
        }
        match v {
            Val::Imm(n) => self.move_an(r, if op == Alu::Add { n as i32 } else { (n as i32).wrapping_neg() }),
            Val::Reg(from) => {
                // It leaves the flags alone.
                self.save();
                self.alu(op, Size::L, to, Val::Reg(from));
                self.set_held(r, false, None);
            }
        }
    }

    fn unary(&mut self, op: Unary, sz: Size, ea: Ea, word: &mut usize) {
        match op {
            Unary::Tst => {
                let at = self.read_place(ea, sz, word);
                self.commit();
                self.nz(sz, at);
            }
            Unary::Clr => {
                match ea {
                    Ea::D(r) if sz == Size::L => {
                        self.kill();
                        self.mov_imm(loc(r), 0);
                    }
                    Ea::D(r) => {
                        self.kill();
                        self.alu(Alu::And, sz, loc(r), Val::Imm(0));
                    }
                    _ => {
                        let addr = self.address(ea, sz, word);
                        self.guard(sz.bytes(), addr);
                        asm!(self.ops ; mov edx, 0);
                        self.access(sz, addr, None, Some(Val::Reg(EDX)), false);
                        self.commit();
                        self.kill();
                    }
                }
                if self.insn.flags_seen {
                    asm!(self.ops ; cmp eax, eax);
                    self.flags(Pending::All);
                }
            }
            Unary::Not => {
                let place = self.change(ea, sz, word);
                // NOT leaves the flags alone.
                self.alu(Alu::Eor, sz, place.rm(), Val::Imm(sz.mask()));
                self.changed(place, sz);
                self.flags(Pending::All);
            }
            Unary::Neg => {
                let place = self.change(ea, sz, word);
                self.sized(sz, 0xF6, 3, place.rm());
                self.changed(place, sz);
                self.keep_x();
                self.flags(Pending::All);
            }
            Unary::Negx => {
                let Ea::D(r) = ea else { unreachable!("in memory it is the interpreter's") };
                self.save();
                asm!(self.ops ; mov edx, 0);
                self.carry_from_x();
                self.rm(width(sz), &[0x1A | u8::from(sz != Size::B)], EDX, loc(r));
                self.mov(sz, loc(r), EDX);
                self.after_extended();
            }
        }
    }

    fn set_on(&mut self, cond: Cond, ea: Ea, word: &mut usize) {
        // Its value goes to `edx`, and nothing more is done with memory's.
        let addr = match ea {
            Ea::D(_) => None,
            _ => {
                let addr = self.address(ea, Size::B, word);
                self.guard(1, addr);
                Some(addr)
            }
        };
        match cond {
            Cond::T => asm!(self.ops ; mov edx, 0xFF),
            Cond::F => asm!(self.ops ; mov edx, 0),
            _ => {
                let cc = match self.host_condition(cond) {
                    Some(cc) => cc,
                    None => {
                        self.save();
                        self.saved_condition(cond)
                    }
                };
                self.rm(RM8, &[0x0F, 0x90 | cc], 0, Rm::Reg(EDX));
                self.save();
                asm!(self.ops ; movzx edx, dl ; neg edx);
            }
        }
        if let Some(addr) = addr {
            self.access(Size::B, addr, None, Some(Val::Reg(EDX)), false);
            return self.commit();
        }
        self.mov(Size::B, self.place_of(ea), EDX);
        if !matches!(cond, Cond::T | Cond::F) {
            // Two cycles more if it holds.
            self.lea(13, 13, Some((EDX, 1)), 0);
        }
    }

    /// The place of a data register.
    fn place_of(&self, ea: Ea) -> Rm {
        let Ea::D(r) = ea else { unreachable!("memory is written with a site") };
        loc(r)
    }

    fn count_down(&mut self, cond: Cond, dn: u8) {
        let insn = self.insn;
        let next = insn.next_pc();
        let met = self.ops.new_dynamic_label();
        match cond {
            Cond::T => return self.exit(next, self.spent + 12),
            Cond::F => self.save(),
            _ => {
                self.jump_if(cond, met);
                self.cold.push(Cold::Exit { label: met, target: next, spent: self.spent + 12, save: self.pending });
                self.save();
            }
        }
        self.alu(Alu::Sub, Size::W, loc(dn), Val::Imm(1));
        align_jump(&mut self.ops, self.base, 2);
        asm!(self.ops ; jb BYTE >over);
        self.exit(insn.target(), self.spent + insn.taken);
        asm!(self.ops ; over:);
        self.exit(next, self.spent + insn.cycles);
    }

    /// Pushes a long.
    fn push(&mut self, v: Val) {
        let mut word = 1;
        let addr = self.address(Ea::Dec(7), Size::L, &mut word);
        self.guard(4, addr);
        self.access(Size::L, addr, None, Some(v), false);
    }

    /// Leaves JSR to the interpreter if it pushes to the first word where it goes, which it
    /// has fetched before: to `target`, or else the address in `edx`. Changes `eax`.
    fn guard_target(&mut self, target: Option<u32>) {
        let sp = HOST[15].expect("A7 has a register");
        self.save();
        let leave = self.leave(Pending::None);
        match target {
            Some(target) if target & 0xFF_FFFF < RAM_START => return,
            Some(target) => self.lea(EAX, sp, None, (target as i32).wrapping_neg().wrapping_sub(1)),
            None => {
                self.lea(EAX, sp, None, -1);
                asm!(self.ops ; sub eax, edx);
            }
        }
        asm!(self.ops ; movzx eax, ax);
        align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp eax, 5), |ops| asm!(ops ; jb =>leave));
    }

    /// Goes to `target` after a push of where to come back; `jsr` rather than BSR.
    fn call(&mut self, target: u32, jsr: bool) {
        if jsr {
            self.guard_target(Some(target));
        }
        self.push(Val::Imm(self.insn.next_pc()));
        self.commit();
        self.exit(target, self.spent + self.insn.taken.max(self.insn.cycles));
    }

    /// `rax` = the slot of [`crate::ctx::Targets`] with the block at the address in `edx`; without
    /// one, leaves the instruction to the interpreter. The flags are saved. Changes `ecx`.
    fn find_target(&mut self) {
        let leave = self.leave(Pending::None);
        asm!(self.ops
            ; mov eax, edx
            ; shr eax, 1
            ; rorx ecx, edx, TARGET_BITS as i8 + 1
            ; xor eax, ecx
            ; and eax, (1 << TARGET_BITS) - 1
            ; shl eax, TARGET_SHIFT as i8
            ; add rax, QWORD [BYTE r14 + off::TARGETS]
        );
        align_fused(
            &mut self.ops,
            self.base,
            |ops| asm!(ops ; cmp DWORD [BYTE rax + off::TARGET_PC], edx),
            |ops| asm!(ops ; jne =>leave),
        );
    }

    /// Goes to the address in `edx`, if there is a block, after a push of where to come back for
    /// `link`.
    fn jump_dynamic(&mut self, link: bool) {
        self.save();
        if link {
            self.guard_target(None);
        }
        self.find_target();
        if link {
            asm!(self.ops ; mov rdx, QWORD [BYTE rax + off::TARGET_ENTRY]);
            // An address on the stack takes `ecx` and `eax` at most.
            self.push(Val::Imm(self.insn.next_pc()));
        }
        self.commit();
        self.spend(self.spent + self.insn.cycles);
        if link {
            align_jump(&mut self.ops, self.base, 2);
            asm!(self.ops ; jmp rdx);
        } else {
            align_jump(&mut self.ops, self.base, 3);
            asm!(self.ops ; jmp QWORD [BYTE rax + off::TARGET_ENTRY]);
        }
    }

    fn multiply(&mut self, signed: bool, src: Ea, dn: u8, word: &mut usize) {
        let v = self.operand(src, Size::W, word);
        self.commit();
        self.kill();
        match v {
            Val::Imm(n) => asm!(self.ops ; mov edx, if signed { Size::W.extend(n) } else { n } as i32),
            Val::Reg(r) => self.extend(EDX, Rm::Reg(r), Size::W, signed),
        }
        // Two cycles for each bit that the core counts.
        if signed {
            asm!(self.ops ; lea eax, [rdx + rdx] ; xor eax, edx ; movzx eax, ax ; popcnt eax, eax);
        } else {
            asm!(self.ops ; popcnt eax, edx);
        }
        asm!(self.ops ; add eax, eax ; sub r13d, eax);
        self.extend(EAX, loc(dn), Size::W, signed);
        asm!(self.ops ; imul eax, edx);
        self.mov(Size::L, loc(dn), EAX);
        self.nz(Size::L, Rm::Reg(EAX));
    }

    /// A shift of a data register by `n`, less than its bits.
    fn shift(&mut self, op: Shift, left: bool, sz: Size, n: u8, dn: u8) {
        let to = loc(dn);
        let digit = shift_digit(op, left);
        self.kill();
        match op {
            Shift::Ro => {
                self.shift_imm(sz, digit, to, n);
                if self.insn.flags_seen {
                    asm!(self.ops ; setc cl);
                    self.test(sz, to);
                    self.flags_with_carry(false);
                }
            }
            Shift::Rox => {
                self.carry_from_x();
                self.shift_imm(sz, digit, to, n);
                asm!(self.ops ; setc cl ; mov BYTE [BYTE r14 + off::X], cl);
                if self.insn.flags_seen {
                    self.test(sz, to);
                    self.flags_with_carry(false);
                }
            }
            Shift::As if left && n > 1 && self.insn.flags_seen => {
                // V: the bits that go through the sign's place are not all the same.
                self.extend(EDX, to, sz, true);
                asm!(self.ops
                    ; sar edx, (8 * sz.bytes() - 1) as i8 - n as i8
                    ; inc edx
                    ; cmp edx, 1
                    ; seta ch
                );
                self.shift_imm(sz, digit, to, n);
                asm!(self.ops ; setc cl);
                if self.insn.x_seen {
                    asm!(self.ops ; mov BYTE [BYTE r14 + off::X], cl);
                }
                self.flags_with_carry(true);
            }
            _ => {
                self.shift_imm(sz, digit, to, n);
                self.keep_x();
                self.flags(if op == Shift::As && left { Pending::All } else { Pending::NoV });
            }
        }
    }

    /// A shift of a data register by another, whose number of bits is left to the interpreter
    /// if it is more than 31.
    fn shift_by(&mut self, op: Shift, left: bool, sz: Size, count: u8, dn: u8) {
        let to = loc(dn);
        let bits = 8 * sz.bytes() as i8;
        self.save();
        let leave = self.leave(Pending::None);
        self.get(ECX, loc(count));
        asm!(self.ops ; and ecx, 63);
        align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp ecx, 31), |ops| asm!(ops ; ja =>leave));
        align_fused_short(&mut self.ops, self.base, |ops| asm!(ops ; test ecx, ecx), |ops| asm!(ops ; jz BYTE >zero));
        asm!(self.ops ; lea eax, [rcx + rcx] ; sub r13d, eax);
        let v = op == Shift::As && left;
        match (op, left) {
            (Shift::Ro, _) => {
                self.get(EDX, to);
                self.sized(sz, 0xD2, shift_digit(op, left), Rm::Reg(EDX));
                asm!(self.ops ; bt edx, if left { 0 } else { bits - 1 } ; setc cl);
            }
            (_, true) => {
                self.extend(EDX, to, sz, v);
                if v {
                    asm!(self.ops ; movsxd rdx, edx);
                }
                asm!(self.ops ; shlx rdx, rdx, rcx ; bt rdx, bits ; setc cl);
                if v {
                    match sz {
                        Size::B => asm!(self.ops ; movsx rax, dl),
                        Size::W => asm!(self.ops ; movsx rax, dx),
                        Size::L => asm!(self.ops ; movsxd rax, edx),
                    }
                    asm!(self.ops ; cmp rax, rdx ; setne ch);
                }
            }
            (_, false) => {
                self.extend(EDX, to, sz, op == Shift::As);
                if op == Shift::As {
                    asm!(self.ops ; movsxd rdx, edx ; add rdx, rdx ; sarx rdx, rdx, rcx);
                } else {
                    asm!(self.ops ; add rdx, rdx ; shrx rdx, rdx, rcx);
                }
                asm!(self.ops ; shr rdx, 1 ; setc cl);
            }
        }
        self.mov(sz, to, EDX);
        if self.insn.x_seen && op != Shift::Ro {
            asm!(self.ops ; mov BYTE [BYTE r14 + off::X], cl);
        }
        if self.insn.flags_seen {
            self.test(sz, Rm::Reg(EDX));
            self.flags_with_carry(v);
            asm!(self.ops ; jmp BYTE >done ; zero:);
            self.test(sz, to);
            self.save_these(Pending::NoV);
            asm!(self.ops ; done:);
        } else {
            asm!(self.ops ; zero:);
        }
    }

    fn bit(&mut self, op: BitOp, dn: Option<u8>, ea: Ea, word: &mut usize) {
        let digit = match op {
            BitOp::Tst => 4,
            BitOp::Set => 5,
            BitOp::Clr => 6,
            BitOp::Chg => 7,
        };
        let number = u32::from(self.insn.words[1]);
        if dn.is_none() {
            *word += 1;
        }
        let place = if op == BitOp::Tst && ea.memory() {
            let addr = self.address(ea, Size::B, word);
            self.load(Size::B, EDX, addr);
            self.save();
            self.commit();
            None
        } else {
            Some(self.change(ea, Size::B, word))
        };
        let to = place.map_or(Rm::Reg(EDX), Place::rm);
        let (sz, mask) = if ea.memory() { (Size::B, 7) } else { (Size::L, 31) };
        match dn {
            None => {
                self.rm(0, &[0x0F, 0xBA], digit, to);
                self.ops.push(number as u8 & mask);
            }
            Some(n) => {
                self.get(EAX, loc(n));
                if sz == Size::L && op != BitOp::Tst {
                    // Two cycles more in the upper half.
                    asm!(self.ops ; mov ecx, eax ; and ecx, 16 ; shr ecx, 3 ; sub r13d, ecx);
                } else if sz == Size::B {
                    asm!(self.ops ; and eax, 7);
                }
                let opcode = [0x0F, 0x83 | digit << 3];
                match to {
                    Rm::Reg(_) => self.rm(0, &opcode, EAX, to),
                    _ => {
                        // In memory the number would go beyond the register's bits.
                        self.get(EDX, to);
                        self.rm(0, &opcode, EAX, Rm::Reg(EDX));
                        if op != BitOp::Tst {
                            self.mov(Size::L, to, EDX);
                        }
                    }
                }
            }
        }
        if op != BitOp::Tst
            && let Some(place) = place
        {
            self.changed(place, sz);
        }
        self.flags(Pending::BitC);
    }

    /// MOVEM: looks at the pages of all of it first, and then moves without sites.
    fn movem(&mut self, sz: Size, ea: Ea, store: bool) {
        let list = self.insn.words[1];
        let list = if matches!(ea, Ea::Dec(_)) { list.reverse_bits() } else { list };
        let bytes = sz.bytes() as i32;
        let length = bytes * list.count_ones() as i32;
        self.save();
        // The first address to `ecx`.
        let (at, ext) = (self.insn.pc.wrapping_add(4), self.insn.words[2]);
        match ea {
            Ea::Ind(r) | Ea::Inc(r) => self.get(ECX, loc(an(r))),
            Ea::Dec(r) | Ea::Disp(r) => {
                let by = if matches!(ea, Ea::Dec(_)) { -length } else { i32::from(ext as i16) };
                self.get(ECX, loc(an(r)));
                self.lea(ECX, ECX, None, by);
            }
            Ea::Index(_) | Ea::PcIndex => self.indexed(ECX, ea, at, ext),
            _ => {
                let addr = constant(ea, at, &self.insn.words[2..]).expect("what is left has its address in it");
                asm!(self.ops ; mov ecx, addr as i32);
            }
        }
        let leave = self.leave(Pending::None);
        let total = if store { length } else { length + 2 };
        if total != 0 {
            let attr = if store { ATTR_WRITE } else { ATTR_READ } as i8;
            asm!(self.ops ; and ecx, 0xFF_FFFF);
            align_fused(&mut self.ops, self.base, |ops| asm!(ops ; test cl, 1), |ops| asm!(ops ; jnz =>leave));
            asm!(self.ops ; mov eax, ecx ; shr eax, PAGE_SHIFT as i8 ; add rax, QWORD [BYTE r14 + off::ATTRS]);
            align_fused(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; test BYTE [rax], attr),
                |ops| asm!(ops ; jz =>leave),
            );
            asm!(self.ops ; lea eax, [rcx + total - 1]);
            align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp eax, 0xFF_FFFF), |ops| asm!(ops ; ja =>leave));
            asm!(self.ops ; shr eax, PAGE_SHIFT as i8 ; add rax, QWORD [BYTE r14 + off::ATTRS]);
            align_fused(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; test BYTE [rax], attr),
                |ops| asm!(ops ; jz =>leave),
            );
            if store {
                self.guard(length as u32, Addr { index: Some((ECX, 0)), disp: 0, proves: None, taken: None });
            }
        }
        let mut disp = 0;
        for r in (0..16).filter(|r| list >> r & 1 != 0) {
            let at = Rm::Mem { base: BASE, index: Some((ECX, 0)), disp };
            disp += bytes;
            if store {
                let Val::Reg(from) = self.register(r) else { unreachable!("a register is no immediate") };
                self.reach(0, sz, at, None, Some(Val::Reg(from)));
                continue;
            }
            // (An)+ leaves its own register after the last access.
            if ea == Ea::Inc(r.wrapping_sub(8)) {
                continue;
            }
            match (sz, loc(r)) {
                (Size::L, Rm::Reg(host)) => self.reach(0, sz, at, Some(host), None),
                (_, to) => {
                    self.reach(0, sz, at, Some(EDX), None);
                    if sz == Size::W {
                        self.extend(EDX, Rm::Reg(EDX), Size::W, true);
                    }
                    self.mov(Size::L, to, EDX);
                }
            }
            if r >= 8 {
                self.set_held(r - 8, false, None);
            }
        }
        match ea {
            Ea::Dec(r) => self.move_an(r, -length),
            Ea::Inc(r) => self.move_an(r, length),
            _ => {}
        }
    }

    // ---- the block's start

    /// The start of an instruction in a block that stops before each: all that it, and what comes
    /// after a stop, may look at is where the entries expect it, and the event is still ahead. Code in
    /// RAM is entered at the `first` alone, where it is compared.
    fn start(&mut self, first: bool) {
        self.save();
        self.even = 0;
        (self.insn.flags_seen, self.insn.x_seen) = (true, true);
        let (pc, spent) = (self.insn.pc, self.spent);
        if first || !self.block.in_ram {
            let start = if first { 0 } else { self.ops.offset().0 as u32 };
            self.out.starts.push(Start { pc, start, spent });
        }
        self.stop(pc, 0);
    }

    /// Stops before the instruction at `pc`, the next one, whose flags are saved, if the next event comes
    /// before the instruction that is `lead` cycles later.
    fn stop(&mut self, pc: u32, lead: u32) {
        let (label, again, spent) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label(), self.spent);
        let least = (spent + lead) as i32;
        asm!(self.ops ; =>again);
        align_fused(&mut self.ops, self.base, |ops| alu_imm(ops, Alu::Cmp, LEFT, least), |ops| asm!(ops ; jle =>label));
        self.cold.push(Cold::Stop { label, again, pc, spent });
    }

    /// Whether the block may run up to its last instruction before the next event.
    fn enter(&mut self, budget: DynamicLabel) {
        let lead = self.block.lead as i32;
        align_fused(&mut self.ops, self.base, |ops| alu_imm(ops, Alu::Cmp, LEFT, lead), |ops| asm!(ops ; jle =>budget));
    }

    /// Whether the block's code is what it was, if it is in RAM.
    fn compare(&mut self, modified: DynamicLabel) {
        if !self.block.in_ram {
            return;
        }
        // The words as they are in memory, and a mask of what to compare of each.
        let words: Vec<(u16, u16)> = self
            .block
            .insns
            .iter()
            .flat_map(|insn| {
                (0..insn.count as usize).map(|i| {
                    let mask = if insn.varying >> i & 1 != 0 { 0 } else { 0xFFFF };
                    (insn.words[i].to_be(), mask)
                })
            })
            .collect();
        let mut at = (self.block.pc & 0xFF_FFFF) as i32;
        let mut rest = &words[..];
        while !rest.is_empty() {
            if let Some((four, more)) = rest.split_first_chunk::<4>() {
                let all = |part: fn(&(u16, u16)) -> u16| four.iter().rev().fold(0, |v, w| v << 16 | i64::from(part(w)));
                let (value, mask) = (all(|w| w.0 & w.1), all(|w| w.1));
                match mask {
                    0 => {}
                    -1 => {
                        asm!(self.ops ; mov rax, QWORD value);
                        align_fused(
                            &mut self.ops,
                            self.base,
                            |ops| asm!(ops ; cmp QWORD [r15 + at], rax),
                            |ops| asm!(ops ; jne =>modified),
                        );
                    }
                    _ => {
                        asm!(self.ops ; mov rax, QWORD mask ; and rax, QWORD [r15 + at] ; mov rcx, QWORD value);
                        align_fused(
                            &mut self.ops,
                            self.base,
                            |ops| asm!(ops ; cmp rax, rcx),
                            |ops| asm!(ops ; jne =>modified),
                        );
                    }
                }
                (at, rest) = (at + 8, more);
            } else {
                let (&(word, mask), more) = rest.split_first().expect("a word");
                if mask != 0 {
                    asm!(self.ops ; movzx eax, WORD [r15 + at]);
                    align_fused(
                        &mut self.ops,
                        self.base,
                        |ops| asm!(ops ; cmp eax, i32::from(word)),
                        |ops| asm!(ops ; jne =>modified),
                    );
                }
                (at, rest) = (at + 2, more);
            }
        }
    }
}

/// The number of an operation in x86 opcodes.
fn digit(op: Alu) -> u8 {
    match op {
        Alu::Add => 0,
        Alu::Or => 1,
        Alu::And => 4,
        Alu::Sub => 5,
        Alu::Eor => 6,
        Alu::Cmp => 7,
    }
}

fn shift_digit(op: Shift, left: bool) -> u8 {
    match (op, left) {
        (Shift::Ro, true) => 0,
        (Shift::Ro, false) => 1,
        (Shift::Rox, true) => 2,
        (Shift::Rox, false) => 3,
        (_, true) => 4,
        (Shift::Ls, false) => 5,
        (Shift::As, false) => 7,
    }
}

/// The routines that the blocks share.
#[derive(Debug)]
pub struct Globals {
    pub code: Vec<u8>,
    /// Offset of `extern "sysv64" fn(*mut JitCtx, entry)`.
    pub enter: usize,
    pub env: Env,
}

/// Emits at host address `base` the entry routine, which loads the guest's registers and jumps to
/// a block, and those of [`Env`]. `device` is the function that [`Env::device`] calls, an `extern
/// "sysv64" fn(*mut JitCtx, addr: u32, value: u32) -> u64` that gives a [`DECLINED`] or what was read,
/// and `events` that of [`Env::events`], an `extern "sysv64" fn(*mut JitCtx, pc: u32) -> u32` that
/// gives why the code is to leave, or [`ExitReason::Next`].
pub fn emit_globals(base: usize, device: usize, events: usize) -> Globals {
    let mut ops = Assembler::new();
    let mapped = || (0..16u8).filter_map(|r| HOST[usize::from(r)].map(|host| (off::D + 4 * r as i8, host)));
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
        ; mov rax, rsi
        ; mov r15, QWORD [BYTE r14 + off::FASTMEM]
        ; mov r13d, DWORD [BYTE r14 + off::LEFT]
        ; mov r12d, DWORD [BYTE r14 + off::FLAGS]
    );
    for (at, host) in mapped() {
        asm!(ops ; mov Rd(host), DWORD [BYTE r14 + at]);
    }
    align_jump(&mut ops, base, 2);
    asm!(ops ; jmp rax);
    let mut env = Env::default();
    let out = ops.new_dynamic_label();
    use ExitReason::{Budget, Event, Interpret, Modified, Next};
    for reason in [Next, Interpret, Budget, Modified, Event] {
        ops.align(16, 0xCC);
        env.exits[reason as usize] = base + ops.offset().0;
        asm!(ops ; mov DWORD [BYTE r14 + off::REASON], reason as i32 ; jmp =>out);
    }
    ops.align(16, 0xCC);
    asm!(ops ; =>out ; mov DWORD [BYTE r14 + off::PC], ecx);
    for (at, host) in mapped() {
        asm!(ops ; mov DWORD [BYTE r14 + at], Rd(host));
    }
    asm!(ops
        ; mov DWORD [BYTE r14 + off::LEFT], r13d
        ; mov DWORD [BYTE r14 + off::FLAGS], r12d
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
        ; ret
    );
    for (write, attr) in [ATTR_READ, ATTR_WRITE].into_iter().enumerate() {
        for sz in [Size::B, Size::W, Size::L] {
            ops.align(16, 0xCC);
            env.checks[write][sz as usize] = base + ops.offset().0;
            if sz != Size::B {
                asm!(ops ; test cl, 1 ; jnz BYTE >fail);
            }
            asm!(ops
                ; and ecx, 0xFF_FFFF
                ; mov eax, ecx
                ; shr eax, PAGE_SHIFT as i8
                ; add rax, QWORD [BYTE r14 + off::ATTRS]
                ; test BYTE [rax], attr as i8
                ; jz BYTE >fail
            );
            if sz == Size::L {
                asm!(ops
                    ; lea eax, [rcx + 2]
                    ; cmp eax, 0xFF_FFFF
                    ; ja BYTE >fail
                    ; shr eax, PAGE_SHIFT as i8
                    ; add rax, QWORD [BYTE r14 + off::ATTRS]
                    ; test BYTE [rax], attr as i8
                    ; jz BYTE >fail
                );
            }
            // The test cleared the carry.
            asm!(ops ; ret ; fail: ; stc ; ret);
        }
    }
    // Calls a function with the context, `ecx` and `edx`. Keeps `kept`, whose push has the stack
    // aligned, and the guest's registers, some of which the function may change.
    let call = |ops: &mut Assembler, function: usize, kept: u8| {
        let guest = || mapped().filter(|(_, host)| matches!(host, 6..=11));
        for (at, host) in guest() {
            asm!(ops ; mov DWORD [BYTE r14 + at], Rd(host));
        }
        asm!(ops
            ; push Rq(kept)
            ; mov DWORD [BYTE r14 + off::LEFT], r13d
            ; mov rdi, r14
            ; mov esi, ecx
            ; mov rax, QWORD function as i64
            ; call rax
            ; pop Rq(kept)
            ; mov r13d, DWORD [BYTE r14 + off::LEFT]
        );
        for (at, host) in guest() {
            asm!(ops ; mov Rd(host), DWORD [BYTE r14 + at]);
        }
    };
    ops.align(16, 0xCC);
    env.device = base + ops.offset().0;
    // The code may still take the flags of the value written.
    call(&mut ops, device, EDX);
    asm!(ops ; bt rax, DECLINED as i8 ; ret);
    ops.align(16, 0xCC);
    env.events = base + ops.offset().0;
    let near = ops.new_dynamic_label();
    asm!(ops ; test r13d, r13d ; jg =>near);
    call(&mut ops, events, ECX);
    // To leave, past the address to come back to.
    asm!(ops
        ; test eax, eax
        ; jnz BYTE >leave
        ; ret
        ; =>near
        ; mov eax, Budget as i32
        ; leave:
        ; add rsp, 8
        ; mov DWORD [BYTE r14 + off::REASON], eax
        ; jmp =>out
    );
    Globals { code: ops.finalize(), enter, env }
}
