//! The Cx4's program compiled for x86-64 ([`X64Cx4Jit`], which [`Cx4::run_compiled`] runs): a
//! cache page at a time, as it holds the words of a program page, with the wait states of $7F50
//! then.
//!
//! The code of a page has its 256 instructions in a row, in stretches. A stretch starts at the
//! target of a jump or call of the page, at the return address of a call, and at an instruction
//! that the one before does not go on to, and holds the instructions that follow up to the next
//! start, past the jumps and calls not taken and the skips. The cycle at which each instruction
//! of a stretch starts is known from its start, and so is the access to the cartridge's bus that
//! a read of ROM (or of the RAM that no board has, or a write of it) leaves under way, with the
//! cycle at which it ends: the code brings its byte to MBR before the instruction that starts
//! then, as the interpreter does, and a wait takes the cycles up to it. As it starts, a stretch
//! checks that its last instruction starts before the limit of the run; if not, it leaves the
//! rest of the run to the interpreter, which stops where the limit falls. Each instruction has
//! an entry, through which the dispatcher and the returns of the page come in, which checks the
//! rest of its stretch so.
//!
//! The interpreter runs what code leaves to it, an instruction at a time: the stop, the far
//! jumps and calls, a return to another program page and a write of PC, the last instruction of
//! the page, a jump, call or return while an access to the bus is under way, and the instruction
//! after a skip that the page's code does not hold the start of, or a stretch that code would go
//! on to with an access under way.
//!
//! Registers while generated code runs:
//!
//! | host | role                                                               |
//! |------|--------------------------------------------------------------------|
//! | r15  | `&mut Regs`, the chip's state, [`MIDDLE`] bytes into it             |
//! | r14  | `&mut Cx4Ctx`                                                      |
//! | r13  | the chip's clock at the start of the stretch that runs             |
//! | ebx  | A                                                                  |
//! | r12d | N and Z: Z = (r12d & 0xFFFFFF) == 0, N = (r12d & 0x1800000) != 0   |
//! | ebp  | C (0/1)                                                            |
//!
//! The other registers and V are the fields of `Regs`, which code reads and writes in place.
//! The flags that no instruction reads before others set them again are not worked out: only a
//! jump, call or skip reads them, and the interpreter, which code may leave to anywhere.

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::mem::offset_of;

use dynasmrt::x64::Rq;
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler as Asm, CodeMemory, align_fused, align_fused_short, align_jump};
use oksfc_core::cx4::{
    BusAccess, Cx4, Cx4Engine, DATA_ROM, Insn, Kind, MASK, P_MASK, PAGE_WORDS, RAM_SIZE, Regs, STACK, rom_byte, slot,
};

use crate::{Cx4Stats, JitError};

type EnterFn = unsafe extern "sysv64" fn(*mut Cx4Ctx, *const u8) -> u32;

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

/// The code cache's size: a page's code takes some 20 KiB.
const CODE_SIZE: usize = 4 << 20;

/// Bytes of a page's entry for an instruction: the entries of a page are in a row, from that
/// of instruction 0, which a return indexes by 8.
const ENTRY: usize = 8;

/// Why generated code returned to the dispatcher.
const NEXT: u32 = 0;
/// The stretch that would run next does not end before the limit: the interpreter runs on up
/// to it.
const REST: u32 = 1;

/// What generated code reads besides the chip's state (`r14` points here).
#[derive(Debug, Default)]
#[repr(C)]
struct Cx4Ctx {
    /// The chip's state, [`MIDDLE`] bytes into it.
    regs: u64,
    ram: u64,
    rom: u64,
    rom_len: u64,
    /// Code runs the instructions that start before this cycle.
    limit: u64,
    /// The program page that the running cache page holds, and it shifted to its place in a
    /// return address.
    page: u32,
    page_shifted: u32,
    /// An access to the bus that code left under way: the cycle at which it ends, the byte that
    /// it brings (that a read brings, until then), and what it is: 0 none, 1 a read, 2 a write.
    bus_at: u64,
    bus_value: u32,
    bus_kind: u32,
}

/// How far into the chip's state r15 points: the fields that generated code uses are then all
/// within a displacement of a byte, not of four.
const MIDDLE: usize = size_of::<Regs>() / 2;

/// The displacement of the field at `offset` from a register that points to `from`.
const fn near(offset: usize, from: usize) -> i8 {
    let at = offset as isize - from as isize;
    assert!(at == at as i8 as isize, "a field that generated code uses, out of a byte's reach");
    at as i8
}

/// Displacements in the context.
mod ctx {
    use super::*;
    pub const REGS: i8 = near(offset_of!(Cx4Ctx, regs), 0);
    pub const RAM: i8 = near(offset_of!(Cx4Ctx, ram), 0);
    pub const ROM: i8 = near(offset_of!(Cx4Ctx, rom), 0);
    pub const ROM_LEN: i8 = near(offset_of!(Cx4Ctx, rom_len), 0);
    pub const LIMIT: i8 = near(offset_of!(Cx4Ctx, limit), 0);
    pub const PAGE: i8 = near(offset_of!(Cx4Ctx, page), 0);
    pub const PAGE_SHIFTED: i8 = near(offset_of!(Cx4Ctx, page_shifted), 0);
    pub const BUS_AT: i8 = near(offset_of!(Cx4Ctx, bus_at), 0);
    pub const BUS_VALUE: i8 = near(offset_of!(Cx4Ctx, bus_value), 0);
    pub const BUS_KIND: i8 = near(offset_of!(Cx4Ctx, bus_kind), 0);
}

/// Displacements in the chip's state, from its [`MIDDLE`].
mod regs {
    use super::*;
    pub const CYCLES: i8 = near(offset_of!(Regs, cycles), MIDDLE);
    pub const PC: i8 = near(offset_of!(Regs, pc), MIDDLE);
    pub const A: i8 = near(offset_of!(Regs, a), MIDDLE);
    pub const Z: i8 = near(offset_of!(Regs, flags.z), MIDDLE);
    pub const C: i8 = near(offset_of!(Regs, flags.c), MIDDLE);
    pub const N: i8 = near(offset_of!(Regs, flags.n), MIDDLE);
    pub const V: i8 = near(offset_of!(Regs, flags.v), MIDDLE);
    pub const MACH: i8 = near(offset_of!(Regs, mach), MIDDLE);
    pub const MACL: i8 = near(offset_of!(Regs, macl), MIDDLE);
    pub const MBR: i8 = near(offset_of!(Regs, mbr), MIDDLE);
    pub const MAR: i8 = near(offset_of!(Regs, mar), MIDDLE);
    pub const ROMB: i8 = near(offset_of!(Regs, romb), MIDDLE);
    pub const RAMB: i8 = near(offset_of!(Regs, ramb), MIDDLE);
    pub const DPR: i8 = near(offset_of!(Regs, dpr), MIDDLE);
    pub const P: i8 = near(offset_of!(Regs, p), MIDDLE);
    /// R0, and all up to R15.
    pub const GPR: i8 = near(offset_of!(Regs, gpr), MIDDLE);
    const _: i8 = near(offset_of!(Regs, gpr) + 4 * 15, MIDDLE);
    pub const STACK: i8 = near(offset_of!(Regs, stack), MIDDLE);
    pub const SP: i8 = near(offset_of!(Regs, sp), MIDDLE);
    pub const SKIP: i8 = near(offset_of!(Regs, skip), MIDDLE);
}

/// Bits of r12d: Z is clear if any of the low 24 is set, N if any of these is.
const N_BITS: i32 = 0x180_0000;

/// The flags, as bits of the sets that liveness works out.
const NZ: u8 = 1;
const C: u8 = 2;
const V: u8 = 4;
const ALL: u8 = NZ | C | V;

// ---------------------------------------------------------------------- the interpreter's side

/// The byte of ROM at `addr` of the cartridge's bus, for a read that generated code's own does
/// not reach.
unsafe extern "sysv64" fn h_rom_byte(ctx: *const Cx4Ctx, addr: u32) -> u32 {
    // SAFETY: the dispatcher set the context from the ROM it was given, which outlives the run
    // of generated code.
    let rom = unsafe {
        let ctx = &*ctx;
        std::slice::from_raw_parts(ctx.rom as *const u8, ctx.rom_len as usize)
    };
    rom_byte(addr, rom).into()
}

// ---------------------------------------------------------------------- the dispatcher

/// The compiled page of a cache page, by the identity of its words.
#[derive(Debug, Clone, Copy)]
struct Slot {
    id: u64,
    wait: u8,
    entries: usize,
}

/// The Cx4's compiler: what [`Cx4::run_compiled`] runs.
pub struct X64Cx4Jit {
    code: CodeMemory,
    enter: EnterFn,
    env: Env,
    globals_end: usize,
    /// The entries of the pages compiled, by their words and the wait states they were compiled
    /// for.
    pages: HashMap<([u16; PAGE_WORDS], u8), usize>,
    /// What each cache page held when last run.
    slots: [Option<Slot>; 2],
    ctx: Box<Cx4Ctx>,
    stats: Cx4Stats,
}

impl fmt::Debug for X64Cx4Jit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X64Cx4Jit")
            .field("pages", &self.pages.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// The cycle up to which the interpreter runs after code has left it the next instruction:
/// that one, or those up to the end of the access to the bus under way.
fn next(r: &Regs) -> u64 {
    match r.bus {
        Some(b) => b.ready_at.max(r.cycles + 1),
        None => r.cycles + 1,
    }
}

impl X64Cx4Jit {
    pub fn new() -> Result<Self, JitError> {
        let mut code = CodeMemory::new("oksfc-cx4-jit-code", CODE_SIZE)?;
        let (globals, enter, exit) = emit_globals();
        let offset = code.append(&globals).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base() + offset;
        // SAFETY: `enter` is the entry routine just written, which follows the System V calling
        // convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + enter) };
        Ok(Self {
            globals_end: code.cursor(),
            code,
            enter,
            env: Env { exit: rx + exit, rom_byte: h_rom_byte as usize },
            pages: HashMap::new(),
            slots: [None; 2],
            ctx: Box::default(),
            stats: Cx4Stats::default(),
        })
    }

    pub fn stats(&self) -> Cx4Stats {
        self.stats
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        self.pages.clear();
        self.slots = [None; 2];
        self.code.truncate(self.globals_end);
        self.stats.flushes += 1;
    }

    /// The entries of the page of `words` compiled for wait states `wait`, compiled now if it
    /// is new; `None` if the code cache has no room for it.
    fn page(&mut self, words: [u16; PAGE_WORDS], wait: u8) -> Option<usize> {
        if let Some(&entries) = self.pages.get(&(words, wait)) {
            return Some(entries);
        }
        if self.code.remaining() < 256 * 1024 {
            self.flush();
        }
        let base = self.code.next_rx();
        let (code, entries) = emit_page(&words, wait, base, &self.env);
        let offset = self.code.append(&code)?;
        let entries = self.code.rx_base() + offset + entries;
        self.stats.pages_compiled += 1;
        self.stats.code_bytes += code.len() as u64;
        self.pages.insert((words, wait), entries);
        Some(entries)
    }

    /// `self` as `Any`, to get it back from the bus.
    pub fn from_engine(engine: Box<dyn Cx4Engine>) -> Option<Box<Self>> {
        (engine as Box<dyn Any>).downcast().ok()
    }
}

impl Cx4Engine for X64Cx4Jit {
    fn run(&mut self, chip: &mut Cx4, limit: u64, rom: &[u8]) -> u64 {
        let r = &mut chip.r;
        // The byte of an access that has ended comes to MBR before the next instruction, as
        // the interpreter has it.
        if let Some(b) = r.bus
            && b.ready_at <= r.cycles
        {
            r.mbr = b.value.unwrap_or(r.mbr);
            r.bus = None;
        }
        if r.skip || r.bus.is_some() {
            self.stats.declined += 1;
            return next(r);
        }
        let (cache, wait) = (usize::from(r.cache_page) % 2, r.wait);
        let id = chip.cache_id(cache);
        let entries = match self.slots[cache] {
            Some(s) if s.id == id && s.wait == wait => s.entries,
            _ => {
                let mut words = [0; PAGE_WORDS];
                words.copy_from_slice(&chip.r.cache[cache * PAGE_WORDS..][..PAGE_WORDS]);
                let Some(entries) = self.page(words, wait) else {
                    self.stats.declined += 1;
                    return next(&chip.r);
                };
                self.slots[cache] = Some(Slot { id, wait, entries });
                entries
            }
        };
        let r = &mut chip.r;
        let page = u32::from(r.tags[cache].unwrap_or(0));
        let entry = entries + ENTRY * usize::from(r.pc);
        let ctx = &mut *self.ctx;
        ctx.ram = r.ram.as_mut_ptr() as u64;
        ctx.regs = std::ptr::from_mut(r) as u64 + MIDDLE as u64;
        (ctx.rom, ctx.rom_len) = (rom.as_ptr() as u64, rom.len() as u64);
        ctx.limit = limit;
        (ctx.page, ctx.page_shifted) = (page, page << 8);
        ctx.bus_kind = 0;
        self.stats.runs += 1;
        // SAFETY: `entry` is an entry of a page of this cache; generated code reaches the chip's
        // state, its RAM and ROM only through the context, while nothing else uses them.
        let reason = unsafe { (self.enter)(ctx, entry as *const u8) };
        let r = &mut chip.r;
        if ctx.bus_kind != 0 {
            let value = (ctx.bus_kind == 1).then_some(ctx.bus_value as u8);
            r.bus = Some(BusAccess { ready_at: ctx.bus_at, value });
        }
        if reason == REST { limit } else { next(r) }
    }
}

// ---------------------------------------------------------------------- analysis

/// An access to the cartridge's bus under way in a stretch: the cycle at which it ends, from
/// the stretch's start, and whether it is a read, which brings a byte to MBR then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pend {
    due: u32,
    read: bool,
}

/// Where the code of a stretch is as an instruction starts: its cycle from the stretch's start,
/// and the access under way, before the instruction's start brings its byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct State {
    at: u32,
    pend: Option<Pend>,
}

impl State {
    /// The state once an access that has ended has brought its byte, as the instruction
    /// starts, and whether it brought one to MBR.
    fn delivered(self) -> (Self, bool) {
        match self.pend {
            Some(p) if p.due <= self.at => (Self { pend: None, ..self }, p.read),
            _ => (self, false),
        }
    }
}

/// What the compiler knows of an instruction of the page.
#[derive(Debug, Clone, Copy)]
struct Info {
    insn: Insn,
    /// A jump or call of the page goes to it, or a return: a stretch starts there.
    target: bool,
    /// A stretch starts there.
    start: bool,
    /// As it starts.
    state: State,
    /// The instruction its stretch starts at.
    stretch: usize,
    /// It is left to the interpreter.
    exit: bool,
    /// The code goes on to the next instruction after it, in state `after`.
    falls: bool,
    after: State,
    /// The state at the instruction after the next if it is a skip that skips that one, where
    /// that one is not the start of a stretch or the page's last.
    skipped: Option<State>,
    /// The flags that code may read after it before they are set again.
    live: u8,
}

/// Whether `kind` may jump.
fn jumps(kind: Kind) -> bool {
    matches!(kind, Kind::Jump | Kind::JumpZ | Kind::JumpC | Kind::JumpN | Kind::JumpV | Kind::Call | Kind::Return)
}

fn skips(kind: Kind) -> bool {
    matches!(kind, Kind::SkipV | Kind::SkipC | Kind::SkipZ | Kind::SkipN)
}

/// The state after `insn`, which starts in `s` (its access's byte brought) and does not jump,
/// with wait states `wait`.
fn transfer(insn: Insn, s: State, wait: u8) -> State {
    let access =
        |states: u8, read| State { at: s.at + 1, pend: Some(Pend { due: s.at + 1 + u32::from(states.max(1)), read }) };
    match insn.kind {
        Kind::Wait => match s.pend {
            Some(p) => State { at: p.due, pend: None },
            None => State { at: s.at + 1, pend: None },
        },
        Kind::ReadRom => access(wait >> 4, true),
        Kind::ReadRam => access(wait & 7, true),
        Kind::WriteRam => access(wait & 7, false),
        _ => State { at: s.at + 1, pend: s.pend },
    }
}

/// The flag that a jump, skip or call of condition `cond` reads.
fn flag_read(insn: Insn) -> u8 {
    match insn.kind {
        Kind::JumpZ | Kind::JumpN | Kind::SkipZ | Kind::SkipN => NZ,
        Kind::JumpC | Kind::SkipC => C,
        Kind::JumpV | Kind::SkipV => V,
        Kind::Call => match insn.slot {
            2 => 0,
            3 | 5 => NZ,
            4 => C,
            _ => V,
        },
        _ => 0,
    }
}

/// The flags that `insn` sets.
fn flags_set(insn: Insn) -> u8 {
    match insn.kind {
        Kind::Add | Kind::Sub | Kind::SubFrom | Kind::Cmp | Kind::CmpFrom => ALL,
        Kind::Xnor
        | Kind::Xor
        | Kind::And
        | Kind::Or
        | Kind::Shr
        | Kind::Sar
        | Kind::Ror
        | Kind::Shl
        | Kind::Sext8
        | Kind::Sext16 => NZ,
        _ => 0,
    }
}

/// The flags live where the code goes on to instruction `to` in state `from`, as
/// [`Em::go_on`] does: all of them if it leaves to the interpreter there.
fn live_on(info: &[Info], live_in: &[u8; PAGE_WORDS], from: State, to: usize) -> u8 {
    match info.get(to) {
        Some(t) if t.target && from.pend.is_none() => live_in[to],
        Some(t) if !t.target && t.state == from => live_in[to],
        _ => ALL,
    }
}

/// The flags live after instruction `i`, which code does not leave to the interpreter.
fn live_out(info: &[Info], live_in: &[u8; PAGE_WORDS], i: usize) -> u8 {
    let f = info[i];
    let on = if f.falls { live_on(info, live_in, f.after, i + 1) } else { 0 };
    match f.insn.kind {
        Kind::Jump => live_in[f.insn.imm as usize],
        Kind::JumpZ | Kind::JumpC | Kind::JumpN | Kind::JumpV | Kind::Call => live_in[f.insn.imm as usize] | on,
        Kind::Return => ALL,
        k if skips(k) => on | f.skipped.map_or(ALL, |s| live_on(info, live_in, s, i + 2)),
        _ => on,
    }
}

/// The instructions of the page of `words`, for wait states `wait`.
fn analyze(words: &[u16; PAGE_WORDS], wait: u8) -> Vec<Info> {
    let insns: Vec<Insn> = words.iter().map(|&w| Insn::decode(w)).collect();
    let mut target = [false; PAGE_WORDS];
    for (i, insn) in insns.iter().enumerate() {
        match insn.kind {
            Kind::Jump | Kind::JumpZ | Kind::JumpC | Kind::JumpN | Kind::JumpV => target[insn.imm as usize] = true,
            Kind::Call => {
                target[insn.imm as usize] = true;
                if i + 1 < PAGE_WORDS {
                    target[i + 1] = true;
                }
            }
            _ => {}
        }
    }
    let mut info: Vec<Info> = Vec::with_capacity(PAGE_WORDS);
    for (i, &insn) in insns.iter().enumerate() {
        let normal = i.checked_sub(1).map(|p| &info[p]).filter(|p| p.falls).map(|p| p.after);
        let by_skip = i.checked_sub(2).and_then(|p| info[p].skipped);
        let (start, state) = match normal.or(by_skip) {
            Some(s) if !target[i] => (false, s),
            _ => (true, State::default()),
        };
        let now = state.delivered().0;
        let exit = i == PAGE_WORDS - 1 || insn.kind == Kind::Step || (jumps(insn.kind) && now.pend.is_some());
        let falls = !exit && !matches!(insn.kind, Kind::Jump | Kind::Return);
        let after = if falls { transfer(insn, now, wait) } else { now };
        // The skip before, if it skips this instruction: on to the next.
        if let Some(p) = i.checked_sub(1)
            && skips(info[p].insn.kind)
            && info[p].falls
            && !target[i]
            && i < PAGE_WORDS - 1
        {
            info[p].skipped = Some(State { at: now.at + 1, pend: now.pend });
        }
        let stretch = if start { i } else { info[i - 1].stretch };
        info.push(Info { insn, target: target[i], start, state, stretch, exit, falls, after, skipped: None, live: 0 });
    }
    // The flags live after each instruction, as far as the page's jumps, calls and skips tell:
    // all of them where code may leave to the interpreter, which takes them all from the chip's
    // state: at an exit, after a return and at the start of a stretch, whose check may leave.
    let mut live_in = [0u8; PAGE_WORDS];
    loop {
        let mut changed = false;
        for i in (0..PAGE_WORDS).rev() {
            let f = info[i];
            let (out, into) = if f.exit {
                (ALL, ALL)
            } else {
                let out = live_out(&info, &live_in, i);
                (out, if f.start { ALL } else { flag_read(f.insn) | (out & !flags_set(f.insn)) })
            };
            info[i].live = out;
            if into != live_in[i] {
                live_in[i] = into;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    info
}

// ---------------------------------------------------------------------- code generation

/// Host addresses baked into generated code.
#[derive(Debug, Clone, Copy)]
struct Env {
    /// The exit routine: reached with the reason in eax, PC in ecx and the clock in r13.
    exit: usize,
    rom_byte: usize,
}

/// A flag that a jump, call or skip tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flag {
    Z,
    C,
    N,
    V,
}

/// Code emitted after the page's instructions.
#[derive(Debug, Clone, Copy)]
enum Later {
    /// Leave to the interpreter the instruction at `pc`, in `state`, with a skip pending if
    /// `skip`, for `reason`.
    Exit { pc: usize, state: State, skip: bool, reason: u32 },
    /// The path of the skip at `pc` that skips the next instruction.
    Skipped(usize),
}

struct Em<'a> {
    ops: Asm,
    base: usize,
    env: &'a Env,
    info: &'a [Info],
    /// The cycle of the last instruction of each stretch, by its start, from there.
    last: Vec<u32>,
    /// Each instruction's check of its stretch (for a start) and its code.
    check: Vec<DynamicLabel>,
    body: Vec<DynamicLabel>,
    entries: DynamicLabel,
    later: Vec<(DynamicLabel, Later)>,
}

/// The code of the page of `words` for wait states `wait`, to go at host address `base`, and the
/// offset in it of its entries.
fn emit_page(words: &[u16; PAGE_WORDS], wait: u8, base: usize, env: &Env) -> (Vec<u8>, usize) {
    let info = analyze(words, wait);
    let mut last = vec![0; PAGE_WORDS];
    for f in &info {
        last[f.stretch] = last[f.stretch].max(f.state.at);
    }
    let mut ops = Asm::new();
    let check = (0..PAGE_WORDS).map(|_| ops.new_dynamic_label()).collect();
    let body = (0..PAGE_WORDS).map(|_| ops.new_dynamic_label()).collect();
    let entries = ops.new_dynamic_label();
    let mut em = Em { ops, base, env, info: &info, last, check, body, entries, later: Vec::new() };
    for (i, f) in info.iter().enumerate() {
        if f.start {
            em.check(i);
        }
        let body = em.body[i];
        asm!(em.ops ; =>body);
        em.instruction(i);
    }
    em.emit_later();
    // The entries that are not a stretch's start check the rest of their stretch, from where
    // they come in.
    let mut to = Vec::with_capacity(PAGE_WORDS);
    for (i, f) in info.iter().enumerate() {
        if f.start {
            to.push(em.check[i]);
            continue;
        }
        let label = em.ops.new_dynamic_label();
        asm!(em.ops ; =>label);
        to.push(label);
        if f.exit || f.state.pend.is_some() {
            // The code assumes an access that the run did not leave under way.
            em.exit(i, State::default(), false, NEXT);
            continue;
        }
        let rest = em.last[f.stretch] - f.state.at;
        let leave = em.later_exit(i, State::default(), false, REST);
        em.clock(Rq::RAX, rest as i32);
        em.fused(|ops| asm!(ops ; cmp rax, QWORD [BYTE r14 + ctx::LIMIT]), |ops| asm!(ops ; jae =>leave));
        em.clock(Rq::R13, -(f.state.at as i32));
        em.jmp(em.body[i]);
    }
    em.emit_later();
    em.ops.align(ENTRY, 0xCC);
    let at = em.ops.offset().0;
    let entries = em.entries;
    asm!(em.ops ; =>entries);
    for (i, label) in to.into_iter().enumerate() {
        debug_assert_eq!(em.ops.offset().0, at + ENTRY * i);
        asm!(em.ops ; jmp =>label);
        em.ops.align(ENTRY, 0xCC);
    }
    (em.ops.finalize(), at)
}

impl Em<'_> {
    /// Emit the code left for after the page's instructions.
    fn emit_later(&mut self) {
        while let Some((label, later)) = self.later.pop() {
            asm!(self.ops ; =>label);
            match later {
                Later::Exit { pc, state, skip, reason } => self.exit(pc, state, skip, reason),
                Later::Skipped(i) => self.skipped(i),
            }
        }
    }

    /// The check of the stretch that starts at `i`: the run leaves the rest to the interpreter
    /// unless its last instruction starts before the limit.
    fn check(&mut self, i: usize) {
        let label = self.check[i];
        asm!(self.ops ; =>label);
        let leave = self.later_exit(i, State::default(), false, REST);
        let last = self.last[i] as i32;
        if last == 0 {
            self.fused(|ops| asm!(ops ; cmp r13, QWORD [BYTE r14 + ctx::LIMIT]), |ops| asm!(ops ; jae =>leave));
        } else {
            self.clock(Rq::RAX, last);
            self.fused(|ops| asm!(ops ; cmp rax, QWORD [BYTE r14 + ctx::LIMIT]), |ops| asm!(ops ; jae =>leave));
        }
    }

    /// `to` = the clock in r13 and `cycles` more, by a displacement of a byte if that reaches.
    fn clock(&mut self, to: Rq, cycles: i32) {
        match i8::try_from(cycles) {
            Ok(cycles) => asm!(self.ops ; lea Rq(to), [BYTE r13 + cycles]),
            Err(_) => asm!(self.ops ; lea Rq(to), [r13 + cycles]),
        }
    }

    /// Emit `cmp`, a compare or test, and the conditional jump `jcc` that fuses with it, inside
    /// a 32-byte chunk ([`align_fused`]).
    fn fused(&mut self, cmp: impl Fn(&mut Asm), jcc: impl FnOnce(&mut Asm)) {
        align_fused(&mut self.ops, self.base, cmp, jcc);
    }

    /// The same with a jump that takes a rel8 ([`align_fused_short`]).
    fn fused_short(&mut self, cmp: impl Fn(&mut Asm), jcc: impl FnOnce(&mut Asm)) {
        align_fused_short(&mut self.ops, self.base, cmp, jcc);
    }

    /// Jump to `label`, inside a 32-byte chunk.
    fn jmp(&mut self, label: DynamicLabel) {
        align_jump(&mut self.ops, self.base, 5);
        asm!(self.ops ; jmp =>label);
    }

    /// A label of code that leaves to the interpreter, emitted after the page's instructions.
    fn later_exit(&mut self, pc: usize, state: State, skip: bool, reason: u32) -> DynamicLabel {
        let label = self.ops.new_dynamic_label();
        self.later.push((label, Later::Exit { pc, state, skip, reason }));
        label
    }

    /// Leave the instruction at `pc` to the interpreter, the code being in `state`, a skip
    /// pending if `skip`, for `reason`.
    fn exit(&mut self, pc: usize, state: State, skip: bool, reason: u32) {
        if state.at != 0 {
            self.clock(Rq::R13, state.at as i32);
        }
        if let Some(p) = state.pend {
            self.clock(Rq::RAX, p.due as i32 - state.at as i32);
            asm!(self.ops
                ; mov QWORD [BYTE r14 + ctx::BUS_AT], rax
                ; mov DWORD [BYTE r14 + ctx::BUS_KIND], if p.read { 1 } else { 2 }
            );
        }
        if skip {
            asm!(self.ops ; mov BYTE [BYTE r15 + regs::SKIP], 1);
        }
        asm!(self.ops
            ; mov ecx, pc as i32
            ; mov eax, reason as i32
        );
        let at = self.ops.offset().0;
        let rel = self.env.exit as i64 - (self.base + at + 5) as i64;
        self.ops.push(0xE9);
        self.ops.extend((rel as i32).to_le_bytes());
    }

    /// The code goes on to instruction `to` from the code just emitted, in state `from`.
    /// `follows`: `to`'s code comes next.
    fn go_on(&mut self, from: State, to: usize, follows: bool) {
        let t = self.info[to];
        if t.target && from.pend.is_none() {
            if from.at != 0 {
                self.clock(Rq::R13, from.at as i32);
            }
            if !follows {
                self.jmp(self.check[to]);
            }
        } else if !t.target && t.state == from {
            if !follows {
                self.jmp(self.body[to]);
            }
        } else {
            self.exit(to, from, false, NEXT);
        }
    }

    /// Bring the byte of the access that has ended to MBR.
    fn deliver(&mut self) {
        asm!(self.ops
            ; mov eax, DWORD [BYTE r14 + ctx::BUS_VALUE]
            ; mov BYTE [BYTE r15 + regs::MBR], al
        );
    }

    /// The skipped path of the skip at `i`: the next instruction takes a cycle, doing nothing.
    fn skipped(&mut self, i: usize) {
        let f = self.info[i];
        let j = i + 1;
        match f.skipped {
            None => self.exit(j, f.after, true, NEXT),
            Some(s) => {
                if self.info[j].state.delivered().1 {
                    self.deliver();
                }
                self.go_on(s, j + 1, false);
            }
        }
    }

    /// Test `flag`, which leaves ZF clear if it is set, but Z set.
    fn test(ops: &mut Asm, flag: Flag) {
        match flag {
            Flag::Z => asm!(ops ; test r12d, MASK as i32),
            Flag::N => asm!(ops ; test r12d, N_BITS),
            Flag::C => asm!(ops ; test bpl, bpl),
            Flag::V => asm!(ops ; cmp BYTE [BYTE r15 + regs::V], 0),
        }
    }

    /// Jump to `label` if `flag` is `value`.
    fn branch(&mut self, flag: Flag, value: bool, label: DynamicLabel) {
        let test = |ops: &mut Asm| Self::test(ops, flag);
        if (flag == Flag::Z) == value {
            self.fused(test, |ops| asm!(ops ; jz =>label));
        } else {
            self.fused(test, |ops| asm!(ops ; jnz =>label));
        }
    }

    /// Jump to `not_taken`, close by, unless `flag` is set.
    fn unless(&mut self, flag: Flag) {
        let test = |ops: &mut Asm| Self::test(ops, flag);
        if flag == Flag::Z {
            self.fused_short(test, |ops| asm!(ops ; jnz BYTE >not_taken));
        } else {
            self.fused_short(test, |ops| asm!(ops ; jz BYTE >not_taken));
        }
    }

    /// Go to the target `to` of a jump or call taken at cycle `at` of the stretch.
    fn taken(&mut self, at: u32, to: u32) {
        self.clock(Rq::R13, at as i32 + 3);
        self.jmp(self.check[to as usize]);
    }

    /// Load register slot `s` ORed with `imm`, the operand of an instruction, into the low 32
    /// bits of register `r`.
    fn load(&mut self, r: Rq, s: u8, imm: u32) {
        if s == slot::ZERO {
            asm!(self.ops ; mov Rd(r), imm as i32);
            return;
        }
        debug_assert_eq!(imm, 0, "a register operand ORs nothing");
        let (at, bytes) = field(s);
        match bytes {
            4 => asm!(self.ops ; mov Rd(r), DWORD [BYTE r15 + at]),
            2 => asm!(self.ops ; movzx Rd(r), WORD [BYTE r15 + at]),
            _ => asm!(self.ops ; movzx Rd(r), BYTE [BYTE r15 + at]),
        }
    }

    /// Store the low 32 bits of register `r`, which hold no more bits than register slot `s` has,
    /// to it.
    fn store(&mut self, s: u8, r: Rq) {
        let (at, bytes) = field(s);
        match bytes {
            4 => asm!(self.ops ; mov DWORD [BYTE r15 + at], Rd(r)),
            2 => asm!(self.ops ; mov WORD [BYTE r15 + at], Rw(r)),
            _ => asm!(self.ops ; mov BYTE [BYTE r15 + at], Rb(r)),
        }
    }

    /// Set N and Z from eax, if live after the instruction.
    fn nz(&mut self, live: u8) {
        if live & NZ != 0 {
            asm!(self.ops ; mov r12d, eax);
        }
    }

    /// The address in the RAM of an access at A or at DPR plus the immediate, in eax (12 bits).
    fn ram_address(&mut self, at_a: bool, imm: u32) {
        if at_a {
            asm!(self.ops ; movzx eax, bx);
        } else {
            asm!(self.ops
                ; movzx eax, WORD [BYTE r15 + regs::DPR]
                ; add eax, imm as i32
            );
        }
        asm!(self.ops ; and eax, 0xFFF);
    }

    /// The code of instruction `i`.
    fn instruction(&mut self, i: usize) {
        let f = self.info[i];
        if f.exit {
            self.exit(i, f.state, false, NEXT);
            return;
        }
        let (now, deliver) = f.state.delivered();
        if deliver {
            self.deliver();
        }
        let (insn, at, live) = (f.insn, now.at, f.live);
        let shift = insn.shift as i8;
        match insn.kind {
            Kind::Nop | Kind::Step => {}
            Kind::Jump => {
                self.taken(at, insn.imm);
                return;
            }
            Kind::JumpZ | Kind::JumpC | Kind::JumpN | Kind::JumpV => {
                let flag = match insn.kind {
                    Kind::JumpZ => Flag::Z,
                    Kind::JumpC => Flag::C,
                    Kind::JumpN => Flag::N,
                    _ => Flag::V,
                };
                self.unless(flag);
                self.taken(at, insn.imm);
                asm!(self.ops ; not_taken:);
            }
            Kind::Call => {
                let flag = match insn.slot {
                    2 => None,
                    3 => Some(Flag::Z),
                    4 => Some(Flag::C),
                    5 => Some(Flag::N),
                    _ => Some(Flag::V),
                };
                if let Some(flag) = flag {
                    self.unless(flag);
                }
                // The return address: the program page that runs and the next instruction.
                asm!(self.ops
                    ; movzx eax, BYTE [BYTE r15 + regs::SP]
                    ; and eax, (STACK - 1) as i32
                    ; mov ecx, DWORD [BYTE r14 + ctx::PAGE_SHIFTED]
                    ; or ecx, (i + 1) as i32
                    ; mov DWORD [BYTE r15 + rax * 4 + regs::STACK], ecx
                    ; inc eax
                    ; and eax, (STACK - 1) as i32
                    ; mov BYTE [BYTE r15 + regs::SP], al
                );
                self.taken(at, insn.imm);
                asm!(self.ops ; not_taken:);
            }
            Kind::Return => {
                // To another program page, by the interpreter.
                let away = self.later_exit(i, now, false, NEXT);
                asm!(self.ops
                    ; movzx eax, BYTE [BYTE r15 + regs::SP]
                    ; dec eax
                    ; and eax, (STACK - 1) as i32
                    ; mov ecx, DWORD [BYTE r15 + rax * 4 + regs::STACK]
                    ; mov edx, ecx
                    ; shr edx, 8
                    ; and edx, i32::from(P_MASK)
                );
                self.fused(|ops| asm!(ops ; cmp edx, DWORD [BYTE r14 + ctx::PAGE]), |ops| asm!(ops ; jne =>away));
                let entries = self.entries;
                asm!(self.ops
                    ; mov BYTE [BYTE r15 + regs::SP], al
                    ; movzx ecx, cl
                );
                self.clock(Rq::R13, at as i32 + 3);
                asm!(self.ops
                    ; lea rdx, [=>entries]
                    ; lea rdx, [rdx + rcx * 8]
                    ; jmp rdx
                );
                return;
            }
            Kind::SkipV | Kind::SkipC | Kind::SkipZ | Kind::SkipN => {
                let flag = match insn.kind {
                    Kind::SkipV => Flag::V,
                    Kind::SkipC => Flag::C,
                    Kind::SkipZ => Flag::Z,
                    _ => Flag::N,
                };
                let label = self.ops.new_dynamic_label();
                self.later.push((label, Later::Skipped(i)));
                self.branch(flag, insn.imm != 0, label);
            }
            Kind::Wait => {
                if now.pend.is_some_and(|p| p.read) {
                    self.deliver();
                }
            }
            Kind::IncMar => asm!(self.ops
                ; mov eax, DWORD [BYTE r15 + regs::MAR]
                ; inc eax
                ; and eax, MASK as i32
                ; mov DWORD [BYTE r15 + regs::MAR], eax
            ),
            // A compare whose flags no instruction reads does nothing.
            Kind::Cmp | Kind::CmpFrom if live == 0 => {}
            Kind::Add | Kind::Sub | Kind::Cmp | Kind::SubFrom | Kind::CmpFrom => {
                // In the top 24 bits, where the host's carry and overflow are the chip's.
                let from_operand = matches!(insn.kind, Kind::SubFrom | Kind::CmpFrom);
                let (x, y) = if from_operand { (Rq::RCX, Rq::RAX) } else { (Rq::RAX, Rq::RCX) };
                asm!(self.ops
                    ; mov Rd(x), ebx
                    ; shl Rd(x), shift + 8
                );
                self.load(y, insn.slot, insn.imm);
                asm!(self.ops ; shl Rd(y), 8);
                if insn.kind == Kind::Add {
                    asm!(self.ops ; add eax, ecx);
                    if live & C != 0 {
                        asm!(self.ops ; setc bpl);
                    }
                } else {
                    asm!(self.ops ; sub eax, ecx);
                    if live & C != 0 {
                        asm!(self.ops ; setnc bpl);
                    }
                }
                if live & V != 0 {
                    asm!(self.ops ; seto BYTE [BYTE r15 + regs::V]);
                }
                asm!(self.ops ; shr eax, 8);
                if !matches!(insn.kind, Kind::Cmp | Kind::CmpFrom) {
                    asm!(self.ops ; mov ebx, eax);
                }
                self.nz(live);
            }
            Kind::Sext8 | Kind::Sext16 => {
                if insn.kind == Kind::Sext8 {
                    asm!(self.ops ; movsx eax, bl);
                } else {
                    asm!(self.ops ; movsx eax, bx);
                }
                asm!(self.ops
                    ; and eax, MASK as i32
                    ; mov ebx, eax
                );
                self.nz(live);
            }
            Kind::MovA => self.load(Rq::RBX, insn.slot, insn.imm),
            Kind::MovMbr => {
                self.load(Rq::RAX, insn.slot, insn.imm);
                asm!(self.ops ; mov BYTE [BYTE r15 + regs::MBR], al);
            }
            Kind::MovMar => {
                self.load(Rq::RAX, insn.slot, insn.imm);
                asm!(self.ops ; mov DWORD [BYTE r15 + regs::MAR], eax);
            }
            Kind::MovP => {
                self.load(Rq::RAX, insn.slot, insn.imm);
                asm!(self.ops
                    ; and eax, i32::from(P_MASK)
                    ; mov WORD [BYTE r15 + regs::P], ax
                );
            }
            Kind::ReadRom => {
                // ROM at MAR as LoROM decodes it, read by the helper past the ROM's end, where
                // it mirrors.
                let rom_byte = self.env.rom_byte as i64;
                asm!(self.ops
                    ; mov eax, DWORD [BYTE r15 + regs::MAR]
                    ; mov ecx, eax
                    ; shr ecx, 1
                    ; and ecx, 0x3F_8000
                    ; and eax, 0x7FFF
                    ; or eax, ecx
                    ; cmp rax, QWORD [BYTE r14 + ctx::ROM_LEN]
                    ; jae BYTE >mirrored
                    ; mov rcx, QWORD [BYTE r14 + ctx::ROM]
                    ; movzx eax, BYTE [rcx + rax]
                    ; jmp BYTE >read
                    ; mirrored:
                    ; mov rdi, r14
                    ; mov esi, DWORD [BYTE r15 + regs::MAR]
                    ; mov rax, QWORD rom_byte
                    ; call rax
                    ; read:
                    ; mov DWORD [BYTE r14 + ctx::BUS_VALUE], eax
                );
            }
            Kind::ReadRam => asm!(self.ops ; mov DWORD [BYTE r14 + ctx::BUS_VALUE], 0),
            Kind::WriteRam => {}
            Kind::LdRambA | Kind::LdRambDpr => {
                self.ram_address(insn.kind == Kind::LdRambA, insn.imm);
                // Past the 3 KiB of RAM, 0.
                asm!(self.ops
                    ; xor ecx, ecx
                    ; cmp eax, RAM_SIZE as i32
                    ; jae BYTE >out
                    ; mov rdx, QWORD [BYTE r14 + ctx::RAM]
                    ; movzx ecx, BYTE [rdx + rax]
                    ; out:
                    ; shl ecx, shift
                    ; mov eax, DWORD [BYTE r15 + regs::RAMB]
                    ; and eax, !(0xFF << insn.shift)
                    ; or eax, ecx
                    ; mov DWORD [BYTE r15 + regs::RAMB], eax
                );
            }
            Kind::StRamA | Kind::StRamDpr => {
                self.ram_address(insn.kind == Kind::StRamA, insn.imm);
                asm!(self.ops
                    ; cmp eax, RAM_SIZE as i32
                    ; jae BYTE >out
                    ; mov ecx, DWORD [BYTE r15 + regs::RAMB]
                    ; shr ecx, shift
                    ; mov rdx, QWORD [BYTE r14 + ctx::RAM]
                    ; mov BYTE [rdx + rax], cl
                    ; out:
                );
            }
            Kind::LdRomA => {
                let data_rom = DATA_ROM.as_ptr() as i64;
                asm!(self.ops
                    ; mov eax, ebx
                    ; and eax, 0x3FF
                    ; mov rcx, QWORD data_rom
                    ; mov eax, DWORD [rcx + rax * 4]
                    ; mov DWORD [BYTE r15 + regs::ROMB], eax
                );
            }
            Kind::LdRom => {
                let v = DATA_ROM[(insn.imm & 0x3FF) as usize];
                asm!(self.ops ; mov DWORD [BYTE r15 + regs::ROMB], v as i32);
            }
            Kind::SetPLo | Kind::SetPHi => {
                self.load(Rq::RCX, insn.slot, insn.imm);
                if insn.kind == Kind::SetPLo {
                    asm!(self.ops
                        ; movzx eax, WORD [BYTE r15 + regs::P]
                        ; and eax, 0x7F00
                        ; and ecx, 0xFF
                    );
                } else {
                    asm!(self.ops
                        ; movzx eax, WORD [BYTE r15 + regs::P]
                        ; and eax, 0xFF
                        ; and ecx, 0x7F
                        ; shl ecx, 8
                    );
                }
                asm!(self.ops
                    ; or eax, ecx
                    ; mov WORD [BYTE r15 + regs::P], ax
                );
            }
            Kind::Mul => {
                // MACH:MACL = A × the operand, as signed numbers of 24 bits.
                asm!(self.ops
                    ; mov eax, ebx
                    ; shl eax, 8
                    ; sar eax, 8
                    ; movsxd rax, eax
                );
                if insn.slot == slot::ZERO {
                    let y = ((insn.imm << 8) as i32) >> 8;
                    asm!(self.ops ; imul rax, rax, y);
                } else {
                    self.load(Rq::RCX, insn.slot, insn.imm);
                    asm!(self.ops
                        ; shl ecx, 8
                        ; sar ecx, 8
                        ; movsxd rcx, ecx
                        ; imul rax, rcx
                    );
                }
                asm!(self.ops
                    ; mov ecx, eax
                    ; and ecx, MASK as i32
                    ; mov DWORD [BYTE r15 + regs::MACL], ecx
                    ; sar rax, 24
                    ; and eax, MASK as i32
                    ; mov DWORD [BYTE r15 + regs::MACH], eax
                );
            }
            Kind::Xnor | Kind::Xor | Kind::And | Kind::Or => {
                asm!(self.ops ; mov eax, ebx);
                if shift != 0 {
                    asm!(self.ops
                        ; shl eax, shift
                        ; and eax, MASK as i32
                    );
                }
                self.load(Rq::RCX, insn.slot, insn.imm);
                match insn.kind {
                    Kind::Xnor => asm!(self.ops
                        ; xor eax, ecx
                        ; not eax
                        ; and eax, MASK as i32
                    ),
                    Kind::Xor => asm!(self.ops ; xor eax, ecx),
                    Kind::And => asm!(self.ops ; and eax, ecx),
                    _ => asm!(self.ops ; or eax, ecx),
                }
                asm!(self.ops ; mov ebx, eax);
                self.nz(live);
            }
            Kind::Shr | Kind::Sar | Kind::Ror | Kind::Shl => {
                // The count in ecx: the operand's low 5 bits, none past 24.
                if insn.slot == slot::ZERO {
                    let count = insn.imm & 0x1F;
                    let count = if count > 24 { 0 } else { count };
                    asm!(self.ops ; mov ecx, count as i32);
                } else {
                    self.load(Rq::RCX, insn.slot, insn.imm);
                    asm!(self.ops
                        ; and ecx, 0x1F
                        ; xor edx, edx
                        ; cmp ecx, 24
                        ; cmova ecx, edx
                    );
                }
                match insn.kind {
                    Kind::Shr => asm!(self.ops
                        ; mov eax, ebx
                        ; shr eax, cl
                    ),
                    Kind::Sar => asm!(self.ops
                        ; mov eax, ebx
                        ; shl eax, 8
                        ; sar eax, 8
                        ; sar eax, cl
                        ; and eax, MASK as i32
                    ),
                    Kind::Ror => asm!(self.ops
                        ; mov eax, ebx
                        ; shr eax, cl
                        ; mov edx, ebx
                        ; neg ecx
                        ; add ecx, 24
                        ; shl edx, cl
                        ; or eax, edx
                        ; and eax, MASK as i32
                    ),
                    _ => asm!(self.ops
                        ; mov eax, ebx
                        ; shl eax, cl
                        ; and eax, MASK as i32
                    ),
                }
                asm!(self.ops ; mov ebx, eax);
                self.nz(live);
            }
            Kind::Store | Kind::StoreMbr => {
                if insn.kind == Kind::Store {
                    asm!(self.ops ; mov eax, ebx);
                } else {
                    asm!(self.ops ; movzx eax, BYTE [BYTE r15 + regs::MBR]);
                }
                asm!(self.ops ; and eax, insn.imm as i32);
                self.store(insn.slot, Rq::RAX);
            }
            Kind::Swap => {
                let at = field(insn.slot).0;
                asm!(self.ops
                    ; mov eax, DWORD [BYTE r15 + at]
                    ; mov DWORD [BYTE r15 + at], ebx
                    ; mov ebx, eax
                );
            }
            Kind::Clear => asm!(self.ops
                ; xor ebx, ebx
                ; mov WORD [BYTE r15 + regs::DPR], 0
                ; mov WORD [BYTE r15 + regs::P], 0
                ; mov DWORD [BYTE r15 + regs::RAMB], 0
            ),
        }
        if f.falls {
            self.go_on(f.after, i + 1, true);
        }
    }
}

/// The displacement from r15 of the register in slot `s` and its bytes.
fn field(s: u8) -> (i8, u8) {
    match s {
        0..=15 => (regs::GPR + 4 * s as i8, 4),
        slot::MACH => (regs::MACH, 4),
        slot::MACL => (regs::MACL, 4),
        slot::MBR => (regs::MBR, 1),
        slot::ROMB => (regs::ROMB, 4),
        slot::RAMB => (regs::RAMB, 4),
        slot::MAR => (regs::MAR, 4),
        slot::DPR => (regs::DPR, 2),
        slot::P => (regs::P, 2),
        _ => unreachable!("slot {s} holds no register"),
    }
}

/// The routines that enter generated code and leave it: their code, and the offsets of the
/// entry and of the exit.
fn emit_globals() -> (Vec<u8>, usize, usize) {
    let mut ops = Asm::new();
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
        ; mov r15, QWORD [BYTE r14 + ctx::REGS]
        ; mov r13, QWORD [BYTE r15 + regs::CYCLES]
        ; mov ebx, DWORD [BYTE r15 + regs::A]
        ; movzx r12d, BYTE [BYTE r15 + regs::Z]
        ; xor r12d, 1
        ; movzx eax, BYTE [BYTE r15 + regs::N]
        ; shl eax, 24
        ; or r12d, eax
        ; movzx ebp, BYTE [BYTE r15 + regs::C]
        ; jmp rsi
    );
    ops.align(16, 0xCC);
    let exit = ops.offset().0;
    asm!(ops
        ; mov QWORD [BYTE r15 + regs::CYCLES], r13
        ; mov BYTE [BYTE r15 + regs::PC], cl
        ; mov DWORD [BYTE r15 + regs::A], ebx
        ; test r12d, MASK as i32
        ; setz BYTE [BYTE r15 + regs::Z]
        ; test r12d, N_BITS
        ; setnz BYTE [BYTE r15 + regs::N]
        ; mov BYTE [BYTE r15 + regs::C], bpl
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
        ; ret
    );
    (ops.finalize(), enter, exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page of `code` then stops.
    fn page(code: &[u16]) -> [u16; PAGE_WORDS] {
        let mut words = [0xFC00; PAGE_WORDS];
        words[..code.len()].copy_from_slice(code);
        words
    }

    #[test]
    fn stretches_start_at_targets_and_return_addresses() {
        // 0: mov A,#1; 1: call 5; 2: jmp 0; 3: stop; 5: ret
        let words = page(&[0x6401, 0x2805, 0x0800, 0xFC00, 0xFC00, 0x3C00]);
        let info = analyze(&words, 0x44);
        assert!(info[0].target && info[2].target && info[5].target);
        assert!(info[0].start && !info[1].start && info[2].start && info[5].start);
        assert_eq!((info[1].state.at, info[1].stretch), (1, 0));
        assert!(info[3].exit && info[255].exit);
    }

    #[test]
    fn a_read_of_rom_brings_its_byte_as_the_wait_states_end() {
        // read ROM; inc MAR; wait; mov A,MBR
        let words = page(&[0x612E, 0x4000, 0x1C00, 0x6003]);
        let info = analyze(&words, 0x30);
        assert_eq!(info[1].state.pend, Some(Pend { due: 4, read: true }));
        // The wait takes the cycles up to the end of the read.
        assert_eq!(info[3].state, State { at: 4, pend: None });
        let info = analyze(&words, 0x10);
        // Over by the wait: it takes a cycle.
        assert_eq!(info[2].state, State { at: 2, pend: Some(Pend { due: 2, read: true }) });
        assert_eq!(info[3].state, State { at: 3, pend: None });
    }

    #[test]
    fn flags_set_again_before_they_are_read_are_not_live() {
        // 0: add #1; 1: sub #2; 2: and #3; 3: stop
        let info = analyze(&page(&[0x8401, 0x9402, 0xB403]), 0);
        assert_eq!(info[0].live, 0, "the subtraction sets them all again");
        assert_eq!(info[1].live, C | V, "the AND sets N and Z again");
        // The stop leaves to the interpreter, which takes them all.
        assert_eq!(info[2].live, ALL);
        // 0: add #1; 1: cmp #2; 2: jmpC 0: the jump goes to the start of a stretch, whose
        // check may leave to the interpreter.
        let info = analyze(&page(&[0x8401, 0x5402, 0x1000]), 0);
        assert_eq!(info[0].live, 0);
        assert_eq!(info[1].live, ALL);
    }
}
