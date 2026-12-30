//! The x86-64 backend: the code cache, and the dispatcher that runs compiled blocks between the
//! interpreter's instructions.

mod emit;
mod seen;
mod varying;
mod z80;

use std::any::Any;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use ok_jit_x64::CodeMemory;
use ok_jit_x64::fault::{self, FaultTable, Registration, Site};
use okmd_core::arena::{Arena, PAGES, RAM_START};
use okmd_core::bus::{Bus, StatusLoop};
use okmd_core::m68k::{Bus as _, Regs, State, TRACE, alu};
use okmd_core::system::MegaDrive;

use crate::ctx::{DECLINED, ExitReason, HOW_BEFORE, HOW_BYTES, HOW_IN_RAM, HOW_WRITE, JitCtx, MASK, Targets};
use crate::frontend::{FillLoop, MAX_POLL_INSNS, PollLoop, code_word, decode_block, fill_loop, page, poll_loop};
use crate::{Dispatched, JitConfig, JitError, JitStats};
use emit::{Emitted, Env, Inner, Start, Stops, emit_block, emit_entry, emit_globals};
use seen::Seen;
use varying::{Varying, Word};
use z80::X64Z80Jit;

type EnterFn = unsafe extern "sysv64" fn(*mut JitCtx, *const u8);

/// The code cache's size.
const CACHE_SIZE: usize = 32 << 20;
/// How much of it [`X64Jit::prepare`] has ready.
const READY: usize = 2 << 20;
/// Room for the largest block.
const LARGEST: usize = 64 << 10;

/// The times the code of a block in RAM may change before it is left to the interpreter: code
/// that the program changes as it runs would otherwise be compiled again and again.
const MAX_RECOMPILES: u32 = 16;

/// [`X64Jit::code_tags`] of a page that no code was decoded from.
const NO_CODE: u64 = u64::MAX;
/// [`X64Jit::code_tags`] of a page that code was decoded from with different tags: some of it is
/// stale.
const MIXED: u64 = u64::MAX - 1;

/// A map by addresses.
type PcMap<V> = HashMap<u32, V, BuildHasherDefault<PcHasher>>;

/// The hasher of [`PcMap`]: addresses need only be spread. The multiplication mixes each bit into
/// those above it, and the rotation brings the best-mixed ones down to where the map takes a key's
/// bucket from.
#[derive(Debug, Default)]
struct PcHasher(u64);

impl Hasher for PcHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u32(b.into());
        }
    }

    fn write_u32(&mut self, v: u32) {
        self.0 = (self.0 ^ u64::from(v)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

/// Addresses that the maps have room for from the start: more than a game's first minutes have code
/// at. A map that is full moves all that it holds to one twice as large, for which two frames of a
/// game waited 40 and 230 µs.
const ROOM: usize = 7 << 11;

/// An empty map with [`ROOM`].
fn roomy<V>() -> PcMap<V> {
    PcMap::with_capacity_and_hasher(ROOM, BuildHasherDefault::default())
}

/// Has the memory of an empty map there, by filling it with what `value` gives and emptying it again. The
/// kernel gives a page once it is written to, and entries go all over a map's: in a frame that begins a
/// scene, up to 30 were the first in theirs, which took 6% of it.
fn have_ready<V>(map: &mut PcMap<V>, value: impl Fn() -> V) {
    if map.is_empty() {
        map.extend((0..ROOM as u32).map(|pc| (pc, value())));
        map.clear();
    }
}

/// A compiled block, or an entry inside one.
#[derive(Debug)]
struct Compiled {
    entry: usize,
    len: usize,
    /// The exits linked to it (the cache offsets of their jumps' rel32).
    incoming: Vec<usize>,
    /// The instructions of the block that can have an entry each.
    inner: Box<[Inner]>,
    /// Of a block in RAM: what it was compiled from.
    words: Box<[Word]>,
    /// Of an entry: the address of the block that it is inside.
    inside: Option<u32>,
    /// Where it goes if an event is too near for it: the cache offset of the jump's rel32.
    near: usize,
    /// Of a block: how often that came to the dispatcher, of it and its entries,
    waits: u32,
    /// and where it goes instead since ([`X64Jit::stopping`]).
    stopping: Option<Stopping>,
}

/// A block's code that can stop before each instruction, for the next event.
#[derive(Debug)]
struct Stopping {
    code: usize,
    starts: Box<[Start]>,
}

impl Stopping {
    /// The address of the code from the instruction at `pc` on, and the cycles that it takes to be
    /// spent already.
    fn start(&self, pc: u32) -> Option<(usize, u32)> {
        let at = self.starts.iter().find(|s| s.pc == pc)?;
        Some((self.code + at.start as usize, at.spent))
    }
}

/// What the dispatcher does at an address.
#[derive(Debug)]
enum Kind {
    Compiled(Compiled),
    /// A polling loop, which [`X64Jit::poll`] or [`X64Jit::poll_device`] runs.
    Poll(PollLoop),
    /// A loop that writes one value to the VDP, which [`X64Jit::fill`] runs.
    Fill(FillLoop),
    /// The interpreter runs the instruction there.
    Interpret,
}

/// With the pages that the code was decoded from and their tags then: a page mapped otherwise
/// since makes it stale. None for code in RAM that changed too often.
#[derive(Debug)]
struct Entry {
    kind: Kind,
    pages: Vec<(usize, u32)>,
}

/// The compiled block at `pc`, if one starts there.
fn compiled(blocks: &mut PcMap<Entry>, pc: u32) -> Option<&mut Compiled> {
    match &mut blocks.get_mut(&pc)?.kind {
        Kind::Compiled(b) if b.inside.is_none() => Some(b),
        _ => None,
    }
}

/// The pages still show what they did when their tags were taken.
fn fresh(arena: &Arena, pages: &[(usize, u32)]) -> bool {
    pages.iter().all(|&(p, tag)| arena.tag(p) == tag)
}

/// Slots of [`X64Jit::recent`].
const RECENT: usize = 4096;

/// What the dispatcher found last at an address.
#[derive(Debug, Clone, Copy)]
struct Recent {
    /// Odd for an empty slot.
    pc: u32,
    /// How many of the last runs that began here were [`SHORT`],
    short: u16,
    /// and how many times more the interpreter runs the code from here for that.
    rest: u16,
    /// The entry of the compiled code, 0 for the interpreter, or [`LOOP`].
    entry: usize,
}

/// [`Recent::entry`] of a loop that the dispatcher runs: no code starts there.
const LOOP: usize = 1;

const NOTHING: Recent = Recent { pc: 1, short: 0, rest: 0, entry: 0 };

/// The times that an event is too near for a block until it is compiled to stop for one. Each has
/// the interpreter run some four instructions, and compiling the block takes as long as 32 of them,
/// but a block that has had a few mostly goes on to have many: while the Z80 plays samples, an event
/// comes every 64 cycles. The slowest 20 frames of each of five games and a demo took 1.5% less time
/// with 8 than with 32 on average, and about as long with 4.
const WAITS: u32 = 8;

/// Compiled code that runs for fewer cycles before it leaves takes longer, with what it takes to
/// enter it, than the interpreter would: a short loop does that has an instruction of the
/// interpreter's, such as one that changes bits of a device's register.
/// After [`SHORT_RUNS`] such runs in a row the interpreter has [`REST`].
const SHORT: u32 = 48;
const SHORT_RUNS: u16 = 32;
const REST: u16 = 64;
/// How far from where it began, either way, the interpreter then goes on, up to the next event or
/// loop of the dispatcher's: a loop that waits is within, and what follows it may be worth entering.
const NEAR: u32 = 64;

fn recent_slot(pc: u32) -> usize {
    ((pc >> 1 ^ pc >> 13) as usize) % RECENT
}

/// What [`X64Jit::find`] found.
#[derive(Debug, Clone, Copy)]
enum Dispatch {
    /// Compiled code, at this entry.
    Run(usize),
    /// A loop that the dispatcher runs: [`Kind::Poll`] or [`Kind::Fill`].
    Loop,
    /// The interpreter runs the instruction there.
    Interpret,
    /// New code, which the interpreter runs up to a jump to code that is not.
    New,
    /// Code not worth entering, which it runs as long as it stays near ([`NEAR`]).
    Rest,
}

/// How far [`X64Jit::interpret`] goes.
#[derive(Debug, Clone, Copy)]
enum Stretch {
    /// An instruction.
    One,
    /// Up to a jump to code that is not new, or at which the dispatcher may have something.
    New,
    /// Until it is more than `span` bytes after `first`, or at a loop of the dispatcher's.
    Near { first: u32, span: u32 },
}

#[derive(Debug)]
pub struct X64Jit {
    /// First, as fields drop in order: the fault handler must stop matching the cache's range
    /// before `code` unmaps it and `faults` is freed.
    _registration: Registration,
    code: CodeMemory,
    faults: Box<FaultTable>,
    enter: EnterFn,
    env: Env,
    globals_end: usize,
    blocks: PcMap<Entry>,
    /// The code that is new, which the interpreter runs; `None` to compile it at once
    /// ([`JitConfig::eager`]).
    seen: Option<Seen>,
    /// What was found last at the addresses whose slots these are.
    recent: Box<[Recent; RECENT]>,
    /// Exits (the cache offsets of their jumps' rel32) waiting for the blocks they lead to.
    unlinked: PcMap<Vec<usize>>,
    /// The block that each instruction after the first of one was compiled in last
    /// ([`X64Jit::inside`]).
    within: PcMap<u32>,
    /// Where jumps to addresses worked out find their blocks: empty without
    /// [`JitConfig::linking`].
    targets: Targets,
    /// The times the code of each block in RAM changed.
    recompiles: PcMap<u32>,
    /// The displacements in RAM that change.
    varying: Varying,
    ctx: Box<JitCtx>,
    emitted: Emitted,
    stats: JitStats,
    linking: bool,
    /// The bus's [`okmd_core::bus::Bus::map_generation`] that the code was last checked against
    /// ([`X64Jit::drop_stale`]).
    map_generation: u64,
    /// The tag of each page that the dispatcher's entries were decoded from, [`NO_CODE`] or
    /// [`MIXED`].
    code_tags: Box<[u64]>,
    /// The Z80's compiled code. The bus has it while a frame runs.
    z80: Option<Box<X64Z80Jit>>,
}

impl X64Jit {
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        let mut code = CodeMemory::new("okmd-jit-code", CACHE_SIZE)?;
        let globals = emit_globals(code.next_rx(), device_access as usize, run_events as usize);
        let base = code.append(&globals.code).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base();
        // SAFETY: `enter` points at the entry routine just written, which follows the System V
        // calling convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + base + globals.enter) };
        let faults = Box::new(FaultTable::new(rx, code.rw_base()));
        let registration = fault::register(rx, rx + code.size(), &*faults).ok_or(JitError::Memory(
            std::io::Error::other("too many JIT instances registered with the fault handler"),
        ))?;
        Ok(Self {
            _registration: registration,
            globals_end: code.cursor(),
            code,
            faults,
            enter,
            env: globals.env,
            blocks: roomy(),
            seen: (!config.eager).then(Seen::default),
            recent: Box::new([NOTHING; RECENT]),
            unlinked: roomy(),
            within: roomy(),
            targets: Targets::default(),
            recompiles: PcMap::default(),
            varying: Varying::default(),
            ctx: Box::default(),
            emitted: Emitted::default(),
            stats: JitStats::default(),
            linking: config.linking,
            map_generation: 0,
            code_tags: vec![NO_CODE; PAGES].into_boxed_slice(),
            z80: Some(Box::new(X64Z80Jit::new()?)),
        })
    }

    /// [`crate::Jit::prepare`].
    pub fn prepare(&mut self) {
        self.code.populate(0..READY);
        have_ready(&mut self.blocks, || Entry { kind: Kind::Interpret, pages: Vec::new() });
        have_ready(&mut self.unlinked, Vec::new);
        have_ready(&mut self.within, || 0);
        if let Some(z80) = &self.z80 {
            z80.prepare();
        }
    }

    pub fn stats(&self) -> JitStats {
        let JitCtx { devices, events, .. } = *self.ctx;
        let z80 = self.z80.as_ref().map(|z| z.stats()).unwrap_or_default();
        JitStats { fastmem_faults: self.faults.faults(), devices, events, z80, ..self.stats }
    }

    /// Drops all compiled code.
    pub fn flush(&mut self) {
        self.flush_68000();
        if let Some(z80) = &mut self.z80 {
            z80.flush();
        }
    }

    fn flush_68000(&mut self) {
        self.blocks.clear();
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
        self.recent.fill(NOTHING);
        self.unlinked.clear();
        self.within.clear();
        self.targets.clear();
        self.recompiles.clear();
        self.varying.clear();
        self.code.truncate(self.globals_end);
        self.faults.truncate(self.globals_end as u32);
        self.code_tags.fill(NO_CODE);
        self.stats.flushes += 1;
    }

    /// Pages were mapped otherwise since the last look: drops what the dispatcher has for code
    /// whose pages changed, as a block linked to another runs it without a look at its pages.
    fn drop_stale(&mut self, arena: &Arena) {
        let changed = |(p, &tag): (usize, &u64)| tag != NO_CODE && tag != u64::from(arena.tag(p));
        if !self.code_tags.iter().enumerate().any(changed) {
            return;
        }
        let stale: Vec<u32> = self.blocks.iter().filter(|(_, e)| !fresh(arena, &e.pages)).map(|(&pc, _)| pc).collect();
        for pc in stale {
            self.invalidate(pc);
        }
        self.code_tags.fill(NO_CODE);
        for &(p, tag) in self.blocks.values().flat_map(|e| &e.pages) {
            self.code_tags[p] = tag.into();
        }
    }

    /// What to do at `pc`, as [`X64Jit::recent`] has it, or else [`X64Jit::find`].
    #[inline]
    fn dispatch(&mut self, arena: &Arena, pc: u32, a: &[u32; 8]) -> Dispatch {
        let slot = &mut self.recent[recent_slot(pc)];
        if slot.pc == pc {
            if slot.rest != 0 {
                slot.rest -= 1;
                return Dispatch::Rest;
            }
            return match slot.entry {
                0 => Dispatch::Interpret,
                LOOP => Dispatch::Loop,
                entry => Dispatch::Run(entry),
            };
        }
        let found = self.find(arena, pc, a);
        let entry = match found {
            Dispatch::Run(entry) => entry,
            Dispatch::Loop => LOOP,
            Dispatch::Interpret => 0,
            Dispatch::New | Dispatch::Rest => return found,
        };
        self.recent[recent_slot(pc)] = Recent { pc, entry, ..NOTHING };
        found
    }

    /// The code at `pc` ran for `cycles`.
    #[inline]
    fn ran(&mut self, pc: u32, cycles: u32) {
        let slot = &mut self.recent[recent_slot(pc)];
        if cycles >= SHORT || slot.pc != pc {
            slot.short = 0;
            return;
        }
        slot.short += 1;
        // Not where the most code is to run compiled.
        if slot.short == SHORT_RUNS && self.linking && self.seen.is_some() {
            (slot.short, slot.rest) = (SHORT_RUNS / 2, REST);
        }
    }

    /// What to do at `pc`, with `a` in the address registers: its block is compiled now if there is
    /// none, unless its code is new ([`Seen`]).
    fn find(&mut self, arena: &Arena, pc: u32, a: &[u32; 8]) -> Dispatch {
        // Most new code: the maps are looks at memory that is far away.
        if self.seen.as_mut().is_some_and(|s| s.is_new_and_unknown(pc)) {
            return Dispatch::New;
        }
        match self.blocks.get(&pc) {
            Some(Entry { kind: Kind::Compiled(b), .. }) => return Dispatch::Run(b.entry),
            Some(Entry { kind: Kind::Poll(_) | Kind::Fill(_), .. }) => return Dispatch::Loop,
            Some(Entry { kind: Kind::Interpret, .. }) => return Dispatch::Interpret,
            None if self.inside(pc).is_some() => {
                if self.seen.as_mut().is_some_and(|s| s.is_new_inside(pc)) {
                    return Dispatch::New;
                }
            }
            None if self.seen.as_mut().is_some_and(|s| s.is_new(pc)) => return Dispatch::New,
            None => {}
        }
        let entry = self.compile(arena, pc, a);
        for &(p, tag) in &entry.pages {
            let t = &mut self.code_tags[p];
            *t = if *t == NO_CODE || *t == u64::from(tag) { tag.into() } else { MIXED };
        }
        let found = match &entry.kind {
            Kind::Compiled(b) => Dispatch::Run(b.entry),
            Kind::Poll(_) | Kind::Fill(_) => Dispatch::Loop,
            Kind::Interpret => Dispatch::Interpret,
        };
        let around = match &entry.kind {
            Kind::Compiled(b) => b.inside,
            _ => None,
        };
        self.blocks.insert(pc, entry);
        if let Some(seen) = &mut self.seen {
            seen.know(pc);
        }
        if let Some(around) = around {
            self.go_on_stopping(pc, around);
        }
        if let Dispatch::Run(_) = found {
            // The exits that wait for this block go to it now.
            for rel32 in self.unlinked.remove(&pc).unwrap_or_default() {
                self.link(rel32, pc);
            }
        }
        found
    }

    /// The compiled block that has the instruction at `pc` after its first, with its address, and
    /// where the instruction is in it.
    ///
    /// Code is entered in the middle of blocks all the time: where a run stopped before an event,
    /// and after an instruction left to the interpreter. In Overdrive 2 blocks of their own for
    /// such addresses were seven eighths of all blocks, and of the code.
    fn inside(&self, pc: u32) -> Option<(u32, &Entry, &Compiled, Inner)> {
        let &block = self.within.get(&pc)?;
        let entry = self.blocks.get(&block)?;
        let Kind::Compiled(b) = &entry.kind else { return None };
        // Another block may have been compiled there since.
        let &at = b.inner.iter().find(|i| i.pc == pc)?;
        Some((block, entry, b, at))
    }

    /// The address of the block that the code compiled for `pc` is an entry inside of.
    pub fn block_around(&self, pc: u32) -> Option<u32> {
        match &self.blocks.get(&pc)?.kind {
            Kind::Compiled(b) => b.inside,
            Kind::Poll(_) | Kind::Fill(_) | Kind::Interpret => None,
        }
    }

    /// What the dispatcher has at `pc`, and the code compiled for it: its address and bytes.
    pub fn lookup(&self, arena: &Arena, pc: u32) -> (Dispatched, Option<(u64, Vec<u8>)>) {
        match self.blocks.get(&pc) {
            None => (Dispatched::Nothing, None),
            Some(e) if !fresh(arena, &e.pages) => (Dispatched::Stale, None),
            Some(Entry { kind: Kind::Poll(_), .. }) => (Dispatched::PollLoop, None),
            Some(Entry { kind: Kind::Fill(_), .. }) => (Dispatched::FillLoop, None),
            Some(Entry { kind: Kind::Interpret, .. }) => (Dispatched::Interpreter, None),
            Some(Entry { kind: Kind::Compiled(b), .. }) => {
                // SAFETY: `[entry, entry + len)` was written by `append` and lies inside the
                // mapped, readable view of the code cache.
                let bytes = unsafe { std::slice::from_raw_parts(b.entry as *const u8, b.len) }.to_vec();
                (Dispatched::Compiled, Some((b.entry as u64, bytes)))
            }
        }
    }

    /// Drops the block at `pc`: the exits linked to it go to the dispatcher again, and wait for the
    /// block compiled next there.
    fn invalidate(&mut self, pc: u32) {
        self.targets.take(pc);
        let slot = &mut self.recent[recent_slot(pc)];
        if slot.pc == pc {
            *slot = NOTHING;
        }
        if let Some(Entry { kind: Kind::Compiled(b), .. }) = self.blocks.remove(&pc) {
            for &rel32 in &b.incoming {
                // The jump's own next instruction: the exit to the dispatcher.
                self.code.patch(rel32, &0i32.to_le_bytes());
            }
            self.unlinked.entry(pc).or_default().extend(b.incoming);
        }
    }

    /// The code of the block at `pc`, in RAM, changed: it is compiled anew, or left to the
    /// interpreter once it has changed too often.
    fn modified(&mut self, arena: &Arena, pc: u32) {
        self.stats.self_modified += 1;
        if let Some(b) = compiled(&mut self.blocks, pc) {
            self.varying.changed(arena, pc, &b.words);
        }
        self.invalidate(pc);
        let times = self.recompiles.entry(pc).or_default();
        *times += 1;
        if *times >= MAX_RECOMPILES {
            self.blocks.insert(pc, Entry { kind: Kind::Interpret, pages: Vec::new() });
        }
    }

    /// The block at `pc` compiled, or an entry inside one that is, or the loop there that the
    /// dispatcher runs, or else the interpreter's.
    fn compile(&mut self, arena: &Arena, pc: u32, a: &[u32; 8]) -> Entry {
        if self.code.remaining() < LARGEST {
            self.flush_68000();
        }
        let pages = |bytes: u32| -> Vec<(usize, u32)> {
            let (first, last) = (page(pc), page(pc.wrapping_add(bytes - 1)));
            (first..=last.max(first)).map(|p| (p, arena.tag(p))).collect()
        };
        // Looked for before an entry: a loop may start inside a block, whose branch back to it then
        // leads here.
        if let Some(l) = poll_loop(arena, pc) {
            let pages = pages(l.end.wrapping_sub(pc) + 4);
            return Entry { kind: Kind::Poll(l), pages };
        }
        if let Some(l) = fill_loop(arena, pc, a) {
            let pages = pages(l.end.wrapping_sub(pc) + 4);
            return Entry { kind: Kind::Fill(l), pages };
        }
        if let Some((block, Entry { pages, .. }, b, at)) = self.inside(pc) {
            let (pages, to) = (pages.clone(), b.entry);
            emit_entry(&mut self.emitted, &at, to, self.code.next_rx(), &self.env);
            self.stats.inner_entries += 1;
            return self.install(pages, Some(block), Box::default());
        }
        let mut block = decode_block(arena, pc);
        self.varying.mark(&mut block);
        let words = if block.in_ram { varying::words(&block).collect() } else { Box::default() };
        // An instruction that is the interpreter's is so for the words that it has at most.
        let pages = pages(if block.insns.is_empty() { 10 } else { block.end_pc().wrapping_sub(pc) + 4 });
        if block.insns.is_empty() {
            return Entry { kind: Kind::Interpret, pages };
        }
        emit_block(&mut self.emitted, &block, Stops::Before, self.code.next_rx(), &self.env, arena, a);
        self.stats.blocks_compiled += 1;
        for i in &self.emitted.inner {
            self.within.insert(i.pc, pc);
        }
        if let Some(seen) = &mut self.seen {
            seen.compiled();
            self.emitted.inner.iter().for_each(|i| seen.know(i.pc));
        }
        self.install(pages, None, words)
    }

    /// Puts what was emitted into the code cache, for code decoded from `pages`, which in RAM has
    /// `words`.
    fn install(&mut self, pages: Vec<(usize, u32)>, inside: Option<u32>, words: Box<[Word]>) -> Entry {
        let Some(offset) = self.place() else {
            return Entry { kind: Kind::Interpret, pages };
        };
        let compiled = Compiled {
            entry: self.code.rx_base() + offset,
            len: self.emitted.code.len(),
            incoming: Vec::new(),
            inner: self.emitted.inner.as_slice().into(),
            words,
            inside,
            near: offset + self.emitted.near,
            waits: 0,
            stopping: None,
        };
        Entry { kind: Kind::Compiled(compiled), pages }
    }

    /// Puts what was emitted into the code cache, and gives its offset there.
    fn place(&mut self) -> Option<usize> {
        let offset = self.code.append(&self.emitted.code)?;
        for &(site, thunk) in &self.emitted.sites {
            self.faults.push(Site { site: (offset + site) as u32, thunk: (offset + thunk) as u32 });
        }
        if self.linking {
            for i in 0..self.emitted.links.len() {
                let link = self.emitted.links[i];
                let rel32 = offset + link.rel32;
                match self.blocks.get(&link.target) {
                    Some(Entry { kind: Kind::Compiled(_), .. }) => self.link(rel32, link.target),
                    _ => self.unlinked.entry(link.target).or_default().push(rel32),
                }
            }
        }
        self.stats.code_bytes += self.emitted.code.len() as u64;
        Some(offset)
    }

    /// The next event is too near for the code at `pc`. Gives code of the block around it that goes on
    /// from there and stops for the event, with the cycles that it takes to be spent already: the
    /// block is compiled so now if that was so often, and it and its entries go there themselves from
    /// then on.
    fn stopping(&mut self, arena: &Arena, pc: u32, a: &[u32; 8]) -> Option<(usize, u32)> {
        let around = self.block_around(pc).unwrap_or(pc);
        let b = compiled(&mut self.blocks, around)?;
        if b.stopping.is_none() {
            b.waits += 1;
            if b.waits < WAITS && self.seen.is_some() || self.code.remaining() < LARGEST {
                return None;
            }
            let mut block = decode_block(arena, around);
            self.varying.mark(&mut block);
            if block.insns.is_empty() {
                // It is in RAM, and changed since.
                return None;
            }
            // At its start the address registers mostly held what they hold here, or something near.
            emit_block(&mut self.emitted, &block, Stops::Between, self.code.next_rx(), &self.env, arena, a);
            let code = self.code.rx_base() + self.place()?;
            self.stats.stopping_blocks += 1;
            let starts = self.emitted.starts.as_slice().into();
            compiled(&mut self.blocks, around)?.stopping = Some(Stopping { code, starts });
            for i in 0..self.emitted.starts.len() {
                self.go_on_stopping(self.emitted.starts[i].pc, around);
            }
        }
        compiled(&mut self.blocks, around)?.stopping.as_ref()?.start(pc)
    }

    /// Has the block at `around`, or its entry at `pc`, go on in the block's code that stops for an
    /// event, if there is any, where one is too near.
    fn go_on_stopping(&mut self, pc: u32, around: u32) {
        let Some(Entry { kind: Kind::Compiled(b), .. }) = self.blocks.get(&around) else { return };
        let Some((to, _)) = b.stopping.as_ref().and_then(|s| s.start(pc)) else { return };
        match self.blocks.get(&pc) {
            Some(Entry { kind: Kind::Compiled(b), .. }) if pc == around || b.inside == Some(around) => {
                self.jump(b.near, to);
            }
            _ => {}
        }
    }

    /// Makes the jump whose rel32 is at cache offset `rel32` go to the host address `to`.
    fn jump(&mut self, rel32: usize, to: usize) {
        let from = self.code.rx_base() + rel32 + 4;
        self.code.patch(rel32, &((to as i64 - from as i64) as i32).to_le_bytes());
    }

    /// Makes the exit whose jump's rel32 is at cache offset `rel32` jump to the compiled block at
    /// `target`.
    fn link(&mut self, rel32: usize, target: u32) {
        let Some(Entry { kind: Kind::Compiled(b), .. }) = self.blocks.get_mut(&target) else { return };
        b.incoming.push(rel32);
        let to = b.entry;
        self.jump(rel32, to);
        self.stats.links += 1;
    }

    /// Whether compiled code may run now. It would run the words that are in memory: the processor
    /// has fetched two already, which the program may have changed since.
    fn may_enter(console: &MegaDrive) -> bool {
        let (regs, arena) = (&console.cpu.regs, &console.bus.arena);
        regs.pc & 1 == 0
            && regs.system & TRACE == 0
            && code_word(arena, regs.pc) == Some(regs.ir)
            && code_word(arena, regs.pc.wrapping_add(2)) == Some(regs.irc)
    }

    /// Runs the console until the picture of a frame is done.
    pub fn run_frame(&mut self, console: &mut MegaDrive) {
        let Ok(()) = self.drive(console, |_, _| Ok::<(), std::convert::Infallible>(()));
    }

    /// [`X64Jit::run_frame`], calling `after` after each step of the interpreter (with `None`) and
    /// each run of compiled code (with where it was entered and why it ended), and stopping at its
    /// first error.
    pub fn drive<E>(
        &mut self,
        console: &mut MegaDrive,
        after: impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        if let Some(z80) = self.z80.take() {
            console.bus.sub_engine = Some(z80);
        }
        let done = self.drive_68000(console, after);
        if let Some(engine) = console.bus.sub_engine.take() {
            self.z80 = (engine as Box<dyn Any>).downcast().ok();
        }
        done
    }

    fn drive_68000<E>(
        &mut self,
        console: &mut MegaDrive,
        mut after: impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let frame = console.bus.vdp.frames;
        if let Some(seen) = &mut self.seen {
            seen.frame();
        }
        // The instruction is the interpreter's whatever is compiled there, and its successor is
        // where a jump of compiled code may go again.
        let (mut interpret, mut jumped) = (false, false);
        while console.bus.vdp.frames == frame {
            let ready = console.prepare();
            if !ready || console.bus.vdp.frames != frame {
                if ready {
                    console.cpu.step(&mut console.bus);
                }
                self.stats.interpreted += 1;
                after(console, None)?;
                interpret = false;
                continue;
            }
            if console.bus.map_generation != self.map_generation {
                self.drop_stale(&console.bus.arena);
                self.map_generation = console.bus.map_generation;
            }
            let pc = console.cpu.regs.pc;
            if !interpret && Self::may_enter(console) {
                match self.dispatch(&console.bus.arena, pc, &console.cpu.regs.a) {
                    Dispatch::Run(entry) => {
                        if jumped && self.linking {
                            self.targets.put(pc, entry);
                        }
                        let clock = console.bus.clock;
                        let mut reason = self.run(console, entry, 0);
                        // An event soon after its start says nothing of the code.
                        let stopped = matches!(reason, ExitReason::Budget | ExitReason::Event);
                        if !stopped && console.bus.deadline >= clock + u64::from(SHORT) {
                            self.ran(pc, (console.bus.clock - clock) as u32);
                        }
                        after(console, Some((pc, reason)))?;
                        while reason == ExitReason::Budget && console.bus.clock < console.bus.deadline {
                            let pc = console.cpu.regs.pc;
                            let a = &console.cpu.regs.a;
                            let Some((entry, spent)) = self.stopping(&console.bus.arena, pc, a) else {
                                self.up_to_event(console, u32::MAX, &mut after)?;
                                break;
                            };
                            reason = self.run(console, entry, spent);
                            after(console, Some((pc, reason)))?;
                        }
                        jumped = reason == ExitReason::Interpret;
                        match reason {
                            ExitReason::Next | ExitReason::Skipped | ExitReason::Budget => {}
                            ExitReason::Interpret => interpret = true,
                            // What comes after the events that ended the frame's picture is still the
                            // frame's, as in [`MegaDrive::run_frame`].
                            ExitReason::Event if console.bus.vdp.frames != frame => {
                                console.step();
                                self.stats.interpreted += 1;
                                after(console, None)?;
                            }
                            ExitReason::Event => {}
                            // The code of the block entered, or of one that it went on in.
                            ExitReason::Modified => self.modified(&console.bus.arena, console.cpu.regs.pc),
                        }
                        continue;
                    }
                    Dispatch::Loop => {
                        match self.blocks.get(&pc).map(|e| &e.kind) {
                            Some(Kind::Poll(l)) => {
                                let (arena, a) = (&console.bus.arena, &console.cpu.regs.a);
                                if l.reads.iter().all(|r| r.value(arena, a).is_some()) {
                                    Self::poll(console, l, &mut self.stats, &mut after)?;
                                } else {
                                    Self::poll_device(console, l, &mut self.stats, &mut after)?;
                                }
                            }
                            Some(Kind::Fill(l)) if Self::fill(console, l, &mut self.stats, &mut after)? => {}
                            // It writes elsewhere this time, or something is to see each write.
                            _ => self.up_to_event(console, NEAR, &mut after)?,
                        }
                        jumped = false;
                        continue;
                    }
                    Dispatch::Interpret => {}
                    Dispatch::Rest => {
                        self.up_to_event(console, NEAR, &mut after)?;
                        continue;
                    }
                    Dispatch::New => {
                        self.interpret(console, Stretch::New, &mut after)?;
                        continue;
                    }
                }
            }
            interpret = false;
            self.interpret(console, Stretch::One, &mut after)?;
        }
        console.bus.end_frame();
        Ok(())
    }

    /// Runs an iteration of the polling loop `l`, which starts at the next instruction and reads
    /// memory, in the interpreter. If it left the registers as they were, goes past those that do the
    /// same, event by event, to the one that brings an interrupt, a change of what the loop reads or
    /// the end of the frame, and runs what comes then.
    fn poll<E>(
        console: &mut MegaDrive,
        l: &PollLoop,
        stats: &mut JitStats,
        after: &mut impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let (event, frame) = (console.bus.deadline, console.bus.vdp.frames);
        let head = console.cpu.regs.pc;
        // The registers before each instruction of the iteration, and its cycles.
        let mut steps: [(Regs, u32); MAX_POLL_INSNS] = Default::default();
        let mut count = 0;
        loop {
            let (regs, clock) = (console.cpu.regs.clone(), console.bus.clock);
            console.cpu.step(&mut console.bus);
            stats.interpreted += 1;
            after(console, None)?;
            steps[count] = (regs, (console.bus.clock - clock) as u32);
            count += 1;
            let pc = console.cpu.regs.pc;
            if pc == head {
                break;
            }
            let within = pc.wrapping_sub(head) < l.end.wrapping_sub(head);
            if !within || count == steps.len() || console.bus.clock >= event || console.bus.deadline != event {
                return Ok(());
            }
        }
        let steps = &steps[..count];
        let (regs, bus) = (&mut console.cpu.regs, &mut console.bus);
        if *regs != steps[0].0 {
            return Ok(());
        }
        let mut polled = [None; MAX_POLL_INSNS];
        for (value, read) in polled.iter_mut().zip(&l.reads) {
            *value = read.value(&bus.arena, &regs.a);
        }
        let iteration: u32 = steps.iter().map(|s| s.1).sum();
        let mut at = 0;
        loop {
            // Whole iterations, then instructions up to the one after which the event is due.
            let left = bus.deadline.saturating_sub(bus.clock) as u32;
            let times = left.saturating_sub(1) / iteration;
            bus.clock += u64::from(times * iteration);
            stats.skipped += u64::from(times) * count as u64;
            while bus.clock < bus.deadline {
                bus.clock += u64::from(steps[at].1);
                at = if at + 1 == count { 0 } else { at + 1 };
                stats.skipped += 1;
            }
            bus.events();
            if bus.irq > regs.mask()
                || bus.vdp.frames != frame
                || l.reads.iter().zip(&polled).any(|(read, &value)| read.value(&bus.arena, &regs.a) != value)
            {
                break;
            }
        }
        regs.clone_from(&steps[at].0);
        bus.open = regs.irc;
        console.step();
        stats.interpreted += 1;
        after(console, Some((head, ExitReason::Skipped)))
    }

    /// Runs the polling loop `l`, which starts at the next instruction and reads something else than
    /// memory, in the interpreter, until something else runs or the frame is done. If it waits for
    /// the VDP's status, goes past the iterations that find it as one did, event by event.
    fn poll_device<E>(
        console: &mut MegaDrive,
        l: &PollLoop,
        stats: &mut JitStats,
        after: &mut impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let (head, frame) = (console.cpu.regs.pc, console.bus.vdp.frames);
        let device = l.device.as_ref();
        let status = device.and_then(|d| Some((d, l.reads[0].status_bits(d.tested, &console.cpu.regs.a)?)));
        // The instructions of the iteration so far, the next event after its read, and whether
        // iterations were skipped before it.
        let (mut count, mut event, mut skipped) = (0, 0, false);
        loop {
            console.step();
            stats.interpreted += 1;
            after(console, skipped.then_some((head, ExitReason::Skipped)))?;
            skipped = false;
            count += 1;
            if count == 1 {
                event = console.bus.deadline;
            }
            let pc = console.cpu.regs.pc;
            if pc.wrapping_sub(head) >= l.end.wrapping_sub(head) || console.bus.vdp.frames != frame {
                return Ok(());
            }
            if pc != head {
                continue;
            }
            // The iterations skipped take the way of this one, through all of the loop. An event since its
            // read may have changed the status, unseen by it.
            if let Some((device, tested)) = status
                && count == device.cycles.len()
                && console.bus.clock < event
            {
                let l = StatusLoop { tested, cycles: &device.cycles, read: device.read };
                if let Some(skip) = console.bus.skip_status_loop(&l, console.cpu.regs.mask()) {
                    device.go_on(&mut console.cpu, &console.bus.arena, skip.status, skip.at);
                    console.bus.open = console.cpu.regs.irc;
                    stats.skipped += skip.done;
                    if console.bus.vdp.frames != frame && console.bus.clock >= console.bus.deadline {
                        // A read ended the frame, not the events, after which an instruction is still its.
                        return after(console, Some((head, ExitReason::Skipped)));
                    }
                    (count, event, skipped) = (skip.at, console.bus.deadline, true);
                    continue;
                }
            }
            count = 0;
        }
    }

    /// Runs the loop `l`, which starts at the next instruction and writes one value to the VDP, to its
    /// end, to an interrupt or to the end of the frame. Gives whether it could.
    fn fill<E>(
        console: &mut MegaDrive,
        l: &FillLoop,
        stats: &mut JitStats,
        after: &mut impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<bool, E> {
        let (regs, bus) = (&mut console.cpu.regs, &mut console.bus);
        let Some(mut run) = l.start(regs, bus) else { return Ok(false) };
        let head = regs.pc;
        let stopped = bus.run_data_loop(&mut run, regs.mask());
        l.stop(&run, regs);
        // The words that the processor has fetched: the loop and those after it are in ROM.
        let [ir, irc] = [0, 2].map(|i| code_word(&bus.arena, regs.pc.wrapping_add(i)));
        (regs.ir, regs.irc) = (ir.unwrap_or(regs.ir), irc.unwrap_or(regs.irc));
        bus.open = regs.irc;
        stats.skipped += run.done;
        if stopped {
            // The interrupt, or what comes after the events that ended the frame's picture.
            console.step();
            stats.interpreted += 1;
        }
        after(console, Some((head, ExitReason::Skipped)))?;
        Ok(true)
    }

    /// Runs the interpreter up to the next event or loop of the dispatcher's, or until it is more than
    /// `near` bytes away.
    fn up_to_event<E>(
        &mut self,
        console: &mut MegaDrive,
        near: u32,
        after: &mut impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let first = console.cpu.regs.pc.wrapping_sub(near);
        self.interpret(console, Stretch::Near { first, span: near.saturating_mul(2) }, after)
    }

    /// Runs the next instruction, before which nothing else comes ([`MegaDrive::prepare`]), in the
    /// interpreter, and those after it as far as `stretch` goes: up to one before which something does at
    /// most.
    ///
    /// A scene that begins has thousands of instructions that run once or twice. With a call of the
    /// interpreter for each, and the dispatcher's looks after each jump, they took a third longer.
    #[inline(never)]
    fn interpret<E>(
        &mut self,
        console: &mut MegaDrive,
        stretch: Stretch,
        after: &mut impl FnMut(&MegaDrive, Option<(u32, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let event = console.bus.deadline;
        debug_assert!(console.bus.clock < event && console.bus.irq <= console.cpu.regs.mask());
        loop {
            let from = console.cpu.regs.pc;
            console.cpu.step_inlined(&mut console.bus);
            self.stats.interpreted += 1;
            after(console, None)?;
            let (regs, bus) = (&console.cpu.regs, &console.bus);
            if bus.clock >= event || bus.deadline != event || bus.irq > regs.mask() || regs.state != State::Running {
                return Ok(());
            }
            let to = regs.pc;
            let goes_on = match stretch {
                Stretch::One => false,
                Stretch::New => {
                    (2..=10).contains(&to.wrapping_sub(from))
                        || self.seen.as_mut().is_some_and(|s| s.is_new_and_unknown(to))
                }
                // A loop goes back to its start: looking at each instruction took 1% of a game's time.
                Stretch::Near { first, span } => {
                    let recent = &self.recent[recent_slot(to)];
                    to.wrapping_sub(first) <= span && !(to <= from && recent.pc == to && recent.entry == LOOP)
                }
            };
            if !goes_on {
                return Ok(());
            }
        }
    }

    /// Runs compiled code from `entry` on, which takes `spent` cycles to be spent already, and gives why
    /// it ended.
    fn run(&mut self, console: &mut MegaDrive, entry: usize, spent: u32) -> ExitReason {
        let (regs, bus) = (&mut console.cpu.regs, &mut console.bus);
        let ctx = &mut *self.ctx;
        ctx.d = regs.d;
        ctx.a = regs.a;
        ctx.system = u32::from(regs.system) << 8;
        ctx.irq = u32::from(bus.irq) << 8;
        ctx.x = u32::from(regs.ccr & alu::X != 0);
        ctx.flags = host_flags(regs.ccr);
        let left = bus.deadline.saturating_sub(bus.clock) + u64::from(spent);
        let left = i32::try_from(left).unwrap_or(i32::MAX);
        ctx.left = left;
        ctx.end = bus.clock.wrapping_add_signed(i64::from(left)) - u64::from(spent);
        ctx.fastmem = bus.arena.base() as u64;
        ctx.attrs = bus.arena.attrs_ptr() as u64;
        ctx.targets = self.targets.as_ptr() as u64;
        ctx.bus = &raw mut *bus as u64;
        ctx.frame = bus.vdp.frames;
        self.stats.dispatches += 1;
        // SAFETY: `entry` is that of a block in the code cache, compiled for this arena's mapping
        // ([`X64Jit::drop_stale`]). It reaches what the context points to, which outlives the
        // call, and guest memory through plain accesses that the fault handler catches where
        // there is none. [`device_access`] and [`run_events`] reach the bus, which nothing here does
        // meanwhile.
        unsafe { (self.enter)(ctx, entry as *const u8) };
        regs.d = ctx.d;
        regs.a = ctx.a;
        regs.ccr = guest_flags(ctx.flags) | if ctx.x != 0 { alu::X } else { 0 };
        regs.system = (ctx.system >> 8) as u8;
        bus.clock = ctx.end.wrapping_add_signed(-i64::from(ctx.left));
        regs.pc = ctx.pc;
        // The words that the processor has fetched.
        if let Some([ir, irc]) = ctx.prefetched.take().or_else(|| words_at(&bus.arena, ctx.pc)) {
            (regs.ir, regs.irc) = (ir, irc);
            bus.open = irc;
        } else {
            // Its page was taken away from under a jump to it that is in the code.
            let clock = bus.clock;
            regs.ir = bus.fetch(ctx.pc);
            regs.irc = bus.fetch(ctx.pc.wrapping_add(2));
            bus.clock = clock;
        }
        match ctx.reason {
            0 => ExitReason::Next,
            1 => ExitReason::Interpret,
            2 => ExitReason::Budget,
            3 => ExitReason::Modified,
            _ => ExitReason::Event,
        }
    }
}

/// Called by compiled code for the last access of an instruction, at `addr`, which goes to a device or
/// at least not to plain memory: a read, or a write of `value`, as [`JitCtx::how`] says. The bus does
/// it as for the interpreter, at the same cycle, and the code goes on with the clock and the next
/// event as they are then. Gives what was read, or [`DECLINED`] for the interpreter to run the
/// instruction:
///
/// - with a word or long at an odd address, for the exception;
/// - with a write to the cartridge's registers, which may map other code;
/// - from code in RAM while the Z80 runs, which may change that code before the access: the 68000 has
///   fetched some of it already.
///
/// The interpreter ran all of these instructions at first, each between two runs of compiled code or
/// in a loop of a few: a frame in which a game clears VRAM took three tenths longer.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Jit::run`], whose bus it holds.
unsafe extern "sysv64" fn device_access(ctx: *mut JitCtx, addr: u32, value: u32) -> u64 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut Bus) };
    let (bytes, write) = (ctx.how >> HOW_BYTES & 7, ctx.how & HOW_WRITE != 0);
    let board = |addr: u32| addr >> 8 & 0xFFFF == 0xA130;
    if bytes != 1 && addr & 1 != 0
        || write && (board(addr) || board(addr.wrapping_add(bytes - 1)))
        || ctx.how & HOW_IN_RAM != 0 && !bus.sub.requested && !bus.sub.reset
    {
        return 1 << DECLINED;
    }
    let before = i64::from(ctx.how & HOW_BEFORE);
    bus.clock = ctx.end.wrapping_add_signed(before - i64::from(ctx.left));
    let read = if write {
        match bytes {
            1 => bus.write8(addr, value as u8),
            _ if bus.write_data_port(addr, value, bytes) => {}
            2 => bus.write16(addr, value as u16),
            _ => {
                bus.write16(addr, (value >> 16) as u16);
                bus.write16(addr.wrapping_add(2), value as u16);
            }
        }
        0
    } else {
        bus.open = code_word(&bus.arena, ctx.fetched).unwrap_or(bus.open);
        match bytes {
            1 => bus.read8(addr).into(),
            2 => bus.read16(addr).into(),
            _ => u32::from(bus.read16(addr)) << 16 | u32::from(bus.read16(addr.wrapping_add(2))),
        }
    };
    ctx.devices += 1;
    // The code takes the cycles of the access from those left itself.
    let after = before + 4 * i64::from(bytes.div_ceil(2));
    // None are left if the event is due already.
    let left = (bus.deadline as i64 - bus.clock as i64).clamp(0, i64::from(i32::MAX / 2)) + after;
    ctx.left = left as i32;
    ctx.end = bus.clock.wrapping_add_signed(left - after);
    read.into()
}

/// The words that the processor has fetched before the instruction at `pc`, if they are in memory.
fn words_at(arena: &Arena, pc: u32) -> Option<[u16; 2]> {
    Some([code_word(arena, pc)?, code_word(arena, pc.wrapping_add(2))?])
}

/// Called by compiled code before the instruction at `pc` where the next event is due: runs the
/// events, and gives [`ExitReason::Next`] for the code to go on with the clock and the next event as
/// they are then, or else the reason to leave for. For code in RAM that is also that the Z80 wrote to
/// the 68000's memory: the interpreter then runs the words fetched before, and the block is compared
/// when it is entered again.
///
/// One comes at the end of each line at least. The dispatcher ran them at first, which was what nine
/// tenths of the entries into compiled code came from, and some 5% of the time of ordinary frames.
/// Code in RAM left for them for longer. In a game that draws with such code while the Z80 plays
/// samples, the interpreter ran the instructions before each event: 6000 of them in a frame.
///
/// # Safety
///
/// As for [`device_access`].
unsafe extern "sysv64" fn run_events(ctx: *mut JitCtx, pc: u32) -> u32 {
    // SAFETY: the caller's.
    let ctx = unsafe { &mut *ctx };
    // SAFETY: `X64Jit::run` put the bus there, and leaves it to compiled code while it runs.
    let bus = unsafe { &mut *(ctx.bus as *mut Bus) };
    bus.clock = ctx.end.wrapping_add_signed(-i64::from(ctx.left));
    // The last instruction's access of a device ran the VDP up to there: the frame is over.
    if bus.vdp.frames != ctx.frame {
        return ExitReason::Budget as u32;
    }
    let fetched = if pc & 0xFF_FFFF >= RAM_START { words_at(&bus.arena, pc) } else { None };
    let written = bus.written_by_sub;
    bus.events();
    ctx.events += 1;
    ctx.prefetched = fetched.filter(|_| bus.written_by_sub != written);
    let left = (bus.deadline - bus.clock).min(i32::MAX as u64);
    ctx.left = left as i32;
    ctx.end = bus.clock + left;
    ctx.irq = u32::from(bus.irq) << 8;
    let interrupted = ctx.irq > ctx.system & MASK;
    let leaves = interrupted || ctx.prefetched.is_some() || bus.vdp.frames != ctx.frame;
    (if leaves { ExitReason::Event } else { ExitReason::Next }) as u32
}

/// N, Z, V and C as LAHF and SETO AL leave them.
fn host_flags(ccr: u8) -> u32 {
    let bit = |flag: u8, at: u32| u32::from(ccr & flag != 0) << at;
    bit(alu::V, 0) | bit(alu::C, 8) | bit(alu::Z, 14) | bit(alu::N, 15)
}

fn guest_flags(flags: u32) -> u8 {
    let bit = |at: u32, flag: u8| if flags >> at & 1 != 0 { flag } else { 0 };
    bit(0, alu::V) | bit(8, alu::C) | bit(14, alu::Z) | bit(15, alu::N)
}
