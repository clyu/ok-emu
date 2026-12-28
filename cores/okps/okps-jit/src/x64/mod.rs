//! The x86-64 backend: the code cache, and the dispatcher that runs compiled blocks between the
//! interpreter's instructions.

mod emit;
mod seen;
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

use crate::frontend::{Block, MAX_INSNS, decode_block, is_compiled_at};
use crate::{Dispatched, ExitReason, JitConfig, JitError, JitStats};
use emit::{Emitted, Env, Functions, Pointers, emit_block, emit_globals};
use seen::Seen;
use wait::Waits;

type EnterFn = unsafe extern "sysv64" fn(*mut PlayStation, *const u8, *const Pointers, *mut u8) -> u32;

/// The code cache's size.
const CACHE_SIZE: usize = 32 << 20;
/// How much of it [`X64Jit::prepare`] has ready.
const READY: usize = 2 << 20;
/// Room for the largest block.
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
    /// Where it goes if an event is too near for it: the cache offset of the jump's rel32.
    near: usize,
    /// How often that came to the dispatcher,
    waits: u32,
    /// and where it goes instead since: to code that stops for the event.
    stopping: Option<usize>,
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

/// The first instruction, by its number, that is no jump and does not only compute in the processor's
/// registers: those from here on may change the system coprocessor's registers or reach a device.
const FIRST_OTHER: u32 = 0x10 << 26;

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
    blocks: Blocks,
    /// The numbers of the blocks that have bytes of each page of RAM.
    pages: Box<[Vec<u32>]>,
    /// The code that is new, which the interpreter runs; `None` to compile it at once
    /// ([`JitConfig::eager`]).
    seen: Option<Seen>,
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
    /// The interpreter runs the instruction there,
    Interpret,
    /// or, as the code is new, all up to a jump or a block.
    New,
}

impl X64Jit {
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        let mut code = CodeMemory::new("okps-jit-code", CACHE_SIZE)?;
        let functions = Functions {
            read: read as *const () as usize,
            write: write as *const () as usize,
            write_side: write_side as *const () as usize,
            fill: fill as *const () as usize,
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
            blocks: Blocks::default(),
            pages: vec![Vec::new(); PAGES].into_boxed_slice(),
            seen: (!config.eager).then(Seen::default),
            waits: Waits::new(config.eager),
            targets: Targets::default(),
            emitted: Emitted::default(),
            stats: JitStats::default(),
            linking: config.linking,
        })
    }

    /// [`crate::Jit::prepare`].
    pub fn prepare(&self) {
        self.code.populate(READY);
    }

    pub fn stats(&self) -> JitStats {
        JitStats { fastmem_faults: self.faults.faults(), ..self.stats }
    }

    /// Drops all compiled code.
    pub fn flush(&mut self) {
        self.blocks.clear();
        self.pages.iter_mut().for_each(Vec::clear);
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
        self.targets.0.fill(EMPTY);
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
        if self.linking {
            self.targets.put(key, entry);
        }
        found
    }

    /// [`X64Jit::find`] without [`Targets`].
    fn block_at(&mut self, console: &mut PlayStation, key: Key) -> Dispatch {
        let known = self.blocks.get(key);
        match known.map(|e| &e.kind) {
            Some(Kind::Compiled(b)) => return Dispatch::Run(b.entry),
            Some(Kind::Interpret) => return Dispatch::Interpret,
            _ => {}
        }
        // Without linking, nothing says which blocks lead to others.
        let led_to = !self.linking || known.is_some_and(|e| !e.exits.is_empty());
        let mut within = false;
        if let Some(seen) = &mut self.seen {
            within = !led_to && seen.is_within(key.pc());
            if seen.is_new(key.pc(), within) {
                return Dispatch::New;
            }
        }
        if self.code.remaining() < LARGEST {
            self.flush();
        }
        let n = self.blocks.number(key);
        let block = self.decode(&console.bus, key);
        let kind = if block.insns.is_empty() { None } else { self.compile(console, &block, key, false) };
        let bytes = (key.pc() & (RAM_SIZE as u32 - 1), 4 * block.insns.len().max(1) as u32);
        for line in bytes.0 / 16..(bytes.0 + bytes.1).div_ceil(16) {
            console.bus.mark_compiled(line as usize * 16);
        }
        for page in bytes.0 >> PAGE_SHIFT..=(bytes.0 + bytes.1 - 1) >> PAGE_SHIFT {
            self.pages[page as usize].push(n as u32);
        }
        self.blocks.entries[n].bytes = bytes;
        let Some(b) = kind else {
            self.blocks.entries[n].kind = Kind::Interpret;
            return Dispatch::Interpret;
        };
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
    /// starts: past there, code that is entered at several places would be compiled for each of them.
    pub fn decode(&self, bus: &Board, key: Key) -> Block {
        let compiled = self.blocks.get(key).filter(|e| e.compiled().is_some());
        let end = compiled.map(|e| key.pc().wrapping_add(e.bytes.1));
        decode_block(bus, key.pc(), |pc| match end {
            // Changes of what lies past `Entry::bytes` would not drop it.
            Some(end) => pc == end,
            None => self.seen.as_ref().is_some_and(|s| s.starts(pc)),
        })
    }

    /// Compiles a block and puts it into the code cache.
    fn compile(&mut self, console: &PlayStation, block: &Block, key: Key, stops: bool) -> Option<Compiled> {
        emit_block(&mut self.emitted, block, key.load(), stops, self.code.next_rx(), &self.env, console);
        let offset = self.code.append(&self.emitted.code)?;
        for &(site, thunk) in &self.emitted.sites {
            self.faults.push(Site { site: (offset + site) as u32, thunk: (offset + thunk) as u32 });
        }
        if self.linking {
            for i in 0..self.emitted.links.len() {
                let link = self.emitted.links[i];
                let rel32 = offset + link.rel32;
                let n = self.blocks.number(link.target);
                let target = &mut self.blocks.entries[n];
                target.exits.push(rel32);
                if let Some(entry) = target.compiled().map(|b| b.entry) {
                    self.link(rel32, entry);
                }
            }
        }
        self.stats.code_bytes += self.emitted.code.len() as u64;
        Some(Compiled {
            entry: self.code.rx_base() + offset,
            len: self.emitted.code.len(),
            near: offset + self.emitted.near,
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
    /// if that was so often. The block goes there itself from then on.
    fn stopping(&mut self, console: &PlayStation, key: Key) -> Option<usize> {
        let eager = self.seen.is_none();
        let full = self.code.remaining() < LARGEST;
        let n = *self.blocks.numbers.get(&key)? as usize;
        let Kind::Compiled(b) = &mut self.blocks.entries[n].kind else { return None };
        if b.stopping.is_some() {
            return b.stopping;
        }
        b.waits += 1;
        if b.waits < WAITS && !eager || full {
            return None;
        }
        let near = b.near;
        let block = self.decode(&console.bus, key);
        let entry = self.compile(console, &block, key, true)?.entry;
        self.stats.stopping_blocks += 1;
        if self.linking {
            self.jump(near, entry);
        }
        if let Kind::Compiled(b) = &mut self.blocks.entries[n].kind {
            b.stopping = Some(entry);
        }
        Some(entry)
    }

    /// Drops block `n`: the exits linked to it go to the dispatcher again, and wait for the block
    /// compiled next there.
    fn invalidate(&mut self, n: u32) {
        let entry = &mut self.blocks.entries[n as usize];
        self.targets.take(entry.key);
        match std::mem::replace(&mut entry.kind, Kind::Unknown) {
            Kind::Unknown => return,
            Kind::Interpret => {}
            Kind::Compiled(_) => {
                if let Some(seen) = &mut self.seen {
                    seen.dropped(entry.key.pc(), entry.bytes.1 as usize / 4);
                }
                for &rel32 in &entry.exits {
                    // The jump's own next instruction: the exit to the dispatcher.
                    self.code.patch(rel32, &0i32.to_le_bytes());
                }
            }
        }
        self.stats.self_modified += 1;
    }

    /// Drops the blocks whose code was written to.
    #[cold]
    fn drop_modified(&mut self, bus: &mut Board) {
        for line in std::mem::take(&mut bus.code_writes) {
            let offset = line * 16;
            // A block has bytes of two pages at most.
            let page = &self.pages[(offset >> PAGE_SHIFT) as usize];
            let gone = |n: u32| {
                let entry = &self.blocks.entries[n as usize];
                matches!(entry.kind, Kind::Unknown) || entry.has(offset)
            };
            let (gone, kept): (Vec<u32>, Vec<u32>) = page.iter().partition(|n| gone(**n));
            self.pages[(offset >> PAGE_SHIFT) as usize] = kept;
            for n in gone {
                self.invalidate(n);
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
        let frame = console.bus.gpu.frames;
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
                if due && self.waits.may_wait(console) {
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
            if let Dispatch::New = found {
                let from = console.cpu.pc;
                self.up_to_jump(console, &mut after)?;
                if console.cpu.pc == from
                    && let Some(seen) = &mut self.seen
                {
                    seen.looped(from);
                }
                continue;
            }
            console.execute();
            self.stats.interpreted += 1;
            after(console, None)?;
        }
        console.end_frame();
        Ok(())
    }

    /// Runs the interpreter up to the next event.
    fn up_to_event<E>(
        &mut self,
        console: &mut PlayStation,
        after: &mut impl FnMut(&PlayStation, Option<(Key, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        while console.bus.clock < console.bus.sched.deadline() {
            console.step();
            self.stats.interpreted += 1;
            after(console, None)?;
        }
        Ok(())
    }

    /// Runs the interpreter from the next instruction, where compiled code may run ([`X64Jit::key`]) and
    /// before which nothing comes, up to a jump, a block or the next event. It looks at what only some
    /// instructions change after those alone. The code of a new scene runs here, a hundred thousand
    /// instructions in a frame: a function of its own keeps more of what it needs in registers.
    #[inline(never)]
    fn up_to_jump<E>(
        &mut self,
        console: &mut PlayStation,
        after: &mut impl FnMut(&PlayStation, Option<(Key, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let seen = self.seen.as_ref().expect("code is new only where it is counted");
        let hooks = PlayStation::may_be_hooked(console.cpu.pc, MAX_INSNS as u32);
        let mut ran = 0;
        let end = loop {
            let (next, delay) = (console.cpu.next_pc, console.cpu.delay);
            let quiet = if hooks && PlayStation::is_hooked(console.cpu.pc) {
                console.execute();
                false
            } else {
                console.execute_cached() < FIRST_OTHER
            };
            ran += 1;
            if let Err(e) = after(console, None) {
                break Err(e);
            }
            let on = console.cpu.pc == next && delay == NO_DELAY && (quiet || Self::goes_on(console));
            let due = console.bus.clock >= console.bus.sched.deadline();
            if !on || due || seen.starts(next) || ran == MAX_INSNS as u64 {
                break Ok(());
            }
        };
        self.stats.interpreted += ran;
        end
    }

    /// Whether the next instruction, if no event is due, is run as the last one was, which may have been any:
    /// no interrupt comes before it, and compiled code may run there.
    #[inline(always)]
    fn goes_on(console: &PlayStation) -> bool {
        let (cpu, bus) = (&console.cpu, &console.bus);
        cpu.hold == 0 && !cpu.interrupted(bus.irq()) && bus.cache_is_usual() && !cpu.has_breakpoints()
    }

    /// Enters compiled code.
    #[inline]
    fn run(&mut self, console: &mut PlayStation, entry: usize) -> ExitReason {
        let arena = &mut console.bus.arena;
        let base = arena.base();
        let pointers = Pointers {
            ram: arena.ram_ptr(),
            scratchpad: arena.scratchpad_ptr(),
            code: arena.code_ptr(),
            targets: self.targets.0.as_ptr(),
        };
        // SAFETY: `entry` is that of a block in the code cache, whose code was made for consoles of this
        // layout. It has the console to itself, whose memories the pointers are, and calls only the
        // functions below with it.
        let reason = unsafe { (self.enter)(console, entry as *const u8, &pointers, base) };
        self.stats.dispatches += 1;
        let cpu = &mut console.cpu;
        if cpu.delay == NO_DELAY {
            cpu.next_pc = cpu.pc.wrapping_add(4);
        }
        ExitReason::ALL[reason as usize]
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
    access(console, info, |bus| {
        if size(info) == Size::Word && bus.is_gpu(addr) {
            return Ok(bus.read_gpu(addr));
        }
        let v = bus.read(addr, size(info))?;
        Ok(match (size(info), info & INFO_SIGNED != 0) {
            (Size::Byte, true) => v as i8 as u32,
            (Size::Half, true) => v as i16 as u32,
            _ => v,
        })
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
}
