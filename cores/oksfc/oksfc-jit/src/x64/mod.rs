//! The x86-64 backend: the code cache and the dispatcher that runs compiled blocks between the
//! interpreter's instructions.

pub mod cx4;
mod cycles;
mod emit;
pub mod gsu;
pub mod sa1;
mod seen;

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use ok_jit_x64::fault::{self, FaultTable, Registration, Site};
use ok_jit_x64::{CodeMemory, map_ready};
use oksfc_core::Snes;
use oksfc_core::arena::{ATTR_READ, ATTR_WRITE, Arena, PAGE_SHIFT, PAGE_SIZE, PAGES};
use oksfc_core::bus::{Ahead, HblankPoll, SLOW, SysBus, speed};
use oksfc_core::cart::MapMode;
use oksfc_core::cpu::{self, Cpu, flags};
use oksfc_core::obc1;

use crate::ctx::{ExitReason, JitCtx, Targets};
use crate::frontend::{
    BlockKey, Insn, Kind, Mode, PollLoop, StackReg, Transfer, code_byte, decode_block, poll_loop, poll_loop_of_two,
};
use crate::{Dispatched, JitConfig, JitError, JitStats};
use cx4::X64Cx4Jit as Cx4Jit;
use cycles::Cycles;
use emit::{
    ALU_REGISTERS, ALU_SYNC, CALL_DECLINE, CALL_WIDE, CALL_WRITE, Emitted, Env, IO_FETCHED, Processor, emit_block,
    emit_call, emit_globals, emit_pass,
};
use gsu::X64GsuJit as GsuJit;
use sa1::X64Sa1Jit as Sa1Jit;
use seen::Seen;

type EnterFn = unsafe extern "sysv64" fn(*mut JitCtx, *const u8) -> u32;

/// The code cache's size.
const CACHE_SIZE: usize = 32 << 20;
/// How much of the S-CPU's code cache, and of the SA-1's, [`X64Jit::prepare`] has ready: more than
/// most games have compiled after a minute.
const READY: usize = 2 << 20;
/// How many entries [`X64Jit::blocks`] has room for from the start, and the other maps by what they
/// hold beside it: none of 46 runs of games had more than 6559 blocks, 17626 instructions inside
/// them and 1748 blocks to come that exits lead to. 2.5 MB.
const ROOM: usize = 7 << 11;

/// The times the code of a block in RAM may change before it is left to the interpreter: code
/// that the program changes as it runs (an operand rewritten on each pass of a loop) would
/// otherwise be compiled again and again.
const MAX_RECOMPILES: u32 = 16;

/// The instructions that the interpreter runs before the pages of ROM whose mapping the bus put
/// off are mapped, for compiled code to go on: these take a fraction of the time that mapping
/// the pages does, and Star Ocean has its banks back after 11 to 45.
const PUT_OFF: usize = 64;

/// [`X64Jit::code_tags`] of a page that no code was decoded from.
const NO_CODE: u64 = u64::MAX;
/// [`X64Jit::code_tags`] of a page that code was decoded from with different tags: some of it is
/// stale.
const MIXED: u64 = u64::MAX - 1;

/// A map keyed by [`BlockKey`].
type KeyMap<V> = HashMap<BlockKey, V, BuildHasherDefault<KeyHasher>>;

/// The hasher of [`KeyMap`]: the dispatcher looks a block up before each run of compiled
/// code, and the standard maps' SipHash, which withstands keys chosen to collide, made games
/// take 2-4% longer. Keys come from the game's code, and need only be spread: a multiply by
/// an odd constant mixes each bit of the key into the bits above it, and the rotation brings
/// the best-mixed bits down to the bottom, where the map takes a key's bucket from.
#[derive(Debug, Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b.into());
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

/// Has room for `room` entries in `map`, in memory that is there, with entries of `value` while it
/// is touched.
fn have_ready<V>(map: &mut KeyMap<V>, room: usize, value: impl Fn() -> V) {
    map_ready(map, room, |pc| (BlockKey { pc, m8: false, x8: false, memsel: false }, value()));
}

/// A compiled block: its entry, the pages of its code with their tags when it was compiled (a
/// page mapped otherwise since makes it stale), and the exits linked to it (the cache offsets
/// of their jumps' rel32).
#[derive(Debug)]
struct Compiled {
    entry: usize,
    len: usize,
    pages: Vec<(usize, u32)>,
    incoming: Vec<usize>,
}

/// An instruction after the first of a compiled block of code in ROM: the block's key, the
/// entry it was compiled at, and the offset in its code where the code of the instruction
/// starts, which runs the block from the instruction on.
#[derive(Debug, Clone, Copy)]
struct Within {
    block: BlockKey,
    entry: usize,
    start: usize,
}

/// What the dispatcher does at a block's key.
#[derive(Debug)]
enum Entry {
    Compiled(Compiled),
    /// A polling loop in the pages given with their tags, which [`X64Jit::poll`] runs; in RAM,
    /// as long as its bytes are still these.
    Poll(PollLoop, Vec<(usize, u32)>, Option<Vec<u8>>),
    /// The interpreter runs the code, as it was in the pages given with their tags (none for
    /// code in RAM that changed too often).
    Interpret(Vec<(usize, u32)>),
}

impl Entry {
    /// The pages of the code, with their tags when it was decoded.
    fn pages(&self) -> &[(usize, u32)] {
        match self {
            Entry::Compiled(b) => &b.pages,
            Entry::Poll(_, pages, _) | Entry::Interpret(pages) => pages,
        }
    }
}

/// Slots of [`X64Jit::recent`]: 128 KiB of them.
const RECENT: usize = 4096;

/// A slot of [`X64Jit::recent`]: a block's key ([`BlockKey::packed`], 0 in an empty slot), the tag
/// of the page of its code when the dispatcher found what to do there, and that.
#[derive(Debug, Clone, Copy)]
struct Recent {
    key: u32,
    tag: u32,
    found: Found,
}

// Two to a cache line.
const _: () = assert!(size_of::<Recent>() == 32);

impl Default for Recent {
    fn default() -> Self {
        Self { key: 0, tag: 0, found: Found::Interpret }
    }
}

/// What a slot of [`X64Jit::recent`] has the dispatcher do.
#[derive(Debug, Clone, Copy)]
enum Found {
    /// Compiled code, at this entry.
    Run(usize),
    Interpret,
    Poll(PollLoop),
    /// A polling loop in RAM, as long as the 8 bytes at its key ([`eight_bytes`]), which hold
    /// its code, are still these.
    PollInRam(PollLoop, u64),
}

/// The slot of a key from [`BlockKey::packed`] in [`X64Jit::recent`].
fn recent_slot(key: u32) -> usize {
    (u64::from(key).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - RECENT.trailing_zeros())) as usize
}

/// The page of the first instruction at `key`.
fn first_page(key: BlockKey) -> usize {
    (key.pc >> PAGE_SHIFT) as usize
}

/// The 8 bytes at `pc`, in its page, which a plain load reads.
///
/// # Safety
///
/// The page of `pc` must have [`ATTR_READ`] and hold the 8 bytes.
unsafe fn eight_bytes(arena: &Arena, pc: u32) -> u64 {
    // SAFETY: a page with ATTR_READ is mapped readable, and the caller says it holds them.
    unsafe { arena.base().add(pc as usize).cast::<u64>().read_unaligned() }
}

/// Keep in `recent` what `entry` has the dispatcher do at `key`, if that holds as long as the
/// page of `key` shows what it does now: the interpreter, which [`X64Jit::block`] keeps to
/// whatever the pages show, and compiled code and polling loops whose bytes all lie in that
/// page; for a loop in RAM, as long as the 8 bytes at `key`, which hold its own and a plain
/// load reads, stay the same too.
fn remember(recent: &mut [Recent; RECENT], arena: &Arena, key: BlockKey, entry: &Entry) {
    let (page, tag) = (first_page(key), arena.tag(first_page(key)));
    let in_page = |pages: &[(usize, u32)]| pages == [(page, tag)];
    let found = match entry {
        Entry::Interpret(_) => Found::Interpret,
        Entry::Compiled(b) if in_page(&b.pages) => Found::Run(b.entry),
        &Entry::Poll(l, ref pages, None) if in_page(pages) => Found::Poll(l),
        &Entry::Poll(l, ref pages, Some(ref check))
            if in_page(pages)
                && check.len() <= 8
                && key.pc as usize % PAGE_SIZE <= PAGE_SIZE - 8
                && arena.attr(key.pc) & ATTR_READ != 0 =>
        {
            // SAFETY: just checked.
            Found::PollInRam(l, unsafe { eight_bytes(arena, key.pc) })
        }
        _ => return,
    };
    let key = key.packed();
    recent[recent_slot(key)] = Recent { key, tag, found };
}

/// The pages still show what they did when their tags were taken.
fn fresh(arena: &Arena, pages: &[(usize, u32)]) -> bool {
    pages.iter().all(|&(p, tag)| arena.tag(p) == tag)
}

/// Whether the plain access of the operand of each instruction of a block, in their order, faults
/// as `cpu` enters the block, where its address is known: with the data bank and the direct page
/// that `cpu` has, until an instruction loads others. Its site then goes to its thunk from the
/// start ([`emit_block`]), as a fault, which takes some 1.5 µs, would have it do: the frames in
/// which Tales of Phantasia starts a scene had up to 191, and took 1.1 ms rather than 0.8 ms.
fn faults(arena: &Arena, cpu: &Cpu) -> impl FnMut(&Insn) -> bool {
    let (mut db, mut d) = (Some(cpu.db), Some(cpu.d));
    move |insn| {
        match insn.kind {
            Kind::Pull(StackReg::Db) => db = None,
            Kind::Pull(StackReg::D) | Kind::Transfer(Transfer::Tcd) => d = None,
            _ => {}
        }
        let Some((mode, write, _)) = insn.operand_access() else { return false };
        let addr = match mode {
            Mode::Abs => db.map(|db| u32::from(db) << 16 | insn.operand()),
            Mode::Long => Some(insn.operand()),
            Mode::Dp => d.map(|d| d.wrapping_add(insn.operand() as u16).into()),
            _ => None,
        };
        addr.is_some_and(|addr| arena.attr(addr) & if write { ATTR_WRITE } else { ATTR_READ } == 0)
    }
}

/// What [`X64Jit::block`] found.
#[derive(Debug, Clone, Copy)]
enum Dispatch {
    /// Compiled code, at this entry.
    Run(usize),
    Poll(PollLoop),
    /// The interpreter runs the instruction there.
    Interpret,
    /// New code, which the interpreter runs up to a jump.
    New,
}

#[derive(Debug)]
pub struct X64Jit {
    /// First, as fields drop in order: the fault handler must stop matching the cache's range
    /// before `code` unmaps it and `faults` is freed.
    _registration: Registration,
    code: CodeMemory,
    faults: Box<FaultTable>,
    enter: EnterFn,
    /// The routines of [`emit_globals`].
    exit: usize,
    not_found: usize,
    /// The routines of [`emit_pass`] and of [`emit_call`] for the multiplier and divider
    /// ([`alu_access`]), for the OBC1 ([`obc1_access`]) and for the rest of what is not memory
    /// ([`io_access`]).
    pass: usize,
    alu: usize,
    obc1: usize,
    io: usize,
    moves: usize,
    globals_end: usize,
    blocks: KeyMap<Entry>,
    /// The code that is new, which the interpreter runs; `None` to compile it at once
    /// ([`JitConfig::eager`]).
    seen: Option<Seen>,
    /// What the dispatcher found last at the keys whose slots these are, for those that the
    /// page of their first instruction tells to be still so ([`remember`]). Looking in
    /// `blocks` took games 3-7% of their time, half of it waiting for the memory that holds a
    /// key's entry and its pages, out of the caches among some 20,000 others.
    recent: Box<[Recent; RECENT]>,
    /// Exits (the cache offsets of their jumps' rel32) waiting for the blocks they lead to.
    unlinked: KeyMap<Vec<usize>>,
    /// The blocks that compiled code goes on in after a return or a jump through a pointer, none
    /// without [`X64Jit::linking`].
    targets: Targets,
    /// The instructions inside compiled blocks of code in ROM, by their keys: what the
    /// dispatcher finds at one is the rest of its block's code ([`X64Jit::compile`]).
    within: KeyMap<Within>,
    /// The times the code of each block in RAM changed.
    recompiles: KeyMap<u32>,
    ctx: Box<JitCtx>,
    /// Master cycles of an access by 32 KiB of the address space, with MEMSEL set.
    speeds: Box<[u8; 0x202]>,
    emitted: Emitted,
    stats: JitStats,
    /// Exits jump to the blocks they lead to ([`JitConfig::linking`]).
    linking: bool,
    /// The bus's [`oksfc_core::bus::SysBus::map_generation`] that the code was last checked
    /// against ([`X64Jit::drop_stale`]).
    map_generation: u64,
    /// The tag of each page of the S-CPU's space that the dispatcher's entries were decoded
    /// from, [`NO_CODE`] or [`MIXED`]: a remap that changes none of these pages leaves all the
    /// entries as they are.
    code_tags: Box<[u64]>,
    /// The GSU's compiler, which the bus has while a frame runs ([`X64Jit::drive`]); `None`
    /// if its code memory could not be had.
    gsu: Option<Box<GsuJit>>,
    /// The SA-1's, likewise.
    sa1: Option<Box<Sa1Jit>>,
    /// The Cx4's, likewise.
    cx4: Option<Box<Cx4Jit>>,
    /// The polling loops of $4212 that did not go on alike whatever hblank flag they read,
    /// with the accumulator they last had then, and the last that did, with what it found
    /// ([`X64Jit::hblank_poll`]).
    hblank_declined: KeyMap<u16>,
    hblank_found: Option<(BlockKey, HblankPoll)>,
}

impl X64Jit {
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        let mut code = CodeMemory::new("oksfc-jit-code", CACHE_SIZE)?;
        let globals = emit_globals(code.next_rx());
        let base = code.append(&globals.code).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base();
        // SAFETY: `enter` points at the entry routine just written, which follows the System V
        // calling convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + base + globals.enter) };
        let (exit, not_found) = (rx + base + globals.exit, rx + base + globals.not_found);
        let pass = emit_pass(code.next_rx(), exit, pass_events as usize);
        let pass = rx + code.append(&pass).ok_or(JitError::Unsupported)?;
        let alu = emit_call(code.next_rx(), alu_access as usize, false);
        let alu = rx + code.append(&alu).ok_or(JitError::Unsupported)?;
        let obc1 = emit_call(code.next_rx(), obc1_access as usize, false);
        let obc1 = rx + code.append(&obc1).ok_or(JitError::Unsupported)?;
        let io = emit_call(code.next_rx(), io_access as usize, true);
        let io = rx + code.append(&io).ok_or(JitError::Unsupported)?;
        let moves = emit_call(code.next_rx(), move_access as usize, true);
        let moves = rx + code.append(&moves).ok_or(JitError::Unsupported)?;
        let faults = Box::new(FaultTable::new(rx, code.rw_base()));
        let registration = fault::register(rx, rx + code.size(), &*faults).ok_or(JitError::Memory(
            std::io::Error::other("too many JIT instances registered with the fault handler"),
        ))?;
        let speeds = Box::new(std::array::from_fn(|i| speed(((i as u32) << 15) & 0xFF_FFFF, true) as u8));
        Ok(Self {
            _registration: registration,
            globals_end: code.cursor(),
            exit,
            not_found,
            pass,
            alu,
            obc1,
            io,
            moves,
            code,
            faults,
            enter,
            blocks: KeyMap::default(),
            seen: (!config.eager).then(Seen::default),
            recent: Box::new([Recent::default(); RECENT]),
            unlinked: KeyMap::default(),
            targets: Targets::default(),
            within: KeyMap::default(),
            recompiles: KeyMap::default(),
            ctx: Box::default(),
            speeds,
            emitted: Emitted::default(),
            stats: JitStats::default(),
            linking: config.linking,
            map_generation: 0,
            code_tags: vec![NO_CODE; PAGES].into_boxed_slice(),
            gsu: GsuJit::new(config.eager).ok().map(Box::new),
            sa1: Sa1Jit::new(config.linking, config.eager).ok().map(Box::new),
            cx4: Cx4Jit::new().ok().map(Box::new),
            hblank_declined: KeyMap::default(),
            hblank_found: None,
        })
    }

    /// [`crate::Jit::prepare`].
    pub fn prepare(&mut self, snes: &Snes) {
        self.code.populate(0..READY);
        have_ready(&mut self.blocks, ROOM, || Entry::Interpret(Vec::new()));
        let block = BlockKey { pc: 0, m8: false, x8: false, memsel: false };
        have_ready(&mut self.within, 2 * ROOM, || Within { block, entry: 0, start: 0 });
        have_ready(&mut self.unlinked, ROOM / 4, Vec::new);
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
        if snes.bus.sa1.is_some()
            && let Some(sa1) = &mut self.sa1
        {
            sa1.prepare();
        }
        if snes.bus.gsu.is_some()
            && let Some(gsu) = &mut self.gsu
        {
            gsu.prepare();
        }
    }

    pub fn stats(&self) -> JitStats {
        let gsu = self.gsu.as_ref().map(|g| g.stats()).unwrap_or_default();
        let sa1 = self.sa1.as_ref().map(|s| s.stats()).unwrap_or_default();
        let cx4 = self.cx4.as_ref().map(|c| c.stats()).unwrap_or_default();
        JitStats { fastmem_faults: self.faults.faults(), passed: self.ctx.passed, gsu, sa1, cx4, ..self.stats }
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        if let Some(gsu) = &mut self.gsu {
            gsu.flush();
        }
        if let Some(sa1) = &mut self.sa1 {
            sa1.flush();
        }
        if let Some(cx4) = &mut self.cx4 {
            cx4.flush();
        }
        self.blocks.clear();
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
        self.recent.fill(Recent::default());
        self.unlinked.clear();
        self.targets.clear();
        self.within.clear();
        self.recompiles.clear();
        self.hblank_declined.clear();
        self.hblank_found = None;
        self.code.truncate(self.globals_end);
        self.faults.truncate(self.globals_end as u32);
        self.code_tags.fill(NO_CODE);
        self.stats.flushes += 1;
    }

    /// Whether compiled code may run now: native mode, nothing to interrupt, wait or stop the
    /// processor, no DMA or multiplication going on.
    fn may_enter(snes: &Snes) -> bool {
        let (c, b) = (&snes.cpu, &snes.bus);
        !(c.e || c.waiting || c.stopped || c.pending.is_some() || b.io.alu_busy()) && Self::may_go_on(c.p, b)
    }

    /// Whether compiled code that runs with the status register `p` may go on: no interrupt is
    /// requested and no DMA waits.
    fn may_go_on(p: u8, bus: &SysBus) -> bool {
        !(bus.io.nmi_pending || bus.irq_line() && p & flags::I == 0 || bus.dma_due())
    }

    /// The key of the block where the processor is.
    fn key(snes: &Snes) -> BlockKey {
        let c = &snes.cpu;
        BlockKey { pc: c.pc24(), m8: c.m8(), x8: c.x8(), memsel: snes.bus.memsel }
    }

    /// The pages of ROM were mapped otherwise since the last look: drop what the dispatcher
    /// has for code whose pages changed. A block linked to another runs it without the
    /// dispatcher's look at its pages, and the exits linked to a block dropped go to the
    /// dispatcher again. Dropping only these keeps the code of the pages that stayed: a game
    /// that switches banks of data four times a frame (Star Ocean) spent a quarter of its
    /// time compiling its program anew when a switch dropped all the code.
    fn drop_stale(&mut self, arena: &Arena) {
        let changed = |(p, &tag): (usize, &u64)| tag != NO_CODE && tag != u64::from(arena.tag(p));
        if !self.code_tags.iter().enumerate().any(changed) {
            return;
        }
        let stale: Vec<BlockKey> =
            self.blocks.iter().filter(|(_, e)| !fresh(arena, e.pages())).map(|(&key, _)| key).collect();
        for key in stale {
            self.invalidate(key);
        }
        let Self { blocks, code_tags, .. } = self;
        code_tags.fill(NO_CODE);
        for &(p, tag) in blocks.values().flat_map(Entry::pages) {
            code_tags[p] = tag.into();
        }
    }

    /// What to do at `key`, as [`X64Jit::recent`] has it, or else [`X64Jit::block`].
    #[inline]
    fn dispatch(&mut self, snes: &Snes, key: BlockKey) -> Dispatch {
        let (packed, arena) = (key.packed(), &snes.bus.arena);
        let r = self.recent[recent_slot(packed)];
        if r.key == packed && r.tag == arena.tag(first_page(key)) {
            match r.found {
                Found::Run(entry) => return Dispatch::Run(entry),
                Found::Interpret => return Dispatch::Interpret,
                Found::Poll(l) => return Dispatch::Poll(l),
                // SAFETY: the page shows what it did when `remember` checked this.
                Found::PollInRam(l, bytes) if unsafe { eight_bytes(arena, key.pc) } == bytes => {
                    return Dispatch::Poll(l);
                }
                Found::PollInRam(..) => {}
            }
        }
        self.block(snes, key)
    }

    /// What to do at `key`: its block is compiled now if there is none, unless its code is new
    /// ([`Seen`]), or if it is stale.
    #[inline(never)]
    fn block(&mut self, snes: &Snes, key: BlockKey) -> Dispatch {
        let arena = &snes.bus.arena;
        match self.blocks.get(&key) {
            // Remaps drop those that are stale ([`X64Jit::drop_stale`]).
            Some(e @ Entry::Interpret(_)) => {
                remember(&mut self.recent, arena, key, e);
                return Dispatch::Interpret;
            }
            Some(e @ Entry::Compiled(b)) if fresh(arena, &b.pages) => {
                remember(&mut self.recent, arena, key, e);
                return Dispatch::Run(b.entry);
            }
            Some(e @ &Entry::Poll(l, ref pages, ref check)) if fresh(arena, pages) && intact(snes, key.pc, check) => {
                remember(&mut self.recent, arena, key, e);
                return Dispatch::Poll(l);
            }
            Some(_) => self.invalidate(key),
            None if self.seen.as_mut().is_some_and(|s| s.is_new(key)) => {
                // Where a run stopped inside a block, the rest of it is compiled already, and may
                // be long: Planet's Champ TG 3000 ran 45% more instructions in the interpreter
                // with this left out.
                let within = self.within.contains_key(&key);
                return if within { Dispatch::Interpret } else { Dispatch::New };
            }
            None => {}
        }
        let entry = self.compile(snes, key);
        for &(p, tag) in entry.pages() {
            let t = &mut self.code_tags[p];
            *t = if *t == NO_CODE || *t == u64::from(tag) { tag.into() } else { MIXED };
        }
        let found = match &entry {
            Entry::Compiled(b) => Dispatch::Run(b.entry),
            &Entry::Poll(l, _, _) => Dispatch::Poll(l),
            Entry::Interpret(_) => Dispatch::Interpret,
        };
        remember(&mut self.recent, arena, key, &entry);
        self.blocks.insert(key, entry);
        if let Dispatch::Run(_) = found {
            // The exits that wait for this block go to it now.
            for rel32 in self.unlinked.remove(&key).unwrap_or_default() {
                self.link(rel32, key);
            }
        }
        found
    }

    /// What the dispatcher has for `key`, and the code compiled for it: its address and bytes.
    pub fn lookup(&self, snes: &Snes, key: BlockKey) -> (Dispatched, Option<(u64, Vec<u8>)>) {
        let fresh = |pages: &[(usize, u32)]| fresh(&snes.bus.arena, pages);
        match self.blocks.get(&key) {
            None => (Dispatched::Nothing, None),
            Some(Entry::Interpret(pages)) if fresh(pages) => (Dispatched::Interpreter, None),
            Some(Entry::Poll(_, pages, check)) if fresh(pages) && intact(snes, key.pc, check) => {
                (Dispatched::PollLoop, None)
            }
            Some(Entry::Compiled(b)) if fresh(&b.pages) => {
                // SAFETY: `[entry, entry + len)` was written by `append` and lies inside the
                // mapped, readable view of the code cache.
                let bytes = unsafe { std::slice::from_raw_parts(b.entry as *const u8, b.len) }.to_vec();
                (Dispatched::Compiled, Some((b.entry as u64, bytes)))
            }
            Some(_) => (Dispatched::Stale, None),
        }
    }

    /// Drop the block of `key`: the exits linked to it go to the dispatcher again, and wait
    /// for the block compiled next for `key`.
    fn invalidate(&mut self, key: BlockKey) {
        self.hblank_declined.remove(&key);
        if self.hblank_found.as_ref().is_some_and(|(k, _)| *k == key) {
            self.hblank_found = None;
        }
        self.targets.take(key);
        let packed = key.packed();
        let slot = &mut self.recent[recent_slot(packed)];
        if slot.key == packed {
            *slot = Recent::default();
        }
        if let Some(Entry::Compiled(b)) = self.blocks.remove(&key) {
            for &rel32 in &b.incoming {
                // The jump's own next instruction: the exit to the dispatcher.
                self.code.patch(rel32, &0i32.to_le_bytes());
            }
            self.unlinked.entry(key).or_default().extend(b.incoming);
        }
    }

    /// The code of the block of `key`, in RAM, changed: compile it anew, or leave it to the
    /// interpreter once it has changed too often.
    fn modified(&mut self, key: BlockKey) {
        self.stats.self_modified += 1;
        self.invalidate(key);
        let times = self.recompiles.entry(key).or_default();
        *times += 1;
        if *times >= MAX_RECOMPILES {
            self.blocks.insert(key, Entry::Interpret(Vec::new()));
        }
    }

    /// The block of `key` compiled, or the polling loop it is, or else the interpreter's.
    fn compile(&mut self, snes: &Snes, key: BlockKey) -> Entry {
        let bus = &snes.bus;
        let block = decode_block(key, |addr| code_byte(snes, addr));
        let mut pages: Vec<(usize, u32)> = Vec::new();
        let mut add = |pc: u32, len: u8| {
            for i in 0..u32::from(len) {
                let page = ((pc & 0xFF_0000 | (pc + i) & 0xFFFF) >> PAGE_SHIFT) as usize;
                if !pages.iter().any(|&(p, _)| p == page) {
                    pages.push((page, bus.arena.tag(page)));
                }
            }
        };
        if block.insns.is_empty() {
            // Its bytes decided it: the pages of as many as the longest instruction has.
            add(key.pc, 4);
            return Entry::Interpret(pages);
        }
        for insn in &block.insns {
            add(insn.pc, insn.d.len);
        }
        // A polling loop of registers whose reads the bus forecasts runs in `poll`. In RAM,
        // of those that read the SA-1's registers or memories, only one that waits for it to
        // change SFR (Kirby Super Deluxe's, while the SA-1 works) or a byte of I-RAM (Super
        // Mario RPG's, as long as the SA-1 works): others there ran as fast compiled. One
        // that waits for the GSU (Star Fox's, from WRAM while the GSU has ROM) or the Cx4
        // (Mega Man X2's, from WRAM while the Cx4 has ROM) or reads $4210-$4212 (Super Mario
        // RPG's, from WRAM) runs there too, which goes past its iterations faster than
        // compiled code. The addresses are those of the processor's data bank and direct page
        // now, which a loop keeps.
        let cpu = &snes.cpu;
        let taken = |l: &PollLoop| {
            if block.check.is_some() {
                let sa1 = bus.sa1.is_some() && l.addrs(cpu.db, cpu.d).any(|addr| bus.reaches_sa1(addr));
                if sa1 {
                    sa1_polled(bus, l, cpu) || sa1_memory_polled(bus, l, cpu)
                } else {
                    forecast(bus, l, cpu, bus.clock)
                }
            } else {
                forecast(bus, l, cpu, bus.clock)
            }
        };
        if let Some(l) = poll_loop(&block).filter(taken) {
            return Entry::Poll(l, pages, block.check);
        }
        // One of two bytes of the SA-1's memories (Super Mario RPG's, from WRAM) goes on past a
        // branch, in the next block.
        if bus.sa1.is_some()
            && let Some(last) = block.insns.last()
        {
            let next = decode_block(BlockKey { pc: last.next_pc(), ..key }, |addr| code_byte(snes, addr));
            if let Some((l, second)) = poll_loop_of_two(&block, &next)
                && block.check.is_some() == next.check.is_some()
                && [l, second].iter().all(|read| sa1_memory_polled(bus, read, cpu))
            {
                for insn in &next.insns {
                    add(insn.pc, insn.d.len);
                }
                let check = block.check.zip(next.check).map(|(a, b)| [a, b].concat());
                return Entry::Poll(l, pages, check);
            }
        }
        // A run that stops inside a block (at the deadline, or at an access left to the
        // interpreter) goes on in the rest of the block's code, rather than in code of its
        // own: blocks of their own for such keys were 55-75% of the blocks that games
        // compiled and 65-85% of the code, more for the host's caches to hold. They are looked
        // for here, after polling loops, which may start inside a block too. The block must
        // still be the one compiled then, from pages that still show its code; the code in RAM
        // compares its bytes at the block's start, so it has no such entries.
        if let Some(w) = self.within.get(&key)
            && let Some(Entry::Compiled(b)) = self.blocks.get(&w.block)
            && b.entry == w.entry
            && fresh(&bus.arena, &b.pages)
        {
            let (entry, len) = (b.entry + w.start, b.len - w.start);
            return Entry::Compiled(Compiled { entry, len, pages, incoming: Vec::new() });
        }
        let (attrs, speeds) = (bus.arena.attrs_ptr() as usize, self.speeds.as_ptr() as usize);
        let obc1 = (bus.board.map == MapMode::Obc1).then_some(self.obc1);
        let (pass, alu, io, moves) = (self.pass, self.alu, self.io, self.moves);
        let processor = Processor::Cpu { attrs, speeds, pass, alu, obc1, io, moves };
        let env = Env { processor, exit: self.exit, not_found: self.not_found };
        if self.code.remaining() < 64 * 1024 {
            self.flush();
        }
        let base = self.code.next_rx();
        emit_block(&mut self.emitted, &block, base, &env, faults(&bus.arena, cpu));
        let Some(offset) = self.code.append(&self.emitted.code) else { return Entry::Interpret(pages) };
        for &(site, thunk) in &self.emitted.sites {
            self.faults.push(Site { site: (offset + site) as u32, thunk: (offset + thunk) as u32 });
        }
        if self.linking {
            for i in 0..self.emitted.links.len() {
                let link = self.emitted.links[i];
                let rel32 = offset + link.rel32;
                match self.blocks.get(&link.target) {
                    Some(Entry::Compiled(_)) => self.link(rel32, link.target),
                    Some(_) => {}
                    None => self.unlinked.entry(link.target).or_default().push(rel32),
                }
            }
        }
        if let Some(seen) = &mut self.seen {
            seen.compiled();
        }
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += self.emitted.code.len() as u64;
        let entry = self.code.rx_base() + offset;
        if block.check.is_none() {
            for (insn, &start) in block.insns.iter().zip(&self.emitted.starts).skip(1) {
                self.within.insert(insn.key(key), Within { block: key, entry, start });
            }
        }
        Entry::Compiled(Compiled { entry, len: self.emitted.code.len(), pages, incoming: Vec::new() })
    }

    /// Make the exit whose jump's rel32 is at cache offset `rel32` jump to the compiled block
    /// of `target`.
    fn link(&mut self, rel32: usize, target: BlockKey) {
        let Some(Entry::Compiled(b)) = self.blocks.get_mut(&target) else { return };
        b.incoming.push(rel32);
        let from = self.code.rx_base() + rel32 + 4;
        let rel = (b.entry as i64 - from as i64) as i32;
        self.code.patch(rel32, &rel.to_le_bytes());
        self.stats.links += 1;
    }

    /// Run the console until the picture of a frame is done.
    pub fn run_frame(&mut self, snes: &mut Snes) {
        let Ok(()) = self.drive(snes, |_, _| Ok::<(), std::convert::Infallible>(()));
    }

    /// [`X64Jit::run_frame`], calling `after` after each instruction of the interpreter (with
    /// `None`) and each run of compiled code (with its block's key and why it ended), and
    /// stopping at its first error.
    pub fn drive<E>(
        &mut self,
        snes: &mut Snes,
        after: impl FnMut(&Snes, Option<(BlockKey, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        // The GSU's and the SA-1's code and the Cx4's program run compiled while the frame does.
        if snes.bus.gsu.is_some()
            && let Some(gsu) = self.gsu.take()
        {
            snes.bus.gsu_engine = Some(gsu);
        }
        if snes.bus.sa1.is_some()
            && let Some(mut sa1) = self.sa1.take()
        {
            sa1.frame();
            snes.bus.sa1_engine = Some(sa1);
        }
        if snes.bus.cx4.is_some()
            && let Some(cx4) = self.cx4.take()
        {
            snes.bus.cx4_engine = Some(cx4);
        }
        let result = self.drive_frame(snes, after);
        if let Some(engine) = snes.bus.gsu_engine.take() {
            self.gsu = GsuJit::from_engine(engine);
        }
        if let Some(engine) = snes.bus.sa1_engine.take() {
            self.sa1 = Sa1Jit::from_engine(engine);
        }
        if let Some(engine) = snes.bus.cx4_engine.take() {
            self.cx4 = Cx4Jit::from_engine(engine);
        }
        result
    }

    fn drive_frame<E>(
        &mut self,
        snes: &mut Snes,
        mut after: impl FnMut(&Snes, Option<(BlockKey, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        snes.bus.frame_done = false;
        if let Some(seen) = &mut self.seen {
            seen.frame();
        }
        let mut interpret = false;
        while !snes.bus.frame_done {
            if snes.bus.rom_put_off() {
                // Compiled code would read what the pages showed before.
                for _ in 0..PUT_OFF {
                    snes.step();
                    self.stats.interpreted += 1;
                    after(snes, None)?;
                    if snes.bus.frame_done || !snes.bus.rom_put_off() {
                        break;
                    }
                }
                snes.bus.map_rom().expect("the ROM's pages can be mapped");
                continue;
            }
            if snes.bus.map_generation != self.map_generation {
                self.drop_stale(&snes.bus.arena);
                self.map_generation = snes.bus.map_generation;
            }
            if !interpret && Self::may_enter(snes) {
                let key = Self::key(snes);
                let entry = match self.dispatch(snes, key) {
                    Dispatch::Run(entry) => Some(entry),
                    Dispatch::Poll(l) => {
                        self.poll(snes, key, l, &mut after)?;
                        continue;
                    }
                    Dispatch::Interpret => None,
                    Dispatch::New => {
                        // Looking at each instruction, and compiling the code that starts at some
                        // of them once they have run a few times, took a fifth to two fifths of
                        // the slowest frames of Tales of Phantasia and Seiken Densetsu 3.
                        loop {
                            let pc = snes.cpu.pc24();
                            snes.step();
                            self.stats.interpreted += 1;
                            after(snes, None)?;
                            if snes.bus.frame_done || !snes.cpu.went_on_from(pc) {
                                break;
                            }
                        }
                        continue;
                    }
                };
                if let Some(entry) = entry {
                    if key.packed() == self.ctx.wanted && self.linking {
                        self.targets.put(key, entry);
                    }
                    let reason = self.run(snes, entry);
                    after(snes, Some((key, reason)))?;
                    match reason {
                        ExitReason::Next | ExitReason::Skipped => {}
                        ExitReason::Interpret => interpret = true,
                        // The code of the block entered, or of one that it went on in.
                        ExitReason::Modified => self.modified(Self::key(snes)),
                        ExitReason::Budget => {
                            // Up to the event that compiled code stopped short of, and at least
                            // an instruction, unless the frame ended in the last: the clock can
                            // be at an event that has not happened yet (an I/O write scheduled
                            // it there), which the next cycle makes happen.
                            let event = self.ctx.deadline;
                            while !snes.bus.frame_done {
                                snes.step();
                                self.stats.interpreted += 1;
                                after(snes, None)?;
                                if snes.bus.clock >= event {
                                    break;
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            interpret = false;
            snes.step();
            self.stats.interpreted += 1;
            after(snes, None)?;
        }
        snes.bus.sync_apu();
        Ok(())
    }

    /// Run an iteration of the polling loop `l` at `key` in the interpreter, and if it changed
    /// nothing but the clock, skip the iterations that would follow it alike: those that end
    /// before the next event, whose reads come before a byte read may change
    /// ([`oksfc_core::bus::SysBus::poll_steady`]), or for GSU's SFR, before GO does, which the
    /// GSU runs ahead to tell ([`oksfc_core::bus::SysBus::gsu_polled`]), for the S-SMP's
    /// ports, before it writes them ([`oksfc_core::bus::SysBus::apu_polled`]), or for the
    /// Cx4's busy flag, before the chip is done ([`oksfc_core::bus::SysBus::cx4_polled`]).
    /// Each skipped iteration takes the time of the one that ran, as it meets no event (which
    /// could stop the processor) and runs the same instructions on the same registers, and has
    /// the SA-1 catch up as that one did ([`oksfc_core::bus::SysBus::skip_polling`]). A loop whose
    /// reads read the same through the events that change nothing it sees or does, such as
    /// the DRAM refresh or the start of a line, goes on past them
    /// ([`oksfc_core::bus::SysBus::skip_polling_through`]); one of the SA-1's or the GSU's
    /// SFR, of the S-SMP's ports or of the Cx4's busy flag, as far as the chip, running ahead,
    /// leaves it as read ([`oksfc_core::bus::SysBus::sa1_polled`],
    /// [`oksfc_core::bus::SysBus::gsu_polled`], [`oksfc_core::bus::SysBus::apu_polled`],
    /// [`oksfc_core::bus::SysBus::cx4_polled`]); one of the SA-1's memories, as far as the SA-1,
    /// catching up as each read would, leaves them as read
    /// ([`oksfc_core::bus::SysBus::skip_sa1_polling`]), and to the end of the instruction that
    /// finds them changed; one
    /// of $4212 that goes on alike whatever hblank flag it reads, as one waiting for vblank
    /// does, past the flag's changes too, ending as the last iteration skipped would have
    /// ([`oksfc_core::bus::SysBus::hblank_poll`]).
    ///
    /// [`X64Jit::may_enter`]'s checks have passed: no interrupt is to be taken, and only an
    /// event can request one; no DMA or multiplication runs, and only a write could start one.
    /// The loop reads nothing but the registers and its own code, which the dispatcher has
    /// found unchanged, and writes nothing ([`poll_loop`]), so all that an iteration changes is
    /// in the processor's registers and [`oksfc_core::bus::SysBus::poll_mark`]. For a loop of
    /// the GSU's SFR, the GSU's event in the iteration, which has the chip catch up and run
    /// ahead, changes nothing it sees but as the chip stops, after which the reads would see
    /// it stopped.
    ///
    /// Out of line: inlined, it made the dispatcher's loop around it slower for games that
    /// hardly poll.
    #[inline(never)]
    fn poll<E>(
        &mut self,
        snes: &mut Snes,
        key: BlockKey,
        l: PollLoop,
        after: &mut impl FnMut(&Snes, Option<(BlockKey, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let gsu = gsu_polled(&snes.bus, &l, &snes.cpu);
        let event = if gsu { snes.bus.next_event_but_gsu() } else { snes.bus.next_event() };
        let running = |snes: &Snes| snes.bus.gsu.as_deref().is_some_and(|g| g.running());
        let (start, go) = (snes.bus.clock, running(snes));
        let (cpu, mark) = (snes.cpu.clone(), snes.bus.poll_mark());
        for _ in 0..l.insns {
            snes.step();
            self.stats.interpreted += 1;
            after(snes, None)?;
            if snes.bus.frame_done {
                return Ok(());
            }
        }
        let now = snes.bus.clock;
        // The same again, before the event: the clock would have gone past it with it.
        if snes.cpu != cpu || snes.bus.poll_mark() != mark || now >= event || running(snes) != go {
            return Ok(());
        }
        let (db, d) = (snes.cpu.db, snes.cpu.d);
        // The SA-1 catches up as each read of its memories would only where it is not quiet past
        // this iteration, which leaves them as they are.
        // `l` tells only the first of two bytes, which go this way whether it is quiet or not.
        let sa1 = l.two
            || sa1_memory_polled(&snes.bus, &l, &snes.cpu)
                && steady_until(&snes.bus, l.addrs(db, d), start).is_some_and(|steady| steady < now);
        // The instructions gone past.
        let skip = if sa1 {
            snes.bus.skip_sa1_polling(&mut snes.cpu, l.insns, start)
        } else {
            let iterations = if gsu {
                // Nothing tells how long the reads see the bits they use as they did but the GSU
                // run ahead.
                snes.bus.skip_polling_through(&mut snes.cpu, l.insns, start, start, Some(Ahead::Gsu), None)
            } else if cx4_polled(&snes.bus, &l, &snes.cpu) {
                // Nor how long they find the Cx4 busy but the chip run ahead.
                snes.bus.skip_polling_through(&mut snes.cpu, l.insns, start, start, Some(Ahead::Cx4), None)
            } else {
                let Some(steady) = steady_until(&snes.bus, l.addrs(db, d), start) else { return Ok(()) };
                let through = |addr| snes.bus.poll_through_events(addr);
                if l.addrs(db, d).all(through) {
                    let ahead = if sa1_polled(&snes.bus, &l, &snes.cpu) {
                        Some(Ahead::Sa1)
                    } else if l.addrs(db, d).all(|addr| snes.bus.apu_polled(addr)) {
                        Some(Ahead::Apu)
                    } else {
                        None
                    };
                    snes.bus.skip_polling_through(&mut snes.cpu, l.insns, start, steady, ahead, None)
                } else if l.addrs(db, d).all(|addr| through(addr) || SysBus::polls_hblank(addr))
                    && let Some(hblank) = self.hblank_poll(snes, key, l.insns)
                {
                    // The reads of $4212 read the same but for the hblank flag.
                    let others = l.addrs(db, d).filter(|&addr| !SysBus::polls_hblank(addr));
                    let Some(steady) = steady_until(&snes.bus, others, start) else { return Ok(()) };
                    snes.bus.skip_polling_through(&mut snes.cpu, l.insns, start, steady, None, Some(&hblank))
                } else {
                    let (period, room) = (now - start, (event - 1 - now) / (now - start));
                    let skip = room.min(steady.saturating_sub(now) / period);
                    snes.bus.skip_polling(skip * period, start);
                    skip
                }
            };
            iterations * u64::from(l.insns)
        };
        if skip > 0 {
            self.stats.skipped += skip;
            after(snes, Some((key, ExitReason::Skipped)))?;
        }
        Ok(())
    }

    /// [`SysBus::hblank_poll`] for the polling loop at `key` of `insns` instructions, whose code
    /// the dispatcher has found unchanged. Finding it out takes as long as running some
    /// iterations, and a loop comes here again after each event that it does not go past, as
    /// often as every line. What was last found for a loop that goes on alike serves again
    /// while it holds ([`HblankPoll::holds`]); a loop declined last with the same accumulator
    /// (with 8 bits of it, the same A) is declined again, as the code and the accumulator tell
    /// what it waits for (BIT's mask) while B and the index registers may change from line to
    /// line. Declining only leaves the loop to stop at the flag's changes, as it would without;
    /// finding out anew in every line that a loop waiting for hblank does not go on alike took
    /// a game 1% of its time, and doing so for one that does took another 3%.
    fn hblank_poll(&mut self, snes: &Snes, key: BlockKey, insns: u8) -> Option<HblankPoll> {
        if let Some((k, found)) = &self.hblank_found
            && *k == key
            && found.holds(&snes.bus, &snes.cpu)
        {
            return Some(found.clone());
        }
        let a = if key.m8 { snes.cpu.a & 0xFF } else { snes.cpu.a };
        if self.hblank_declined.get(&key) == Some(&a) {
            return None;
        }
        let hblank = snes.bus.hblank_poll(&snes.cpu, insns);
        match &hblank {
            Some(found) => self.hblank_found = Some((key, found.clone())),
            None => _ = self.hblank_declined.insert(key, a),
        }
        hblank
    }

    /// Run the block at `entry` and the state back into the console.
    fn run(&mut self, snes: &mut Snes, entry: usize) -> ExitReason {
        debug_assert!(!snes.bus.rom_put_off(), "compiled code reads the pages as they are mapped");
        let (c, b) = (&snes.cpu, &snes.bus);
        let ctx = &mut *self.ctx;
        (ctx.a, ctx.x, ctx.y, ctx.s) = (c.a.into(), c.x.into(), c.y.into(), c.s.into());
        (ctx.d, ctx.db, ctx.p) = (c.d.into(), c.db.into(), c.p.into());
        ctx.mdr = b.mdr.into();
        ctx.clock = b.clock;
        ctx.deadline = b.next_event();
        ctx.fastmem = b.arena.base() as u64;
        ctx.targets = self.targets.as_ptr() as u64;
        // As the bus last found it, if nothing it depends on has changed since.
        ctx.clear = b.known_pass_until();
        (ctx.synced, ctx.stop) = (b.clock, 0);
        ctx.bus = (&raw mut snes.bus) as u64;
        // SAFETY: `entry` is a block of this cache, compiled against the arena whose base the
        // context holds; generated code reaches guest memory only through it and the context,
        // and the bus only through the helpers that it calls, while nothing else here holds it.
        let reason = unsafe { (self.enter)(ctx, entry as *const u8) };
        let (c, b) = (&mut snes.cpu, &mut snes.bus);
        (c.a, c.x, c.y, c.s) = (ctx.a as u16, ctx.x as u16, ctx.y as u16, ctx.s as u16);
        (c.d, c.db, c.p) = (ctx.d as u16, ctx.db as u8, ctx.p as u8);
        (c.pb, c.pc) = ((ctx.exit_pc >> 16) as u8, ctx.exit_pc as u16);
        b.mdr = ctx.mdr as u8;
        b.clock = ctx.clock;
        // The last instruction that ran may have met events, which it ran through: they happen
        // now, at its end. Those due where the bus was already ([`JitCtx::synced`]) are for the
        // next cycle to make happen.
        if ctx.through != 0 {
            finish_through(ctx, b);
        } else if b.clock != ctx.synced && b.clock >= b.next_event() {
            let passed = b.pass_events(0);
            debug_assert!(passed, "compiled code ran only through events that it may run through");
            ctx.passed += 1;
        }
        if ctx.stop != 0 {
            // Its last cycle may have polled an interrupt, for after the instruction.
            c.poll_interrupts(b);
        }
        self.stats.dispatches += 1;
        match reason {
            0 => ExitReason::Next,
            1 => ExitReason::Interpret,
            2 => ExitReason::Budget,
            _ => ExitReason::Modified,
        }
    }
}

/// Called by the multiplier's and divider's routine of [`emit_call`] in the S-CPU's compiled
/// code: have them run to the cycle of the block that `at` gives, which they have run to
/// ([`JitCtx::alu_at`]) since a write of the block may have started them; then with
/// [`ALU_SYNC`], whether they are still busy, or else the read or write of their registers at
/// `addr` that `at` gives, of the value `value`: the value read or written, or
/// [`CALL_DECLINE`] for the interpreter to do it, which a debugger's watch needs.
///
/// Compiled code runs with them free, and keeps them free unless it starts them; it tells where
/// it is by the cycles of the instructions of its block, which it knows but for those of the
/// direct page while D's low byte is not 0, the instructions before it that `at` also gives
/// ([`ALU_SYNC`]).
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::run`], whose bus
/// it holds.
unsafe extern "sysv64" fn alu_access(ctx: *mut JitCtx, addr: u32, value: u32, at: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut SysBus) };
    let cycle = (at & 0xFFFF) + if ctx.d & 0xFF != 0 { at >> 16 & 0xFF } else { 0 };
    if at & ALU_SYNC != 0 {
        alu_run_to(ctx, bus, cycle);
        return bus.io.alu_busy().into();
    }
    let (write, registers) = (at & CALL_WRITE != 0, addr & 0x40_0000 == 0);
    // Out of the system banks, the address is the memory's: the code's own access, which
    // leaves what is not memory to the interpreter. Both bytes of one of two are in a page.
    let memory = |a: u32| if write { bus.arena.attr(a) & ATTR_WRITE != 0 } else { bus.arena.read(a).is_some() };
    if registers && bus.watch.is_some() || !registers && !memory(addr) {
        return CALL_DECLINE;
    }
    let mut read = 0;
    for k in 0..1 + u32::from(at & CALL_WIDE != 0) {
        // A cycle that writes has them run its step first, one that reads after.
        let (a, v) = (addr + k, (value >> (8 * k)) as u8);
        if write {
            alu_run_to(ctx, bus, cycle + k + 1);
            if registers {
                bus.write_access(a, v);
            } else {
                bus.arena.write(a, v);
            }
        } else {
            alu_run_to(ctx, bus, cycle + k);
            let v = if registers { bus.read_access(a) } else { bus.arena.read(a).unwrap_or_default() };
            read |= u32::from(v) << (8 * k);
        }
    }
    (if write { value } else { read }) | if registers { ALU_REGISTERS } else { 0 }
}

/// Called by the OBC1's routine of [`emit_call`] in the S-CPU's compiled code, on its board,
/// for an access that may reach the page of its ports: the read or write at `addr` that `how`
/// gives, of the value `value`, of memory or of the SRAM behind the OBC1
/// ([`SysBus::obc1_sram`]): the value read or written, or [`CALL_DECLINE`] for the interpreter
/// to do it, where it reaches neither, or a debugger's watch needs it. Metal Combat: Falcon's
/// Revenge, which makes some 200 a frame for its sprites, took 1.9% more cycles while the
/// interpreter did them all.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::run`], whose bus
/// it holds.
unsafe extern "sysv64" fn obc1_access(ctx: *mut JitCtx, addr: u32, value: u32, how: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut SysBus) };
    let write = how & CALL_WRITE != 0;
    let bytes = 0..1 + u32::from(how & CALL_WIDE != 0);
    let mut read = 0;
    // Both bytes of one of two are in a page, which is wholly memory, the OBC1's or neither.
    if bus.arena.attr(addr) & if write { ATTR_WRITE } else { ATTR_READ } != 0 {
        for k in bytes {
            if write {
                bus.arena.write(addr + k, (value >> (8 * k)) as u8);
            } else {
                read |= u32::from(bus.arena.read(addr + k).unwrap_or_default()) << (8 * k);
            }
        }
    } else if bus.watch.is_none()
        && let Some((sram, o)) = bus.obc1_sram(addr)
    {
        for k in bytes {
            if write {
                obc1::write(sram, o + k as usize, (value >> (8 * k)) as u8);
            } else {
                read |= u32::from(obc1::read(sram, o + k as usize)) << (8 * k);
            }
        }
    } else {
        return CALL_DECLINE;
    }
    if write { value } else { read }
}

/// Called by the routine of [`emit_call`] for what is not memory, in the S-CPU's compiled code,
/// at the access that ends an instruction which only reads or writes its operand: the read or
/// write at `addr` that `how` gives, of the value `value`: the value read or written, or
/// [`CALL_DECLINE`] for the interpreter to do it. The bus does the access at its master cycle,
/// after the events that come in the instruction, which it may run through ([`pass_events`]):
/// all is as the interpreter would leave it at the instruction's end, and what needs seeing to
/// before the next one has compiled code stop there ([`JitCtx::stop`]). Games make some 390 of
/// these accesses a frame in play, and up to 1100, most of them of the S-SMP's ports; the
/// interpreter did them all at first, which took games 5% more cycles, and up to 15%.
///
/// It leaves to the interpreter those of instructions that the HDMA of a line comes in, whose
/// cycles pass after them ([`run_through`]), and those that reach the multiplier and divider or
/// come while they run, whose cycles the block counts ([`alu_access`]).
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::run`], whose bus
/// it holds.
unsafe extern "sysv64" fn io_access(ctx: *mut JitCtx, addr: u32, value: u32, how: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut SysBus) };
    let (write, bytes) = (how & CALL_WRITE != 0, 1 + u32::from(how & CALL_WIDE != 0));
    if ctx.through != 0 || bus.io.alu_busy() || write && starts_alu(addr) {
        return CALL_DECLINE;
    }
    // What the code adds to the clock after this: the cycles before the access, and those that
    // it counts for it, as for one of memory in the same 32 KiB.
    let before = u64::from(how & 0xFF);
    let counted = if bus.memsel { bus.speed(addr & 0xFF_8000) } else { SLOW } * u64::from(bytes);
    let code = (bus.map_generation, bus.memsel);
    // The events that came before the access happen as its own cycle passes, before it.
    bus.clock = ctx.clock + before;
    bus.mdr = if how & IO_FETCHED != 0 { (how >> 8) as u8 } else { ctx.mdr as u8 };
    let mut read = 0;
    for k in 0..bytes {
        if write {
            cpu::Bus::write(bus, addr + k, (value >> (8 * k)) as u8);
        } else {
            read |= u32::from(cpu::Bus::read(bus, addr + k)) << (8 * k);
        }
    }
    (ctx.clock, ctx.synced) = (bus.clock - before - counted, bus.clock);
    after_io(ctx, bus, code);
    if write { value } else { read }
}

/// A write at `addr` reaches the multiplier's and divider's registers, which may start them.
fn starts_alu(addr: u32) -> bool {
    addr & 0x40_0000 == 0 && matches!(addr & 0xFFFF, 0x4202..=0x4206)
}

/// After an instruction of compiled code that `bus` ran to the end of: where compiled code goes
/// on up to, or that it stops ([`JitCtx::stop`]). `code` tells how code was mapped and fetched
/// before.
fn after_io(ctx: &mut JitCtx, bus: &SysBus, code: (u64, bool)) {
    // An access of $4000-$41FF takes longer than the code counts: the frame may end in it.
    let same = code == (bus.map_generation, bus.memsel) && !bus.rom_put_off() && !bus.frame_done;
    if same && X64Jit::may_go_on(ctx.p as u8, bus) {
        (ctx.deadline, ctx.clear) = (bus.next_event(), bus.known_pass_until());
    } else {
        // The next instruction's check of the deadline calls [`pass_events`].
        (ctx.stop, ctx.deadline, ctx.clear) = (1, 0, 0);
    }
}

/// Called by the routine of [`emit_call`] for the block moves of the S-CPU's compiled code, at
/// one from `from` or to `to` that is not memory: the bus reads and writes the byte and passes
/// the instruction's last cycles, all but its fetches, which `how` gives, at their master
/// cycles, and is then where the interpreter would leave it ([`io_access`]). The context has
/// the clock at the instruction's start ([`JitCtx::insn_clock`]), and is left that at its end.
/// It returns [`CALL_DECLINE`] for the interpreter to run the instruction, where [`io_access`]
/// would.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::run`], whose bus
/// it holds.
unsafe extern "sysv64" fn move_access(ctx: *mut JitCtx, from: u32, to: u32, how: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut SysBus) };
    if bus.io.alu_busy() || starts_alu(to) {
        return CALL_DECLINE;
    }
    let code = (bus.map_generation, bus.memsel);
    (bus.clock, bus.mdr) = (ctx.insn_clock + u64::from(how & 0xFF), (how >> 8) as u8);
    let v = cpu::Bus::read(bus, from);
    cpu::Bus::write(bus, to, v);
    cpu::Bus::idle(bus);
    cpu::Bus::idle(bus);
    (ctx.clock, ctx.synced, ctx.mdr) = (bus.clock, bus.clock, bus.mdr.into());
    after_io(ctx, bus, code);
    0
}

/// Have the multiplier and divider, if busy, run to the cycle `to` of the block of compiled
/// code ([`alu_access`]). Free, they stay so until the block's code starts them, as they were
/// at its start.
fn alu_run_to(ctx: &mut JitCtx, bus: &mut SysBus, to: u32) {
    if bus.io.alu_busy() {
        debug_assert!(to >= ctx.alu_at, "the multiplier ran to cycle {} of the block, past {to}", ctx.alu_at);
        for _ in ctx.alu_at..to {
            bus.io.alu_cycle();
        }
    }
    ctx.alu_at = to;
}

/// Called by the routine of [`emit_pass`] at an instruction of the S-CPU's compiled code that
/// may reach the deadline, at master cycle `clock`, which takes at most `most`: whether it may
/// run it ([`SysBus::pass_events`]), with the HDMA of a line in it if need be
/// ([`run_through`]). The clock and the deadline that the events it has happen leave go into
/// the context, and the first event that compiled code may not run through
/// ([`SysBus::pass_until`]): found here, it lets the instructions that come near the next
/// event go on without a call, which took games longer than finding it.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::run`], whose bus
/// it holds.
unsafe extern "sysv64" fn pass_events(ctx: *mut JitCtx, clock: u64, most: u64, insn: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut SysBus) };
    if ctx.stop != 0 {
        ctx.clock = clock;
        return 0;
    }
    bus.clock = clock;
    let waits = ctx.through != 0 && hdma_waits(ctx, bus, most, insn);
    let due = bus.clock >= bus.next_event();
    let go = !waits && bus.pass_events(most);
    if due && bus.clock < bus.next_event() {
        ctx.passed += 1;
    }
    (ctx.clock, ctx.deadline, ctx.clear) = (bus.clock, bus.next_event(), bus.pass_until());
    (go || run_through(ctx, bus, most, insn)).into()
}

/// After an instruction that ran through the HDMA of a line ([`run_through`]), at the
/// instruction `insn` ([`emit_pass`]), of at most `most` master cycles: the cycles of the one
/// before pass, and HDMA that waits for this one runs, if it may before it
/// ([`SysBus::hdma_before`]). Whether it still waits.
#[cold]
#[inline(never)]
fn hdma_waits(ctx: &mut JitCtx, bus: &mut SysBus, most: u64, insn: u32) -> bool {
    bus.mdr = ctx.mdr as u8;
    finish_through(ctx, bus);
    ctx.mdr = bus.mdr.into();
    let speed = bus.speed(insn & 0xFF_FFFF);
    bus.dma_due() && !cycles(bus, insn).is_some_and(|c| bus.hdma_before(most, speed, c.long()))
}

/// The cycles of the instruction `insn` ([`emit_pass`]).
fn cycles(bus: &SysBus, insn: u32) -> Option<Cycles> {
    let op = bus.arena.read(insn & 0xFF_FFFF)?;
    // A block move's two accesses may take different times: the interpreter runs it.
    if matches!(op, 0x44 | 0x54) {
        return None;
    }
    Some(Cycles::of(op, insn >> 24 & 1 != 0, insn >> 25 & 1 != 0))
}

/// Whether compiled code may run the instruction `insn` ([`emit_pass`]), of at most `most`
/// master cycles, at the bus's clock though the HDMA of a line comes in it
/// ([`SysBus::pass_hdma`]). Its cycles then pass after it ([`finish_through`]): at the next
/// instruction, which a deadline of 0 has call [`pass_events`], or at the exit.
#[cold]
#[inline(never)]
fn run_through(ctx: &mut JitCtx, bus: &SysBus, most: u64, insn: u32) -> bool {
    let Some(conflicts) = bus.pass_hdma(most) else { return false };
    let Some(cycles) = cycles(bus, insn).filter(|c| c.writes() & conflicts == 0) else { return false };
    (ctx.through, ctx.through_at) = (cycles.fetched(bus.speed(insn & 0xFF_FFFF)), bus.clock);
    ctx.deadline = 0;
    true
}

/// The cycles of the instruction that ran through the HDMA of a line ([`run_through`]), which
/// ended at the bus's clock, pass on the bus.
fn finish_through(ctx: &mut JitCtx, bus: &mut SysBus) {
    let cycles = std::mem::take(&mut ctx.through);
    let took = bus.clock - ctx.through_at;
    // None if it left itself to the interpreter.
    if took != 0 {
        bus.replay(ctx.through_at, cycles::taken(cycles, took, ctx.d & 0xFF != 0));
        ctx.passed += 1;
    }
}

/// The master cycle up to which a polling loop's reads of `addrs` read the same bytes from
/// master cycle `from` on ([`oksfc_core::bus::SysBus::poll_steady`] of each), if the bus can
/// tell for all of them.
fn steady_until(bus: &SysBus, mut addrs: impl Iterator<Item = u32>, from: u64) -> Option<u64> {
    addrs.try_fold(u64::MAX, |m, addr| Some(m.min(bus.poll_steady(addr, from)?)))
}

/// The polling loop `l` reads, run by `cpu`, bits of the GSU's SFR that the bus forecasts by
/// running the chip ahead ([`oksfc_core::bus::SysBus::gsu_polled`]), 16 of them only by BIT.
fn gsu_polled(bus: &SysBus, l: &PollLoop, cpu: &Cpu) -> bool {
    (l.bit || !l.wide) && bus.gsu_polled(l.addr(cpu.db, cpu.d), l.wide, l.used(cpu.a))
}

/// The polling loop `l` reads, run by `cpu`, the Cx4's busy flag and no other bit of its
/// status, which the bus forecasts by running the chip ahead
/// ([`oksfc_core::bus::SysBus::cx4_polled`]), 8 bits at a time: the chip, ahead, may stop
/// between the reads of two bytes, after which the first would find it stopped.
fn cx4_polled(bus: &SysBus, l: &PollLoop, cpu: &Cpu) -> bool {
    !l.wide && bus.cx4_polled(l.addr(cpu.db, cpu.d), l.used(cpu.a) as u8)
}

/// The polling loop `l` reads, run by `cpu`, the SA-1's SFR, which the bus forecasts by
/// running the chip ahead ([`oksfc_core::bus::SysBus::sa1_polled`]).
fn sa1_polled(bus: &SysBus, l: &PollLoop, cpu: &Cpu) -> bool {
    bus.sa1_polled(l.addr(cpu.db, cpu.d))
}

/// The polling loop `l` reads, run by `cpu`, a byte or two of the SA-1's I-RAM or BW-RAM, whose
/// reads that follow the bus has catch the SA-1 up as they would
/// ([`oksfc_core::bus::SysBus::sa1_memory_polled`]).
fn sa1_memory_polled(bus: &SysBus, l: &PollLoop, cpu: &Cpu) -> bool {
    l.addrs(cpu.db, cpu.d).all(|addr| bus.sa1_memory_polled(addr))
}

/// The bus forecasts the reads of the polling loop `l`, run by `cpu`, from master cycle `from`
/// on.
fn forecast(bus: &SysBus, l: &PollLoop, cpu: &Cpu, from: u64) -> bool {
    gsu_polled(bus, l, cpu) || cx4_polled(bus, l, cpu) || steady_until(bus, l.addrs(cpu.db, cpu.d), from).is_some()
}

/// The bytes of code at `pc` are still `check`, if it holds those of code in RAM.
fn intact(snes: &Snes, pc: u32, check: &Option<Vec<u8>>) -> bool {
    check
        .as_deref()
        .is_none_or(|bytes| bytes.iter().zip(0..).all(|(&b, i)| snes.bus.peek(pc & 0xFF_0000 | (pc + i) & 0xFFFF) == b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::CodeByte;
    use oksfc_core::cart::Cartridge;
    use oksfc_core::watch::BusWatch;

    /// A console whose ROM holds NOPs.
    fn console() -> Snes {
        let mut rom = vec![0xEA; 0x2_0000];
        let h = 0x7FC0;
        rom[h..h + 0x40].fill(0);
        rom[h..h + 21].copy_from_slice(b"OKSFC JIT DISPATCH   ");
        rom[h + 0x15] = 0x20;
        rom[h + 0x17] = 0x07;
        rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
        rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
        Snes::new(&Cartridge::from_bytes(&rom).unwrap(), None).unwrap()
    }

    #[test]
    fn accesses_that_fault_are_told_as_long_as_their_address_is_known() {
        let mut snes = console();
        (snes.cpu.db, snes.cpu.d) = (0x00, 0x2100);
        #[rustfmt::skip]
        let code: [(&[u8], bool); 13] = [
            (&[0xAD, 0x40, 0x21], true), // LDA $2140
            (&[0xAD, 0x00, 0x10], false), // LDA $1000
            (&[0x8D, 0x00, 0x80], true), // STA $8000, in ROM
            (&[0xAD, 0x00, 0x80], false), // LDA $8000
            (&[0xAF, 0x40, 0x21, 0x7E], false), // LDA $7E2140
            (&[0xBD, 0x40, 0x21], false), // LDA $2140,X, which X may take elsewhere
            (&[0xA5, 0x40], true), // LDA $40, of the direct page at $2100
            (&[0xAB], false), // PLB
            (&[0xAD, 0x40, 0x21], false), // LDA $2140
            (&[0xA5, 0x40], true), // LDA $40
            (&[0x5B], false), // TCD
            (&[0xA5, 0x40], false), // LDA $40
            (&[0xAF, 0x40, 0x21, 0x00], true), // LDA $002140
        ];
        let bytes = code.map(|(insn, _)| insn).concat();
        let key = BlockKey { pc: 0x00_8000, m8: true, x8: true, memsel: false };
        let byte = |a: u32| bytes.get(a as usize - 0x8000).map(|&value| CodeByte { value, ram: false });
        let block = decode_block(key, byte);
        let told: Vec<bool> = block.insns.iter().map(faults(&snes.bus.arena, &snes.cpu)).collect();
        assert_eq!(told, code.map(|(_, faults)| faults));
    }

    #[test]
    fn the_dispatcher_drops_code_whose_page_is_mapped_otherwise() {
        let mut snes = console();
        let mut jit = X64Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
        let key = BlockKey { pc: 0x00_8000, m8: true, x8: true, memsel: false };
        let Dispatch::Run(entry) = jit.dispatch(&snes, key) else { panic!("NOPs in ROM, compiled") };
        assert!(matches!(jit.dispatch(&snes, key), Dispatch::Run(e) if e == entry));
        // Its page goes the slow way, which a debugger's watch makes it do.
        let mut watch = BusWatch::default();
        watch.add(0x00_8000, 0x00_8000, true, false);
        snes.bus.set_watch(Some(watch)).unwrap();
        assert!(!matches!(jit.dispatch(&snes, key), Dispatch::Run(e) if e == entry));
    }

    #[test]
    fn the_dispatcher_takes_a_polling_loop_in_ram_as_its_code_is_now() {
        let mut snes = console();
        let mut jit = X64Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
        let key = BlockKey { pc: 0x7E_0200, m8: true, x8: true, memsel: false };
        for addr in [0x4210u16, 0x4212, 0x4210] {
            // LDA addr; AND #$80; BEQ to the LDA; RTL.
            let [lo, hi] = addr.to_le_bytes();
            for (b, i) in [0xAD, lo, hi, 0x29, 0x80, 0xF0, 0xF9, 0x6B].into_iter().zip(0u32..) {
                assert!(snes.bus.arena.write(key.pc + i, b));
            }
            for _ in 0..2 {
                let found = jit.dispatch(&snes, key);
                assert!(matches!(found, Dispatch::Poll(l) if l.addr == u32::from(addr)), "{addr:04X}: {found:?}");
            }
        }
    }
}
