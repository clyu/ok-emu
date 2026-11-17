//! The x86-64 backend: the code cache and the dispatcher that runs compiled blocks between the
//! interpreter's instructions.

mod emit;

use std::collections::HashMap;

use ok_jit_x64::CodeMemory;
use ok_jit_x64::fault::{self, FaultTable, Registration, Site};
use oksfc_core::Snes;
use oksfc_core::arena::PAGE_SHIFT;
use oksfc_core::bus::speed;
use oksfc_core::cpu::flags;

use crate::ctx::{ExitReason, JitCtx};
use crate::frontend::{BlockKey, code_byte, decode_block};
use crate::{JitConfig, JitError, JitStats};
use emit::{Emitted, Env, emit_block, emit_globals};

type EnterFn = unsafe extern "sysv64" fn(*mut JitCtx, *const u8) -> u32;

/// The code cache's size.
const CACHE_SIZE: usize = 32 << 20;

/// The times the code of a block in RAM may change before it is left to the interpreter: code
/// that the program changes as it runs (an operand rewritten on each pass of a loop) would
/// otherwise be compiled again and again.
const MAX_RECOMPILES: u32 = 16;

/// A compiled block: its entry, the most master cycles it takes, the pages of its code with
/// their tags when it was compiled (a page mapped otherwise since makes it stale), and the
/// exits linked to it (the cache offsets of their jumps' rel32).
#[derive(Debug)]
struct Compiled {
    entry: usize,
    max_cycles: u64,
    pages: Vec<(usize, u32)>,
    incoming: Vec<usize>,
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
    /// `None` for code that the interpreter runs.
    blocks: HashMap<BlockKey, Option<Compiled>>,
    /// Exits (the cache offsets of their jumps' rel32) waiting for the blocks they lead to.
    unlinked: HashMap<BlockKey, Vec<usize>>,
    /// The times the code of each block in RAM changed.
    recompiles: HashMap<BlockKey, u32>,
    ctx: Box<JitCtx>,
    /// Master cycles of an access by 32 KiB of the address space, with MEMSEL set.
    speeds: Box<[u8; 0x202]>,
    emitted: Emitted,
    stats: JitStats,
    /// Exits jump to the blocks they lead to ([`JitConfig::linking`]).
    linking: bool,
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
            blocks: HashMap::new(),
            unlinked: HashMap::new(),
            recompiles: HashMap::new(),
            ctx: Box::default(),
            speeds,
            emitted: Emitted::default(),
            stats: JitStats::default(),
            linking: config.linking,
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
        let interrupt = c.pending.is_some() || b.io.nmi_pending || (b.io.irq_flag && c.p & flags::I == 0);
        !(c.e || c.waiting || c.stopped || interrupt || b.dma_due()) && b.io.mul_left == 0 && b.io.div_left == 0
    }

    /// The block for `key`, compiled now if it is new or stale.
    fn block(&mut self, snes: &Snes, key: BlockKey) -> Option<(usize, u64)> {
        let arena = &snes.bus.arena;
        match self.blocks.get(&key) {
            Some(None) => return None,
            Some(Some(b)) if b.pages.iter().all(|&(p, tag)| arena.tag(p) == tag) => {
                return Some((b.entry, b.max_cycles));
            }
            Some(Some(_)) => self.invalidate(key),
            None => {}
        }
        let compiled = self.compile(snes, key);
        let found = compiled.as_ref().map(|b| (b.entry, b.max_cycles));
        self.blocks.insert(key, compiled);
        if found.is_some() {
            // The exits that wait for this block go to it now.
            for rel32 in self.unlinked.remove(&key).unwrap_or_default() {
                self.link(rel32, key);
            }
        }
        found
    }

    /// Drop the block of `key`: the exits linked to it go to the dispatcher again, and wait
    /// for the block compiled next for `key`.
    fn invalidate(&mut self, key: BlockKey) {
        if let Some(Some(b)) = self.blocks.remove(&key) {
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
            self.blocks.insert(key, None);
        }
    }

    fn compile(&mut self, snes: &Snes, key: BlockKey) -> Option<Compiled> {
        let bus = &snes.bus;
        let block = decode_block(key, |addr| code_byte(snes, addr));
        if block.insns.is_empty() {
            return None;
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
        let env = Env { attrs: bus.arena.attrs_ptr() as usize, speeds: self.speeds.as_ptr() as usize, exit: self.exit };
        if self.code.remaining() < 64 * 1024 {
            self.flush();
        }
        let base = self.code.next_rx();
        self.emitted = emit_block(&block, base, &env);
        let offset = self.code.append(&self.emitted.code)?;
        for &(site, thunk) in &self.emitted.sites {
            self.faults.push(Site { site: (offset + site) as u32, thunk: (offset + thunk) as u32 });
        }
        for link in std::mem::take(&mut self.emitted.links) {
            if !self.linking {
                break;
            }
            let rel32 = offset + link.rel32;
            match self.blocks.get(&link.target) {
                Some(Some(_)) => self.link(rel32, link.target),
                Some(None) => {}
                None => self.unlinked.entry(link.target).or_default().push(rel32),
            }
        }
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += self.emitted.code.len() as u64;
        Some(Compiled {
            entry: self.code.rx_base() + offset,
            max_cycles: u64::from(self.emitted.max_cycles),
            pages,
            incoming: Vec::new(),
        })
    }

    /// Make the exit whose jump's rel32 is at cache offset `rel32` jump to the compiled block
    /// of `target`.
    fn link(&mut self, rel32: usize, target: BlockKey) {
        let Some(Some(b)) = self.blocks.get_mut(&target) else { return };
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
            if !interpret && Self::may_enter(snes) {
                let c = &snes.cpu;
                let key = BlockKey { pc: c.pc24(), m8: c.m8(), x8: c.x8(), memsel: snes.bus.memsel };
                if let Some((entry, _)) = self.block(snes, key) {
                    let reason = self.run(snes, entry);
                    after(snes, Some((key, reason)))?;
                    match reason {
                        ExitReason::Next => {}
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
