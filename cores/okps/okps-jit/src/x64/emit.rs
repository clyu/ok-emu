//! Compiles blocks to x86-64.
//!
//! Registers while compiled code runs:
//!
//! | Host             | Holds                                                               |
//! |------------------|---------------------------------------------------------------------|
//! | `r15`            | host address of guest address 0 (fastmem)                           |
//! | `r14`            | the console, [`BIAS`] past its registers, which stay where they are |
//! | `rbx`            | the clock, without the cycles that the code knows ([`Gen::pend`])   |
//! | `rbp`            | when RAM has taken the last store ([`Board::stored`])               |
//! | see [`HOSTS`]    | the guest's registers that a block uses, as it goes ([`Regs`])      |
//! | `eax`, `ecx`, `edx` | scratch                                                          |
//!
//! The upper halves of the host's registers are 0 where they hold a guest's register, so that an
//! address is `r15` plus one of them and the displacement.
//!
//! Between blocks the guest's registers are in the console, as they are between a block and the
//! interpreter: a block loads what it needs, and stores what it changed as it ends. What is known as
//! the block is compiled, such as the address that LUI starts to make, has no code of its own.
//!
//! A block looks once, as it is entered, whether its last instruction starts before the next event,
//! and does not begin otherwise. One that so often did not is compiled a second time, with a look
//! before each instruction ([`emit_block`]'s `stops`), and goes on in that code then. There, events happen
//! between two instructions ([`Env::event`]), and the block goes on after most of them.
//!
//! At each line of the instruction cache that a block comes to, it looks whether the cache has it,
//! and has the line filled if not. A line that the cache has but not as RAM does now is the
//! interpreter's.
//!
//! An access is a plain load or store (a *site*) that takes RAM's time. One that finds no memory
//! there, or RAM that has code, faults, and goes to its thunk from then on, which looks at the address:
//! the scratchpad and RAM are reached there and then, everything else by the bus
//! ([`Env::read`], [`Env::write`]). A fault takes some 4 µs: a site that, by what the registers and the
//! memories have as its block is compiled ([`Gen::held`]), goes to something but RAM goes to its thunk
//! from the start, and the repetitions of RAM that sites go to by that are mapped before the block runs
//! ([`Emitted::repetitions`]). One that goes to the scratchpad by that is no site: the block looks at the
//! address and does it itself ([`Gen::scratchpad`]), and only goes to the thunk for another.
//!
//! The bus may bring the next event nearer, or an interrupt, or change code: then the block ends
//! after the instruction. What it does not do, an access that is an exception, and what overflows is
//! left to the interpreter with nothing of the instruction done.
//!
//! What the interpreter waits for, RAM taking stores, a product, a command of the GTE, takes a
//! comparison, which is left out where the time that has passed since shows that it is over
//! ([`Gen::stored`] and those after it).

#![allow(clippy::useless_conversion, reason = "dynasm converts the numbers of registers")]

use std::mem::offset_of;

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler, align_fused, align_fused_short, align_jump};
use okps_core::arena::{GRANULE_SHIFT, PAGE_SHIFT, RAM_SIZE, RAM_SPAN};
use okps_core::bus::{
    Board, InstructionCache, RAM_FILL, RAM_READ_WAIT, RAM_WRITE, RAM_WRITE_LEAD, RAM_WRITE_NEXT, STALE,
};
use okps_core::cpu::exec::{DIVIDE_CYCLES, multiply_cycles};
use okps_core::cpu::{Cop0, Cpu, DELAY, sr};
use okps_core::gte::{self, Gte};
use okps_core::sched::Scheduler;
use okps_core::system::PlayStation;

use super::spin::{NOWHERE, Spin, Spins};
use super::{DECLINED, ExitReason, INFO_NEED, INFO_SIGNED, Key, TARGET_MASK};
use crate::frontend::{Alu, Block, Cond, End, Insn, MAX_INSNS, Op, Operand, Part, Shift};

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

const EAX: u8 = 0;
const ECX: u8 = 1;
const EDX: u8 = 2;
const RBX: u8 = 3;
const RBP: u8 = 5;
const CPU: u8 = 14;
const BASE: u8 = 15;
/// The host's registers for the guest's. The first two stay as they are across calls.
const HOSTS: [u8; 8] = [12, 13, 6, 7, 8, 9, 10, 11];
/// Those that a function may change.
const VOLATILE: [u8; 6] = [6, 7, 8, 9, 10, 11];

/// How far `r14` is into the console from its registers, so that 8 bits reach all of them.
const BIAS: i32 = 128;

/// Offsets from `r14`: those of 8 bits are for a displacement of a byte, which `asm!` takes only as `BYTE r14 +`.
mod off {
    use super::*;

    const fn cpu(field: usize) -> i32 {
        field as i32 - BIAS
    }
    const fn near(field: usize) -> i8 {
        let offset = cpu(field);
        assert!(offset == offset as i8 as i32, "a field that compiled code uses, out of a byte's reach");
        offset as i8
    }
    const fn board(field: usize) -> i32 {
        (offset_of!(PlayStation, bus) + field) as i32 - CONSOLE
    }

    /// Of `r14` in the console.
    pub const CONSOLE: i32 = offset_of!(PlayStation, cpu) as i32 + BIAS;
    pub const R: i32 = cpu(offset_of!(Cpu, r));
    pub const HI: i8 = near(offset_of!(Cpu, hi));
    pub const LO: i8 = near(offset_of!(Cpu, lo));
    pub const PC: i8 = near(offset_of!(Cpu, pc));
    pub const NEXT_PC: i8 = near(offset_of!(Cpu, next_pc));
    pub const DELAY: i8 = near(offset_of!(Cpu, delay));
    pub const LOAD: i8 = near(offset_of!(Cpu, load));
    pub const LOAD_VALUE: i8 = near(offset_of!(Cpu, load_value));
    pub const SR: i8 = near(offset_of!(Cpu, cop0) + offset_of!(Cop0, sr));
    pub const PRODUCT_READY: i8 = near(offset_of!(Cpu, product_ready));
    pub const GTE_READY: i8 = near(offset_of!(Cpu, gte_ready));
    pub const GTE: i32 = cpu(offset_of!(Cpu, gte));
    pub const GTE_DATA: i32 = GTE + offset_of!(Gte, data) as i32;
    pub const GTE_CONTROL: i32 = GTE + offset_of!(Gte, control) as i32;
    pub const CLOCK: i32 = board(offset_of!(Board, clock));
    pub const STORED: i32 = board(offset_of!(Board, stored));
    pub const DEADLINE: i32 = board(offset_of!(Board, sched) + Scheduler::DEADLINE_OFFSET);
    pub const TAGS: i32 = board(offset_of!(Board, cache) + offset_of!(InstructionCache, tags));
    pub const WORDS: i32 = board(offset_of!(Board, cache) + offset_of!(InstructionCache, words));
}

/// What compiled code has on the stack, by offsets from `rsp`, each a displacement of a byte.
mod frame {
    /// Room for the clock.
    pub const CLOCK: i8 = 0;
    /// The home of [`super::DECIDED`].
    pub const DECIDED: i8 = 8;
    /// Why the code leaves.
    pub const REASON: i8 = 16;
    /// The pointers of [`super::Pointers`], in their order.
    pub const POINTERS: i8 = 24;
    pub const RAM: i8 = POINTERS;
    pub const SCRATCHPAD: i8 = POINTERS + 8;
    pub const CODE: i8 = POINTERS + 16;
    pub const TARGETS: i8 = POINTERS + 24;
    pub const WAITS: i8 = POINTERS + 32;
    /// A multiple of 16, with which the calls of functions find the stack as they need it.
    pub const SIZE: i8 = POINTERS + 40;
    const _: () = assert!(SIZE % 16 == 0);
}

/// Offsets from [`Pointers::waits`].
mod spins {
    use super::super::Waits;
    use super::*;

    const fn of(field: usize) -> i32 {
        (offset_of!(Waits, spins) + field) as i32
    }

    pub const PC: i32 = of(offset_of!(Spins, pc));
    pub const INSNS: i32 = of(offset_of!(Spins, insns));
    pub const STEP: i32 = of(offset_of!(Spins, step));
    pub const COUNT: i32 = of(offset_of!(Spins, count));
    /// That of the loop which read last.
    pub const LAST: i32 = of(Spins::LAST);
}

/// What a run of compiled code is given.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct Pointers {
    /// RAM where it is always writable,
    pub ram: *mut u8,
    pub scratchpad: *mut u8,
    /// [`okps_core::arena::Arena::code_ptr`],
    pub code: *const u64,
    /// the blocks that jumps through a register go to ([`super::Targets`]),
    pub targets: *const super::Target,
    /// and what is known of the loops in which the program waits.
    pub waits: *mut super::Waits,
}

/// The addresses that compiled blocks jump to or call ([`emit_globals`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Env {
    /// Where each [`ExitReason`] leaves; what comes after is set.
    pub exits: [usize; ExitReason::COUNT],
    /// The same for the reason that the frame has.
    pub out: usize,
    /// What [`super::Targets`] have for an instruction of the interpreter's, in place of a block: leaves
    /// for it to run, with its address in `eax`.
    pub interpret: usize,
    /// Reads the address in `ecx`, as `eax` says ([`INFO_NEED`] and those before it): what was read
    /// in `eax`, and if there is more to do, not 0 and flags for that in `edx`.
    pub read: usize,
    /// The same in a loop that does nothing else, told to [`Spins`]; `rdx` is [`Pointers::waits`].
    pub read_again: usize,
    /// Writes `edx` there in the same way,
    pub write: usize,
    /// or the bytes of SWL or, with [`INFO_SIGNED`], SWR.
    pub write_side: usize,
    /// Makes the address in `ecx` the host's of RAM, or sets the carry if that is not plain RAM to
    /// write to. Changes `eax`.
    pub plain: usize,
    /// Fill the line of the cache from the physical address in `ecx` on, that of the word of the line that
    /// this is the number of, if the time in `eax` allows it ([`fill_time`]). The zero flag is clear if the
    /// code is to leave, for the reason that the frame has then.
    pub fill: [usize; 4],
    /// Has the events happen that are due before the instruction whose address is in `ecx`, in a delay slot
    /// if `eax` is not 0; `rdx` is [`Pointers::waits`]. Gives 0 in `eax`, or why the code is to leave.
    pub event: usize,
    /// Has the GTE run the command in `ecx`,
    pub command: usize,
    /// give the register whose number that is in `eax`,
    pub gte_read: usize,
    /// or take `edx` in it.
    pub gte_write: usize,
}

/// An exit that may be linked: the offset of its jump's rel32, and where it leads.
#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub rel32: usize,
    pub target: Key,
}

/// A compiled block, and buffers that serve one after the other.
#[derive(Debug, Default)]
pub struct Emitted {
    pub code: Vec<u8>,
    /// The offsets of the sites and of their thunks.
    pub sites: Vec<(usize, usize)>,
    pub links: Vec<Link>,
    /// Addresses that sites go to in repetitions of RAM, for [`okps_core::arena::Arena::open`].
    pub repetitions: Vec<u32>,
    /// Where an event is too near for the block: the offsets of the rel32 of the jump that is taken then,
    /// which may be made to go to the code that stops for it, and of the code that leaves, where it goes
    /// until then. One that stops has none.
    pub near: (usize, usize),
    ops: Assembler,
    points: Vec<Point>,
    cold: Vec<Cold>,
}

/// No register.
const NONE: u8 = 0xFF;
/// What the last instruction read, on its way to its register,
const LOADED: u8 = 32;
/// and where a jump goes, or not 0 if a branch is taken, where the instruction in its delay slot
/// changes what that depends on. They have places in [`Regs`] like registers.
const DECIDED: u8 = 33;
const SLOTS: usize = 34;

/// Where the guest's registers are.
#[derive(Debug, Clone)]
struct Regs {
    /// The index in [`HOSTS`] of the register that has it, or [`NONE`].
    host: [u8; SLOTS],
    /// The guest's register that each of [`HOSTS`] has.
    guest: [u8; HOSTS.len()],
    /// Those whose value is known, in `value`. No register of the host has them.
    known: u64,
    value: [u32; SLOTS],
    /// Those that are otherwise in memory.
    dirty: u64,
}

impl Regs {
    fn new() -> Self {
        // Register 0.
        Self { host: [NONE; SLOTS], guest: [NONE; HOSTS.len()], known: 1, value: [0; SLOTS], dirty: 0 }
    }

    fn is_known(&self, g: u8) -> bool {
        self.known >> g & 1 != 0
    }

    /// The register of the host that has `g`.
    fn at(&self, g: u8) -> Option<u8> {
        let h = self.host[usize::from(g)];
        (h != NONE).then(|| HOSTS[usize::from(h)])
    }

    fn unmap(&mut self, g: u8) {
        let h = std::mem::replace(&mut self.host[usize::from(g)], NONE);
        if h != NONE {
            self.guest[usize::from(h)] = NONE;
        }
    }

    /// Nothing is left of `g`.
    fn drop(&mut self, g: u8) {
        self.unmap(g);
        self.known &= !(1 << g);
        self.dirty &= !(1 << g);
    }
}

/// Where a register is in memory.
fn home(g: u8) -> Rm {
    match g {
        LOADED => ctx(off::LOAD_VALUE.into()),
        DECIDED => Rm::Mem { base: 4, index: None, disp: frame::DECIDED.into() },
        _ => ctx(off::R + 4 * i32::from(g)),
    }
}

/// Where an operand of an x86 instruction is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rm {
    Reg(u8),
    Mem { base: u8, index: Option<u8>, disp: i32 },
}

const fn ctx(disp: i32) -> Rm {
    Rm::Mem { base: CPU, index: None, disp }
}

/// A value to compute with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    Reg(u8),
    Imm(u32),
}

/// The address of an access.
#[derive(Debug, Clone, Copy)]
enum Addr {
    At(u32),
    /// A register of the host, and what to add to it.
    Reg(u8, i32),
}

/// What an address belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Memory {
    /// RAM or a repetition of it, at this offset.
    Ram(u32),
    Scratchpad(u32),
    Other,
}

fn memory(addr: u32) -> Memory {
    let phys = addr & 0x1FFF_FFFF;
    if matches!(addr >> 29, 0 | 4 | 5) && phys < RAM_SPAN as u32 {
        Memory::Ram(phys & (RAM_SIZE as u32 - 1))
    } else if addr & 0x7FFF_FC00 == 0x1F80_0000 {
        Memory::Scratchpad(addr & 0x3FF)
    } else {
        Memory::Other
    }
}

/// Where the code goes after a delay slot.
#[derive(Debug, Clone, Copy)]
enum Decision {
    To(u32),
    /// To the address in the register, which may be [`DECIDED`].
    Register(u8),
    /// To `to` if the condition is true, else to `other`.
    If {
        cond: Cond,
        s: u8,
        t: u8,
        to: u32,
        other: u32,
    },
}

/// What a comparison found out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    Always,
    Never,
    /// The host's condition.
    If(u8),
}

/// Which instruction comes next.
#[derive(Debug, Clone, Copy)]
enum Place {
    At(u32),
    /// The one at the address, in the delay slot of a jump.
    Slot(u32, Decision),
    /// Where that jump goes.
    After(Decision),
}

/// All that code needs to know to leave a block between two instructions.
#[derive(Debug, Clone)]
struct Point {
    regs: Regs,
    /// [`Gen::pend`] and [`Gen::loading`].
    pend: i32,
    loading: u8,
    place: Place,
}

/// Code that follows the block's.
#[derive(Debug)]
enum Cold {
    /// Leaves at a point, for `reason` or for that in the frame.
    Leave {
        label: DynamicLabel,
        point: usize,
        reason: Option<ExitReason>,
    },
    /// Goes to the block at `to`.
    Exit {
        label: DynamicLabel,
        point: usize,
        to: u32,
    },
    /// Has the events happen that are due before an instruction.
    Event {
        label: DynamicLabel,
        back: DynamicLabel,
        point: usize,
    },
    /// Has the cache's line from the instruction on filled, the `n`th of the block.
    Fill {
        label: DynamicLabel,
        back: DynamicLabel,
        /// Leaves, for the reason in the frame.
        left: DynamicLabel,
        n: usize,
        phys: u32,
        /// [`Gen::pend`] there, and the cycles that this may take.
        pend: i32,
        cycles: u32,
    },
    Access(Access),
}

impl Cold {
    /// How many kinds there are by how often they run.
    const RANKS: u8 = 3;

    /// Which of these it is, the most frequent first. What runs now and then takes the processor longest to
    /// fetch, so that it lies next to the block, and what is only there in case behind all of that: two thirds
    /// of the code would otherwise lie in between.
    fn rank(&self) -> u8 {
        match self {
            Self::Fill { .. } | Self::Exit { .. } => 0,
            // Without a site, each such access goes there.
            Self::Access(a) if a.sites[0].is_none() && !a.scratchpad => 0,
            Self::Event { .. } => 1,
            Self::Leave { .. } | Self::Access(_) => 2,
        }
    }
}

/// An access, whose thunk does it if a site cannot.
#[derive(Debug)]
struct Access {
    label: DynamicLabel,
    /// Where the block goes on after the sites, whose time it then takes to pass,
    timed: DynamicLabel,
    /// and after that.
    back: DynamicLabel,
    /// The offsets of the sites.
    sites: [Option<usize>; 2],
    /// The block does it itself where it goes to the scratchpad ([`Gen::scratchpad`]). The thunk then lets the
    /// time of one of RAM pass, not the block.
    scratchpad: bool,
    /// Before the instruction, the `n`th of the block, and after it.
    before: usize,
    after: usize,
    n: usize,
    addr: Addr,
    part: Part,
    what: What,
    /// [`Gen::pend`] as the access happens, and at `back`.
    pend: [i32; 2],
}

#[derive(Debug, Clone, Copy)]
enum What {
    /// To the register of the host `to`. `whole`: that is all of the instruction, which otherwise
    /// goes on at `back` with it.
    Load { to: u8, signed: bool, whole: bool },
    /// `gte`: after having waited for the GTE, which is this far behind at most. `stored`: [`Gen::stored`]
    /// before it.
    Store { value: Val, gte: u32, stored: u32 },
}

/// Prefixes and kinds of operands ([`rm`]).
const P66: u8 = 1;
/// The operand in the ModRM byte's `reg` is a byte, or that in its `rm`.
const REG8: u8 = 2;
const RM8: u8 = 4;
/// The instruction has 5 bytes or more, for the fault handler.
const SITE: u8 = 8;

/// An instruction with a ModRM byte: `flags` as [`P66`] and the others, `reg` the register or the
/// digit of the opcode in the byte's `reg`.
fn rm(ops: &mut Assembler, flags: u8, opcode: &[u8], reg: u8, rm: Rm) {
    if flags & P66 != 0 {
        ops.push(0x66);
    }
    let mut rex = reg >> 3 << 2;
    let mut needed = flags & REG8 != 0 && (4..8).contains(&reg);
    match rm {
        Rm::Reg(r) => {
            rex |= r >> 3;
            needed |= flags & RM8 != 0 && (4..8).contains(&r);
        }
        Rm::Mem { base, index, .. } => rex |= base >> 3 | index.map_or(0, |i| i >> 3 << 1),
    }
    if rex != 0 || needed {
        ops.push(0x40 | rex);
    }
    ops.extend(opcode);
    let reg = (reg & 7) << 3;
    match rm {
        Rm::Reg(r) => ops.push(0xC0 | reg | r & 7),
        Rm::Mem { base, index, disp } => {
            let site = flags & SITE != 0;
            let none = disp == 0 && base & 7 != 5 && !site;
            let mode = if none {
                0
            } else if i8::try_from(disp).is_ok() && !(site && index.is_none()) {
                0x40
            } else {
                0x80
            };
            if index.is_some() || base & 7 == 4 {
                ops.push(mode | reg | 4);
                ops.push((index.unwrap_or(4) & 7) << 3 | base & 7);
            } else {
                ops.push(mode | reg | base & 7);
            }
            if mode == 0x40 {
                ops.push(disp as u8);
            } else if mode == 0x80 {
                ops.extend(disp.to_le_bytes());
            }
        }
    }
}

/// `to` op= `v`, for the operation that has the number `digit` in x86 opcodes.
fn alu(ops: &mut Assembler, digit: u8, to: Rm, v: Val) {
    match v {
        Val::Reg(r) => rm(ops, 0, &[digit << 3 | 1], r, to),
        Val::Imm(n) => {
            if let Ok(n) = i8::try_from(n as i32) {
                rm(ops, 0, &[0x83], digit, to);
                ops.push(n as u8);
            } else {
                rm(ops, 0, &[0x81], digit, to);
                ops.extend(n.to_le_bytes());
            }
        }
    }
}

const ADD: u8 = 0;
const OR: u8 = 1;
const AND: u8 = 4;
const SUB: u8 = 5;
const XOR: u8 = 6;
const CMP: u8 = 7;

/// The host's conditions, as numbered in its opcodes.
mod cc {
    pub const O: u8 = 0x0;
    pub const B: u8 = 0x2;
    pub const E: u8 = 0x4;
    pub const NE: u8 = 0x5;
    pub const A: u8 = 0x7;
    pub const S: u8 = 0x8;
    pub const NS: u8 = 0x9;
    pub const L: u8 = 0xC;
    pub const LE: u8 = 0xE;
    pub const G: u8 = 0xF;
}

fn mov(ops: &mut Assembler, to: u8, from: Val) {
    match from {
        Val::Reg(r) if r == to => {}
        Val::Reg(r) => rm(ops, 0, &[0x8B], to, Rm::Reg(r)),
        Val::Imm(v) => {
            if to >= 8 {
                ops.push(0x41);
            }
            ops.push(0xB8 | to & 7);
            ops.extend(v.to_le_bytes());
        }
    }
}

/// Stores the lower bytes of `v` that `part` has.
fn store(ops: &mut Assembler, flags: u8, part: Part, to: Rm, v: Val) {
    match (part, v) {
        (Part::Byte, Val::Reg(r)) => rm(ops, flags | REG8, &[0x88], r, to),
        (Part::Half, Val::Reg(r)) => rm(ops, flags | P66, &[0x89], r, to),
        (_, Val::Reg(r)) => rm(ops, flags, &[0x89], r, to),
        (Part::Byte, Val::Imm(v)) => {
            rm(ops, flags, &[0xC6], 0, to);
            ops.push(v as u8);
        }
        (Part::Half, Val::Imm(v)) => {
            rm(ops, flags | P66, &[0xC7], 0, to);
            ops.extend((v as u16).to_le_bytes());
        }
        (_, Val::Imm(v)) => {
            rm(ops, flags, &[0xC7], 0, to);
            ops.extend(v.to_le_bytes());
        }
    }
}

/// Loads the bytes that `part` has, extended.
fn load(ops: &mut Assembler, flags: u8, part: Part, signed: bool, to: u8, from: Rm) {
    match (part, signed) {
        (Part::Byte, false) => rm(ops, flags | RM8, &[0x0F, 0xB6], to, from),
        (Part::Byte, true) => rm(ops, flags | RM8, &[0x0F, 0xBE], to, from),
        (Part::Half, false) => rm(ops, flags, &[0x0F, 0xB7], to, from),
        (Part::Half, true) => rm(ops, flags, &[0x0F, 0xBF], to, from),
        _ => rm(ops, flags, &[0x8B], to, from),
    }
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
    align_jump(ops, base, 5);
    let next = base + ops.offset().0 + 5;
    ops.push(0xE8);
    ops.extend((target.wrapping_sub(next) as i32).to_le_bytes());
}

/// A jump that goes on behind it until its rel32 is another, whose offset this gives.
fn open_jump(ops: &mut Assembler, base: usize) -> usize {
    align_jump(ops, base, 5);
    ops.extend([0xE9, 0, 0, 0, 0]);
    ops.offset().0 - 4
}

fn jcc(ops: &mut Assembler, cc: u8, to: DynamicLabel) {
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

/// `to` = `from` + `n`, all of 64 bits, without a change of the flags, by a displacement of a byte if that
/// reaches: `asm!` takes four bytes for any that is not a literal. Both are of the first eight registers,
/// and `from` is not `rsp`.
fn lea(ops: &mut Assembler, to: u8, from: u8, n: i32) {
    debug_assert!(to < 8 && from < 8 && from != 4);
    if to == from && n == 0 {
        return;
    }
    let operands = to << 3 | from;
    if let Ok(n) = i8::try_from(n) {
        ops.extend(&[0x48, 0x8D, 0x40 | operands, n as u8]);
    } else {
        ops.extend(&[0x48, 0x8D, 0x80 | operands]);
        ops.extend(n.to_le_bytes());
    }
}

/// `rbx` += `n`, without a change of the flags.
fn spend(ops: &mut Assembler, n: i32) {
    lea(ops, RBX, RBX, n);
}

/// The most cycles that a command of the GTE is still under way as a block starts, that a product
/// is, and that RAM is behind with stores.
const GTE_MOST: u32 = 44;
const PRODUCT_MOST: u32 = DIVIDE_CYCLES as u32 + 1;
const STORED_MOST: u32 = RAM_WRITE_LEAD as u32;

struct Gen<'a> {
    ops: Assembler,
    /// The host address of the code.
    base: usize,
    env: &'a Env,
    block: &'a Block,
    out: &'a mut Emitted,
    stops: bool,
    regs: Regs,
    /// When each of [`HOSTS`] was used last,
    used: [u32; HOSTS.len()],
    uses: u32,
    /// and those that the instruction still needs.
    pinned: u8,
    /// The number of the instruction.
    n: usize,
    /// The cycles since what `rbx` says, and those as the instruction started.
    pend: i32,
    start: i32,
    /// The most cycles from the block's start to each instruction's.
    worst: [u32; MAX_INSNS + 1],
    /// How many cycles from now RAM will have taken all stores at most,
    stored: u32,
    /// the GTE will be done,
    gte: u32,
    /// and HI and LO will be there.
    product: u32,
    /// The register that gets [`LOADED`] once this instruction has its operands, or 0.
    loading: u8,
    /// The console has that too, as the block was entered with it.
    noted: bool,
    /// The jump in whose delay slot the instruction is.
    decision: Option<Decision>,
    /// How many of its lower bits each register is known to have 0.
    align: [u8; 32],
    /// The values that the registers and [`LOADED`] would have if the block ran as it is compiled, as far
    /// as they are known: only to guess where accesses go.
    held: [Option<u32>; SLOTS],
    /// The memories as the block is compiled, for the same.
    bus: &'a Board,
    /// The GTE was found usable.
    usable: bool,
    /// The block is a loop that waits for a device.
    spin: Option<Spin>,
}

/// Compiles `block`, whose code will be at the host address `base`, to be entered with a loaded
/// value on its way to the register `load` if that is not 0. With `stops`, it stops before the first
/// instruction that an event comes before; else it does not begin if one may come before its last.
pub fn emit_block(
    out: &mut Emitted,
    block: &Block,
    load: u8,
    stops: bool,
    base: usize,
    env: &Env,
    console: &PlayStation,
) {
    out.sites.clear();
    out.links.clear();
    out.repetitions.clear();
    out.points.clear();
    out.cold.clear();
    let mut held = [None; SLOTS];
    held[..32].copy_from_slice(&console.cpu.r.map(Some));
    held[usize::from(LOADED)] = Some(console.cpu.load_value);
    held[0] = Some(0);
    let mut g = Gen {
        ops: std::mem::take(&mut out.ops),
        base,
        env,
        block,
        out,
        stops,
        regs: Regs::new(),
        used: [0; HOSTS.len()],
        uses: 0,
        pinned: 0,
        n: 0,
        pend: 0,
        start: 0,
        worst: [0; MAX_INSNS + 1],
        stored: STORED_MOST,
        gte: GTE_MOST,
        product: PRODUCT_MOST,
        loading: load,
        noted: load != 0,
        decision: None,
        align: [0; 32],
        held,
        bus: &console.bus,
        usable: false,
        // The first iteration of one entered with a value on its way is not like the next.
        spin: if load == 0 { Spin::of(block) } else { None },
    };
    g.block();
    let Gen { mut ops, out, .. } = g;
    ops.finish(&mut out.code);
    out.ops = ops;
}

impl Gen<'_> {
    fn block(&mut self) {
        let block = self.block;
        let entry = (!self.stops).then(|| {
            let budget = self.ops.new_dynamic_label();
            asm!(self.ops ; lea rax, [rbx + 0x1000]);
            let worst = self.ops.offset().0 - 4;
            align_fused(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; cmp rax, [r14 + off::DEADLINE]),
                |ops| asm!(ops ; jae =>budget),
            );
            self.out.near.0 = self.ops.offset().0 - 4;
            (budget, worst, self.point(Place::At(block.pc)))
        });
        for (n, insn) in block.insns.iter().enumerate() {
            self.n = n;
            self.start = self.pend;
            if self.stops {
                self.stop(insn.pc);
            }
            if n == 0 || insn.pc & 0xF == 0 {
                self.line(insn.pc);
            }
            self.pinned = 0;
            self.pend += 1;
            self.spent(1);
            [self.stored, self.gte, self.product] =
                [self.stored, self.gte, self.product].map(|cycles| cycles.saturating_sub(1));
            let slot = self.decision.is_some();
            self.instruction(insn);
            if slot && let Some(decision) = self.decision.take() {
                if n + 1 == block.insns.len() && block.end == End::Jump {
                    self.finish(decision);
                } else {
                    self.side_exit(decision);
                }
                self.regs.drop(DECIDED);
            }
        }
        match block.end {
            End::Jump => {}
            End::Next(pc) => {
                let point = self.point(Place::At(pc));
                self.exit(point, pc);
            }
            End::Interpret(pc) => {
                let point = self.point(Place::At(pc));
                self.leave(point, Some(ExitReason::Interpret));
            }
        }
        if let Some((_, at, _)) = entry {
            self.ops.set_u32(at, self.worst[block.insns.len() - 1]);
        }
        let cold = std::mem::take(&mut self.out.cold);
        for rank in 0..Cold::RANKS {
            cold.iter().filter(|cold| cold.rank() == rank).for_each(|cold| self.cold(cold));
        }
        debug_assert!(self.out.cold.is_empty(), "it is all there before the first of it");
        self.out.cold = cold;
        if let Some((budget, _, point)) = entry {
            asm!(self.ops ; =>budget);
            self.out.near.1 = self.ops.offset().0;
            self.leave(point, Some(ExitReason::Budget));
        }
    }

    // ------------------------------------------------------------------ time

    /// The block may take `n` cycles more up to the next instruction.
    fn spent(&mut self, n: u32) {
        let next = self.n + 1;
        if self.worst[next] == 0 {
            self.worst[next] = self.worst[self.n];
        }
        self.worst[next] += n;
    }

    /// The most cycles from the start of the `n`th instruction to that of the last: how far the next
    /// event has to be away. 0 for a block that looks before each.
    fn rest(&self, n: usize) -> u32 {
        let last = self.block.insns.len() - 1;
        if self.stops || n > last { 0 } else { self.worst[last] - self.worst[n] }
    }

    /// Has the next event happen if it is due.
    fn stop(&mut self, pc: u32) {
        let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        lea(&mut self.ops, EAX, RBX, self.pend);
        align_fused(
            &mut self.ops,
            self.base,
            |ops| asm!(ops ; cmp rax, [r14 + off::DEADLINE]),
            |ops| asm!(ops ; jae =>label),
        );
        asm!(self.ops ; =>back);
        let point = self.point(self.before(pc));
        self.out.cold.push(Cold::Event { label, back, point });
    }

    /// Has the instruction cache have the line from the instruction at `pc` on.
    fn line(&mut self, pc: u32) {
        let phys = pc & 0x1FFF_FFFF;
        let tag = off::TAGS + 4 * (phys as i32 >> 4 & 0xFF);
        let words = 0xF << (phys >> 2 & 3) & 0xF;
        let expected = (phys & 0xFFFF_F000 | words) as i32;
        let (label, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        let jne = |ops: &mut Assembler| asm!(ops ; jne =>label);
        if words == 0xF {
            align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp DWORD [r14 + tag], expected), jne);
        } else {
            // The words before may be there or not.
            let mask = (0xFFFF_F000 | STALE | words) as i32;
            asm!(self.ops ; mov eax, [r14 + tag] ; and eax, mask);
            align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp eax, expected), jne);
        }
        asm!(self.ops ; =>back);
        let (point, left) = (self.point(self.before(pc)), self.ops.new_dynamic_label());
        let cycles = self.stored + RAM_FILL as u32;
        self.out.cold.push(Cold::Fill { label, back, left, n: self.n, phys, pend: self.pend, cycles });
        self.out.cold.push(Cold::Leave { label: left, point, reason: None });
    }

    /// Waits until RAM has taken all stores. Changes `ecx`.
    fn drain(&mut self) {
        if self.stored != 0 {
            lea(&mut self.ops, ECX, RBP, -self.pend);
            asm!(self.ops ; cmp rcx, rbx ; cmovg rbx, rcx);
            self.spent(self.stored);
        }
    }

    /// RAM was read. That the read may have been one of the scratchpad, which waits for nothing,
    /// leaves [`Gen::stored`] as it is.
    fn load_time(&mut self) {
        self.drain();
        self.pend += RAM_READ_WAIT as i32;
        self.spent(RAM_READ_WAIT as u32);
    }

    /// RAM was given a store, and is `stored` cycles behind with those before at most. Gives how far
    /// it is behind now, and how long the processor may have waited. Changes `ecx`.
    fn store_time(ops: &mut Assembler, stored: u32, pend: i32) -> (u32, u32) {
        let (behind, waited) = Self::store_behind(stored);
        let at = pend + RAM_WRITE as i32;
        if stored + RAM_WRITE_NEXT as u32 <= RAM_WRITE as u32 {
            lea(ops, RBP, RBX, at);
            return (behind, waited);
        }
        lea(ops, ECX, RBX, at);
        lea(ops, RBP, RBP, RAM_WRITE_NEXT as i32);
        asm!(ops ; cmp rbp, rcx ; cmovl rbp, rcx);
        if waited != 0 {
            lea(ops, ECX, RBP, -(RAM_WRITE_LEAD as i32) - pend);
            asm!(ops ; cmp rcx, rbx ; cmovg rbx, rcx);
        }
        (behind, waited)
    }

    /// What [`Gen::store_time`] gives.
    fn store_behind(stored: u32) -> (u32, u32) {
        let (behind, lead) = ((stored + RAM_WRITE_NEXT as u32).max(RAM_WRITE as u32), RAM_WRITE_LEAD as u32);
        (behind.min(lead), behind.saturating_sub(lead))
    }

    /// Does an access at `addr` where it lies in the scratchpad's 1 KiB from `base` on, by `access`, which is
    /// given its operand and changes no register but `ecx` and what it loads. Goes to `label` for any other.
    fn scratchpad(&mut self, addr: Addr, base: u32, label: DynamicLabel, access: impl FnOnce(&mut Assembler, Rm)) {
        let Addr::Reg(h, disp) = addr else { unreachable!("a known address needs no comparison") };
        rm(&mut self.ops, 0, &[0x8D], ECX, Rm::Mem { base: h, index: None, disp: disp.wrapping_sub(base as i32) });
        align_fused(&mut self.ops, self.base, |ops| asm!(ops ; cmp ecx, 0x3FF), |ops| asm!(ops ; ja =>label));
        asm!(self.ops ; add rcx, [BYTE rsp + frame::SCRATCHPAD]);
        access(&mut self.ops, Rm::Mem { base: ECX, index: None, disp: 0 });
    }

    /// Waits for the GTE, which is `gte` cycles from being done at most. Changes `ecx`.
    fn gte_time(ops: &mut Assembler, gte: u32, pend: i32) {
        if gte != 0 {
            asm!(ops ; mov rcx, [BYTE r14 + off::GTE_READY]);
            lea(ops, ECX, ECX, -pend);
            asm!(ops ; cmp rcx, rbx ; lea rcx, [rcx + 1] ; cmovg rbx, rcx);
        }
    }

    fn wait_for_gte(&mut self) {
        Self::gte_time(&mut self.ops, self.gte, self.pend);
        if self.gte != 0 {
            self.spent(self.gte + 1);
        }
        self.gte = 0;
    }

    fn wait_for_product(&mut self) {
        if self.product != 0 {
            asm!(self.ops ; mov rcx, [BYTE r14 + off::PRODUCT_READY]);
            lea(&mut self.ops, ECX, ECX, -self.pend);
            asm!(self.ops ; cmp rcx, rbx ; cmovg rbx, rcx);
            self.spent(self.product);
        }
        self.product = 0;
    }

    // ------------------------------------------------------------------ registers

    fn pin(&mut self, h: u8) {
        self.pinned |= 1 << h;
        self.uses += 1;
        self.used[usize::from(h)] = self.uses;
    }

    /// A register of the host, by its index, for something else than it has.
    fn free(&mut self) -> u8 {
        let mut best = NONE;
        for h in 0..HOSTS.len() as u8 {
            if self.pinned >> h & 1 != 0 {
                continue;
            }
            if self.regs.guest[usize::from(h)] == NONE {
                best = h;
                break;
            }
            if best == NONE || self.used[usize::from(h)] < self.used[usize::from(best)] {
                best = h;
            }
        }
        assert!(best != NONE, "an instruction needs few registers");
        let g = self.regs.guest[usize::from(best)];
        if g != NONE {
            if self.regs.dirty >> g & 1 != 0 {
                rm(&mut self.ops, 0, &[0x89], HOSTS[usize::from(best)], home(g));
                self.regs.dirty &= !(1 << g);
            }
            self.regs.unmap(g);
        }
        self.pin(best);
        best
    }

    /// A register of the host for a while, which has nothing of the guest's.
    fn temp(&mut self) -> u8 {
        HOSTS[usize::from(self.free())]
    }

    /// The value of the guest's register `g`, which stays where it is during the instruction.
    fn operand(&mut self, g: u8) -> Val {
        if self.regs.is_known(g) {
            return Val::Imm(self.regs.value[usize::from(g)]);
        }
        let h = self.regs.host[usize::from(g)];
        if h != NONE {
            self.pin(h);
            return Val::Reg(HOSTS[usize::from(h)]);
        }
        let h = self.free();
        rm(&mut self.ops, 0, &[0x8B], HOSTS[usize::from(h)], home(g));
        self.regs.host[usize::from(g)] = h;
        self.regs.guest[usize::from(h)] = g;
        Val::Reg(HOSTS[usize::from(h)])
    }

    /// The register of the host that `g` is to be computed in, which may have an operand: it has
    /// `g`'s new value from [`Gen::define`] on.
    fn dest(&mut self, g: u8) -> u8 {
        let h = self.regs.host[usize::from(g)];
        if h != NONE {
            self.pin(h);
            return HOSTS[usize::from(h)];
        }
        self.temp()
    }

    /// `g` is in the register `host` now, and nowhere else.
    fn define(&mut self, g: u8, host: u8) {
        self.regs.drop(g);
        let h = HOSTS.iter().position(|&h| h == host).expect("a register for the guest's") as u8;
        self.regs.host[usize::from(g)] = h;
        self.regs.guest[usize::from(h)] = g;
        self.regs.dirty |= 1 << g;
        self.held[usize::from(g)] = None;
        if g < 32 {
            self.align[usize::from(g)] = 0;
        }
    }

    fn define_known(&mut self, g: u8, v: u32) {
        if g == 0 {
            return;
        }
        self.regs.drop(g);
        self.regs.known |= 1 << g;
        self.regs.dirty |= 1 << g;
        self.regs.value[usize::from(g)] = v;
        self.held[usize::from(g)] = Some(v);
        if g < 32 {
            self.align[usize::from(g)] = v.trailing_zeros().min(2) as u8;
        }
    }

    /// Before the instruction's operands: what the last one loaded is in a register of the host, so
    /// that [`Gen::arrive`] does not change any.
    fn await_load(&mut self) {
        if self.loading != 0 {
            self.operand(LOADED);
        }
    }

    /// The instruction has its operands, and changes register `changed`, or none if 0: what the last
    /// one loaded comes to its register, unless it is that one.
    fn arrive(&mut self, changed: u8) {
        if self.loading == 0 {
            return;
        }
        let g = std::mem::take(&mut self.loading);
        if std::mem::take(&mut self.noted) {
            asm!(self.ops ; mov DWORD [BYTE r14 + off::LOAD], 0);
        }
        if g == changed {
            self.regs.drop(LOADED);
        } else if let Some(host) = self.regs.at(LOADED) {
            self.regs.drop(LOADED);
            self.define(g, host);
            self.held[usize::from(g)] = self.held[usize::from(LOADED)];
        } else {
            // Its value was known.
            let v = self.regs.value[usize::from(LOADED)];
            self.regs.drop(LOADED);
            self.define_known(g, v);
        }
    }

    // ------------------------------------------------------------------ leaving

    /// Where the instruction at `pc`, the next, is.
    fn before(&self, pc: u32) -> Place {
        self.decision.map_or(Place::At(pc), |d| Place::Slot(pc, d))
    }

    fn point(&mut self, place: Place) -> usize {
        self.point_at(place, self.pend)
    }

    fn point_at(&mut self, place: Place, pend: i32) -> usize {
        self.out.points.push(Point { regs: self.regs.clone(), pend, loading: self.loading, place });
        self.out.points.len() - 1
    }

    /// Before the instruction that is being compiled, which has only loaded its operands.
    fn undone(&mut self) -> usize {
        let place = self.before(self.block.insns[self.n].pc);
        self.point_at(place, self.start)
    }

    /// A label where the instruction is left to the interpreter.
    fn interpret(&mut self) -> DynamicLabel {
        let point = self.undone();
        let label = self.ops.new_dynamic_label();
        self.out.cold.push(Cold::Leave { label, point, reason: Some(ExitReason::Undone) });
        label
    }

    /// Leaves the instruction to the interpreter in any case. The code that follows never runs.
    fn give_up(&mut self) {
        let label = self.interpret();
        align_jump(&mut self.ops, self.base, 5);
        asm!(self.ops ; jmp =>label);
    }

    /// Has the console hold what changed at the point. Changes no register and no flags.
    fn write_back(&mut self, p: &Point) {
        let mut dirty = p.regs.dirty & !(1 << DECIDED);
        while dirty != 0 {
            let g = dirty.trailing_zeros() as u8;
            dirty &= dirty - 1;
            let v = match p.regs.at(g) {
                Some(h) => Val::Reg(h),
                None => Val::Imm(p.regs.value[usize::from(g)]),
            };
            store(&mut self.ops, 0, Part::Word, home(g), v);
        }
        if p.loading != 0 {
            asm!(self.ops ; mov DWORD [BYTE r14 + off::LOAD], p.loading.into());
        }
    }

    /// The value of `g` at a point: `scratch` has it if it is in memory.
    fn value_at(&mut self, regs: &Regs, g: u8, scratch: u8) -> Val {
        if regs.is_known(g) {
            Val::Imm(regs.value[usize::from(g)])
        } else if let Some(h) = regs.at(g) {
            Val::Reg(h)
        } else {
            rm(&mut self.ops, 0, &[0x8B], scratch, home(g));
            Val::Reg(scratch)
        }
    }

    /// Finds out whether a branch is taken. May change `eax` and `ecx`.
    fn compare(&mut self, regs: &Regs, cond: Cond, s: u8, t: u8) -> Found {
        match cond {
            Cond::Equal if s == t => return Found::Always,
            Cond::NotEqual if s == t => return Found::Never,
            _ => {}
        }
        let a = self.value_at(regs, s, EAX);
        let b = self.value_at(regs, t, ECX);
        let (Val::Reg(r), other, swapped) = (match (a, b) {
            (Val::Imm(a), Val::Imm(b)) => {
                let taken = match cond {
                    Cond::Equal => a == b,
                    Cond::NotEqual => a != b,
                    Cond::Negative => (a as i32) < 0,
                    Cond::NotNegative => a as i32 >= 0,
                    Cond::Positive => a as i32 > 0,
                    Cond::NotPositive => a as i32 <= 0,
                };
                return if taken { Found::Always } else { Found::Never };
            }
            (Val::Reg(_), _) => (a, b, false),
            (Val::Imm(_), Val::Reg(_)) => (b, a, true),
        }) else {
            unreachable!("one of them is in a register")
        };
        debug_assert!(!swapped || matches!(cond, Cond::Equal | Cond::NotEqual));
        if other == Val::Imm(0) {
            rm(&mut self.ops, 0, &[0x85], r, Rm::Reg(r));
        } else {
            alu(&mut self.ops, CMP, Rm::Reg(r), other);
        }
        Found::If(match cond {
            Cond::Equal => cc::E,
            Cond::NotEqual => cc::NE,
            Cond::Negative => cc::S,
            Cond::NotNegative => cc::NS,
            Cond::Positive => cc::G,
            Cond::NotPositive => cc::LE,
        })
    }

    /// Puts where `decision` leads into `edx` and, with `slot`, whether it is taken into `eax`. May
    /// change `ecx`.
    fn decide(&mut self, regs: &Regs, decision: Decision, slot: bool) {
        let taken = (DELAY + 1) as i32;
        match decision {
            Decision::To(to) => {
                mov(&mut self.ops, EDX, Val::Imm(to));
                if slot {
                    asm!(self.ops ; mov eax, taken);
                }
            }
            Decision::Register(g) => {
                let v = self.value_at(regs, g, EDX);
                mov(&mut self.ops, EDX, v);
                if slot {
                    asm!(self.ops ; mov eax, taken);
                }
            }
            Decision::If { cond, s, t, to, other } => match self.compare(regs, cond, s, t) {
                Found::Always => self.decide(regs, Decision::To(to), slot),
                Found::Never => {
                    mov(&mut self.ops, EDX, Val::Imm(other));
                    if slot {
                        asm!(self.ops ; mov eax, DELAY as i32);
                    }
                }
                Found::If(cc) => {
                    // Moves of constants leave the flags as they are.
                    mov(&mut self.ops, EDX, Val::Imm(other));
                    mov(&mut self.ops, ECX, Val::Imm(to));
                    rm(&mut self.ops, 0, &[0x0F, 0x40 | cc], EDX, Rm::Reg(ECX));
                    if slot {
                        rm(&mut self.ops, RM8, &[0x0F, 0x90 | cc], 0, Rm::Reg(EAX));
                        asm!(self.ops ; movzx eax, al ; add eax, DELAY as i32);
                    }
                }
            },
        }
    }

    /// Leaves compiled code at a point, for `reason` or for that in the frame.
    fn leave(&mut self, point: usize, reason: Option<ExitReason>) {
        let p = self.out.points[point].clone();
        self.write_back(&p);
        spend(&mut self.ops, p.pend);
        self.go(&p, reason);
    }

    /// The rest of [`Gen::leave`]: the console and `rbx` have all but the address.
    fn go(&mut self, p: &Point, reason: Option<ExitReason>) {
        match p.place {
            Place::At(pc) => asm!(self.ops ; mov DWORD [BYTE r14 + off::PC], pc as i32),
            Place::Slot(pc, decision) => {
                self.decide(&p.regs, decision, true);
                asm!(self.ops
                    ; mov DWORD [BYTE r14 + off::PC], pc as i32
                    ; mov [BYTE r14 + off::NEXT_PC], edx
                    ; mov [BYTE r14 + off::DELAY], eax
                );
            }
            Place::After(decision) => {
                self.decide(&p.regs, decision, false);
                asm!(self.ops ; mov [BYTE r14 + off::PC], edx);
            }
        }
        let to = reason.map_or(self.env.out, |r| self.env.exits[r as usize]);
        jump_to(&mut self.ops, self.base, to);
    }

    /// Goes to the block at `to` from a point.
    fn exit(&mut self, point: usize, to: u32) {
        let p = self.out.points[point].clone();
        self.write_back(&p);
        spend(&mut self.ops, p.pend);
        self.link(to, p.loading);
    }

    /// The jump of an exit, after which nothing is left to do.
    fn link(&mut self, to: u32, loading: u8) {
        let rel32 = open_jump(&mut self.ops, self.base);
        self.out.links.push(Link { rel32, target: Key::new(to, loading) });
        asm!(self.ops ; mov DWORD [BYTE r14 + off::PC], to as i32);
        jump_to(&mut self.ops, self.base, self.env.exits[ExitReason::Next as usize]);
    }

    /// The block ends, after a delay slot.
    fn finish(&mut self, decision: Decision) {
        let point = self.point(Place::After(decision));
        let p = self.out.points[point].clone();
        self.write_back(&p);
        spend(&mut self.ops, p.pend);
        match decision {
            Decision::To(to) => self.link(to, p.loading),
            Decision::Register(g) => {
                let v = self.value_at(&p.regs, g, EAX);
                mov(&mut self.ops, EAX, v);
                asm!(self.ops
                    ; mov ecx, eax
                    ; shr ecx, 12
                    ; xor ecx, eax
                    ; and ecx, TARGET_MASK as i32
                    ; mov rdx, [BYTE rsp + frame::TARGETS]
                    ; lea rcx, [rdx + 4 * rcx]
                );
                if p.loading != 0 {
                    let key = Key::new(0, p.loading).0 as i64;
                    asm!(self.ops ; mov rdx, QWORD key ; or rdx, rax);
                } else {
                    asm!(self.ops ; mov edx, eax);
                }
                align_fused_short(
                    &mut self.ops,
                    self.base,
                    |ops| asm!(ops ; cmp [rcx], rdx),
                    |ops| asm!(ops ; jne BYTE >unknown),
                );
                align_jump(&mut self.ops, self.base, 3);
                asm!(self.ops ; jmp QWORD [rcx + 8] ; unknown: ; mov [BYTE r14 + off::PC], eax);
                jump_to(&mut self.ops, self.base, self.env.exits[ExitReason::Jumped as usize]);
            }
            Decision::If { cond, s, t, to, other } => match self.compare(&p.regs, cond, s, t) {
                Found::Always => self.link(to, p.loading),
                Found::Never => self.link(other, p.loading),
                Found::If(cc) => {
                    align_jump(&mut self.ops, self.base, 2);
                    // The branch is one backward, which is mostly taken.
                    self.ops.jcc_short(cc ^ 1, "not");
                    self.link(to, p.loading);
                    asm!(self.ops ; not:);
                    self.link(other, p.loading);
                }
            },
        }
    }

    /// Leaves the block after a delay slot, if the branch is taken.
    fn side_exit(&mut self, decision: Decision) {
        let Decision::If { cond, s, t, to, .. } = decision else { unreachable!("only a branch is not the last") };
        let regs = self.regs.clone();
        let found = self.compare(&regs, cond, s, t);
        if found == Found::Never {
            return;
        }
        let label = self.ops.new_dynamic_label();
        if let Found::If(cc) = found {
            align_jump(&mut self.ops, self.base, 6);
            jcc(&mut self.ops, cc, label);
        } else {
            align_jump(&mut self.ops, self.base, 5);
            asm!(self.ops ; jmp =>label);
        }
        let point = self.point(Place::After(decision));
        self.out.cold.push(Cold::Exit { label, point, to });
    }

    fn cold(&mut self, cold: &Cold) {
        match cold {
            Cold::Leave { label, point, reason } => {
                asm!(self.ops ; =>*label);
                self.leave(*point, *reason);
            }
            Cold::Exit { label, point, to } => {
                asm!(self.ops ; =>*label);
                if self.spin.is_some() {
                    // What comes instead of the rest of the loop may take as long.
                    asm!(self.ops ; mov rax, [BYTE rsp + frame::WAITS] ; mov DWORD [rax + spins::LAST], NOWHERE as i32);
                }
                self.exit(*point, *to);
            }
            &Cold::Event { label, back, point } => {
                let p = self.out.points[point].clone();
                let (Place::At(pc) | Place::Slot(pc, _)) = p.place else { unreachable!("it is before an instruction") };
                let slot = i32::from(matches!(p.place, Place::Slot(..)));
                asm!(self.ops ; =>label);
                self.write_back(&p);
                spend(&mut self.ops, p.pend);
                asm!(self.ops ; mov ecx, pc as i32 ; mov eax, slot ; mov rdx, [BYTE rsp + frame::WAITS]);
                call_to(&mut self.ops, self.base, self.env.event);
                align_fused_short(
                    &mut self.ops,
                    self.base,
                    |ops| asm!(ops ; test eax, eax),
                    |ops| asm!(ops ; jnz BYTE >leaves),
                );
                spend(&mut self.ops, -p.pend);
                if p.loading != 0 {
                    asm!(self.ops ; mov DWORD [BYTE r14 + off::LOAD], 0);
                }
                align_jump(&mut self.ops, self.base, 5);
                asm!(self.ops ; jmp =>back ; leaves: ; mov [BYTE rsp + frame::REASON], eax);
                self.go(&p, None);
            }
            &Cold::Fill { label, back, left, n, phys, pend, cycles } => {
                let need = if self.stops { 0 } else { cycles + self.rest(n) };
                asm!(self.ops ; =>label ; mov ecx, phys as i32 ; mov eax, fill_time(need, pend) as i32);
                call_to(&mut self.ops, self.base, self.env.fill[phys as usize >> 2 & 3]);
                align_jump(&mut self.ops, self.base, 6);
                asm!(self.ops ; jz =>back);
                align_jump(&mut self.ops, self.base, 5);
                asm!(self.ops ; jmp =>left);
            }
            Cold::Access(a) => self.thunk(a),
        }
    }

    // ------------------------------------------------------------------ memory

    fn address(&mut self, base: u8, disp: i16) -> Addr {
        match self.operand(base) {
            Val::Imm(v) => Addr::At(v.wrapping_add(disp as u32)),
            Val::Reg(h) => Addr::Reg(h, disp.into()),
        }
    }

    /// The address in `ecx`.
    fn address_to_ecx(&mut self, addr: Addr) {
        match addr {
            Addr::At(v) => mov(&mut self.ops, ECX, Val::Imm(v)),
            Addr::Reg(h, 0) => mov(&mut self.ops, ECX, Val::Reg(h)),
            Addr::Reg(h, disp) => rm(&mut self.ops, 0, &[0x8D], ECX, Rm::Mem { base: h, index: None, disp }),
        }
    }

    /// Leaves an access at an address that is no multiple of its size to the interpreter; whether
    /// that is every time.
    fn check(&mut self, addr: Addr, base: u8, align: u32) -> bool {
        match addr {
            Addr::At(v) => {
                let odd = v & (align - 1) != 0;
                if odd {
                    self.give_up();
                }
                odd
            }
            Addr::Reg(h, disp) => {
                let bits = align.trailing_zeros() as u8;
                let multiple = disp as u32 & (align - 1) == 0;
                if bits == 0 || multiple && self.align[usize::from(base)] >= bits {
                    return false;
                }
                let label = self.interpret();
                let mask = (align - 1) as u8;
                let tested = if multiple {
                    self.align[usize::from(base)] = bits;
                    h
                } else {
                    self.address_to_ecx(addr);
                    ECX
                };
                align_fused(
                    &mut self.ops,
                    self.base,
                    |ops| {
                        rm(ops, RM8, &[0xF6], 0, Rm::Reg(tested));
                        ops.push(mask);
                    },
                    |ops| asm!(ops ; jnz =>label),
                );
                false
            }
        }
    }

    /// The address of an access: surely, or as far as [`Gen::held`] tells, before [`Gen::arrive`].
    fn likely(&self, addr: Addr, base: u8) -> Option<u32> {
        match addr {
            Addr::At(v) => Some(v),
            Addr::Reg(_, disp) => self.held[usize::from(base)].map(|v| v.wrapping_add(disp as u32)),
        }
    }

    /// What a load finds in memory now. A pointer that it loads mostly leads where it does the next times.
    /// The block's own stores before it are left out, and so are registers, which reading may change.
    fn found(&self, addr: u32, part: Part, signed: bool) -> Option<u32> {
        let word = match memory(addr) {
            Memory::Ram(at) => self.bus.ram_word(at),
            Memory::Scratchpad(at) => {
                let at = at as usize & !3;
                u32::from_le_bytes(self.bus.arena.scratchpad()[at..at + 4].try_into().expect("four bytes"))
            }
            Memory::Other => return None,
        };
        let v = word >> (8 * (addr & 3));
        match (part, signed) {
            (Part::Byte, false) => Some(v & 0xFF),
            (Part::Byte, true) => Some(v as i8 as u32),
            (Part::Half, false) => Some(v & 0xFFFF),
            (Part::Half, true) => Some(v as i16 as u32),
            (Part::Word, _) => Some(v),
            (Part::Left | Part::Right, _) => None,
        }
    }

    /// A site goes to `addr`, which is `likely` as [`Gen::likely`] has it and in RAM as far as that tells.
    fn note_repetition(&mut self, addr: Addr, likely: Option<u32>) {
        // An address that is known is made one of RAM itself.
        if let (Addr::Reg(..), Some(likely)) = (addr, likely)
            && likely & 0x1FFF_FFFF >= RAM_SIZE as u32
        {
            self.out.repetitions.push(likely);
        }
    }

    /// The operand of a site for `addr`, which is in RAM if it is known.
    fn fastmem(addr: Addr) -> Rm {
        match addr {
            Addr::At(v) => Rm::Mem { base: BASE, index: None, disp: (v & (RAM_SIZE as u32 - 1)) as i32 },
            Addr::Reg(h, disp) => Rm::Mem { base: BASE, index: Some(h), disp },
        }
    }

    /// Reads memory at `addr`, which is `likely` as [`Gen::likely`] has it, to the host's register `to`, and
    /// lets the time pass. `whole`: that is the instruction, but for [`Gen::define`]; `before` is before it.
    /// Gives the access, whose thunk needs to know how things are after the instruction.
    #[allow(clippy::too_many_arguments)]
    fn load(
        &mut self,
        addr: Addr,
        likely: Option<u32>,
        part: Part,
        signed: bool,
        to: u8,
        whole: bool,
        before: usize,
    ) -> Option<Access> {
        let guess = likely.map_or(Memory::Ram(0), memory);
        // RAM and the scratchpad have the whole word for LWL and LWR.
        let side = matches!(part, Part::Left | Part::Right);
        let known = matches!(addr, Addr::At(_));
        if known && let Memory::Ram(at) = guess {
            let at = if side { at & !3 } else { at };
            load(&mut self.ops, 0, part, signed, to, Rm::Mem { base: BASE, index: None, disp: at as i32 });
            self.load_time();
            self.stored = 0;
            return None;
        }
        if known && let Memory::Scratchpad(at) = guess {
            let at = if side { at & !3 } else { at };
            asm!(self.ops ; mov rcx, [BYTE rsp + frame::SCRATCHPAD]);
            load(&mut self.ops, 0, part, signed, to, Rm::Mem { base: ECX, index: None, disp: at as i32 });
            return None;
        }
        let [label, timed, back] = [(); 3].map(|()| self.ops.new_dynamic_label());
        let mut access = Access {
            label,
            timed,
            back,
            sites: [None; 2],
            scratchpad: false,
            before,
            after: before,
            n: self.n,
            addr,
            part,
            what: What::Load { to, signed, whole },
            pend: [self.pend; 2],
        };
        if let (Memory::Scratchpad(at), Some(likely), false) = (guess, likely, side) {
            access.scratchpad = true;
            self.scratchpad(addr, likely - at, label, |ops, at| load(ops, 0, part, signed, to, at));
            asm!(self.ops ; =>back);
            return Some(access);
        }
        if matches!(guess, Memory::Ram(_)) {
            self.note_repetition(addr, likely);
            let mut at = Self::fastmem(addr);
            if side {
                self.address_to_ecx(addr);
                asm!(self.ops ; and ecx, -4);
                at = Rm::Mem { base: BASE, index: Some(ECX), disp: 0 };
            }
            access.sites[0] = Some(self.ops.offset().0);
            load(&mut self.ops, SITE, part, signed, to, at);
        } else {
            align_jump(&mut self.ops, self.base, 5);
            asm!(self.ops ; jmp =>label);
        }
        asm!(self.ops ; =>timed);
        self.load_time();
        asm!(self.ops ; =>back);
        access.pend[1] = self.pend;
        Some(access)
    }

    /// Writes `value` at `addr`, which is `likely` as for [`Gen::load`], and lets the time pass. `side`: for SWL and
    /// SWR, a register of the host to work in. `gte`: after having waited for the GTE.
    #[allow(clippy::too_many_arguments)]
    fn store(
        &mut self,
        addr: Addr,
        likely: Option<u32>,
        part: Part,
        value: Val,
        side: Option<u8>,
        gte: bool,
        before: usize,
    ) {
        let guess = likely.map_or(Memory::Ram(0), memory);
        let known = matches!(addr, Addr::At(_));
        if known
            && side.is_none()
            && let Memory::Scratchpad(at) = guess
        {
            if gte {
                self.wait_for_gte();
            }
            asm!(self.ops ; mov rcx, [BYTE rsp + frame::SCRATCHPAD]);
            store(&mut self.ops, 0, part, Rm::Mem { base: ECX, index: None, disp: at as i32 }, value);
            return;
        }
        let [label, timed, back] = [(); 3].map(|()| self.ops.new_dynamic_label());
        let after = self.after();
        let mut access = Access {
            label,
            timed,
            back,
            sites: [None; 2],
            scratchpad: false,
            before,
            after,
            n: self.n,
            addr,
            part,
            what: What::Store { value, gte: if gte { self.gte } else { 0 }, stored: self.stored },
            pend: [self.pend; 2],
        };
        if let (Memory::Scratchpad(at), Some(likely), None) = (guess, likely, side) {
            access.scratchpad = true;
            self.scratchpad(addr, likely - at, label, |ops, at| store(ops, 0, part, at, value));
            if gte {
                self.wait_for_gte();
            }
            // It may have been one of RAM after all, which is never less behind then than before.
            let (stored, waited) = Self::store_behind(self.stored);
            self.stored = stored;
            self.spent(waited);
            asm!(self.ops ; =>back);
            self.out.cold.push(Cold::Access(access));
            return;
        }
        if !matches!(guess, Memory::Ram(_)) {
            align_jump(&mut self.ops, self.base, 5);
            asm!(self.ops ; jmp =>label);
        } else if let Some(temp) = side {
            self.note_repetition(addr, likely);
            access.sites = self.store_side(addr, part == Part::Right, value, temp);
        } else {
            self.note_repetition(addr, likely);
            access.sites[0] = Some(self.ops.offset().0);
            store(&mut self.ops, SITE, part, Self::fastmem(addr), value);
        }
        asm!(self.ops ; =>timed);
        if gte {
            self.wait_for_gte();
        }
        let (stored, waited) = Self::store_time(&mut self.ops, self.stored, self.pend);
        self.stored = stored;
        self.spent(waited);
        asm!(self.ops ; =>back);
        self.out.cold.push(Cold::Access(access));
    }

    /// Puts the bytes of `value` that SWL or, with `right`, SWR writes into the word around `addr` in
    /// RAM; the offsets of the sites.
    fn store_side(&mut self, addr: Addr, right: bool, value: Val, temp: u8) -> [Option<usize>; 2] {
        let word = Rm::Mem { base: BASE, index: Some(ECX), disp: 0 };
        self.address_to_ecx(addr);
        asm!(self.ops ; mov edx, ecx ; and ecx, -4 ; and edx, 3 ; shl edx, 3);
        let first = self.ops.offset().0;
        rm(&mut self.ops, SITE, &[0x8B], EAX, word);
        mov(&mut self.ops, temp, value);
        if right {
            asm!(self.ops ; shlx Rd(temp), Rd(temp), edx ; bzhi eax, eax, edx ; or eax, Rd(temp));
        } else {
            asm!(self.ops
                ; xor edx, 24
                ; shrx Rd(temp), Rd(temp), edx
                ; neg edx
                ; add edx, 32
                ; xor Rd(temp), eax
                ; bzhi Rd(temp), Rd(temp), edx
                ; xor eax, Rd(temp)
            );
        }
        let second = self.ops.offset().0;
        rm(&mut self.ops, SITE, &[0x89], EAX, word);
        [Some(first), Some(second)]
    }

    /// After the instruction, which changed all that it changes.
    fn after(&mut self) -> usize {
        let next = self.block.insns[self.n].pc.wrapping_add(4);
        self.point(self.decision.map_or(Place::At(next), Place::After))
    }

    /// Jumps, if `cc`, over the code that `over` compiles, which has no labels. `over` does nothing else, as it
    /// runs a second time if a jump of a byte does not reach over that.
    fn skip(&mut self, cc: u8, over: impl Fn(&mut Self)) {
        let at = self.ops.offset().0;
        self.ops.extend(&[0x70 | cc, 0]);
        over(self);
        if let Ok(rel) = i8::try_from(self.ops.offset().0 - at - 2) {
            self.ops.set_u8(at + 1, rel as u8);
            return;
        }
        self.ops.truncate(at);
        self.ops.extend(&[0x0F, 0x80 | cc, 0, 0, 0, 0]);
        over(self);
        self.ops.set_u32(at + 2, (self.ops.offset().0 - at - 6) as u32);
    }

    /// The code that does an access where its site cannot.
    fn thunk(&mut self, a: &Access) {
        let start = self.ops.offset().0;
        self.out.sites.extend(a.sites.iter().flatten().map(|&site| (site, start)));
        let [at, end] = a.pend;
        let need = self.rest(a.n + 1);
        let side = matches!(a.part, Part::Left | Part::Right);
        let known = matches!(a.addr, Addr::At(_));
        asm!(self.ops ; =>a.label);
        let declined = self.ops.new_dynamic_label();
        // The scratchpad.
        if !known && !a.scratchpad && !matches!((a.what, side), (What::Store { .. }, true)) {
            let within = if side { 0x3FC } else { 0x3FF };
            self.address_to_ecx(a.addr);
            asm!(self.ops ; mov eax, ecx ; and eax, 0x7FFF_FC00);
            align_fused_short(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; cmp eax, 0x1F80_0000),
                |ops| asm!(ops ; jne BYTE >elsewhere),
            );
            asm!(self.ops ; and ecx, within ; add rcx, [BYTE rsp + frame::SCRATCHPAD]);
            let at_rcx = Rm::Mem { base: ECX, index: None, disp: 0 };
            match a.what {
                What::Load { to, signed, .. } => load(&mut self.ops, 0, a.part, signed, to, at_rcx),
                What::Store { value, gte, .. } => {
                    store(&mut self.ops, 0, a.part, at_rcx, value);
                    Self::gte_time(&mut self.ops, gte, at);
                }
            }
            spend(&mut self.ops, at - end);
            align_jump(&mut self.ops, self.base, 5);
            asm!(self.ops ; jmp =>a.back ; elsewhere:);
        }
        let size = match a.part {
            Part::Byte => 1,
            Part::Half => 2,
            _ => 4,
        };
        let info = size | need << INFO_NEED;
        match a.what {
            // What comes next leaves it to the interpreter.
            What::Load { whole: false, .. } => {}
            What::Load { to, signed, .. } => {
                let spin = self.spin;
                let count = spin.filter(|spin| spin.count != 0).map(|spin| {
                    let regs = &self.out.points[a.after].regs;
                    debug_assert!(!regs.is_known(spin.count), "it differs in each iteration");
                    (home(spin.count), regs.at(spin.count))
                });
                if let Some(spin) = spin {
                    asm!(self.ops
                        ; mov rdx, [BYTE rsp + frame::WAITS]
                        ; mov DWORD [rdx + spins::PC], spin.pc as i32
                        ; mov DWORD [rdx + spins::INSNS], spin.insns as i32
                        ; mov DWORD [rdx + spins::STEP], spin.step as i32
                    );
                }
                if let Some((home, host)) = count {
                    let from = host.unwrap_or(ECX);
                    if host.is_none() {
                        load(&mut self.ops, 0, Part::Word, false, from, home);
                    }
                    let to = Rm::Mem { base: EDX, index: None, disp: spins::COUNT };
                    store(&mut self.ops, 0, Part::Word, to, Val::Reg(from));
                }
                self.address_to_ecx(a.addr);
                spend(&mut self.ops, at);
                asm!(self.ops ; mov eax, (info | (u32::from(signed) * INFO_SIGNED)) as i32);
                let read = if spin.is_some() { self.env.read_again } else { self.env.read };
                call_to(&mut self.ops, self.base, read);
                spend(&mut self.ops, -end);
                if let Some((home, host)) = count {
                    let to = host.unwrap_or(ECX);
                    asm!(self.ops ; mov rcx, [BYTE rsp + frame::WAITS]);
                    load(
                        &mut self.ops,
                        0,
                        Part::Word,
                        false,
                        to,
                        Rm::Mem { base: ECX, index: None, disp: spins::COUNT },
                    );
                    store(&mut self.ops, 0, Part::Word, home, Val::Reg(to));
                }
                align_jump(&mut self.ops, self.base, 2);
                asm!(self.ops ; jnz BYTE >flagged);
                mov(&mut self.ops, to, Val::Reg(EAX));
                align_jump(&mut self.ops, self.base, 5);
                asm!(self.ops ; jmp =>a.back ; flagged:);
                asm!(self.ops ; test edx, DECLINED as i32);
                self.skip(cc::NE, |g| {
                    mov(&mut g.ops, to, Val::Reg(EAX));
                    g.leave(a.after, Some(ExitReason::Event));
                });
            }
            What::Store { value, gte, stored } => {
                // RAM in a page that has code elsewhere.
                if !side {
                    self.address_to_ecx(a.addr);
                    call_to(&mut self.ops, self.base, self.env.plain);
                    align_jump(&mut self.ops, self.base, 2);
                    asm!(self.ops ; jc BYTE >elsewhere);
                    store(&mut self.ops, 0, a.part, Rm::Mem { base: ECX, index: None, disp: 0 }, value);
                    let then = if a.scratchpad {
                        Self::gte_time(&mut self.ops, gte, at);
                        Self::store_time(&mut self.ops, stored, at);
                        a.back
                    } else {
                        a.timed
                    };
                    align_jump(&mut self.ops, self.base, 5);
                    asm!(self.ops ; jmp =>then ; elsewhere:);
                }
                if gte != 0 {
                    asm!(self.ops ; mov [BYTE rsp + frame::CLOCK], rbx);
                    Self::gte_time(&mut self.ops, gte, at);
                }
                self.address_to_ecx(a.addr);
                mov(&mut self.ops, EDX, value);
                spend(&mut self.ops, at);
                let right = u32::from(a.part == Part::Right) * INFO_SIGNED;
                asm!(self.ops ; mov eax, (info | right) as i32);
                let write = if side { self.env.write_side } else { self.env.write };
                call_to(&mut self.ops, self.base, write);
                spend(&mut self.ops, -end);
                align_jump(&mut self.ops, self.base, 6);
                asm!(self.ops ; jz =>a.back);
                if gte != 0 {
                    asm!(self.ops ; test edx, DECLINED as i32 ; jz BYTE >done);
                    asm!(self.ops ; mov rbx, [BYTE rsp + frame::CLOCK]);
                    spend(&mut self.ops, at - end);
                    asm!(self.ops ; jmp =>declined ; done:);
                    self.leave(a.after, Some(ExitReason::Event));
                } else {
                    asm!(self.ops ; test edx, DECLINED as i32);
                    self.skip(cc::NE, |g| g.leave(a.after, Some(ExitReason::Event)));
                }
            }
        }
        asm!(self.ops ; =>declined);
        if !matches!(a.what, What::Load { whole: false, .. }) {
            debug_assert_eq!(self.out.points[a.after].pend, end);
            spend(&mut self.ops, end - at);
        }
        self.leave(a.before, Some(ExitReason::Undone));
    }

    // ------------------------------------------------------------------ instructions

    /// Whether the next instruction may see that `t` does not have the value yet that this one loads.
    fn is_seen(&self, t: u8) -> bool {
        if self.decision.is_some() {
            return true;
        }
        self.block.insns.get(self.n + 1).is_none_or(|i| i.op.takes(t) || i.op.is_load() && i.op.changes() == t)
    }

    /// Which place a loaded value for register `t` gets: `t` itself, if nothing sees that it comes too
    /// early.
    fn landing(&self, t: u8) -> u8 {
        if self.is_seen(t) { LOADED } else { t }
    }

    /// The value for register `t` is in the host's register `host`, which is that for `place`.
    fn landed(&mut self, t: u8, place: u8, host: u8) {
        self.define(place, host);
        if place == LOADED {
            self.loading = t;
        }
    }

    fn instruction(&mut self, insn: &Insn) {
        self.await_load();
        if insn.op.is_gte() && !self.usable {
            let label = self.interpret();
            let bit = (sr::CU0 << 2) as i32;
            align_fused(
                &mut self.ops,
                self.base,
                |ops| asm!(ops ; test DWORD [BYTE r14 + off::SR], bit),
                |ops| asm!(ops ; jz =>label),
            );
            self.usable = true;
        }
        match insn.op {
            Op::Alu { op, d, s, t, overflows } => self.alu(op, d, s, t, overflows),
            Op::Shift { op, d, t, by } => self.shift(op, d, t, by),
            Op::Multiply { signed, s, t } => self.multiply(signed, s, t),
            Op::Divide { signed, s, t } => self.divide(signed, s, t),
            Op::FromProduct { hi, d } => {
                self.wait_for_product();
                self.arrive(d);
                if d != 0 {
                    let h = self.dest(d);
                    rm(&mut self.ops, 0, &[0x8B], h, ctx(if hi { off::HI } else { off::LO }.into()));
                    self.define(d, h);
                }
            }
            Op::ToProduct { hi, s } => {
                let v = self.operand(s);
                store(&mut self.ops, 0, Part::Word, ctx(if hi { off::HI } else { off::LO }.into()), v);
                self.arrive(0);
            }
            Op::Load { part, signed, t, base, disp } => self.load_insn(part, signed, t, base, disp),
            Op::Store { part, t, base, disp } => {
                let addr = self.address(base, disp);
                let value = self.operand(t);
                if self.check(addr, base, part.align()) {
                    return;
                }
                // What it has now is out of the way before the point to come back to.
                let temp = matches!(part, Part::Left | Part::Right).then(|| self.temp());
                let (before, likely) = (self.undone(), self.likely(addr, base));
                self.arrive(0);
                self.store(addr, likely, part, value, temp, false, before);
            }
            Op::Branch { cond, s, t, to, link } => self.branch(insn.pc, cond, s, t, to, link),
            Op::Jump { to, link } => {
                self.arrive(link);
                self.define_known(link, insn.pc.wrapping_add(8));
                self.decision = Some(Decision::To(to));
            }
            Op::JumpRegister { s, link } => {
                let mut from = s;
                if self.is_changed(s, link) {
                    let v = self.operand(s);
                    let h = self.dest(DECIDED);
                    mov(&mut self.ops, h, v);
                    self.define(DECIDED, h);
                    from = DECIDED;
                }
                self.arrive(link);
                self.define_known(link, insn.pc.wrapping_add(8));
                self.decision = Some(Decision::Register(from));
            }
            Op::FromGte { t, n } => {
                self.wait_for_gte();
                self.arrive(t);
                if t == 0 {
                    return;
                }
                let place = self.landing(t);
                let h = self.dest(place);
                match n {
                    15 => rm(&mut self.ops, 0, &[0x8B], h, ctx(off::GTE_DATA + 4 * 14)),
                    28 | 29 => {
                        asm!(self.ops ; mov ecx, n.into());
                        call_to(&mut self.ops, self.base, self.env.gte_read);
                        mov(&mut self.ops, h, Val::Reg(EAX));
                    }
                    0..32 => rm(&mut self.ops, 0, &[0x8B], h, ctx(off::GTE_DATA + 4 * i32::from(n))),
                    _ => rm(&mut self.ops, 0, &[0x8B], h, ctx(off::GTE_CONTROL + 4 * i32::from(n - 32))),
                }
                self.landed(t, place, h);
            }
            Op::ToGte { t, n } => {
                let v = self.operand(t);
                self.gte_register(n, v);
                self.arrive(0);
            }
            Op::LoadGte { n, base, disp } => {
                let addr = self.address(base, disp);
                if self.check(addr, base, 4) {
                    return;
                }
                let (before, likely) = (self.undone(), self.likely(addr, base));
                self.arrive(0);
                if let Some(access) = self.load(addr, likely, Part::Word, false, EAX, false, before) {
                    self.out.cold.push(Cold::Access(access));
                }
                self.gte_register(n, Val::Reg(EAX));
            }
            Op::StoreGte { n, base, disp } => {
                let addr = self.address(base, disp);
                if self.check(addr, base, 4) {
                    return;
                }
                let value = self.temp();
                if matches!(n, 28 | 29) {
                    asm!(self.ops ; mov ecx, n.into());
                    call_to(&mut self.ops, self.base, self.env.gte_read);
                    mov(&mut self.ops, value, Val::Reg(EAX));
                } else {
                    let n = if n == 15 { 14 } else { i32::from(n) };
                    rm(&mut self.ops, 0, &[0x8B], value, ctx(off::GTE_DATA + 4 * n));
                }
                let (before, likely) = (self.undone(), self.likely(addr, base));
                self.arrive(0);
                self.store(addr, likely, Part::Word, Val::Reg(value), None, true, before);
            }
            Op::GteCommand(command) => {
                self.wait_for_gte();
                self.arrive(0);
                let cycles = gte::cycles(command);
                let ready = self.pend + cycles as i32;
                self.gte = cycles as u32;
                lea(&mut self.ops, EAX, RBX, ready);
                asm!(self.ops ; mov [BYTE r14 + off::GTE_READY], rax ; mov ecx, command as i32);
                call_to(&mut self.ops, self.base, self.env.command);
            }
        }
    }

    /// Whether a jump's operand `g` changes before it goes: `link` is the register that the jump
    /// changes itself.
    fn is_changed(&self, g: u8, link: u8) -> bool {
        g != 0 && (g == self.loading || g == link || g == self.block.insns[self.n + 1].op.changes())
    }

    fn branch(&mut self, pc: u32, cond: Cond, s: u8, t: u8, to: u32, link: bool) {
        let link = 31 * u8::from(link);
        let other = pc.wrapping_add(8);
        let mut decision = Decision::If { cond, s, t, to, other };
        if self.is_changed(s, link) || self.is_changed(t, link) {
            let regs = self.regs.clone();
            decision = match self.compare(&regs, cond, s, t) {
                Found::Always => Decision::If { cond: Cond::Equal, s: 0, t: 0, to, other },
                Found::Never => Decision::If { cond: Cond::NotEqual, s: 0, t: 0, to, other },
                Found::If(cc) => {
                    rm(&mut self.ops, RM8, &[0x0F, 0x90 | cc], 0, Rm::Reg(EAX));
                    let h = self.dest(DECIDED);
                    rm(&mut self.ops, RM8, &[0x0F, 0xB6], h, Rm::Reg(EAX));
                    self.define(DECIDED, h);
                    Decision::If { cond: Cond::NotEqual, s: DECIDED, t: 0, to, other }
                }
            };
        }
        self.arrive(link);
        self.define_known(link, other);
        self.decision = Some(decision);
    }

    fn alu(&mut self, op: Alu, d: u8, s: u8, t: Operand, overflows: bool) {
        let mut a = self.operand(s);
        let mut b = match t {
            Operand::Reg(t) => self.operand(t),
            Operand::Imm(v) => Val::Imm(v),
        };
        if let (Val::Imm(x), Val::Imm(y)) = (a, b) {
            let fits = match op {
                Alu::Add => (x as i32).checked_add(y as i32).is_some(),
                Alu::Sub => (x as i32).checked_sub(y as i32).is_some(),
                _ => true,
            };
            if overflows && !fits {
                self.give_up();
                return;
            }
            self.arrive(d);
            self.define_known(d, evaluate(op, x, y));
            return;
        }
        if overflows {
            let label = self.interpret();
            mov(&mut self.ops, EAX, a);
            let digit = if op == Alu::Add { ADD } else { SUB };
            align_fused(&mut self.ops, self.base, |ops| alu(ops, digit, Rm::Reg(EAX), b), |ops| jcc(ops, cc::O, label));
            (a, b) = (Val::Reg(EAX), Val::Imm(0));
        }
        // What the result is likely to be, for addresses, and what is sure of it.
        let held = |g: &Self, v: Operand| match v {
            Operand::Reg(r) => g.held[usize::from(r)],
            Operand::Imm(v) => Some(v),
        };
        let guess = held(self, Operand::Reg(s)).zip(held(self, t)).map(|(x, y)| evaluate(op, x, y));
        let zeros = |g: &Self, v: Operand| match v {
            Operand::Reg(r) => g.align[usize::from(r)],
            Operand::Imm(v) => v.trailing_zeros().min(2) as u8,
        };
        let (x, y) = (zeros(self, Operand::Reg(s)), zeros(self, t));
        let (x, y) = (if s == 0 { 2 } else { x }, if t == Operand::Reg(0) { 2 } else { y });
        let align = match op {
            Alu::Add | Alu::Sub | Alu::Or | Alu::Xor => x.min(y),
            Alu::And => x.max(y),
            Alu::Nor | Alu::Slt | Alu::Sltu => 0,
        };
        self.arrive(d);
        if d == 0 {
            return;
        }
        let h = self.dest(d);
        self.compute(op, h, a, b);
        self.define(d, h);
        self.held[usize::from(d)] = guess;
        self.align[usize::from(d)] = align;
    }

    /// `h` = `a` op `b`, not both of which are known. `h` may be a register of either.
    fn compute(&mut self, op: Alu, h: u8, a: Val, b: Val) {
        let ops = &mut self.ops;
        let to = Rm::Reg(h);
        // A constant is the second.
        let commutes = !matches!(op, Alu::Sub | Alu::Slt | Alu::Sltu);
        let (a, b) = if commutes && matches!(a, Val::Imm(_)) { (b, a) } else { (a, b) };
        match (op, a, b) {
            (Alu::Add, Val::Reg(x), Val::Imm(n)) | (Alu::Sub, Val::Reg(x), Val::Imm(n)) => {
                let n = if op == Alu::Sub { n.wrapping_neg() } else { n };
                if n == 0 {
                    mov(ops, h, a);
                } else if h == x {
                    alu(ops, ADD, to, Val::Imm(n));
                } else {
                    rm(ops, 0, &[0x8D], h, Rm::Mem { base: x, index: None, disp: n as i32 });
                }
            }
            (Alu::Add, Val::Reg(x), Val::Reg(y)) => {
                if h == x {
                    alu(ops, ADD, to, b);
                } else if h == y {
                    alu(ops, ADD, to, a);
                } else {
                    rm(ops, 0, &[0x8D], h, Rm::Mem { base: x, index: Some(y), disp: 0 });
                }
            }
            (Alu::Sub, _, Val::Reg(y)) => {
                if h == y && a != b {
                    // -y + x
                    rm(ops, 0, &[0xF7], 3, to);
                    if a != Val::Imm(0) {
                        alu(ops, ADD, to, a);
                    }
                } else {
                    mov(ops, h, a);
                    alu(ops, SUB, to, b);
                }
            }
            (Alu::And | Alu::Or | Alu::Xor | Alu::Nor, ..) => {
                let digit = match op {
                    Alu::And => AND,
                    Alu::Xor => XOR,
                    _ => OR,
                };
                let same = b == Val::Imm(0) && op != Alu::And || a == b && matches!(op, Alu::Or | Alu::Nor);
                if same {
                    mov(ops, h, a);
                } else if b == Val::Reg(h) {
                    alu(ops, digit, to, a);
                } else {
                    mov(ops, h, a);
                    alu(ops, digit, to, b);
                }
                if op == Alu::Nor {
                    rm(ops, 0, &[0xF7], 2, to);
                }
            }
            (Alu::Slt | Alu::Sltu, ..) => {
                let signed = op == Alu::Slt;
                let cc = match (a, b) {
                    (Val::Imm(_), Val::Reg(y)) => {
                        alu(ops, CMP, Rm::Reg(y), a);
                        if signed { cc::G } else { cc::A }
                    }
                    (Val::Reg(x), _) => {
                        alu(ops, CMP, Rm::Reg(x), b);
                        if signed { cc::L } else { cc::B }
                    }
                    _ => unreachable!("they are not both known"),
                };
                rm(ops, RM8, &[0x0F, 0x90 | cc], 0, Rm::Reg(EAX));
                rm(ops, RM8, &[0x0F, 0xB6], h, Rm::Reg(EAX));
            }
            (_, Val::Imm(_), Val::Imm(_)) | (Alu::Add, Val::Imm(_), _) => unreachable!("they are not both known"),
        }
    }

    fn shift(&mut self, op: Shift, d: u8, t: u8, by: Operand) {
        let v = self.operand(t);
        let by = match by {
            Operand::Reg(r) => self.operand(r),
            Operand::Imm(n) => Val::Imm(n),
        };
        if let (Val::Imm(v), Val::Imm(n)) = (v, by) {
            self.arrive(d);
            self.define_known(d, shifted(op, v, n));
            return;
        }
        let guess = match by {
            Val::Imm(n) => self.held[usize::from(t)].map(|v| shifted(op, v, n)),
            Val::Reg(_) => None,
        };
        self.arrive(d);
        if d == 0 {
            return;
        }
        let h = self.dest(d);
        let mut align = 0;
        match (v, by) {
            (_, Val::Imm(n)) => {
                let n = n as u8 & 31;
                mov(&mut self.ops, h, v);
                if n != 0 {
                    let digit = match op {
                        Shift::Left => 4,
                        Shift::Right => 5,
                        Shift::RightSigned => 7,
                    };
                    rm(&mut self.ops, 0, &[0xC1], digit, Rm::Reg(h));
                    self.ops.push(n);
                }
                if op == Shift::Left {
                    align = n.min(2);
                }
            }
            (_, Val::Reg(n)) => {
                let v = match v {
                    Val::Reg(r) => r,
                    Val::Imm(_) => {
                        mov(&mut self.ops, EAX, v);
                        EAX
                    }
                };
                match op {
                    Shift::Left => asm!(self.ops ; shlx Rd(h), Rd(v), Rd(n)),
                    Shift::Right => asm!(self.ops ; shrx Rd(h), Rd(v), Rd(n)),
                    Shift::RightSigned => asm!(self.ops ; sarx Rd(h), Rd(v), Rd(n)),
                }
            }
        }
        self.define(d, h);
        self.held[usize::from(d)] = guess;
        self.align[usize::from(d)] = align;
    }

    fn multiply(&mut self, signed: bool, s: u8, t: u8) {
        let (a, b) = (self.operand(s), self.operand(t));
        self.arrive(0);
        let ops = &mut self.ops;
        mov(ops, EDX, b);
        mov(ops, EAX, a);
        rm(ops, 0, &[0xF7], if signed { 5 } else { 4 }, Rm::Reg(EDX));
        asm!(ops ; mov [BYTE r14 + off::LO], eax ; mov [BYTE r14 + off::HI], edx);
        // As `multiply_cycles` has it.
        let ready = self.pend + 1;
        if let Val::Imm(a) = a {
            let cycles = multiply_cycles(a, signed) as i32;
            lea(ops, EAX, RBX, ready + cycles);
        } else {
            mov(ops, EAX, a);
            if signed {
                asm!(ops ; mov ecx, eax ; sar ecx, 31 ; xor eax, ecx);
            }
            asm!(ops
                ; xor ecx, ecx
                ; xor edx, edx
                ; cmp eax, 0x10_0000
                ; setb cl
                ; cmp eax, 0x800
                ; setb dl
                ; lea ecx, [4 * rcx]
                ; lea edx, [rdx + 2 * rdx]
                ; add ecx, edx
            );
            lea(ops, EAX, RBX, ready + 13);
            asm!(ops ; sub rax, rcx);
        }
        asm!(ops ; mov [BYTE r14 + off::PRODUCT_READY], rax);
        self.product = 14;
    }

    fn divide(&mut self, signed: bool, s: u8, t: u8) {
        let (a, b) = (self.operand(s), self.operand(t));
        self.arrive(0);
        let (base, ops) = (self.base, &mut self.ops);
        mov(ops, ECX, b);
        mov(ops, EAX, a);
        align_fused_short(ops, base, |ops| asm!(ops ; test ecx, ecx), |ops| asm!(ops ; jz BYTE >by_zero));
        if signed {
            align_fused_short(ops, base, |ops| asm!(ops ; cmp ecx, -1), |ops| asm!(ops ; je BYTE >by_minus_one));
            asm!(ops ; cdq ; idiv ecx ; jmp BYTE >done);
            asm!(ops ; by_minus_one: ; neg eax ; xor edx, edx ; jmp BYTE >done);
            asm!(ops ; by_zero: ; mov edx, eax ; sar eax, 31 ; and eax, 2 ; dec eax);
        } else {
            asm!(ops ; xor edx, edx ; div ecx ; jmp BYTE >done);
            asm!(ops ; by_zero: ; mov edx, eax ; mov eax, -1);
        }
        let ready = self.pend + 1 + DIVIDE_CYCLES as i32;
        asm!(ops
            ; done:
            ; mov [BYTE r14 + off::LO], eax
            ; mov [BYTE r14 + off::HI], edx
        );
        lea(ops, EAX, RBX, ready);
        asm!(ops ; mov [BYTE r14 + off::PRODUCT_READY], rax);
        self.product = PRODUCT_MOST;
    }

    fn load_insn(&mut self, part: Part, signed: bool, t: u8, base: u8, disp: i16) {
        let side = matches!(part, Part::Left | Part::Right);
        let addr = self.address(base, disp);
        // LWL and LWR leave the register's other bytes, those of a value on its way too.
        let old = side.then(|| self.operand(if t == self.loading && t != 0 { LOADED } else { t }));
        if self.check(addr, base, part.align()) {
            return;
        }
        let temp = side.then(|| self.temp());
        let (before, likely) = (self.undone(), self.likely(addr, base));
        let found = likely.and_then(|addr| self.found(addr, part, signed));
        self.arrive(t);
        if let Some((old, shift)) = old.zip(temp) {
            self.load_side(addr, likely, part, t, old, shift, before);
            return;
        }
        let place = self.landing(t);
        let to = if t == 0 { EAX } else { self.dest(place) };
        let access = self.load(addr, likely, part, signed, to, true, before);
        if t != 0 {
            self.landed(t, place, to);
            self.held[usize::from(place)] = found;
        }
        if let Some(mut access) = access {
            access.after = self.after();
            self.out.cold.push(Cold::Access(access));
        }
    }

    /// LWL and LWR of register `t`, which had the value `old`, with the host's register `shift` to
    /// work in.
    #[allow(clippy::too_many_arguments)]
    fn load_side(&mut self, addr: Addr, likely: Option<u32>, part: Part, t: u8, old: Val, shift: u8, before: usize) {
        if !matches!(addr, Addr::At(_)) {
            self.address_to_ecx(addr);
            asm!(self.ops ; mov Rd(shift), ecx);
        }
        if let Some(access) = self.load(addr, likely, part, false, EAX, false, before) {
            self.out.cold.push(Cold::Access(access));
        }
        if let Addr::At(v) = addr {
            mov(&mut self.ops, shift, Val::Imm(v));
        }
        asm!(self.ops ; and Rd(shift), 3 ; shl Rd(shift), 3);
        mov(&mut self.ops, EDX, old);
        if part == Part::Right {
            asm!(self.ops
                ; shrx eax, eax, Rd(shift)
                ; mov ecx, 32
                ; sub ecx, Rd(shift)
                ; xor eax, edx
                ; bzhi eax, eax, ecx
                ; xor eax, edx
            );
        } else {
            asm!(self.ops
                ; mov ecx, 24
                ; sub ecx, Rd(shift)
                ; shlx eax, eax, ecx
                ; bzhi edx, edx, ecx
                ; or eax, edx
            );
        }
        if t != 0 {
            let place = self.landing(t);
            let to = self.dest(place);
            mov(&mut self.ops, to, Val::Reg(EAX));
            self.landed(t, place, to);
        }
    }

    /// Has the GTE's register `n` take `v`, as [`Gte::write_data`] and [`Gte::write_control`] do. `v` may
    /// be in `eax`.
    fn gte_register(&mut self, n: u8, v: Val) {
        let ops = &mut self.ops;
        let at = match n {
            0..32 => off::GTE_DATA + 4 * i32::from(n),
            _ => off::GTE_CONTROL + 4 * i32::from(n - 32),
        };
        match n {
            1 | 3 | 5 | 8..=11 | 36 | 44 | 52 | 58 | 59 | 61 | 62 => {
                let v = match v {
                    Val::Imm(v) => Val::Imm(v as i16 as u32),
                    Val::Reg(r) => {
                        rm(ops, 0, &[0x0F, 0xBF], EAX, Rm::Reg(r));
                        Val::Reg(EAX)
                    }
                };
                store(ops, 0, Part::Word, ctx(at), v);
            }
            7 | 16..=19 => {
                let v = match v {
                    Val::Imm(v) => Val::Imm(v & 0xFFFF),
                    Val::Reg(r) => {
                        rm(ops, 0, &[0x0F, 0xB7], EAX, Rm::Reg(r));
                        Val::Reg(EAX)
                    }
                };
                store(ops, 0, Part::Word, ctx(at), v);
            }
            15 | 28 | 63 => {
                mov(ops, EDX, v);
                asm!(ops ; mov ecx, n.into());
                call_to(ops, self.base, self.env.gte_write);
            }
            29 | 31 => {}
            30 => {
                store(ops, 0, Part::Word, ctx(at), v);
                mov(ops, EAX, v);
                asm!(ops
                    ; mov ecx, eax
                    ; sar ecx, 31
                    ; xor eax, ecx
                    ; lzcnt eax, eax
                    ; mov [r14 + off::GTE_DATA + 4 * 31], eax
                );
            }
            _ => store(ops, 0, Part::Word, ctx(at), v),
        }
    }
}

/// What the arithmetic unit gives.
fn evaluate(op: Alu, a: u32, b: u32) -> u32 {
    match op {
        Alu::Add => a.wrapping_add(b),
        Alu::Sub => a.wrapping_sub(b),
        Alu::And => a & b,
        Alu::Or => a | b,
        Alu::Xor => a ^ b,
        Alu::Nor => !(a | b),
        Alu::Slt => u32::from((a as i32) < b as i32),
        Alu::Sltu => u32::from(a < b),
    }
}

fn shifted(op: Shift, v: u32, by: u32) -> u32 {
    match op {
        Shift::Left => v << (by & 31),
        Shift::Right => v >> (by & 31),
        Shift::RightSigned => (v as i32 >> (by & 31)) as u32,
    }
}

/// The routines that the blocks share.
#[derive(Debug)]
pub struct Globals {
    pub code: Vec<u8>,
    /// Offset of `extern "sysv64" fn(*mut PlayStation, entry, *const Pointers, base: *mut u8) -> reason`.
    pub enter: usize,
    pub env: Env,
}

/// The functions that compiled code calls, each an `extern "sysv64" fn`.
#[derive(Debug, Clone, Copy)]
pub struct Functions {
    /// `fn(*mut PlayStation, addr: u32, value: u32, info: u32) -> u64` for [`Env::read`],
    pub read: usize,
    /// `fn(*mut PlayStation, addr: u32, *mut Waits, info: u32) -> u64` for [`Env::read_again`],
    pub read_again: usize,
    /// [`Env::write`]
    pub write: usize,
    /// and [`Env::write_side`]: the value, and flags in the upper half.
    pub write_side: usize,
    /// `fn(*mut PlayStation, phys: u32, _, need: u32) -> u32` for [`Env::fill`].
    pub fill: usize,
    /// `fn(*mut PlayStation, pc: u32, *mut Waits, slot: u32) -> u32` for [`Env::event`].
    pub event: usize,
    /// `fn(*mut Gte, n: u32, value: u32) -> u32` for those of the GTE.
    pub command: usize,
    pub gte_read: usize,
    pub gte_write: usize,
}

/// What [`Env::fill`] is given of time: in the lower half how far the next event has to be from what `rbx`
/// says, in the upper half [`Gen::pend`]. `need`: how far from now, or 0 if the instruction runs in any case.
fn fill_time(need: u32, pend: i32) -> u32 {
    let pend = pend as u32;
    assert!(need + pend < 1 << 16, "a block takes few cycles");
    (need + pend) | (pend << 16)
}

/// Emits one of [`Env::fill`], and gives its address. It has the line filled from its word number `word` on,
/// as [`Board::fill_line`] does, and leaves to the function that `other` calls what is rare: an event that is
/// near, and a line that has the word, but not all as RAM does, or not the next. Programs need some 10000 lines
/// in a frame, one in seven not from its start on. Compiled code lies in the first of RAM's repetitions, and
/// its lines are marked as code already ([`Board::mark_compiled`]).
fn emit_fill(ops: &mut Assembler, base: usize, other: usize, word: u8) -> usize {
    ops.align(32, 0xCC);
    let at = base + ops.offset().0;
    asm!(ops
        ; movzx edx, ax
        ; add rdx, rbx
        ; cmp rdx, [r14 + off::DEADLINE]
        ; jae BYTE >other
        ; push rax
        // The offset of the line's tag.
        ; mov edx, ecx
        ; shr edx, 2
        ; and edx, 0x3FC
        // Without the page, what the tag has of the line if it is of the same page.
        ; mov eax, ecx
        ; and eax, 0xFFFF_F000_u32 as i32
        ; xor eax, [r14 + rdx + off::TAGS]
        ; cmp eax, 0x1000
        ; jae BYTE >replaced
    );
    if word == 0 {
        asm!(ops ; test al, 1 ; jnz BYTE >there ; replaced: ; xor eax, eax);
        asm!(ops ; movups xmm0, [r15 + rcx] ; movups [r14 + 4 * rdx + off::WORDS], xmm0);
    } else {
        // Words before that one stay, but those that are not as RAM has them are rare.
        asm!(ops
            ; test al, (STALE as u8 | 1 << word) as i8
            ; jnz BYTE >there
            ; jmp BYTE >kept
            ; replaced:
            ; xor eax, eax
            ; kept:
        );
        let mut from = word;
        if from & 1 != 0 {
            let to = off::WORDS + 4 * i32::from(from);
            asm!(ops ; movd xmm0, [r15 + rcx] ; movd [r14 + 4 * rdx + to], xmm0);
            from += 1;
        }
        if from == 2 {
            let ahead = 4 * (from - word) as i8;
            asm!(ops ; movq xmm0, [BYTE r15 + rcx + ahead] ; movq [r14 + 4 * rdx + off::WORDS + 8], xmm0);
        }
    }
    asm!(ops
        ; and ecx, 0xFFFF_F000_u32 as i32
        ; or ecx, eax
        ; or ecx, BYTE 0xF << word & 0xF
        ; mov [r14 + rdx + off::TAGS], ecx
        // RAM takes all stores first.
        ; pop rax
        ; shr eax, 16
        ; mov rdx, rbp
        ; sub rdx, rax
        ; cmp rbx, rdx
        ; cmovl rbx, rdx
        ; add rbx, BYTE (RAM_FILL - u64::from(word)) as i8
        ; xor eax, eax
        ; ret
        ; there:
        ; pop rax
        ; other:
        ; mov edx, eax
        ; shr edx, 16
        ; add rbx, rdx
        ; push rdx
        ; movzx eax, ax
        ; sub eax, edx
    );
    call_to(ops, base, other);
    asm!(ops
        ; pop rdx
        ; sub rbx, rdx
        ; mov [BYTE rsp + 8 + frame::REASON], eax
        ; test eax, eax
        ; ret
    );
    at
}

/// Emits at host address `base` the entry routine, which jumps to a block, and those of [`Env`].
pub fn emit_globals(base: usize, functions: &Functions) -> Globals {
    let mut ops = Assembler::new();
    let enter = ops.offset().0;
    asm!(ops
        ; push rbx
        ; push rbp
        ; push r12
        ; push r13
        ; push r14
        ; push r15
        ; sub rsp, BYTE frame::SIZE
        ; lea r14, [rdi + off::CONSOLE]
        ; mov r15, rcx
        ; mov rbx, [r14 + off::CLOCK]
        ; mov rbp, [r14 + off::STORED]
    );
    for i in 0..(size_of::<Pointers>() / 8) as i8 {
        asm!(ops ; mov rax, [BYTE rdx + 8 * i] ; mov [BYTE rsp + frame::POINTERS + 8 * i], rax);
    }
    align_jump(&mut ops, base, 2);
    asm!(ops ; jmp rsi);
    let mut env = Env::default();
    let out = ops.new_dynamic_label();
    for reason in ExitReason::ALL {
        ops.align(16, 0xCC);
        env.exits[reason as usize] = base + ops.offset().0;
        asm!(ops ; mov DWORD [BYTE rsp + frame::REASON], reason as i32 ; jmp =>out);
    }
    ops.align(16, 0xCC);
    env.interpret = base + ops.offset().0;
    asm!(ops
        ; mov [BYTE r14 + off::PC], eax
        ; mov DWORD [BYTE rsp + frame::REASON], ExitReason::Interpret as i32
        ; jmp =>out
    );
    ops.align(16, 0xCC);
    env.out = base + ops.offset().0;
    asm!(ops
        ; =>out
        ; mov [r14 + off::CLOCK], rbx
        ; mov [r14 + off::STORED], rbp
        ; mov eax, [BYTE rsp + frame::REASON]
        ; add rsp, BYTE frame::SIZE
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
        ; ret
    );
    // Calls a function with the console or its GTE, `ecx`, `edx` and `eax`. Keeps the guest's
    // registers.
    let call = |ops: &mut Assembler, function: usize, gte: bool| {
        ops.align(16, 0xCC);
        let at = base + ops.offset().0;
        for r in VOLATILE {
            asm!(ops ; push Rq(r));
        }
        if gte {
            asm!(ops ; lea rdi, [r14 + off::GTE]);
        } else {
            asm!(ops
                ; mov [r14 + off::CLOCK], rbx
                ; mov [r14 + off::STORED], rbp
                ; lea rdi, [r14 - off::CONSOLE]
            );
        }
        asm!(ops ; mov esi, ecx ; mov ecx, eax ; mov rax, QWORD function as i64 ; call rax);
        for r in VOLATILE.into_iter().rev() {
            asm!(ops ; pop Rq(r));
        }
        if !gte {
            asm!(ops ; mov rbx, [r14 + off::CLOCK] ; mov rbp, [r14 + off::STORED]);
        }
        at
    };
    for (function, at) in [
        (functions.read, &mut env.read),
        (functions.read_again, &mut env.read_again),
        (functions.write, &mut env.write),
        (functions.write_side, &mut env.write_side),
    ] {
        *at = call(&mut ops, function, false);
        asm!(ops ; mov rdx, rax ; shr rdx, 32 ; ret);
    }
    env.event = call(&mut ops, functions.event, false);
    asm!(ops ; ret);
    let fill = call(&mut ops, functions.fill, false);
    asm!(ops ; ret);
    env.fill = [0, 1, 2, 3].map(|word| emit_fill(&mut ops, base, fill, word));
    for (function, at) in [
        (functions.command, &mut env.command),
        (functions.gte_read, &mut env.gte_read),
        (functions.gte_write, &mut env.gte_write),
    ] {
        *at = call(&mut ops, function, true);
        asm!(ops ; ret);
    }
    ops.align(16, 0xCC);
    env.plain = base + ops.offset().0;
    // The return address and `rdx` are on the stack too.
    const DOWN: i8 = 16;
    // The segments that have RAM.
    const SEGMENTS: i32 = 1 << 0 | 1 << 4 | 1 << 5;
    asm!(ops
        ; push rdx
        ; mov edx, ecx
        ; shr edx, 29
        ; mov eax, SEGMENTS
        ; bt eax, edx
        ; jnc BYTE >other
        ; and ecx, 0x1FFF_FFFF
        ; cmp ecx, RAM_SIZE as i32
        ; jae BYTE >other
        ; mov edx, ecx
        ; shr edx, PAGE_SHIFT as i8
        ; mov rax, [BYTE rsp + DOWN + frame::CODE]
        ; mov rax, [rax + 8 * rdx]
        ; mov edx, ecx
        ; shr edx, GRANULE_SHIFT as i8
        ; bt rax, rdx
        ; jc BYTE >other
        ; add rcx, [BYTE rsp + DOWN + frame::RAM]
        ; pop rdx
        ; clc
        ; ret
        ; other:
        ; pop rdx
        ; stc
        ; ret
    );
    Globals { code: ops.finalize(), enter, env }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_repeats_up_to_8_mib_in_each_segment_that_has_it() {
        for segment in [0, 0x8000_0000, 0xA000_0000] {
            for (at, offset) in [(0, 0), (0x1F_FFFC, 0x1F_FFFC), (0x20_0000, 0), (0x7F_FF05, 0x1F_FF05)] {
                assert_eq!(memory(segment + at), Memory::Ram(offset), "{segment:X}, {at:X}");
            }
            assert_eq!(memory(segment + 0x80_0000), Memory::Other, "{segment:X}");
        }
        assert_eq!([0x6000_0000, 0xC000_0000, 0xFFFF_FFFC].map(memory), [Memory::Other; 3]);
        assert_eq!([0x1F80_03FF, 0x9F80_0000].map(memory), [0x3FF, 0].map(Memory::Scratchpad));
        assert_eq!([0x1F80_0400, 0xBF80_0000].map(memory), [Memory::Other; 2]);
    }

    /// [`lea`] encodes what the assembler does, in as few bytes as it can.
    #[test]
    fn a_sum_takes_a_displacement_of_a_byte_where_that_reaches() {
        for (to, from) in [(EAX, RBX), (ECX, RBP), (RBP, RBX), (RBX, RBX), (ECX, ECX)] {
            for n in [i32::MIN, -129, -128, -1, 0, 1, 127, 128, i32::MAX] {
                let (mut ops, mut expected) = (Assembler::new(), Assembler::new());
                lea(&mut ops, to, from, n);
                match i8::try_from(n) {
                    Ok(0) if to == from => {}
                    Ok(n) => asm!(expected ; lea Rq(to), [BYTE Rq(from) + n]),
                    Err(_) => asm!(expected ; lea Rq(to), [Rq(from) + n]),
                }
                let (code, expected) = (ops.finalize(), expected.finalize());
                let text = |code: &[u8]| ok_jit_x64::disassemble(0, code);
                assert_eq!(text(&code), text(&expected), "{to} = {from} + {n}");
                assert_eq!(
                    code.len(),
                    if to == from && n == 0 {
                        0
                    } else if i8::try_from(n).is_ok() {
                        4
                    } else {
                        7
                    }
                );
            }
        }
    }
}
