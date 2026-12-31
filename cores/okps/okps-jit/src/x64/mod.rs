//! The x86-64 backend: the code cache, and the dispatcher that runs compiled blocks between the
//! interpreter's instructions.
//!
//! The cache has [`PARTS`], which fill up one after the other. After the last the first is next again, so that
//! what a program no longer runs makes room for what it does, without a frame in which all of its code
//! is new. Some time before a part is emptied ([`AHEAD`]), its code becomes *old*: nothing in the cache leads
//! there any more, so that each run of it goes by the dispatcher, which counts them as it does those of new
//! code, and has the block compiled once more, in the part being filled, after as many. What has not run
//! so often when its part is emptied is dropped.

mod emit;
mod runs;
mod seen;
mod spin;
mod wait;

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use ok_jit_x64::CodeMemory;
use ok_jit_x64::fault::{self, FaultTable, Registration, Site};
use okps_core::arena::{PAGE_SHIFT, PAGES, RAM_SIZE};
use okps_core::bus::Board;
use okps_core::cpu::exec::{Bus, Size};
use okps_core::cpu::{NO_DELAY, exec::Unanswered};
use okps_core::gte::Gte;
use okps_core::system::PlayStation;

use crate::frontend::{Block, decode_block, is_compiled_at};
use crate::{Dispatched, ExitReason, JitConfig, JitError, JitStats};
use emit::{Emitted, Env, Functions, Pointers, emit_block, emit_globals};
use runs::Runs;
use seen::Seen;
use spin::Spin;
use wait::Waits;

type EnterFn = unsafe extern "sysv64" fn(*mut PlayStation, *const u8, *const Pointers, *mut u8) -> u32;

/// The parts of the code cache.
const PARTS: usize = 16;
/// How many of them, those to be filled next, have old code. The more, the longer a block that seldom runs has
/// to be compiled once more, and the less of the cache there is for the others.
const AHEAD: usize = 2;
/// How much of it [`X64Jit::prepare`] has ready.
const READY: usize = 2 << 20;
/// A frame begins with so much of it ready for new code at least, and has as much again made ready where there
/// is less. A scene that begins has some 150 KB compiled in a frame.
const NEAR: usize = 128 << 10;
/// Room for the largest block, of which a part has some.
const LARGEST: usize = 128 << 10;

/// Where a block starts, in the lower half, and the register that a loaded value is on its way to as
/// it does, or 0. The code for one entered with such a value differs in its first instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Key(pub u64);

impl Key {
    pub fn new(pc: u32, load: u8) -> Self {
        Self(u64::from(pc) | u64::from(load) << 32)
    }

    pub fn pc(self) -> u32 {
        self.0 as u32
    }

    fn load(self) -> u8 {
        (self.0 >> 32) as u8
    }
}

/// A map by [`Key`].
type KeyMap<V> = HashMap<Key, V, BuildHasherDefault<KeyHasher>>;

/// The hasher of [`KeyMap`]: addresses need only be spread. The multiplication mixes each bit into
/// those above it, and the rotation brings the best-mixed ones down to where the map takes a key's
/// bucket from.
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

/// Blocks that there is room for from the start, so that they need not move in the middle of a game's
/// first minutes.
const ROOM: usize = 7 << 11;

/// The bits of `pc ^ pc >> 12` that choose a slot of [`Targets`].
const TARGET_MASK: u32 = 0x3FFC;

/// Blocks by their keys, one for each slot: where a jump through a register finds the code that it
/// leads to, and the dispatcher too. Where the instruction is the interpreter's, [`Env::interpret`]
/// stands for the block: programs call the functions of [`okps_core::bios`], of which each is such an
/// instruction, up to 8000 times in a frame.
#[derive(Debug)]
struct Targets(Box<[Target]>);

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct Target {
    key: u64,
    entry: u64,
}

/// No register has the number in this key.
const EMPTY: Target = Target { key: u64::MAX, entry: 0 };

impl Default for Targets {
    fn default() -> Self {
        Self(vec![EMPTY; TARGET_MASK as usize / 4 + 1].into_boxed_slice())
    }
}

impl Targets {
    fn slot(key: Key) -> usize {
        ((key.pc() ^ key.pc() >> 12) & TARGET_MASK) as usize / 4
    }

    #[inline]
    fn get(&self, key: Key) -> Option<usize> {
        let slot = self.0[Self::slot(key)];
        (slot.key == key.0).then_some(slot.entry as usize)
    }

    fn put(&mut self, key: Key, entry: usize) {
        self.0[Self::slot(key)] = Target { key: key.0, entry: entry as u64 };
    }

    /// The block at `key` is dropped.
    fn take(&mut self, key: Key) {
        let slot = &mut self.0[Self::slot(key)];
        if slot.key == key.0 {
            *slot = EMPTY;
        }
    }
}

/// A compiled block.
#[derive(Debug)]
struct Compiled {
    entry: usize,
    len: usize,
    /// Where it goes if an event is too near for it.
    near: Near,
    /// How often that came to the dispatcher,
    waits: u32,
    /// and where it goes instead since: to code that stops for the event.
    stopping: Option<usize>,
}

/// The jump of a block that is taken if an event is too near for it.
#[derive(Debug, Clone, Copy)]
struct Near {
    /// The cache offset of its rel32.
    rel32: usize,
    /// Where the block leaves to the dispatcher: the jump goes there while there is no code that stops for the
    /// event.
    leave: usize,
}

/// What the dispatcher does at an address.
#[derive(Debug)]
enum Kind {
    /// It has not looked at the code yet, or that changed since.
    Unknown,
    Compiled(Compiled),
    /// The interpreter runs the instruction there.
    Interpret,
}

/// The block at a key, or the place where one will be that others lead to.
#[derive(Debug)]
struct Entry {
    key: Key,
    kind: Kind,
    /// The bytes of RAM that `kind` was made from: offset and length.
    bytes: (u32, u32),
    /// The exits that lead to it (the cache offsets of their jumps' rel32): they are linked to it while
    /// it is compiled.
    exits: Vec<usize>,
}

impl Entry {
    /// Whether a change of the 16 bytes at `offset` of RAM changes it.
    fn has(&self, offset: u32) -> bool {
        self.bytes.0 < offset + 16 && offset < self.bytes.0 + self.bytes.1
    }

    fn compiled(&self) -> Option<&Compiled> {
        match &self.kind {
            Kind::Compiled(b) => Some(b),
            _ => None,
        }
    }
}

/// The blocks by their numbers, which they get in the order in which they turn up: what the code of a
/// frame needs of them lies together. Their keys' map has nothing but the numbers.
#[derive(Debug)]
struct Blocks {
    numbers: KeyMap<u32>,
    entries: Vec<Entry>,
}

impl Default for Blocks {
    fn default() -> Self {
        Self {
            numbers: KeyMap::with_capacity_and_hasher(ROOM, BuildHasherDefault::default()),
            entries: Vec::with_capacity(ROOM),
        }
    }
}

impl Blocks {
    fn get(&self, key: Key) -> Option<&Entry> {
        self.numbers.get(&key).map(|&n| &self.entries[n as usize])
    }

    /// The number of `key`, which it gets now if it has none.
    fn number(&mut self, key: Key) -> usize {
        let entries = &mut self.entries;
        let n = *self.numbers.entry(key).or_insert_with(|| {
            entries.push(Entry { key, kind: Kind::Unknown, bytes: (0, 0), exits: Vec::new() });
            entries.len() as u32 - 1
        });
        n as usize
    }

    fn clear(&mut self) {
        self.numbers.clear();
        self.entries.clear();
    }
}

/// What there is in a part of the code cache.
#[derive(Debug, Default)]
struct Part {
    /// The numbers of the blocks that its code was compiled for, some of which have none here any more,
    blocks: Vec<u32>,
    /// and of those that its exits lead to.
    targets: Vec<u32>,
}

/// The times that an event is too near for a block until it is compiled to stop for one.
const WAITS: u32 = 8;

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
    parts: [Part; PARTS],
    /// Log2 of a part's size.
    part_shift: u32,
    /// The part being filled.
    part: usize,
    /// The bytes from the start whose pages are ready for code.
    ready: usize,
    blocks: Blocks,
    /// The numbers of the blocks that have bytes of each page of RAM.
    pages: Box<[Vec<u32>]>,
    /// The code that is new, which the interpreter runs; `None` to compile it at once
    /// ([`JitConfig::eager`]).
    seen: Option<Seen>,
    /// It, decoded.
    runs: Runs,
    waits: Waits,
    targets: Targets,
    emitted: Emitted,
    stats: JitStats,
    linking: bool,
}

/// What [`X64Jit::find`] found.
#[derive(Debug, Clone, Copy)]
enum Dispatch {
    /// Compiled code, at this entry.
    Run(usize),
    /// The core's interpreter runs the instruction there,
    Interpret,
    /// or, as the code is new, [`Runs`] all that it can.
    New,
}

impl X64Jit {
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        let part_shift = (config.cache / PARTS).ilog2();
        assert!(config.cache == PARTS << part_shift && LARGEST < 1 << part_shift, "{} bytes", config.cache);
        let mut code = CodeMemory::new("okps-jit-code", config.cache)?;
        let functions = Functions {
            read: read as *const () as usize,
            read_again: read_again as *const () as usize,
            write: write as *const () as usize,
            write_side: write_side as *const () as usize,
            fill: fill as *const () as usize,
            event: event as *const () as usize,
            command: command as *const () as usize,
            gte_read: gte_read as *const () as usize,
            gte_write: gte_write as *const () as usize,
        };
        let globals = emit_globals(code.next_rx(), &functions);
        let base = code.append(&globals.code).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base();
        // SAFETY: `enter` points at the entry routine just written, which follows the System V
        // calling convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + base + globals.enter) };
        let faults = Box::new(FaultTable::with_parts(rx, code.rw_base(), PARTS, part_shift));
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
            parts: Default::default(),
            part_shift,
            part: 0,
            ready: 0,
            blocks: Blocks::default(),
            pages: vec![Vec::new(); PAGES].into_boxed_slice(),
            seen: (!config.eager).then(|| Seen::new(config.compiles)),
            runs: Runs::default(),
            waits: Waits::new(config.eager),
            targets: Targets::default(),
            emitted: Emitted::default(),
            stats: JitStats::default(),
            linking: config.linking,
        })
    }

    /// [`crate::Jit::prepare`].
    pub fn prepare(&mut self) {
        self.have_ready(READY);
    }

    fn have_ready(&mut self, len: usize) {
        if self.ready < len {
            self.code.populate(self.ready..len);
            self.ready = len;
        }
    }

    pub fn stats(&self) -> JitStats {
        let skipped = self.stats.skipped + self.waits.spins.skipped;
        JitStats { fastmem_faults: self.faults.faults(), skipped, ..self.stats }
    }

    /// Drops all compiled code.
    pub fn flush(&mut self) {
        self.blocks.clear();
        self.pages.iter_mut().for_each(Vec::clear);
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
        self.targets.0.fill(EMPTY);
        self.parts = Default::default();
        self.part = 0;
        self.code.truncate(self.globals_end);
        self.faults.truncate(self.globals_end as u32);
        self.stats.flushes += 1;
    }

    /// What to do at `key`, which [`Targets`] have from then on: its block is compiled now if there is
    /// none, unless its code is new.
    fn find(&mut self, console: &mut PlayStation, key: Key) -> Dispatch {
        let found = self.block_at(console, key);
        let entry = match found {
            Dispatch::Run(entry) => entry,
            Dispatch::Interpret => self.env.interpret,
            Dispatch::New => return found,
        };
        if self.linking && !self.is_old(entry) {
            self.targets.put(key, entry);
        }
        found
    }

    /// [`X64Jit::find`] without [`Targets`].
    fn block_at(&mut self, console: &mut PlayStation, key: Key) -> Dispatch {
        let known = self.blocks.get(key);
        let old = match known.map(|e| &e.kind) {
            Some(Kind::Compiled(b)) if !self.is_old(b.entry) => return Dispatch::Run(b.entry),
            Some(Kind::Compiled(b)) => Some(b.entry),
            Some(Kind::Interpret) => return Dispatch::Interpret,
            None | Some(Kind::Unknown) => None,
        };
        // Without linking, nothing says which blocks lead to others.
        let led_to = !self.linking || known.is_some_and(|e| !e.exits.is_empty());
        let mut within = false;
        if let Some(seen) = &mut self.seen {
            within = !led_to && seen.is_within(key.pc());
            if seen.is_new(key.pc(), within) {
                return old.map_or(Dispatch::New, Dispatch::Run);
            }
        }
        // Old code of the block may be gone from here on.
        self.make_room();
        let n = self.blocks.number(key);
        let block = self.decode(&console.bus, key);
        let kind = if block.insns.is_empty() { None } else { self.compile(console, &block, n, false) };
        let stopping = self.blocks.entries[n].compiled().map(|old| (old.stopping, old.waits));
        if stopping.is_none() {
            let bytes = (key.pc() & (RAM_SIZE as u32 - 1), 4 * block.insns.len().max(1) as u32);
            for line in bytes.0 / 16..(bytes.0 + bytes.1).div_ceil(16) {
                console.bus.mark_compiled(line as usize * 16);
            }
            self.blocks.entries[n].bytes = bytes;
            let (first, last) = (bytes.0 >> PAGE_SHIFT, (bytes.0 + bytes.1 - 1) >> PAGE_SHIFT);
            for page in &mut self.pages[first as usize..=last as usize] {
                // A block that was dropped may still be there.
                if !page.contains(&(n as u32)) {
                    page.push(n as u32);
                }
            }
        }
        let Some(mut b) = kind else {
            self.blocks.entries[n].kind = Kind::Interpret;
            return Dispatch::Interpret;
        };
        if let Some((stopping, waits)) = stopping {
            // The code of the block that stops for events is a piece of its own, which stays where it is.
            (b.stopping, b.waits) = (stopping, waits);
            if let Some(entry) = stopping
                && self.linking
                && !self.is_old(entry)
            {
                self.jump(b.near.rel32, entry);
            }
            self.stats.moved += 1;
        }
        self.stats.blocks_compiled += 1;
        if let Some(seen) = &mut self.seen {
            seen.compiled(key.pc(), block.insns.len(), within);
        }
        let entry = b.entry;
        self.blocks.entries[n].kind = Kind::Compiled(b);
        // The exits that wait for this block go to it now.
        for i in 0..self.blocks.entries[n].exits.len() {
            let rel32 = self.blocks.entries[n].exits[i];
            self.link(rel32, entry);
        }
        Dispatch::Run(entry)
    }

    /// The block at `key`: as it was compiled, if it is, or else as it would be. It ends where another
    /// starts: past there, code that is entered at several places would be compiled for each of them. Only a
    /// loop that waits for a device is whole all the same ([`Spin`]): events stop it anywhere.
    pub fn decode(&self, bus: &Board, key: Key) -> Block {
        let block = decode_block(bus, key.pc());
        if let Some(compiled) = self.blocks.get(key).filter(|e| e.compiled().is_some()) {
            // Changes of what lies past `Entry::bytes` would not drop it.
            let end = key.pc().wrapping_add(compiled.bytes.1);
            return block.cut(|pc| pc == end);
        }
        match &self.seen {
            Some(seen) if Spin::of(&block).is_none() => block.cut(|pc| seen.starts(pc)),
            _ => block,
        }
    }

    /// The part of the cache that has the code at the host address `entry`.
    fn part_of(&self, entry: usize) -> usize {
        (entry - self.code.rx_base()) >> self.part_shift
    }

    /// Whether the code there is about to go, as its part is one of those to be filled next.
    fn is_old(&self, entry: usize) -> bool {
        let ahead = (self.part_of(entry) + PARTS - self.part) % PARTS;
        (1..=AHEAD).contains(&ahead)
    }

    /// Sees that a block fits into the part being filled, or else empties the next one for it.
    fn make_room(&mut self) {
        if ((self.part + 1) << self.part_shift) - self.code.cursor() < LARGEST {
            self.next_part();
        }
    }

    /// Empties the next part of the cache, which is filled from now on, and makes old what the last of the
    /// [`AHEAD`] after it has.
    #[cold]
    fn next_part(&mut self) {
        let part = (self.part + 1) % PARTS;
        let Part { blocks, mut targets } = std::mem::take(&mut self.parts[part]);
        for n in blocks {
            self.evict(n as usize, part);
        }
        targets.sort_unstable();
        targets.dedup();
        for n in targets {
            let shift = self.part_shift;
            self.blocks.entries[n as usize].exits.retain(|rel32| rel32 >> shift != part);
        }
        self.faults.clear(part);
        self.part = part;
        self.code.truncate(if part == 0 { self.globals_end } else { part << self.part_shift });
        let old = (part + AHEAD) % PARTS;
        let blocks = std::mem::take(&mut self.parts[old].blocks);
        for &n in &blocks {
            self.retire(n as usize, old);
        }
        self.parts[old].blocks = blocks;
        #[cfg(debug_assertions)]
        self.check();
    }

    /// Panics if anything leads to code that is gone, or directly to old code. The part being filled is empty.
    #[cfg(debug_assertions)]
    fn check(&self) {
        let fresh = |entry: usize| self.part_of(entry) != self.part && !self.is_old(entry);
        let jump = |rel32: usize| {
            assert_ne!(rel32 >> self.part_shift, self.part, "a jump at {rel32:X} that is gone");
            let at = self.code.rx_base() + rel32;
            // SAFETY: `at` is in the code cache's readable view, 4 bytes before the end of a jump there.
            let to = unsafe { (at as *const i32).read_unaligned() };
            (to != 0).then(|| (at + 4).wrapping_add_signed(to as isize))
        };
        for e in &self.blocks.entries {
            let entry = e.compiled().map(|b| b.entry);
            for to in e.exits.iter().filter_map(|&rel32| jump(rel32)) {
                assert!(Some(to) == entry && fresh(to), "{:X?} is led to at {to:X}", e.key);
            }
            let Some(b) = e.compiled() else { continue };
            assert!(std::iter::once(b.entry).chain(b.stopping).all(|entry| self.part_of(entry) != self.part), "{e:X?}");
            let near = jump(b.near.rel32);
            assert!(near == Some(b.near.leave) || near == b.stopping && near.is_some_and(fresh), "{e:X?}, {near:X?}");
        }
        for t in self.targets.0.iter().filter(|t| t.key != EMPTY.key && t.entry as usize != self.env.interpret) {
            assert!(fresh(t.entry as usize), "a jump to {:X} finds {:X}", t.key, t.entry);
        }
        for page in &self.pages {
            let once: std::collections::HashSet<_> = page.iter().collect();
            assert_eq!(once.len(), page.len(), "blocks that a page has more than once");
        }
    }

    /// The code that block `n` has in `part`, if any, is old from now on.
    fn retire(&mut self, n: usize, part: usize) {
        let Some(b) = self.blocks.entries[n].compiled() else { return };
        let (entry, near, stopping) = (b.entry, b.near, b.stopping);
        if self.part_of(entry) == part {
            self.unlink(n);
            if let Some(seen) = &mut self.seen {
                seen.recount(self.blocks.entries[n].key.pc());
            }
        }
        if stopping.is_some_and(|entry| self.part_of(entry) == part) {
            self.stop_going(n, near);
        }
    }

    /// The part is emptied: what block `n` still has there is gone.
    fn evict(&mut self, n: usize, part: usize) {
        let Some(b) = self.blocks.entries[n].compiled() else { return };
        let (entry, near, stopping) = (b.entry, b.near, b.stopping);
        if self.part_of(entry) == part {
            self.forget(n);
            let entry = &self.blocks.entries[n];
            if let Some(seen) = &mut self.seen {
                seen.evicted(entry.key.pc(), entry.bytes.1 as usize / 4);
            }
            self.stats.evicted += 1;
        } else if stopping.is_some_and(|entry| self.part_of(entry) == part) {
            self.stop_going(n, near);
            if let Kind::Compiled(b) = &mut self.blocks.entries[n].kind {
                b.stopping = None;
            }
        }
    }

    /// Where an event is too near for block `n`, it goes to the dispatcher again, which counts anew how often.
    fn stop_going(&mut self, n: usize, near: Near) {
        self.jump(near.rel32, near.leave);
        if let Kind::Compiled(b) = &mut self.blocks.entries[n].kind {
            b.waits = 0;
        }
    }

    /// Compiles block number `n` and puts it into the code cache, which has room for it ([`X64Jit::make_room`]).
    fn compile(&mut self, console: &mut PlayStation, block: &Block, n: usize, stops: bool) -> Option<Compiled> {
        let load = self.blocks.entries[n].key.load();
        emit_block(&mut self.emitted, block, load, stops, self.code.next_rx(), &self.env, console);
        if self.emitted.code.len() > LARGEST {
            return None;
        }
        let offset = self.code.append(&self.emitted.code)?;
        self.emitted.repetitions.iter().for_each(|&addr| console.bus.arena.open(addr));
        self.parts[self.part].blocks.push(n as u32);
        for &(site, thunk) in &self.emitted.sites {
            self.faults.push(Site { site: (offset + site) as u32, thunk: (offset + thunk) as u32 });
        }
        if self.linking {
            for i in 0..self.emitted.links.len() {
                let link = self.emitted.links[i];
                let rel32 = offset + link.rel32;
                let n = self.blocks.number(link.target);
                self.parts[self.part].targets.push(n as u32);
                let target = &mut self.blocks.entries[n];
                target.exits.push(rel32);
                if let Some(entry) = target.compiled().map(|b| b.entry)
                    && !self.is_old(entry)
                {
                    self.link(rel32, entry);
                }
            }
        }
        self.stats.code_bytes += self.emitted.code.len() as u64;
        let entry = self.code.rx_base() + offset;
        let (rel32, leave) = self.emitted.near;
        Some(Compiled {
            entry,
            len: self.emitted.code.len(),
            near: Near { rel32: offset + rel32, leave: entry + leave },
            waits: 0,
            stopping: None,
        })
    }

    /// Makes the jump whose rel32 is at cache offset `rel32` go to the host address `to`.
    fn jump(&mut self, rel32: usize, to: usize) {
        let from = self.code.rx_base() + rel32 + 4;
        self.code.patch(rel32, &((to as i64 - from as i64) as i32).to_le_bytes());
    }

    /// Makes the exit whose jump's rel32 is at cache offset `rel32` jump to the code of the block that
    /// it leads to.
    fn link(&mut self, rel32: usize, entry: usize) {
        self.jump(rel32, entry);
        self.stats.links += 1;
    }

    /// An event came too near for the block at `key`: code of it that stops for the event, compiled now
    /// if that was so often. The block goes there itself from then on. Until then, there may be old code
    /// of that kind.
    fn stopping(&mut self, console: &mut PlayStation, key: Key) -> Option<usize> {
        let eager = self.seen.is_none();
        let n = *self.blocks.numbers.get(&key)? as usize;
        let there = self.blocks.entries[n].compiled()?.stopping;
        if there.is_some_and(|entry| !self.is_old(entry)) {
            return there;
        }
        let Kind::Compiled(b) = &mut self.blocks.entries[n].kind else { return None };
        b.waits += 1;
        if b.waits < WAITS && !eager {
            return there;
        }
        self.make_room();
        // The block itself may be gone now.
        let near = self.blocks.entries[n].compiled()?.near;
        let block = self.decode(&console.bus, key);
        let entry = self.compile(console, &block, n, true)?.entry;
        self.stats.stopping_blocks += 1;
        if self.linking {
            self.jump(near.rel32, entry);
        }
        if let Kind::Compiled(b) = &mut self.blocks.entries[n].kind {
            b.stopping = Some(entry);
        }
        Some(entry)
    }

    /// Nothing leads to the code of block `n` any more: the exits linked to it go to the dispatcher again, and
    /// wait for the block compiled next there.
    fn unlink(&mut self, n: usize) {
        let entry = &self.blocks.entries[n];
        self.targets.take(entry.key);
        for &rel32 in &entry.exits {
            // The jump's own next instruction: the exit to the dispatcher.
            self.code.patch(rel32, &0i32.to_le_bytes());
        }
    }

    /// Drops block `n`, and gives what there was.
    fn forget(&mut self, n: usize) -> Kind {
        self.unlink(n);
        std::mem::replace(&mut self.blocks.entries[n].kind, Kind::Unknown)
    }

    /// Drops block `n`, whose code changed.
    fn invalidate(&mut self, n: usize) {
        let kind = self.forget(n);
        let entry = &self.blocks.entries[n];
        if let (Kind::Compiled(_), Some(seen)) = (&kind, &mut self.seen) {
            seen.dropped(entry.key.pc(), entry.bytes.1 as usize / 4);
        }
        self.stats.self_modified += u64::from(!matches!(kind, Kind::Unknown));
    }

    /// Drops the blocks whose code was written to.
    #[cold]
    fn drop_modified(&mut self, bus: &mut Board) {
        for line in std::mem::take(&mut bus.code_writes) {
            let offset = line * 16;
            if let Some(seen) = &mut self.seen {
                seen.drop_runs(offset);
            }
            // A block has bytes of two pages at most.
            let page = &self.pages[(offset >> PAGE_SHIFT) as usize];
            let gone = |n: u32| {
                let entry = &self.blocks.entries[n as usize];
                matches!(entry.kind, Kind::Unknown) || entry.has(offset)
            };
            let (gone, kept): (Vec<u32>, Vec<u32>) = page.iter().partition(|n| gone(**n));
            self.pages[(offset >> PAGE_SHIFT) as usize] = kept;
            for n in gone {
                self.invalidate(n as usize);
            }
        }
    }

    /// The code compiled for `key`, and what the dispatcher does there.
    pub fn lookup(&self, key: Key) -> (Dispatched, Option<(u64, Vec<u8>)>) {
        match self.blocks.get(key).map(|e| &e.kind) {
            None | Some(Kind::Unknown) => (Dispatched::Nothing, None),
            Some(Kind::Interpret) => (Dispatched::Interpreter, None),
            Some(Kind::Compiled(b)) => {
                // SAFETY: `[entry, entry + len)` was written by `append` and lies inside the
                // mapped, readable view of the code cache.
                let bytes = unsafe { std::slice::from_raw_parts(b.entry as *const u8, b.len) }.to_vec();
                (Dispatched::Compiled, Some((b.entry as u64, bytes)))
            }
        }
    }

    /// Where compiled code may go on from, if it may.
    #[inline]
    fn key(console: &PlayStation) -> Option<Key> {
        let (cpu, bus) = (&console.cpu, &console.bus);
        let may = cpu.delay == NO_DELAY
            && is_compiled_at(cpu.pc)
            && bus.cache_is_usual()
            && !cpu.has_breakpoints()
            && !bus.watched();
        may.then(|| Key::new(cpu.pc, cpu.load as u8))
    }

    /// Runs the console until the picture of a frame is done.
    pub fn run_frame(&mut self, console: &mut PlayStation) {
        let Ok(()) = self.drive(console, |_, _| Ok::<(), std::convert::Infallible>(()));
    }

    /// [`X64Jit::run_frame`], calling `after` after each instruction of the interpreter (with `None`) and
    /// each run of compiled code (with where it was entered and why it ended), and stopping at its
    /// first error.
    pub fn drive<E>(
        &mut self,
        console: &mut PlayStation,
        mut after: impl FnMut(&PlayStation, Option<(Key, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let frame = console.start_frame();
        if self.ready < self.code.cursor() + NEAR {
            self.have_ready(self.code.cursor() + 2 * NEAR);
        }
        if let Some(seen) = &mut self.seen {
            seen.frame();
        }
        // The next instruction is the interpreter's whatever is compiled there.
        let mut interpret = false;
        while console.bus.gpu.frames == frame {
            // One more instruction comes before an interrupt.
            let held = console.cpu.hold != 0;
            let due = console.bus.clock >= console.bus.sched.deadline();
            console.prepare();
            if !console.bus.code_writes.is_empty() {
                self.drop_modified(&mut console.bus);
            }
            let mut found = Dispatch::Interpret;
            if !interpret
                && !held
                && console.bus.gpu.frames == frame
                && let Some(key) = Self::key(console)
            {
                if due && self.waits.looks_at(console) {
                    self.waits.run(console, frame, &mut self.stats, &mut after)?;
                    continue;
                }
                found = match self.targets.get(key) {
                    Some(entry) if entry == self.env.interpret => Dispatch::Interpret,
                    Some(entry) => Dispatch::Run(entry),
                    None => self.find(console, key),
                };
                if let Dispatch::Run(entry) = found {
                    let mut reason = self.run(console, entry);
                    after(console, Some((key, reason)))?;
                    if reason == ExitReason::Budget {
                        let stopping = Self::key(console).and_then(|key| Some((key, self.stopping(console, key)?)));
                        if let Some((key, entry)) = stopping {
                            reason = self.run(console, entry);
                            after(console, Some((key, reason)))?;
                        } else {
                            self.up_to_event(console, &mut after)?;
                        }
                    }
                    if reason == ExitReason::Undone {
                        console.execute();
                        self.stats.interpreted += 1;
                        after(console, None)?;
                    }
                    interpret = reason == ExitReason::Interpret;
                    continue;
                }
            }
            interpret = false;
            if let Dispatch::New = found
                && self.run_new(console)
            {
                after(console, None)?;
                continue;
            }
            console.execute();
            self.stats.interpreted += 1;
            after(console, None)?;
        }
        console.end_frame();
        Ok(())
    }

    /// Runs the interpreter up to the next event, which may come within an instruction of the replacement BIOS.
    fn up_to_event<E>(
        &mut self,
        console: &mut PlayStation,
        after: &mut impl FnMut(&PlayStation, Option<(Key, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let next = console.bus.sched.deadline();
        while console.bus.clock < next.min(console.bus.sched.deadline()) {
            console.step();
            self.stats.interpreted += 1;
            after(console, None)?;
        }
        Ok(())
    }

    /// Has [`Runs`] go on from the next instruction, whose code is new. If false, that one is the core's
    /// interpreter's, and nothing comes before it.
    fn run_new(&mut self, console: &mut PlayStation) -> bool {
        let pc = console.cpu.pc;
        let seen = self.seen.as_mut().expect("code is new only where it is counted");
        let mut start = seen.run(pc);
        if !self.runs.has(start, pc) {
            let Some((run, len)) = self.runs.add(&console.bus, pc, |pc| seen.starts(pc)) else { return false };
            start = run;
            seen.set_run(pc, start);
            let first = pc & (RAM_SIZE as u32 - 1);
            for line in first / 16..(first + 4 * len as u32).div_ceil(16) {
                console.bus.mark_compiled(line as usize * 16);
            }
        }
        self.runs.run(start, seen, console, &mut self.stats.interpreted)
    }

    /// Enters compiled code.
    #[inline]
    fn run(&mut self, console: &mut PlayStation, entry: usize) -> ExitReason {
        self.waits.spins.enter();
        let arena = &mut console.bus.arena;
        let base = arena.base();
        let pointers = Pointers {
            ram: arena.ram_ptr(),
            scratchpad: arena.scratchpad_ptr(),
            code: arena.code_ptr(),
            targets: self.targets.0.as_ptr(),
            waits: &raw mut self.waits,
        };
        // SAFETY: `entry` is that of a block in the code cache, whose code was made for consoles of this
        // layout. It has the console to itself, whose memories the pointers are, and `self.waits`, and calls
        // only the functions below with them.
        let reason = unsafe { (self.enter)(console, entry as *const u8, &pointers, base) };
        self.stats.dispatches += 1;
        let cpu = &mut console.cpu;
        if cpu.delay == NO_DELAY {
            cpu.next_pc = cpu.pc.wrapping_add(4);
        }
        let reason = ExitReason::ALL[reason as usize];
        if reason == ExitReason::Came {
            // Its events are over, and an interrupt is what is left to come.
            console.step();
            self.stats.interpreted += 1;
        }
        reason
    }
}

/// What an access is told: its size in the lower bits,
const INFO_SIZE: u32 = 7;
/// whether what is read has a sign, or a store is SWR,
const INFO_SIGNED: u32 = 1 << 3;
/// and from this bit on how many cycles the next event has to be away for the block to go on.
const INFO_NEED: u32 = 4;

/// What an access gives in its upper half: the interpreter is to do it, as it is an exception,
const DECLINED: u32 = 1;
/// or the block has to end after it.
const LEAVE: u32 = 2;

fn size(info: u32) -> Size {
    match info & INFO_SIZE {
        1 => Size::Byte,
        2 => Size::Half,
        _ => Size::Word,
    }
}

/// Does an access, and says whether the block can go on.
fn access(console: &mut PlayStation, info: u32, access: impl FnOnce(&mut Board) -> Result<u32, Unanswered>) -> u64 {
    let bus = &mut console.bus;
    // Only the clock is put back: an access that nothing answers is no store to RAM. Compiled code has
    // just stored the clock, which a load of it together with `stored`, 16 bytes, would wait for.
    let before = bus.clock;
    #[cfg(debug_assertions)]
    let stored = bus.stored;
    // The instruction's own cycle has passed: the clock is as the interpreter has it.
    let Ok(v) = access(bus) else {
        #[cfg(debug_assertions)]
        assert_eq!(bus.stored, stored);
        bus.clock = before;
        return u64::from(DECLINED) << 32;
    };
    let near = bus.clock + u64::from(info >> INFO_NEED) >= bus.sched.deadline();
    let leave = near || console.cpu.interrupted(bus.irq()) || !bus.code_writes.is_empty() || !bus.cache_is_usual();
    u64::from(v) | u64::from(u32::from(leave) * LEAVE) << 32
}

/// # Safety
///
/// `console` is the console that compiled code runs for.
unsafe extern "sysv64" fn read(console: *mut PlayStation, addr: u32, _: u32, info: u32) -> u64 {
    // SAFETY: compiled code has it to itself, and waits here.
    let console = unsafe { &mut *console };
    access(console, info, |bus| load(bus, addr, info))
}

/// What a load of `info` reads.
#[inline(always)]
fn load(bus: &mut Board, addr: u32, info: u32) -> Result<u32, Unanswered> {
    if size(info) == Size::Word && bus.is_gpu(addr) {
        return Ok(bus.read_gpu(addr));
    }
    let v = bus.read(addr, size(info))?;
    Ok(match (size(info), info & INFO_SIGNED != 0) {
        (Size::Byte, true) => v as i8 as u32,
        (Size::Half, true) => v as i16 as u32,
        _ => v,
    })
}

/// [`read`] in a loop that does nothing else ([`spin::Spin`]), which `waits` have been told: iterations that do what
/// this one does are skipped.
///
/// # Safety
///
/// `console` is the console that compiled code runs for, and `waits` that of its JIT.
unsafe extern "sysv64" fn read_again(console: *mut PlayStation, addr: u32, waits: *mut Waits, info: u32) -> u64 {
    // SAFETY: as in `read`.
    let (console, waits) = unsafe { (&mut *console, &mut *waits) };
    access(console, info, |bus| {
        let before = bus.clock;
        let v = load(bus, addr, info)?;
        bus.clock += waits.spins.skip(bus, addr, v, before, u64::from(info >> INFO_NEED));
        Ok(v)
    })
}

/// # Safety
///
/// `console` is the console that compiled code runs for.
unsafe extern "sysv64" fn write(console: *mut PlayStation, addr: u32, value: u32, info: u32) -> u64 {
    // SAFETY: as in `read`.
    let console = unsafe { &mut *console };
    access(console, info, |bus| {
        if bus.is_gpu(addr) {
            bus.write_gpu(addr, value);
            return Ok(0);
        }
        bus.write(addr, size(info), value).map(|()| 0)
    })
}

/// # Safety
///
/// `console` is the console that compiled code runs for.
unsafe extern "sysv64" fn write_side(console: *mut PlayStation, addr: u32, value: u32, info: u32) -> u64 {
    // SAFETY: as in `read`.
    let console = unsafe { &mut *console };
    access(console, info, |bus| bus.write_side(addr, info & INFO_SIGNED != 0, value).map(|()| 0))
}

/// The cache does not have the line from the physical address `phys` on as compiled code needs it: has
/// it filled, and gives 0, or else why the code is to leave. `need`: how far the next event has to be
/// away, or 0 if the instruction runs in any case.
///
/// # Safety
///
/// `console` is the console that compiled code runs for.
unsafe extern "sysv64" fn fill(console: *mut PlayStation, phys: u32, _: u32, need: u32) -> u32 {
    // SAFETY: as in `read`.
    let bus = unsafe { &mut (*console).bus };
    let tag = bus.cache.tags[phys as usize >> 4 & 0xFF];
    let there = phys & 0xFFFF_F000 | 1 << (phys >> 2 & 3);
    if tag & there == there && tag & 0xFFFF_F000 == phys & 0xFFFF_F000 {
        // The cache has the instruction, but maybe not as RAM does, or not the next.
        return ExitReason::Undone as u32;
    }
    if need != 0 && bus.clock + u64::from(need) >= bus.sched.deadline() {
        return ExitReason::Budget as u32;
    }
    match bus.fill_line(phys) {
        Ok(_) => 0,
        Err(Unanswered) => ExitReason::Undone as u32,
    }
}

/// An event is due before the instruction at `pc`, which is in a delay slot if `slot` is not 0: has it happen
/// and all others that are due, and gives 0 if compiled code goes on, or else why it is to leave.
///
/// # Safety
///
/// `console` is the console that compiled code runs for, and `waits` that of its JIT.
unsafe extern "sysv64" fn event(console: *mut PlayStation, pc: u32, waits: *mut Waits, slot: u32) -> u32 {
    // SAFETY: as in `read`.
    let (console, waits) = unsafe { (&mut *console, &mut *waits) };
    if slot == 0 {
        console.cpu.pc = pc;
        if waits.stops(console) {
            return ExitReason::Event as u32;
        }
    }
    let frame = console.bus.gpu.frames;
    console.bus.events();
    let bus = &console.bus;
    let leave = bus.gpu.frames != frame || console.cpu.interrupted(bus.irq()) || !bus.code_writes.is_empty();
    if leave { ExitReason::Came as u32 } else { 0 }
}

/// # Safety
///
/// `gte` is that of the console that compiled code runs for, like those below.
unsafe extern "sysv64" fn command(gte: *mut Gte, command: u32, _: u32) {
    // SAFETY: as in `read`.
    unsafe { &mut *gte }.command(command);
}

unsafe extern "sysv64" fn gte_read(gte: *mut Gte, n: u32, _: u32) -> u32 {
    // SAFETY: as in `read`.
    unsafe { &*gte }.read_data(n as usize)
}

unsafe extern "sysv64" fn gte_write(gte: *mut Gte, n: u32, value: u32) {
    // SAFETY: as in `read`.
    let gte = unsafe { &mut *gte };
    match n {
        0..32 => gte.write_data(n as usize, value),
        _ => gte.write_control(n as usize - 32, value),
    }
}

#[cfg(test)]
mod tests {
    use okps_core::asm::{Asm, reg::*};
    use okps_core::bus::STALE;
    use okps_core::sched::{EVENTS, Event, NEVER};
    use okps_core::system::Setup;

    use super::*;
    use crate::frontend::End;

    /// A console about to run `code`, which starts at 0x8001_0000.
    fn console(code: &[u32]) -> PlayStation {
        let mut console = PlayStation::new(Setup::default()).unwrap();
        for (i, &w) in code.iter().enumerate() {
            console.bus.set_ram_word(0x1_0000 + 4 * i as u32, w);
        }
        console.cpu.jump(0x8001_0000);
        console
    }

    #[test]
    fn a_frame_begins_with_pages_ready_for_new_code() {
        let mut a = Asm::new(0x8001_0000);
        a.label("round").b("round").nop();
        let mut console = console(&a.finish().0);
        let mut jit = X64Jit::new(JitConfig::default()).unwrap();
        // It starts with none, and goes on where code is compiled, the last part included.
        for part in 0..PARTS {
            assert_eq!(jit.part, part);
            jit.run_frame(&mut console);
            assert!(jit.ready >= jit.code.cursor() + NEAR && jit.ready <= jit.code.cursor() + 2 * NEAR);
            jit.next_part();
        }
        // All that comes from here on has been used before.
        assert_eq!(jit.part, 0);
        let ready = jit.ready;
        jit.run_frame(&mut console);
        assert_eq!(jit.ready, ready);
    }

    #[test]
    fn a_jump_finds_that_the_interpreter_is_to_go_on() {
        let mut a = Asm::new(0x8001_0000);
        a.la(T0, "function").label("call").jalr(RA, T0).nop().b("call").nop();
        a.label("function").mtc0(T1, 3).jr(RA).nop();
        let code = a.finish().0;
        for linking in [true, false] {
            let mut console = console(&code);
            let mut jit = X64Jit::new(JitConfig { linking, ..JitConfig::default() }).unwrap();
            let mut runs = [0; ExitReason::COUNT];
            let Ok(()) = jit.drive(&mut console, |_, run| {
                if let Some((_, reason)) = run {
                    runs[reason as usize] += 1;
                }
                Ok::<(), std::convert::Infallible>(())
            });
            let [interpret, jumped] = [ExitReason::Interpret, ExitReason::Jumped].map(|reason| runs[reason as usize]);
            // Blocks that are not linked all come back to the dispatcher, which looks for the next.
            let (often, seldom) = if linking { (interpret, jumped) } else { (jumped, interpret) };
            assert!(often > 10_000 && seldom < 10, "linking: {linking}, {runs:?}");
        }
    }

    /// An access that something other than RAM answers, or nothing, after others changed up to 20 registers: the
    /// code that stores these, where the block ends after the access, is more than a jump of a byte goes over.
    #[test]
    fn an_access_ends_a_block_however_much_there_is_to_store() {
        const CHANGED: [u32; 20] = [AT, V0, V1, A0, A1, A2, A3, T0, T1, T2, T3, T4, T5, T6, T7, S3, S4, S5, S6, S7];
        let mut jumps = [0; 2];
        for (changed, store) in (0..=CHANGED.len()).flat_map(|n| [(n, false), (n, true)]) {
            let mut a = Asm::new(0x8001_0000);
            a.li(S1, 0xBFC0_0000).lui(S2, 0x1F90).label("round");
            CHANGED[..changed].iter().for_each(|&r| _ = a.lui(r, 0x100 + r));
            // The kernel's ROM is slow, so that an event is often near after it; the other has nothing.
            for base in [S1, S2] {
                if store {
                    a.sw(T8, 0, base)
                } else {
                    a.lw(T9, 0, base)
                };
            }
            a.addiu(T8, T8, 1).b("round").nop();
            let code = a.finish().0;
            // The handler goes on after the instruction.
            let mut a = Asm::new(0x8000_0080);
            a.mfc0(K0, 14).addiu(K1, K1, 1).addiu(K0, K0, 4).jr(K0).rfe();
            let handler = a.finish().0;
            let build = || {
                let mut console = console(&code);
                handler.iter().enumerate().for_each(|(i, &w)| console.bus.set_ram_word(0x80 + 4 * i as u32, w));
                console.cpu.cop0.sr = 0;
                console
            };
            let (mut compiled, mut interpreted) = (build(), build());
            let mut jit = X64Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
            let mut runs = [0; ExitReason::COUNT];
            let Ok(()) = jit.drive(&mut compiled, |_, run| {
                if let Some((_, reason)) = run {
                    runs[reason as usize] += 1;
                }
                Ok::<(), std::convert::Infallible>(())
            });
            interpreted.run_frame();
            assert!(interpreted.save_state() == compiled.save_state(), "{changed} registers, store: {store}");
            let [ended, undone] = [ExitReason::Event, ExitReason::Undone].map(|reason| runs[reason as usize]);
            assert!(ended > 0 && undone > 100 && interpreted.cpu.r[K1 as usize] > 100, "{runs:?}");
            for code in jit.blocks.entries.iter().filter_map(|e| Some(jit.lookup(e.key).1?.1)) {
                // `test edx, 1`, then the jump over the code that ends the block.
                for (at, _) in code.windows(6).enumerate().filter(|(_, w)| *w == [0xF7, 0xC2, 1, 0, 0, 0]) {
                    jumps[0] += usize::from(code[at + 6] == 0x75);
                    jumps[1] += usize::from(code[at + 6..at + 8] == [0x0F, 0x85]);
                }
            }
        }
        assert!(jumps.iter().all(|&n| n > 0), "{jumps:?}");
    }

    /// Behind a block comes what runs now and then, and behind that what is only there in case.
    #[test]
    fn code_that_hardly_ever_runs_lies_behind_the_rest() {
        let mut a = Asm::new(0x8001_0000);
        for base in [S0, S1, S0, S1] {
            a.lw(T0, 0, base).nop().bne(T0, ZERO, "out").nop();
        }
        a.label("out").jr(RA).nop();
        let mut console = console(&a.finish().0);
        // RAM, and the GPU's status.
        (console.cpu.r[S0 as usize], console.cpu.r[S1 as usize]) = (0x8002_0000, 0x1F80_1814);
        let mut jit = X64Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
        let key = Key::new(0x8001_0000, 0);
        jit.find(&mut console, key);
        let (entry, code) = jit.lookup(key).1.expect("it is compiled");
        let Emitted { sites, links, .. } = &jit.emitted;
        let calls = |function: usize| {
            let is_call = |at: &usize| {
                let rel = i32::from_le_bytes(code[at + 1..at + 5].try_into().unwrap());
                code[*at] == 0xE8 && (entry as usize + at + 5).wrapping_add_signed(rel as isize) == function
            };
            (0..code.len() - 4).filter(is_call).collect::<Vec<_>>()
        };
        let last = sites.iter().map(|&(_, thunk)| thunk).min().expect("RAM is reached by sites");
        let (fills, reads) = (calls(jit.env.fill[0]), calls(jit.env.read));
        assert_eq!((sites.len(), links.len(), fills.len(), reads.len()), (2, 4, 5, 4));
        assert!(fills.iter().chain(links.iter().map(|link| &link.rel32)).all(|&at| at < last), "{fills:X?}, {last:X}");
        assert_eq!(reads.iter().filter(|&&at| at < last).count(), 2, "{reads:X?}, {last:X}");
    }

    /// Compiled code fills a line of the cache as the interpreter does, from whatever word on and whatever the
    /// cache has there, with stores under way and events near.
    #[test]
    fn lines_are_filled_as_the_interpreter_fills_them() {
        let mut a = Asm::new(0x8001_0000);
        (1..=6).for_each(|n| _ = a.addiu(T0, T0, n));
        a.jr(RA).nop();
        let code = a.finish().0;
        // What a line has that is not as RAM is.
        let mut a = Asm::new(0);
        a.addiu(T1, T1, 1);
        let other = a.finish().0[0];
        let (mut interpreted, mut compiled) = (console(&code), console(&code));
        let mut jit = X64Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
        for case in 0..4 * 2 * 32 * 3 * 2 {
            let (word, same, low) = (case % 4, case / 4 % 2, case / 8 % 32);
            let (behind, far) = ([0, 9, 15][case / 256 % 3], [6, 400][case / 768]);
            let (start, stale) = (0x8001_0000 + 4 * word as u32, low as u32 & STALE != 0);
            for console in [&mut interpreted, &mut compiled] {
                let bus = &mut console.bus;
                bus.clock += 100;
                bus.stored = bus.clock + behind;
                EVENTS.into_iter().for_each(|event| bus.sched.set(event, NEVER));
                bus.sched.set(Event::Timer2, bus.clock + far);
                bus.cache.tags[..2].copy_from_slice(&[if same != 0 { 0x1_0000 } else { 0x2_0000 } | low as u32, 0]);
                bus.cache.words[0] =
                    std::array::from_fn(|i| if same != 0 && !stale && low >> i & 1 != 0 { code[i] } else { other });
                console.cpu.r[RA as usize] = 0x8001_0100;
                console.cpu.jump(start);
            }
            let Dispatch::Run(entry) = jit.find(&mut compiled, Key::new(start, 0)) else { panic!("it is compiled") };
            jit.run(&mut compiled, entry);
            // It goes on to its end but for an event, or a line that has the first word, though maybe not as RAM does.
            let whole = !stale && low >> word & 0xF >> word == 0xF >> word;
            let ends = far == 400 && (same == 0 || low >> word & 1 == 0 || whole);
            let case = format!("word {word}, tag {low:X}, {same}, {behind}, {far}");
            assert_eq!(compiled.cpu.pc == 0x8001_0100, ends, "{case}");
            for console in [&mut interpreted, &mut compiled] {
                while console.cpu.pc != 0x8001_0100 {
                    console.step();
                }
            }
            let state = |c: &PlayStation| (c.bus.clock, c.bus.stored, c.bus.cache.clone(), c.cpu.r);
            assert_eq!(state(&interpreted), state(&compiled), "{case}");
        }
    }

    /// What lies next to the scratchpad is not taken for it by the code of blocks compiled for accesses to that.
    #[test]
    fn the_scratchpad_ends_where_the_interpreter_has_it_end() {
        const START: u32 = 0x8001_0000;
        const END: u32 = START + 0x100;
        const VECTOR: u32 = 0x8000_0080;
        for store in [false, true] {
            let mut a = Asm::new(START);
            if store {
                a.sw(T1, 4, A0)
            } else {
                a.lw(T0, 4, A0)
            };
            a.jr(RA).nop();
            let code = a.finish().0;
            let build = |to: u32| {
                let mut console = console(&code);
                console.cpu.cop0.sr = 0;
                for (r, v) in [(A0, to.wrapping_sub(4)), (T1, 0x1234_5678), (RA, END)] {
                    console.cpu.r[r as usize] = v;
                }
                console.bus.arena.scratchpad_mut().iter_mut().zip(1..).for_each(|(b, n)| *b = n as u8);
                console
            };
            let mut jit = X64Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
            let within = [0x1F80_0100, 0x1F80_0000, 0x1F80_03FC];
            for to in within.into_iter().chain([0x1F7F_FFFC, 0x1F80_0400, 0x1F80_0FFC, 0x9F80_0400, 0xBF80_0000]) {
                let (mut interpreted, mut compiled) = (build(to), build(to));
                let Dispatch::Run(entry) = jit.find(&mut compiled, Key::new(START, 0)) else { panic!("{to:X}") };
                jit.run(&mut compiled, entry);
                assert!(compiled.cpu.pc == END || !within.contains(&to), "{to:X}, store: {store}");
                for console in [&mut interpreted, &mut compiled] {
                    while ![END, VECTOR].contains(&console.cpu.pc) {
                        console.step();
                    }
                }
                assert!(interpreted.save_state() == compiled.save_state(), "{to:X}, store: {store}");
            }
        }
    }

    #[test]
    fn code_whose_run_is_gone_is_decoded_once_more() {
        let mut a = Asm::new(0x8001_0000);
        a.label("round").addiu(T0, T0, 1).b("round").nop();
        let mut console = console(&a.finish().0);
        let mut jit = X64Jit::new(JitConfig { compiles: false, ..JitConfig::default() }).unwrap();
        for _ in 0..2 {
            jit.run_frame(&mut console);
            assert!(jit.runs.has(jit.seen.as_ref().unwrap().run(0x8001_0000), 0x8001_0000));
            // As if others had taken the place of all.
            jit.runs = Runs::default();
        }
    }

    #[test]
    fn a_loop_within_a_block_is_compiled_as_soon_as_one_leads_to_it() {
        let mut a = Asm::new(0x8001_0000);
        // It goes round once in the first ten rounds, and twice in the last ten.
        a.li(S0, 20).label("round").sltiu(T0, S0, 11).addiu(T0, T0, 1);
        let head = a.here();
        a.label("again").addiu(T0, T0, -1).bne(T0, ZERO, "again").nop();
        a.addiu(S0, S0, -1).bne(S0, ZERO, "round").nop().label("end").b("end").nop();
        let mut console = console(&a.finish().0);
        let mut jit = X64Jit::new(JitConfig::default()).unwrap();
        jit.run_frame(&mut console);
        // The block of the round was compiled before anything went on there, which it did ten times.
        assert_eq!(jit.lookup(Key::new(head, 0)).0, Dispatched::Compiled);
    }

    #[test]
    fn a_block_ends_where_another_starts_as_long_as_it_is_compiled() {
        let mut a = Asm::new(0x8001_0000);
        a.li(S0, 8).li(S1, 8).b("head").nop().pad_to(0x8001_0040);
        let first = a.here();
        a.label("first");
        (0..20).for_each(|_| _ = a.addiu(T0, T0, 1));
        let head = a.here();
        a.label("head");
        (0..8).for_each(|_| _ = a.addiu(T1, T1, 1));
        a.addiu(S0, S0, -1).bgtz(S0, "head").nop();
        a.addiu(S1, S1, -1).bgtz(S1, "first").nop().label("end").b("end").nop();
        let mut console = console(&a.finish().0);
        let mut jit = X64Jit::new(JitConfig::default()).unwrap();
        jit.run_frame(&mut console);
        let block = |jit: &X64Jit, console: &PlayStation, pc| {
            let block = jit.decode(&console.bus, Key::new(pc, 0));
            (jit.lookup(Key::new(pc, 0)).0, block.insns.len(), block.end)
        };
        assert_eq!(block(&jit, &console, head), (Dispatched::Compiled, 11, End::Jump));
        assert_eq!(block(&jit, &console, first), (Dispatched::Compiled, 20, End::Next(head)));
        // The code from the second block on changes. The first is what it was, also where it is compiled once
        // more to stop for events: what is dropped as code changes goes by its length.
        console.bus.write(head, Size::Word, 0).unwrap();
        jit.drop_modified(&mut console.bus);
        assert_eq!(block(&jit, &console, head).0, Dispatched::Nothing);
        assert_eq!(block(&jit, &console, first), (Dispatched::Compiled, 20, End::Next(head)));
        // One compiled now would go on.
        assert_eq!(block(&jit, &console, first + 4), (Dispatched::Nothing, 30, End::Jump));
    }

    #[test]
    fn a_loop_that_waits_for_a_device_is_whole_where_code_starts_within_it() {
        let mut a = Asm::new(0x8001_0000);
        // Its second part runs by itself first.
        a.lui(S1, 0x1F80).li(S0, 100).li(T0, 2);
        a.label("first").li(V0, 2).jal("within").addiu(S0, S0, -1).bgtz(S0, "first").nop();
        a.jal("again").li(T0, 0);
        let head = a.here();
        a.label("again").lhu(V0, 0x1044, S1).nop();
        let within = a.here();
        a.label("within").and(V0, V0, T0).beq(V0, ZERO, "again").nop().jr(RA).nop();
        let mut console = console(&a.finish().0);
        let mut jit = X64Jit::new(JitConfig::default()).unwrap();
        jit.run_frame(&mut console);
        assert!(jit.seen.as_ref().unwrap().starts(within));
        let insns = [head, within].map(|pc| jit.decode(&console.bus, Key::new(pc, 0)).insns.len());
        assert_eq!((insns, jit.lookup(Key::new(head, 0)).0), ([5, 3], Dispatched::Compiled));
    }

    #[test]
    fn code_that_still_runs_stays_compiled_as_the_cache_goes_round() {
        let mut a = Asm::new(0x8001_0000);
        // One function runs ten times and never again, another for ever, and an event comes in each of its
        // instructions at times.
        a.li(S0, 10).la(S1, "function").label("first").jal("once").addiu(S0, S0, -1).bgtz(S0, "first").nop();
        a.label("round").jalr(RA, S1).nop().jal("function").nop().b("round").nop();
        a.pad_to(0x8001_0100).label("once").addiu(T0, T0, 1).jr(RA).nop();
        a.pad_to(0x8001_0200).label("function");
        (0..30).for_each(|n| _ = a.lw(T1, 4 * n, S1).sw(T1, 0x1000, S1));
        a.jr(RA).nop();
        let mut console = console(&a.finish().0);
        // Timer 2 comes to its target, which brings an event but no interrupt.
        for (at, v) in [(0x1F80_1128, 0x1234), (0x1F80_1124, 0x58)] {
            console.bus.write(at, Size::Word, v).unwrap();
        }
        let mut jit = X64Jit::new(JitConfig::default()).unwrap();
        (0..8).for_each(|_| jit.run_frame(&mut console));
        let entry = |jit: &X64Jit, pc| jit.blocks.get(Key::new(pc, 0)).and_then(|e| e.compiled()).map(|b| b.entry);
        let [once, function] = [0x8001_0100, 0x8001_0200];
        assert!(entry(&jit, once).is_some());
        let before = jit.stats();
        for _ in 0..2 * PARTS {
            jit.next_part();
            // Code that is old runs until there is other.
            assert!(entry(&jit, function).is_some());
            jit.run_frame(&mut console);
            assert!(entry(&jit, function).is_some_and(|entry| !jit.is_old(entry)));
        }
        let ran = jit.stats() - before;
        // Where an event is too near, blocks go to the code that stops for it by themselves.
        let goes = jit.blocks.entries.iter().filter_map(Entry::compiled).filter(|b| {
            let at = b.near.rel32;
            let code = jit.code.rx_base() + at - 2;
            // SAFETY: the jump lies inside the mapped, readable view of the code cache.
            let jump = unsafe { *(code as *const [u8; 6]) };
            assert_eq!(jump[..2], [0x0F, 0x83]);
            let rel = i32::from_le_bytes(jump[2..].try_into().unwrap());
            b.stopping == Some((code + 6).wrapping_add_signed(rel as isize))
        });
        assert!(goes.count() > 0);
        // The function and the two blocks of the loop that calls it, twice.
        assert!(ran.moved >= 2 * 3 && ran.evicted > 0 && ran.flushes == 0, "{ran:?}");
        assert_eq!(entry(&jit, once), None);
        // Old code is what runs the next times, and not at once compiled once more.
        while !entry(&jit, function).is_some_and(|entry| jit.is_old(entry)) {
            jit.next_part();
        }
        let old = entry(&jit, function).unwrap();
        let found = jit.block_at(&mut console, Key::new(function, 0));
        assert!(matches!(found, Dispatch::Run(entry) if entry == old), "{found:?}, not {old:X}");
        // After a flush the first part is filled first, and nothing is left of what the others had.
        assert_ne!(jit.part, 0);
        jit.flush();
        jit.run_frame(&mut console);
        assert_eq!(entry(&jit, function).map(|entry| (jit.part, jit.part_of(entry))), Some((0, 0)));
        (0..PARTS).for_each(|_| jit.next_part());
        assert_eq!(entry(&jit, function), None);
    }
}
