//! The x86-64 backend: the code cache and the dispatcher that runs compiled blocks between the
//! interpreter's instructions.

mod emit;

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use ok_jit_x64::CodeMemory;
use ok_jit_x64::fault::{self, FaultTable, Registration, Site};
use oksfc_core::Snes;
use oksfc_core::arena::PAGE_SHIFT;
use oksfc_core::bus::{SysBus, speed};
use oksfc_core::cpu::flags;

use crate::ctx::{ExitReason, JitCtx};
use crate::frontend::{BlockKey, PollLoop, code_byte, decode_block, poll_loop};
use crate::{Dispatched, JitConfig, JitError, JitStats};
use emit::{Emitted, Env, emit_block, emit_globals};

type EnterFn = unsafe extern "sysv64" fn(*mut JitCtx, *const u8) -> u32;

/// The code cache's size.
const CACHE_SIZE: usize = 32 << 20;

/// The times the code of a block in RAM may change before it is left to the interpreter: code
/// that the program changes as it runs (an operand rewritten on each pass of a loop) would
/// otherwise be compiled again and again.
const MAX_RECOMPILES: u32 = 16;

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

/// What the dispatcher does at a block's key.
#[derive(Debug)]
enum Entry {
    Compiled(Compiled),
    /// A polling loop in the pages given with their tags, which [`X64Jit::poll`] runs.
    Poll(PollLoop, Vec<(usize, u32)>),
    /// The interpreter runs the code.
    Interpret,
}

/// What [`X64Jit::block`] found.
#[derive(Debug, Clone, Copy)]
enum Dispatch {
    /// Compiled code, at this entry.
    Run(usize),
    Poll(PollLoop),
    Interpret,
}

#[derive(Debug)]
pub struct X64Jit {
    /// First, as fields drop in order: the fault handler must stop matching the cache's range
    /// before `code` unmaps it and `faults` is freed.
    _registration: Registration,
    code: CodeMemory,
    faults: Box<FaultTable>,
    enter: EnterFn,
    exit: usize,
    globals_end: usize,
    blocks: KeyMap<Entry>,
    /// Exits (the cache offsets of their jumps' rel32) waiting for the blocks they lead to.
    unlinked: KeyMap<Vec<usize>>,
    /// The times the code of each block in RAM changed.
    recompiles: KeyMap<u32>,
    ctx: Box<JitCtx>,
    /// Master cycles of an access by 32 KiB of the address space, with MEMSEL set.
    speeds: Box<[u8; 0x202]>,
    emitted: Emitted,
    stats: JitStats,
    /// Exits jump to the blocks they lead to ([`JitConfig::linking`]).
    linking: bool,
    /// The bus's [`oksfc_core::bus::SysBus::map_generation`] that the code was compiled for:
    /// a block linked to another runs it without the dispatcher's look at its pages.
    map_generation: u64,
}

impl X64Jit {
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        let mut code = CodeMemory::new("oksfc-jit-code", CACHE_SIZE)?;
        let (globals, enter, exit) = emit_globals(code.next_rx());
        let base = code.append(&globals).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base();
        // SAFETY: `enter` points at the entry routine just written, which follows the System V
        // calling convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + base + enter) };
        let faults = Box::new(FaultTable::new(rx, code.rw_base()));
        let registration = fault::register(rx, rx + code.size(), &*faults).ok_or(JitError::Memory(
            std::io::Error::other("too many JIT instances registered with the fault handler"),
        ))?;
        let speeds = Box::new(std::array::from_fn(|i| speed(((i as u32) << 15) & 0xFF_FFFF, true) as u8));
        Ok(Self {
            _registration: registration,
            globals_end: code.cursor(),
            exit: rx + base + exit,
            code,
            faults,
            enter,
            blocks: KeyMap::default(),
            unlinked: KeyMap::default(),
            recompiles: KeyMap::default(),
            ctx: Box::default(),
            speeds,
            emitted: Emitted::default(),
            stats: JitStats::default(),
            linking: config.linking,
            map_generation: 0,
        })
    }

    pub fn stats(&self) -> JitStats {
        JitStats { fastmem_faults: self.faults.faults(), ..self.stats }
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        self.blocks.clear();
        self.unlinked.clear();
        self.recompiles.clear();
        self.code.truncate(self.globals_end);
        self.faults.truncate(self.globals_end as u32);
        self.stats.flushes += 1;
    }

    /// Whether compiled code may run now: native mode, nothing to interrupt, wait or stop the
    /// processor, no DMA or multiplication going on.
    fn may_enter(snes: &Snes) -> bool {
        let (c, b) = (&snes.cpu, &snes.bus);
        let interrupt = c.pending.is_some() || b.io.nmi_pending || (b.irq_line() && c.p & flags::I == 0);
        !(c.e || c.waiting || c.stopped || interrupt || b.dma_due()) && b.io.mul_left == 0 && b.io.div_left == 0
    }

    /// What to do at `key`: its block is compiled now if it is new or stale.
    fn block(&mut self, snes: &Snes, key: BlockKey) -> Dispatch {
        let arena = &snes.bus.arena;
        let fresh = |pages: &[(usize, u32)]| pages.iter().all(|&(p, tag)| arena.tag(p) == tag);
        match self.blocks.get(&key) {
            Some(Entry::Interpret) => return Dispatch::Interpret,
            Some(Entry::Compiled(b)) if fresh(&b.pages) => return Dispatch::Run(b.entry),
            Some(&Entry::Poll(l, ref pages)) if fresh(pages) => return Dispatch::Poll(l),
            Some(_) => self.invalidate(key),
            None => {}
        }
        let entry = self.compile(snes, key);
        let found = match &entry {
            Entry::Compiled(b) => Dispatch::Run(b.entry),
            &Entry::Poll(l, _) => Dispatch::Poll(l),
            Entry::Interpret => Dispatch::Interpret,
        };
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
        let fresh = |pages: &[(usize, u32)]| pages.iter().all(|&(p, tag)| snes.bus.arena.tag(p) == tag);
        match self.blocks.get(&key) {
            None => (Dispatched::Nothing, None),
            Some(Entry::Interpret) => (Dispatched::Interpreter, None),
            Some(Entry::Poll(_, pages)) if fresh(pages) => (Dispatched::PollLoop, None),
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
            self.blocks.insert(key, Entry::Interpret);
        }
    }

    /// The block of `key` compiled, or the polling loop it is, or else the interpreter's.
    fn compile(&mut self, snes: &Snes, key: BlockKey) -> Entry {
        let bus = &snes.bus;
        let block = decode_block(key, |addr| code_byte(snes, addr));
        if block.insns.is_empty() {
            return Entry::Interpret;
        }
        let mut pages: Vec<(usize, u32)> = Vec::new();
        for insn in &block.insns {
            for i in 0..u32::from(insn.d.len) {
                let page = ((insn.pc & 0xFF_0000 | (insn.pc + i) & 0xFFFF) >> PAGE_SHIFT) as usize;
                if !pages.iter().any(|&(p, _)| p == page) {
                    pages.push((page, bus.arena.tag(page)));
                }
            }
        }
        // A polling loop of registers whose reads the bus forecasts runs in `poll`.
        if let Some(l) = poll_loop(&block).filter(|l| steady(bus, l, snes.cpu.db, bus.clock).is_some()) {
            return Entry::Poll(l, pages);
        }
        let env = Env { attrs: bus.arena.attrs_ptr() as usize, speeds: self.speeds.as_ptr() as usize, exit: self.exit };
        if self.code.remaining() < 64 * 1024 {
            self.flush();
        }
        let base = self.code.next_rx();
        self.emitted = emit_block(&block, base, &env);
        let Some(offset) = self.code.append(&self.emitted.code) else { return Entry::Interpret };
        for &(site, thunk) in &self.emitted.sites {
            self.faults.push(Site { site: (offset + site) as u32, thunk: (offset + thunk) as u32 });
        }
        for link in std::mem::take(&mut self.emitted.links) {
            if !self.linking {
                break;
            }
            let rel32 = offset + link.rel32;
            match self.blocks.get(&link.target) {
                Some(Entry::Compiled(_)) => self.link(rel32, link.target),
                Some(_) => {}
                None => self.unlinked.entry(link.target).or_default().push(rel32),
            }
        }
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += self.emitted.code.len() as u64;
        Entry::Compiled(Compiled {
            entry: self.code.rx_base() + offset,
            len: self.emitted.code.len(),
            pages,
            incoming: Vec::new(),
        })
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
        mut after: impl FnMut(&Snes, Option<(BlockKey, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        snes.bus.frame_done = false;
        let mut interpret = false;
        while !snes.bus.frame_done {
            if snes.bus.map_generation != self.map_generation {
                self.flush();
                self.map_generation = snes.bus.map_generation;
            }
            if !interpret && Self::may_enter(snes) {
                let c = &snes.cpu;
                let key = BlockKey { pc: c.pc24(), m8: c.m8(), x8: c.x8(), memsel: snes.bus.memsel };
                let entry = match self.block(snes, key) {
                    Dispatch::Run(entry) => Some(entry),
                    Dispatch::Poll(l) => {
                        self.poll(snes, key, l, &mut after)?;
                        continue;
                    }
                    Dispatch::Interpret => None,
                };
                if let Some(entry) = entry {
                    let reason = self.run(snes, entry);
                    after(snes, Some((key, reason)))?;
                    match reason {
                        ExitReason::Next | ExitReason::Skipped => {}
                        ExitReason::Interpret => interpret = true,
                        ExitReason::Modified => self.modified(key),
                        ExitReason::Budget => {
                            // Up to the event that compiled code stopped short of, and at least
                            // an instruction: the clock can be at an event that has not
                            // happened yet (an I/O write scheduled it there), which the next
                            // cycle makes happen.
                            let event = self.ctx.deadline;
                            loop {
                                snes.step();
                                self.stats.interpreted += 1;
                                after(snes, None)?;
                                if snes.bus.clock >= event || snes.bus.frame_done {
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
    /// ([`oksfc_core::bus::SysBus::poll_steady`]). Each skipped iteration takes the time of the
    /// one that ran, as it meets no event (which could stop the processor) and runs the same
    /// instructions on the same registers, and has the SA-1 catch up as that one did
    /// ([`oksfc_core::bus::SysBus::skip_polling`]).
    ///
    /// [`X64Jit::may_enter`]'s checks have passed: no interrupt is to be taken, and only an
    /// event can request one; no DMA or multiplication runs, and only a write could start one.
    /// The loop reads nothing but the registers and its own code, and writes nothing
    /// ([`poll_loop`]), so all that an iteration changes is in the processor's registers and
    /// [`oksfc_core::bus::SysBus::poll_mark`].
    fn poll<E>(
        &mut self,
        snes: &mut Snes,
        key: BlockKey,
        l: PollLoop,
        after: &mut impl FnMut(&Snes, Option<(BlockKey, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let (start, event) = (snes.bus.clock, snes.bus.next_event());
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
        if snes.cpu != cpu || snes.bus.poll_mark() != mark || now >= event {
            return Ok(());
        }
        let Some(steady) = steady(&snes.bus, &l, snes.cpu.db, start) else { return Ok(()) };
        let period = now - start;
        let skip = ((event - 1 - now) / period).min(steady.saturating_sub(now) / period);
        if skip > 0 {
            snes.bus.skip_polling(skip * period, start);
            self.stats.skipped += skip * u64::from(l.insns);
            after(snes, Some((key, ExitReason::Skipped)))?;
        }
        Ok(())
    }

    /// Run the block at `entry` and the state back into the console.
    fn run(&mut self, snes: &mut Snes, entry: usize) -> ExitReason {
        let (c, b) = (&mut snes.cpu, &mut snes.bus);
        let ctx = &mut *self.ctx;
        (ctx.a, ctx.x, ctx.y, ctx.s) = (c.a.into(), c.x.into(), c.y.into(), c.s.into());
        (ctx.d, ctx.db, ctx.p) = (c.d.into(), c.db.into(), c.p.into());
        ctx.mdr = b.mdr.into();
        ctx.clock = b.clock;
        ctx.deadline = b.next_event();
        ctx.fastmem = b.arena.base() as u64;
        // SAFETY: `entry` is a block of this cache, compiled against the arena whose base the
        // context holds; generated code reaches guest memory only through it and the context.
        let reason = unsafe { (self.enter)(ctx, entry as *const u8) };
        (c.a, c.x, c.y, c.s) = (ctx.a as u16, ctx.x as u16, ctx.y as u16, ctx.s as u16);
        (c.d, c.db, c.p) = (ctx.d as u16, ctx.db as u8, ctx.p as u8);
        (c.pb, c.pc) = ((ctx.exit_pc >> 16) as u8, ctx.exit_pc as u16);
        b.mdr = ctx.mdr as u8;
        b.clock = ctx.clock;
        self.stats.dispatches += 1;
        match reason {
            0 => ExitReason::Next,
            1 => ExitReason::Interpret,
            2 => ExitReason::Budget,
            _ => ExitReason::Modified,
        }
    }
}

/// The master cycle up to which the reads of the polling loop `l`, with the data bank `db`,
/// read the same bytes from master cycle `from` on ([`oksfc_core::bus::SysBus::poll_steady`]
/// of each), if the bus can tell for all of them.
fn steady(bus: &SysBus, l: &PollLoop, db: u8, from: u64) -> Option<u64> {
    l.addrs(db).map(|addr| bus.poll_steady(addr, from)).try_fold(u64::MAX, |m, s| Some(m.min(s?)))
}
