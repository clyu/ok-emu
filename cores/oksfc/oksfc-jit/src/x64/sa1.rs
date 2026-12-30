//! The SA-1's compiled code: its own code cache, the pages of its space that generated code
//! reads ([`Sa1Page`]), and the engine that runs blocks for the core as the SA-1 catches up
//! with the S-CPU or runs ahead of it ([`Sa1Engine`]).
//!
//! The pages are worked out anew when the SA-1's layout changes ([`Sa1Layout`]): only those of
//! $6000-$7FFF for a change of BMAP alone. Code compiled from ROM holds while ROM stays where
//! it was in the pages; code in I-RAM and BW-RAM compares its bytes on entry, wherever its
//! pages are.

use std::any::Any;
use std::collections::hash_map;

use ok_jit_x64::CodeMemory;
use oksfc_core::cpu::flags;
use oksfc_core::sa1::{
    BWRAM_CYCLE, CYCLE, PAGE_SIZE, Sa1Engine, Sa1Layout, Sa1Page as Page, Sa1Run, Sa1Stop, access_cycles,
};

use super::emit::{CALL_DECLINE, CALL_WIDE, CALL_WRITE, Emitted, Env, Processor, emit_block, emit_call, emit_globals};
use super::{EnterFn, KeyMap, READY, Seen, have_ready};
use crate::ctx::{ExitReason, JitCtx, Sa1Page, Targets};
use crate::frontend::{BlockKey, CodeByte, decode_sa1_block};
use crate::{JitError, Sa1Stats};

/// The code cache's size.
const CACHE_SIZE: usize = 32 << 20;

/// Pages of the 24-bit space.
const PAGES: usize = 1 << 24 >> PAGE_SIZE.trailing_zeros();

/// The times the code of a block in RAM may change before it is left to the interpreter.
const MAX_RECOMPILES: u32 = 16;

/// Bytes of the longest instruction.
const MAX_INSN: u32 = 4;

/// How many entries [`X64Sa1Jit::blocks`] has room for from the start: twice as many as the most
/// that a game had, 13131. With [`X64Sa1Jit::unlinked`], which had 656, 2 MB.
const ROOM: usize = 7 << 12;

/// What the engine does at a block's key.
#[derive(Debug)]
enum Entry {
    /// Compiled code at `entry`, with the exits linked to it (the cache offsets of their
    /// jumps' rel32): a block's, or the code of an instruction inside a block from ROM, which
    /// runs the rest of that block.
    Compiled { entry: usize, incoming: Vec<usize> },
    /// The interpreter runs the code: in RAM or where there is no memory, as long as the bytes
    /// from the key on that decided it are these ([`code`]); always, for code in ROM and for
    /// code that changed too often.
    Interpret(Option<Vec<Option<CodeByte>>>),
}

#[derive(Debug)]
pub struct X64Sa1Jit {
    code: CodeMemory,
    enter: EnterFn,
    /// The routines of [`emit_globals`].
    exit: usize,
    not_found: usize,
    /// The routines of [`emit_call`] for the registers of the arithmetic unit
    /// ([`arithmetic_access`]) and of DMA ([`dma_access`]).
    arithmetic: usize,
    dma: usize,
    globals_end: usize,
    blocks: KeyMap<Entry>,
    /// As the S-CPU's ([`super::X64Jit`]).
    seen: Option<Seen>,
    /// Exits (the cache offsets of their jumps' rel32) waiting for the blocks they lead to.
    unlinked: KeyMap<Vec<usize>>,
    /// The blocks that compiled code goes on in after a return or a jump through a pointer, and
    /// that runs start in, none without [`X64Sa1Jit::linking`]: looking in `blocks` at the start
    /// of each run, a few hundred times a frame, took games 0.7% of their time.
    targets: Targets,
    /// The times the code of each block in RAM changed.
    recompiles: KeyMap<u32>,
    ctx: Box<JitCtx>,
    /// The pages, as of `layout`.
    pages: Box<[Sa1Page]>,
    layout: Option<Sa1Layout>,
    emitted: Emitted,
    stats: Sa1Stats,
    /// Exits jump to the blocks they lead to ([`crate::JitConfig::linking`]).
    linking: bool,
}

impl X64Sa1Jit {
    /// With `linking` and `eager` as in [`crate::JitConfig`].
    pub fn new(linking: bool, eager: bool) -> Result<Self, JitError> {
        let mut code = CodeMemory::new("oksfc-sa1-jit-code", CACHE_SIZE)?;
        let globals = emit_globals(code.next_rx());
        let base = code.append(&globals.code).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base();
        // SAFETY: `enter` points at the entry routine just written, which follows the System V
        // calling convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + base + globals.enter) };
        let mut call = |helper: usize, clock| {
            let routine = emit_call(code.next_rx(), helper, clock);
            code.append(&routine).map(|at| rx + at).ok_or(JitError::Unsupported)
        };
        let (arithmetic, dma) = (call(arithmetic_access as usize, false)?, call(dma_access as usize, true)?);
        Ok(Self {
            globals_end: code.cursor(),
            exit: rx + base + globals.exit,
            not_found: rx + base + globals.not_found,
            arithmetic,
            dma,
            code,
            enter,
            blocks: KeyMap::default(),
            seen: (!eager).then(Seen::default),
            unlinked: KeyMap::default(),
            targets: Targets::default(),
            recompiles: KeyMap::default(),
            ctx: Box::default(),
            pages: vec![Sa1Page::default(); PAGES].into_boxed_slice(),
            layout: None,
            emitted: Emitted::default(),
            stats: Sa1Stats::default(),
            linking,
        })
    }

    /// The engine that the bus had, given back.
    pub fn from_engine(engine: Box<dyn Sa1Engine>) -> Option<Box<Self>> {
        (engine as Box<dyn Any>).downcast().ok()
    }

    /// Have the code cache's first pages ready, for a cartridge with the chip, and room for what is
    /// known of blocks: a frame that compiles hundreds of blocks would otherwise spend up to a
    /// tenth of its time waiting for them.
    pub fn prepare(&mut self) {
        self.code.populate(0..READY);
        have_ready(&mut self.blocks, ROOM, || Entry::Interpret(None));
        have_ready(&mut self.unlinked, ROOM / 16, Vec::new);
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
    }

    /// A frame begins.
    pub fn frame(&mut self) {
        if let Some(seen) = &mut self.seen {
            seen.frame();
        }
    }

    pub fn stats(&self) -> Sa1Stats {
        self.stats
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        self.blocks.clear();
        if let Some(seen) = &mut self.seen {
            seen.clear();
        }
        self.unlinked.clear();
        self.targets.clear();
        self.recompiles.clear();
        self.code.truncate(self.globals_end);
        self.stats.flushes += 1;
    }

    /// Work the pages out anew if the layout changed; drop the code compiled from ROM (all of
    /// it) if ROM is no longer where it was.
    fn refresh(&mut self, sa1: &mut Sa1Run<'_, '_>) {
        let layout = sa1.layout();
        match self.layout.replace(layout) {
            Some(old) if old == layout => {}
            Some(old) if Sa1Layout { bmap: layout.bmap, ..old } == layout => {
                // BW-RAM's window at $6000-$7FFF of the banks that have one.
                let window = (0..0x100usize)
                    .filter(|bank| bank & 0x40 == 0)
                    .flat_map(|bank| (0x6000..0x8000).step_by(PAGE_SIZE).map(move |a| (bank << 16 | a) / PAGE_SIZE));
                self.remap(sa1, window);
            }
            _ => self.remap(sa1, 0..PAGES),
        }
    }

    /// Work out the pages `which` anew.
    fn remap(&mut self, sa1: &mut Sa1Run<'_, '_>, which: impl Iterator<Item = usize>) {
        self.stats.remaps += 1;
        let (iram, bwram, rom) = sa1.memories();
        let (iram, bwram, rom) = (iram.as_mut_ptr() as usize, bwram.as_mut_ptr() as usize, rom.as_ptr() as usize);
        let mut rom_moved = false;
        for p in which {
            let addr = (p * PAGE_SIZE) as u32;
            let new = match sa1.page(addr) {
                Page::Rom(o) => Sa1Page::memory(addr, rom + o, false, CYCLE),
                Page::Iram(o) => Sa1Page::memory(addr, iram + o, true, CYCLE),
                Page::Bwram(o) => Sa1Page::memory(addr, bwram + o, true, BWRAM_CYCLE),
                Page::Other => Sa1Page::other(access_cycles(addr)),
            };
            let old = self.pages[p];
            rom_moved |= old.read != 0 && old.write == 0 && old.read != new.read;
            self.pages[p] = new;
        }
        if rom_moved && !self.blocks.is_empty() {
            self.flush();
        }
    }

    /// The entry of the block of `key`, compiled now if there is none, unless its code is new
    /// ([`Seen`]); or where that leaves the run, if the interpreter runs the code there.
    fn block(&mut self, sa1: &Sa1Run<'_, '_>, key: BlockKey) -> Result<usize, Sa1Stop> {
        match self.blocks.get(&key) {
            Some(&Entry::Compiled { entry, .. }) => return Ok(entry),
            Some(Entry::Interpret(None)) => return Err(Sa1Stop::Next),
            Some(Entry::Interpret(Some(bytes))) if *bytes == first_bytes(&self.pages, sa1, key.pc) => {
                return Err(Sa1Stop::Next);
            }
            Some(_) => _ = self.blocks.remove(&key),
            None if self.seen.as_mut().is_some_and(|s| s.is_new(key)) => return Err(Sa1Stop::New),
            None => {}
        }
        let entry = self.compile(sa1, key);
        let found = match entry {
            Entry::Compiled { entry, .. } => Ok(entry),
            Entry::Interpret(_) => Err(Sa1Stop::Next),
        };
        self.blocks.insert(key, entry);
        if found.is_ok() {
            // The exits that wait for this block go to it now.
            for rel32 in self.unlinked.remove(&key).unwrap_or_default() {
                self.link(rel32, key);
            }
        }
        found
    }

    /// The block of `key` compiled, or else the interpreter's.
    fn compile(&mut self, sa1: &Sa1Run<'_, '_>, key: BlockKey) -> Entry {
        let block = decode_sa1_block(key, |addr| code(&self.pages, sa1, addr));
        if block.insns.is_empty() {
            // Code where there is no memory now may be in memory once the layout changes.
            let ram = code(&self.pages, sa1, key.pc).is_none_or(|b| b.ram);
            return Entry::Interpret(ram.then(|| first_bytes(&self.pages, sa1, key.pc)));
        }
        if self.code.remaining() < 64 * 1024 {
            self.flush();
        }
        let env = Env {
            processor: Processor::Sa1 { arithmetic: self.arithmetic, dma: self.dma },
            exit: self.exit,
            not_found: self.not_found,
        };
        emit_block(&mut self.emitted, &block, self.code.next_rx(), &env, |_| false);
        debug_assert!(self.emitted.sites.is_empty(), "the SA-1's accesses have no sites");
        let Some(offset) = self.code.append(&self.emitted.code) else { return Entry::Interpret(None) };
        if self.linking {
            for i in 0..self.emitted.links.len() {
                let link = self.emitted.links[i];
                let rel32 = offset + link.rel32;
                match self.blocks.get(&link.target) {
                    Some(Entry::Compiled { .. }) => self.link(rel32, link.target),
                    Some(_) => {}
                    None => self.unlinked.entry(link.target).or_default().push(rel32),
                }
            }
        }
        let entry = self.code.rx_base() + offset;
        // A run that stops at the deadline mostly stops inside a block, and the next goes on
        // from there: in the code compiled for the block, rather than in a block of its own,
        // which would be more code for the host's caches to hold. Code in RAM compares its
        // bytes at the block's start.
        if block.check.is_none() {
            for (i, insn) in block.insns.iter().enumerate().skip(1) {
                let (within, start) = (insn.key(key), self.emitted.starts[i]);
                if let hash_map::Entry::Vacant(e) = self.blocks.entry(within) {
                    e.insert(Entry::Compiled { entry: entry + start, incoming: Vec::new() });
                    for rel32 in self.unlinked.remove(&within).unwrap_or_default() {
                        self.link(rel32, within);
                    }
                }
            }
        }
        if let Some(seen) = &mut self.seen {
            seen.compiled();
        }
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += self.emitted.code.len() as u64;
        Entry::Compiled { entry, incoming: Vec::new() }
    }

    /// Make the exit whose jump's rel32 is at cache offset `rel32` jump to the compiled block
    /// of `target`.
    fn link(&mut self, rel32: usize, target: BlockKey) {
        let Some(Entry::Compiled { entry, incoming }) = self.blocks.get_mut(&target) else { return };
        incoming.push(rel32);
        let from = self.code.rx_base() + rel32 + 4;
        let rel = (*entry as i64 - from as i64) as i32;
        self.code.patch(rel32, &rel.to_le_bytes());
        self.stats.links += 1;
    }

    /// The code of the block of `key`, in RAM, changed: compile it anew, or leave it to the
    /// interpreter once it has changed too often. The exits linked to it go to the engine
    /// again, and wait for the block compiled next for `key`.
    fn modified(&mut self, key: BlockKey) {
        self.stats.self_modified += 1;
        self.targets.take(key);
        if let Some(Entry::Compiled { incoming, .. }) = self.blocks.remove(&key) {
            for &rel32 in &incoming {
                // The jump's own next instruction: the exit to the engine.
                self.code.patch(rel32, &0i32.to_le_bytes());
            }
            self.unlinked.entry(key).or_default().extend(incoming);
        }
        let times = self.recompiles.entry(key).or_default();
        *times += 1;
        if *times >= MAX_RECOMPILES {
            self.blocks.insert(key, Entry::Interpret(None));
        }
    }
}

impl Sa1Engine for X64Sa1Jit {
    fn run(&mut self, sa1: &mut Sa1Run<'_, '_>, deadline: u64) -> Sa1Stop {
        self.refresh(sa1);
        let ctx = &mut *self.ctx;
        let c = &*sa1.cpu;
        (ctx.a, ctx.x, ctx.y, ctx.s) = (c.a.into(), c.x.into(), c.y.into(), c.s.into());
        (ctx.d, ctx.db, ctx.p) = (c.d.into(), c.db.into(), c.p.into());
        (ctx.mdr, ctx.clock) = (sa1.mdr().into(), sa1.clock());
        (ctx.deadline, ctx.head) = (deadline, sa1.head());
        ctx.fastmem = self.pages.as_ptr() as u64;
        ctx.targets = self.targets.as_ptr() as u64;
        let (mut pc, mut p) = (c.pc24(), c.p);
        let key_of = |pc, p| BlockKey { pc, m8: p & flags::M != 0, x8: p & flags::X != 0, memsel: false };
        let stop = loop {
            let key = key_of(pc, p);
            let entry = match self.targets.get(key) {
                Some(entry) => entry,
                None => match self.block(sa1, key) {
                    Ok(entry) => {
                        if self.linking {
                            self.targets.put(key, entry);
                        }
                        entry
                    }
                    Err(stop) => break stop,
                },
            };
            self.ctx.retries = sa1.retries().as_mut_ptr() as u64;
            self.ctx.sa1 = (&raw mut *sa1) as u64;
            // SAFETY: `entry` is a block of this cache, compiled against the pages that the
            // context points at, which `refresh` has made those of the memories now; generated
            // code reaches guest memory only through them and the context, as it does the counts
            // of jumps back, and the chip only through the helper that it calls, while nothing
            // else here holds it.
            let reason = unsafe { (self.enter)(&mut *self.ctx, entry as *const u8) };
            self.stats.runs += 1;
            (pc, p) = (self.ctx.exit_pc, self.ctx.p as u8);
            match reason {
                r if r == ExitReason::Next as u32 => {}
                // The code of the block entered, or of one that it went on in.
                r if r == ExitReason::Modified as u32 => self.modified(key_of(pc, p)),
                r if r == ExitReason::Budget as u32 => match sa1.go_on(self.ctx.clock) {
                    Some(deadline) => self.ctx.deadline = deadline,
                    None => break Sa1Stop::Deadline,
                },
                _ => break Sa1Stop::Next,
            }
        };
        let (ctx, c) = (&*self.ctx, &mut *sa1.cpu);
        (c.a, c.x, c.y, c.s) = (ctx.a as u16, ctx.x as u16, ctx.y as u16, ctx.s as u16);
        (c.d, c.db, c.p) = (ctx.d as u16, ctx.db as u8, ctx.p as u8);
        (c.pb, c.pc) = ((pc >> 16) as u8, pc as u16);
        sa1.ran(ctx.clock, ctx.mdr as u8);
        stop
    }
}

/// Called by the arithmetic unit's routine of [`emit_call`] in the SA-1's compiled code: the read
/// or write of its registers at `addr` that `how` gives, of the value `value`: the value read or
/// written. Kirby Super Deluxe makes some 420 of these accesses a frame, for 140 products.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Sa1Jit::run`], whose chip
/// it holds.
unsafe extern "sysv64" fn arithmetic_access(ctx: *mut JitCtx, addr: u32, value: u32, how: u32) -> u32 {
    // SAFETY: the caller's; `X64Sa1Jit::run` put the chip there, and leaves it to compiled code
    // while it runs.
    let sa1 = unsafe { &mut *((*ctx).sa1 as *mut Sa1Run<'_, '_>) };
    let (write, mut read) = (how & CALL_WRITE != 0, 0);
    for k in 0..1 + u32::from(how & CALL_WIDE != 0) {
        let a = (addr + k) as u16;
        if write {
            sa1.arithmetic_write(a, (value >> (8 * k)) as u8);
        } else {
            read |= u32::from(sa1.arithmetic_read(a)) << (8 * k);
        }
    }
    if write { value } else { read }
}

/// Called by the routine of [`emit_call`] for DMA's registers in the SA-1's compiled code: the write
/// of `value` to them at `addr` that `how` gives, by an instruction that started at the clock in
/// the context, which the DMA it starts takes on: the value, or [`CALL_DECLINE`] to leave it to
/// the interpreter ([`Sa1Run::dma_write`]). Jumpin' Derby makes some 280 of these writes a frame,
/// for 40 DMAs.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Sa1Jit::run`], whose chip
/// it holds.
unsafe extern "sysv64" fn dma_access(ctx: *mut JitCtx, addr: u32, value: u32, how: u32) -> u32 {
    // SAFETY: the caller's; `X64Sa1Jit::run` put the chip there, and leaves it and the context to
    // compiled code while it runs.
    let (sa1, clock) = unsafe { (&mut *((*ctx).sa1 as *mut Sa1Run<'_, '_>), &mut (*ctx).clock) };
    debug_assert!(how & CALL_WRITE != 0, "compiled code only writes them");
    let Some(after) = sa1.dma_write(addr as u16, value as u16, 1 + u16::from(how & CALL_WIDE != 0), *clock) else {
        return CALL_DECLINE;
    };
    *clock = after;
    value
}

/// The byte of code at `addr` of the SA-1's space, with `pages` as its pages: in ROM, or in
/// I-RAM or BW-RAM, its RAM; none where it is not memory.
fn code(pages: &[Sa1Page], sa1: &Sa1Run<'_, '_>, addr: u32) -> Option<CodeByte> {
    let page = pages[(addr & 0xFF_FFFF) as usize / PAGE_SIZE];
    if page.read == 0 {
        return None;
    }
    Some(CodeByte { value: sa1.peek(addr)?, ram: page.write != 0 })
}

/// The bytes of code from `pc` on, as many as the longest instruction has, in its bank.
fn first_bytes(pages: &[Sa1Page], sa1: &Sa1Run<'_, '_>, pc: u32) -> Vec<Option<CodeByte>> {
    (0..MAX_INSN).map(|i| code(pages, sa1, pc & 0xFF_0000 | (pc + i) & 0xFFFF)).collect()
}

#[cfg(test)]
mod tests {
    use oksfc_core::cpu::disasm::Decoded;
    use oksfc_core::sa1::{Sa1, irq};

    use super::*;
    use crate::frontend::{BlockEnd, classify};

    /// xorshift64*.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u32) -> u32 {
            (self.next() >> 32) as u32 % n
        }

        fn byte(&mut self) -> u8 {
            self.next() as u8
        }
    }

    /// Opcodes that compiled code runs but returns and jumps through pointers, and some that it
    /// leaves to the interpreter (PLP, CLI, SEI, WDM); not those that would stop the SA-1 or
    /// leave native mode.
    fn opcodes() -> Vec<u8> {
        let compiled = (0..=255u8)
            .filter(|&op| classify(&Decoded::decode(0, true, true, |a| [op, 0, 0, 0][a as usize])).is_some())
            .filter(|op| !matches!(op, 0x60 | 0x6B | 0x6C | 0x7C | 0xDC | 0xFC));
        compiled.chain([0x42]).collect()
    }

    /// A 16-bit address of bank $00, where the SA-1 has I-RAM (the most), its registers, open
    /// bus, BW-RAM's window and ROM.
    fn address(rng: &mut Rng) -> u16 {
        let at = |rng: &mut Rng, from: u32, len: u32| (from + rng.below(len)) as u16;
        match rng.below(24) {
            0..=8 => at(rng, 0x3000, 0x400),
            9..=10 => at(rng, 0x0000, 0x400),
            11..=15 => at(rng, 0x7000, 0x1000),
            16..=19 => at(rng, 0x8000, 0x8000),
            20 => at(rng, 0x2200, 0x110),
            21 => at(rng, 0x0800, 0x2800),
            _ => at(rng, 0x3000, 0x800),
        }
    }

    /// `len` bytes of code for `pc` made of `ops`, with operands that reach the SA-1's parts,
    /// branches mostly forward, calls of the routines at `calls` (bank $00), jumps to `pc`,
    /// accesses of the arithmetic unit, DMA, writes of BMAP and of the timer's registers now and then,
    /// jumps through pointers in I-RAM to what follows or back to `pc`; and `end` (a jump back or
    /// a return).
    fn program(rng: &mut Rng, ops: &[u8], pc: u32, len: usize, calls: &[u32], end: &[u8]) -> Vec<u8> {
        let (mut m8, mut x8) = (rng.below(2) == 0, rng.below(2) == 0);
        let mut code = Vec::new();
        while code.len() < len {
            let at = pc + code.len() as u32;
            if rng.below(60) == 0 {
                // LDA #bmap; STA $2225, with A of 8 bits.
                let bmap = [0x00, 0x01, 0x02, 0x80, 0x81][rng.below(5) as usize];
                code.extend([0xE2, 0x20, 0xA9, bmap, 0x8D, 0x25, 0x22]);
                m8 = true;
                continue;
            }
            if rng.below(60) == 0 {
                // LDA #$01 / STA $2210 / LDA #h / STA $2212, with A of 8 bits: it matches on every
                // line.
                code.extend([0xE2, 0x20, 0xA9, 0x01, 0x8D, 0x10, 0x22, 0xA9, rng.byte(), 0x8D, 0x12, 0x22]);
                m8 = true;
                continue;
            }
            if rng.below(60) == 0 {
                // LDA #dcnt / STA $2230 / LDA #n / STA $2238 / STZ $2239 / LDA #to / STA $2235 / LDA #1 /
                // STA $2236 / STZ $2237, with A of 8 bits: from ROM, BW-RAM or I-RAM to a page of
                // I-RAM or BW-RAM without code.
                let dcnt = [0x80, 0x81, 0x84, 0x86, 0xB0][rng.below(5) as usize];
                code.extend([0xE2, 0x20, 0xA9, dcnt, 0x8D, 0x30, 0x22, 0xA9, rng.byte(), 0x8D, 0x38, 0x22]);
                code.extend([0x9C, 0x39, 0x22, 0xA9, rng.byte(), 0x8D, 0x35, 0x22, 0xA9, 0x01, 0x8D, 0x36, 0x22]);
                code.extend([0x9C, 0x37, 0x22]);
                m8 = true;
                continue;
            }
            if rng.below(40) == 0 {
                // REP #$30 / LDA #to / STA $003010 / LDA #bank / STA $003012 / LDX #x, then JMP
                // (abs), JML [abs], JMP (abs,X) or JSR (abs,X), whose return address goes off.
                let x = rng.below(0x40);
                let op = [0x6C, 0xDC, 0x7C, 0xFC][rng.below(4) as usize];
                let (to, p) = (
                    if rng.below(4) == 0 { pc } else { at + 22 },
                    if op & 0x10 == 0 || op == 0xDC { 0x3010 } else { 0x3010 - x },
                );
                code.extend([0xC2, 0x30, 0xA9, to as u8, (to >> 8) as u8, 0x8F, 0x10, 0x30, 0x00]);
                code.extend([0xA9, (to >> 16) as u8, 0x00, 0x8F, 0x12, 0x30, 0x00]);
                code.extend([0xA2, x as u8, 0x00, op, p as u8, (p >> 8) as u8]);
                if op == 0xFC {
                    code.push(0x68);
                }
                (m8, x8) = (false, false);
                continue;
            }
            if rng.below(16) == 0 {
                // Accesses of the arithmetic unit's registers, at absolute and long addresses:
                // STA, STX, STY, STZ, or LDA, LDX, LDY, ADC, CMP, CPX, BIT.
                for _ in 0..4 + rng.below(4) {
                    let long = rng.below(4) == 0;
                    if rng.below(2) == 0 {
                        let op = if long { 0x8F } else { [0x8D, 0x8E, 0x8C, 0x9C][rng.below(4) as usize] };
                        code.extend([op, 0x50 + rng.below(5) as u8, 0x22]);
                    } else {
                        let ops = [0xAD, 0xAE, 0xAC, 0x6D, 0xCD, 0xEC, 0x2C];
                        let op = if long { 0x6F } else { ops[rng.below(7) as usize] };
                        code.extend([op, 0x06 + rng.below(6) as u8, 0x23]);
                    }
                    if long {
                        code.push([0x00, 0x3F, 0x40, 0x80][rng.below(4) as usize]);
                    }
                }
                continue;
            }
            let op = ops[rng.below(ops.len() as u32) as usize];
            if matches!(op, 0x44 | 0x54) {
                // REP #$30 / LDA #n / LDX #from / LDY #to / MVP or MVN / PHK / PLB
                let banks = [0x00, 0x00, 0x00, 0x40, 0x80, 0xC0];
                let [from, to] = [(); 2].map(|_| (address(rng).to_le_bytes(), banks[rng.below(6) as usize]));
                code.extend([0xC2, 0x30, 0xA9, rng.below(24) as u8, 0x00, 0xA2, from.0[0], from.0[1]]);
                code.extend([0xA0, to.0[0], to.0[1], op, to.1, from.1, 0x4B, 0xAB]);
                (m8, x8) = (false, false);
                continue;
            }
            let d = Decoded::decode(at, m8, x8, |a| if a == at { op } else { 0 });
            let mut bytes = vec![op];
            let operand: u32 = match d.mnemonic() {
                "BRA" | "BPL" | "BMI" | "BVC" | "BVS" | "BCC" | "BCS" | "BNE" | "BEQ" => {
                    if rng.below(8) == 0 {
                        (-(rng.below(12) as i32) - 2) as u32 & 0xFF
                    } else {
                        rng.below(24)
                    }
                }
                "BRL" | "PER" => rng.below(64),
                "JSR" => calls[rng.below(calls.len() as u32) as usize],
                "JSL" | "JMP" | "JML" => pc + rng.below(len as u32 / 2),
                _ => match d.len {
                    2 => u32::from(rng.byte()),
                    3 => address(rng).into(),
                    4 => {
                        let bank: u8 = [0x00, 0x00, 0x40, 0x41, 0x60, 0xC0, 0x80][rng.below(7) as usize];
                        u32::from(bank) << 16 | u32::from(address(rng))
                    }
                    _ => 0,
                },
            };
            bytes.extend(operand.to_le_bytes().iter().take(usize::from(d.len) - 1));
            if matches!(d.mnemonic(), "REP" | "SEP") {
                (m8, x8) = Decoded::decode(at, m8, x8, |a| bytes[(a - at) as usize]).widths_after();
            }
            code.extend(bytes);
        }
        code.truncate(len);
        code.extend(end);
        code
    }

    /// Put the SA-1 at the start of the program in ROM, in native mode.
    fn restart(sa1: &mut Sa1, rng: &mut Rng) {
        let c = &mut sa1.cpu;
        (c.e, c.stopped, c.waiting, c.pending) = (false, false, false, None);
        (c.pb, c.pc, c.s, c.db) = (0, 0x8000, 0x37FF, 0);
        c.d = [0x3000, 0x0000, 0x3080][rng.below(3) as usize];
        (c.a, c.x, c.y) = (rng.next() as u16, rng.next() as u16 & 0xFF, rng.next() as u16 & 0xFF);
        c.p = [0x34, 0x04, 0x24, 0x14][rng.below(4) as usize];
        (sa1.r.cie, sa1.r.tmc, sa1.r.nmi_due) = (0, 0, false);
    }

    /// The S-CPU's IRQs come while the SA-1 has them masked, and are taken after the
    /// instruction that follows the PLP.
    #[test]
    fn irqs_masked_come_after_a_plp() {
        // LDA #$80 / STA $220A / CLI / PHP / SEI / six NOPs / PLP / four INC $3010 / BRA to PHP
        let main = [
            &[0xA9, 0x80, 0x8D, 0x0A, 0x22, 0x58, 0x08, 0x78][..],
            &[0xEA; 6],
            &[0x28],
            &[0xEE, 0x10, 0x30].repeat(4),
            &[0x80, 0xE9],
        ]
        .concat();
        // PHA / LDA #$80 / STA $220B / LDA $3010 / STA $3011 / PLA / RTI
        let irq = [0x48, 0xA9, 0x80, 0x8D, 0x0B, 0x22, 0xAD, 0x10, 0x30, 0x8D, 0x11, 0x30, 0x68, 0x40];
        assert_runs_alike(&[(0x8000, &main), (0x9000, &irq)], |step, sa1| {
            sa1.r.civ = 0x9000;
            if step % 5 == 0 {
                sa1.r.cfr |= irq::CPU;
            }
        });
    }

    /// The SA-1 stays alike by the interpreter and with compiled code, running `code` at
    /// $00:8000 of a ROM of zeros in 4000 steps of up to 100 master cycles, half of them ahead;
    /// `poke` does something to it before each step.
    fn assert_runs_alike(code: &[(usize, &[u8])], poke: impl Fn(u32, &mut Sa1)) {
        let mut rom = vec![0; 0x10_0000];
        for &(at, bytes) in code {
            rom[at - 0x8000..][..bytes.len()].copy_from_slice(bytes);
        }
        let rng = &mut Rng(0x9E37_79B9_7F4A_7C15);
        let mut a = Sa1::new(rom.len(), 262);
        a.r.held = false;
        restart(&mut a, rng);
        (a.cpu.p, a.cpu.d) = (0x34, 0x3000);
        let (mut b, mut engine) = (a.clone(), X64Sa1Jit::new(true, true).unwrap());
        let (mut bw_a, mut bw_b, mut target) = (vec![0; 0x4000], vec![0; 0x4000], 0);
        for step in 0..4000 {
            poke(step, &mut a);
            poke(step, &mut b);
            target = target.max(a.r.clock) + u64::from(rng.below(100)) + 1;
            if rng.below(2) == 0 {
                a.run_ahead(target, &rom, &mut bw_a, None);
                b.run_ahead(target, &rom, &mut bw_b, Some(&mut engine));
            } else {
                a.run_until(target, &rom, &mut bw_a);
                b.run_compiled(target, &rom, &mut bw_b, &mut engine);
            }
            assert!(a == b && bw_a == bw_b, "step {step} to master cycle {target}:\n  {:?}\n  {:?}", a.cpu, b.cpu);
        }
        let s = engine.stats();
        assert!(s.runs > 100, "compiled code ran {} times", s.runs);
    }

    /// The timer's IRQs come between the longest instructions, which compiled code runs up to
    /// them, wherever in these they are due.
    #[test]
    fn the_timer_matches_as_the_longest_instructions_run() {
        // LDA #$01 / STA $2210 / LDA #$40 / STA $220A / REP #$30 / LDA #$0020 / LDX #$8100 /
        // LDY #$6000 / MVN $00,$00 / LDX #$0000 / CLI / JMP $6000
        let start = [
            0xA9, 0x01, 0x8D, 0x10, 0x22, 0xA9, 0x40, 0x8D, 0x0A, 0x22, 0xC2, 0x30, 0xA9, 0x20, 0x00, 0xA2, 0x00, 0x81,
            0xA0, 0x00, 0x60, 0x54, 0x00, 0x00, 0xA2, 0x00, 0x00, 0x58, 0x4C, 0x00, 0x60,
        ];
        // In BW-RAM: six LSR $6800,X / INC $6900 / LDA $6900 / AND #$00FF / STA $2212 / NOP / BRA to
        // the first; the NOP has the next six start 2 master cycles off from these, by the timer's
        // dots of 4
        let rest = [0xEE, 0x00, 0x69, 0xAD, 0x00, 0x69, 0x29, 0xFF, 0x00, 0x8D, 0x12, 0x22, 0xEA, 0x80, 0xDF];
        let main = [&[0x5E, 0x00, 0x68].repeat(6)[..], &rest].concat();
        // SEP #$20 / PHA / LDA #$40 / STA $220B / PLA / RTI
        let irq = [0xE2, 0x20, 0x48, 0xA9, 0x40, 0x8D, 0x0B, 0x22, 0x68, 0x40];
        assert_runs_alike(&[(0x8000, &start), (0x8100, &main), (0x9000, &irq)], |_, sa1| sa1.r.civ = 0x9000);
    }

    /// Running ahead, an instruction that goes to the head of the polling loop as an iteration of
    /// it would, or writes a register that the S-CPU sees, is undone, with the byte on the bus.
    #[test]
    fn instructions_undone_leave_the_bus_as_it_was() {
        // Two loops at $8010: LDA $3000 / BNE to STZ / JMP $8010 or JML $008010, which leaves $80
        // or $00 on the bus / STZ $3000 / JMP $9000
        let near = [0xAD, 0x00, 0x30, 0xD0, 0x03, 0x4C, 0x10, 0x80, 0x9C, 0x00, 0x30, 0x4C, 0x00, 0x90];
        let far = [0xAD, 0x00, 0x30, 0xD0, 0x04, 0x5C, 0x10, 0x80, 0x00, 0x9C, 0x00, 0x30, 0x4C, 0x00, 0x90];
        // JMP $9000
        let start = [0x4C, 0x00, 0x90];
        // LDA #$00 / PEA $90FF / RTS, to STA $2209 / PEA $800F / RTS; the second returns back.
        let rts = [0xA9, 0x00, 0xF4, 0xFF, 0x90, 0x60];
        let rts_back = [0x8D, 0x09, 0x22, 0xF4, 0x0F, 0x80, 0x60];
        // LDA #$00 / PHK / PEA $800F / RTL
        let rtl_back = [0xA9, 0x00, 0x4B, 0xF4, 0x0F, 0x80, 0x6B];
        // STA $2209 / LDA $3000 / BEQ to that / REP #$10 / LDX #$2209 / STX $3010 / LDA #$01 /
        // STA ($10) / STA [$10] / BEQ to that, never taken / STA $2251 / STA $2209 / STZ $3000 /
        // BRA to $8000
        let stores = [
            0x8D, 0x09, 0x22, 0xAD, 0x00, 0x30, 0xF0, 0xFB, 0xC2, 0x10, 0xA2, 0x09, 0x22, 0x8E, 0x10, 0x30, 0xA9, 0x01,
            0x92, 0x10, 0x87, 0x10, 0xF0, 0xFC, 0x8D, 0x51, 0x22, 0x8D, 0x09, 0x22, 0x9C, 0x00, 0x30, 0x80, 0xDD,
        ];
        let programs: [&[(usize, &[u8])]; 3] = [
            &[(0x8000, &start), (0x8010, &near), (0x9000, &rts), (0x9100, &rts_back)],
            &[(0x8000, &start), (0x8010, &far), (0x9000, &rtl_back)],
            &[(0x8000, &stores)],
        ];
        for code in programs {
            assert_runs_alike(code, |step, sa1| {
                if step % 7 == 0 {
                    sa1.iram[0] = 1;
                }
            });
        }
    }

    /// The products, quotients and sums of the arithmetic unit, its registers written and read by
    /// 8 bits and by 16, in one block and with a data bank that has no registers too.
    #[test]
    fn the_arithmetic_unit_runs_in_compiled_code() {
        #[rustfmt::skip]
        let code = [
            // INC $3010 / LDA $3010 / STA $2250 / REP #$20 / LDA $3010 / STA $2251 / LDX $3011
            0xEE, 0x10, 0x30, 0xAD, 0x10, 0x30, 0x8D, 0x50, 0x22, 0xC2, 0x20,
            0xAD, 0x10, 0x30, 0x8D, 0x51, 0x22, 0xAE, 0x11, 0x30,
            // STX $2253 / STX $2254 / LDA $2306 / ADC $002308 / STA $3012 / SEP #$20
            0x8E, 0x53, 0x22, 0x8E, 0x54, 0x22, 0xAD, 0x06, 0x23, 0x6F, 0x08, 0x23, 0x00, 0x8D, 0x12, 0x30, 0xE2, 0x20,
            // LDA $230B / EOR $230A / STA $002252 / LDY #$05 / STY $2253 / STZ $2254 / LDA $2306
            0xAD, 0x0B, 0x23, 0x4D, 0x0A, 0x23, 0x8F, 0x52, 0x22, 0x00,
            0xA0, 0x05, 0x8C, 0x53, 0x22, 0x9C, 0x54, 0x22, 0xAD, 0x06, 0x23,
            // PHB / LDA #$40 / PHA / PLB / STA $2251 / LDA $2307 / PLB / INC $3012 / JMP $8000
            0x8B, 0xA9, 0x40, 0x48, 0xAB, 0x8D, 0x51, 0x22, 0xAD, 0x07, 0x23, 0xAB, 0xEE, 0x12, 0x30, 0x4C, 0x00, 0x80,
        ];
        let key = BlockKey { pc: 0, m8: true, x8: true, memsel: false };
        let block = decode_sa1_block(key, |a| code.get(a as usize).map(|&value| CodeByte { value, ram: false }));
        assert_eq!((block.insns.len(), block.end), (29, BlockEnd::Control), "through all its registers");
        assert_runs_alike(&[(0x8000, &code)], |step, sa1| {
            // Operands with their high bits set, and other operations.
            if step % 64 == 0 {
                (sa1.iram[0x10], sa1.iram[0x11]) = (step as u8, (step >> 5) as u8);
            }
        });
    }

    /// DMA of every kind, started by writes of 8 bits and of 16, by itself and with the timer's
    /// matches and the interrupts of both in it, in compiled code where it may be.
    #[test]
    fn dma_runs_in_compiled_code() {
        // LDA #$01 / STA $2210 / LDA #$40 / STA $2212 / CLI: the timer matches on every line.
        let start = [0xA9, 0x01, 0x8D, 0x10, 0x22, 0xA9, 0x40, 0x8D, 0x12, 0x22, 0x58];
        #[rustfmt::skip]
        let code = [
            // INC $3010 / LDA $3012 / STA $2230 / REP #$20 / LDA $3014 / STA $2238 / LDA $3010 / STA $2232
            0xEE, 0x10, 0x30, 0xAD, 0x12, 0x30, 0x8D, 0x30, 0x22, 0xC2, 0x20, 0xAD, 0x14, 0x30, 0x8D, 0x38, 0x22,
            0xAD, 0x10, 0x30, 0x8D, 0x32, 0x22,
            // SEP #$20 / STZ $2234 / LDX $3010 / STX $2235 / LDA #$01 / STA $2236 / STZ $2237
            0xE2, 0x20, 0x9C, 0x34, 0x22, 0xAE, 0x10, 0x30, 0x8E, 0x35, 0x22, 0xA9, 0x01, 0x8D, 0x36, 0x22,
            0x9C, 0x37, 0x22,
            // LDA $3014 / STA $002238 / REP #$20 / LDA #$2000 / STA $2234 / LDA #$0140 / STA $2235 /
            // LDA #$0001 / STA $2236
            0xAD, 0x14, 0x30, 0x8F, 0x38, 0x22, 0x00, 0xC2, 0x20, 0xA9, 0x00, 0x20, 0x8D, 0x34, 0x22,
            0xA9, 0x40, 0x01, 0x8D, 0x35, 0x22, 0xA9, 0x01, 0x00, 0x8D, 0x36, 0x22,
            // SEP #$20 / JMP $800B
            0xE2, 0x20, 0x4C, 0x0B, 0x80,
        ];
        let key = BlockKey { pc: 0, m8: true, x8: true, memsel: false };
        let block = decode_sa1_block(key, |a| code.get(a as usize).map(|&value| CodeByte { value, ram: false }));
        assert_eq!((block.insns.len(), block.end), (26, BlockEnd::Control), "through all its registers");
        let main = [&start[..], &code].concat();
        // SEP #$20 / PHA / LDA #$60 / STA $220B / INC $3018 / PLA / RTI
        let irq = [0xE2, 0x20, 0x48, 0xA9, 0x60, 0x8D, 0x0B, 0x22, 0xEE, 0x18, 0x30, 0x68, 0x40];
        // From ROM or open bus, BW-RAM and I-RAM to I-RAM and BW-RAM, two that move nothing,
        // character conversion of type 1, and none.
        let kinds = [0x80, 0x84, 0x81, 0x86, 0x85, 0x83, 0xB0, 0x00];
        assert_runs_alike(&[(0x8000, &main), (0x9000, &irq)], |step, sa1| {
            sa1.r.civ = 0x9000;
            sa1.r.cie = [0, irq::TIMER, irq::DMA, irq::TIMER | irq::DMA][step as usize / 100 % 4];
            sa1.iram[0x11] = if step % 3 == 0 { 0x50 } else { 0x80 };
            sa1.iram[0x12] = kinds[step as usize / 7 % kinds.len()];
            let len = [3u16, 40, 0x155, 0][step as usize / 5 % 4];
            sa1.iram[0x14..0x16].copy_from_slice(&len.to_le_bytes());
        });
        let mut rom = vec![0; 0x10_0000];
        rom[..main.len()].copy_from_slice(&main);
        let mut sa1 = Sa1::new(rom.len(), 262);
        sa1.r.held = false;
        restart(&mut sa1, &mut Rng(1));
        sa1.cpu.p = 0x34;
        (sa1.iram[0x11], sa1.iram[0x12], sa1.iram[0x14], sa1.iram[0x15]) = (0x80, 0x84, 40, 0);
        let (mut engine, mut bwram) = (X64Sa1Jit::new(true, true).unwrap(), [0; 0x4000]);
        sa1.run_compiled(1_000_000, &rom, &mut bwram, &mut engine);
        assert!(bwram[0x100..0x200].iter().any(|&b| b != 0), "DMA moved ROM");
        // The program takes some 500 master cycles, and the timer matches 733 times.
        let s = engine.stats();
        assert!(s.runs < 1000, "compiled code ran {} times", s.runs);
    }

    /// Code in RAM that changes before each run goes to the interpreter in the end, but not the
    /// code in ROM that jumps to it.
    #[test]
    fn code_that_goes_on_in_changed_code_stays_compiled() {
        // JSR $8020 / BRA $8000
        let main = [0x20, 0x20, 0x80, 0x80, 0xFB];
        // INC $3401 / INC $3411 / LDA $3401 / LSR A / BCS to the last / JMP $3400 / JMP $3410
        let jump = [
            0xEE, 0x01, 0x34, 0xEE, 0x11, 0x34, 0xAD, 0x01, 0x34, 0x4A, 0xB0, 0x03, 0x4C, 0x00, 0x34, 0x4C, 0x10, 0x34,
        ];
        // LDA #$00 / STA $3010 / RTS
        let sub = [0xA9, 0x00, 0x8D, 0x10, 0x30, 0x60];
        let mut rom = vec![0; 0x10_0000];
        rom[..main.len()].copy_from_slice(&main);
        rom[0x20..][..jump.len()].copy_from_slice(&jump);
        let mut sa1 = Sa1::new(rom.len(), 262);
        sa1.r.held = false;
        restart(&mut sa1, &mut Rng(1));
        sa1.cpu.p = 0x34;
        for at in [0x400, 0x410] {
            sa1.iram[at..][..sub.len()].copy_from_slice(&sub);
        }
        let mut engine = X64Sa1Jit::new(true, true).unwrap();
        sa1.run_compiled(100_000, &rom, &mut [0; 0x4000], &mut engine);
        let at = |pc| engine.blocks.get(&BlockKey { pc, m8: true, x8: true, memsel: false });
        for pc in [0x3400, 0x3410] {
            assert!(matches!(at(pc), Some(Entry::Interpret(None))), "${pc:04X}: {:?}", at(pc));
        }
        for pc in [0x8000, 0x8003, 0x8020] {
            assert!(matches!(at(pc), Some(Entry::Compiled { .. })), "${pc:04X}: {:?}", at(pc));
        }
    }

    /// Code is compiled once it has run a few times: what runs once stays the interpreter's, and
    /// loops are compiled.
    #[test]
    fn code_that_runs_once_is_not_compiled() {
        // INC $3010 / LDX #$00 / INC $3011 / DEX / BNE to the last INC / INC $3012 / BRA to it
        let main = [0xEE, 0x10, 0x30, 0xA2, 0x00, 0xEE, 0x11, 0x30, 0xCA, 0xD0, 0xFA, 0xEE, 0x12, 0x30, 0x80, 0xFB];
        let mut rom = vec![0; 0x10_0000];
        rom[..main.len()].copy_from_slice(&main);
        for eager in [false, true] {
            let mut sa1 = Sa1::new(rom.len(), 262);
            sa1.r.held = false;
            restart(&mut sa1, &mut Rng(1));
            sa1.cpu.p = 0x34;
            sa1.iram[0x10] = 0;
            let mut engine = X64Sa1Jit::new(true, eager).unwrap();
            sa1.run_compiled(100_000, &rom, &mut [0; 0x4000], &mut engine);
            assert_eq!(sa1.iram[0x10], 1);
            let compiled = |pc| engine.blocks.contains_key(&BlockKey { pc, m8: true, x8: true, memsel: false });
            assert_eq!([0x8000, 0x8005, 0x800B].map(compiled), [eager, true, true], "eager: {eager}");
        }
    }

    /// Code that has only run on from what comes before it is new where a jump leads to it.
    #[test]
    fn new_code_is_the_interpreter_s_up_to_a_jump() {
        // JSR $8020 four times / JSR $8023 / BRA to itself, and INC $3010 / INC $3011 / RTS
        let main = [0x20, 0x20, 0x80].repeat(4).into_iter().chain([0x20, 0x23, 0x80, 0x80, 0xFE]).collect::<Vec<u8>>();
        let mut rom = vec![0; 0x10_0000];
        rom[..main.len()].copy_from_slice(&main);
        rom[0x20..][..7].copy_from_slice(&[0xEE, 0x10, 0x30, 0xEE, 0x11, 0x30, 0x60]);
        for (eager, compiled) in [(false, [false; 2]), (true, [true; 2])] {
            let mut sa1 = Sa1::new(rom.len(), 262);
            sa1.r.held = false;
            restart(&mut sa1, &mut Rng(1));
            sa1.cpu.p = 0x34;
            sa1.iram[0x10..0x12].fill(0);
            let mut engine = X64Sa1Jit::new(true, eager).unwrap();
            sa1.run_compiled(100_000, &rom, &mut [0; 0x4000], &mut engine);
            assert_eq!(sa1.iram[0x10..0x12], [4, 5]);
            let found = |pc| engine.blocks.contains_key(&BlockKey { pc, m8: true, x8: true, memsel: false });
            assert_eq!([0x8020, 0x8023].map(found), compiled, "eager: {eager}");
        }
    }

    /// Returns to code in RAM go on in it without the engine, also after all the code was dropped,
    /// and as it is now, compiled anew only where it changed.
    #[test]
    fn returns_go_on_in_the_code_as_it_is_now() {
        // INC $3010 / BNE to PEA / INC $3401 / PEA $33FF / RTS / PEA $340F / RTS, and in I-RAM
        // LDA #0 / JMP to the second PEA and LDA #0 / JMP $8000
        let main = [0xEE, 0x10, 0x30, 0xD0, 0x03, 0xEE, 0x01, 0x34, 0xF4, 0xFF, 0x33, 0x60, 0xF4, 0x0F, 0x34, 0x60];
        let routines = [(0x400, [0xA9, 0x00, 0x4C, 0x0C, 0x80]), (0x410, [0xA9, 0x00, 0x4C, 0x00, 0x80])];
        let mut rom = vec![0; 0x10_0000];
        rom[..main.len()].copy_from_slice(&main);
        let mut sa1 = Sa1::new(rom.len(), 262);
        sa1.r.held = false;
        restart(&mut sa1, &mut Rng(1));
        sa1.cpu.p = 0x34;
        sa1.iram[0x10] = 0;
        for (at, code) in routines {
            sa1.iram[at..][..5].copy_from_slice(&code);
        }
        let mut engine = X64Sa1Jit::new(true, true).unwrap();
        for half in [100_000, 200_000] {
            sa1.run_compiled(half, &rom, &mut [0; 0x4000], &mut engine);
            engine.flush();
        }
        let (changes, s) = (sa1.iram[0x401].into(), engine.stats());
        assert!((3..16).contains(&changes) && s.self_modified == changes, "{changes} changes, {s:?}");
        // Its polling loops' finder has a run stop at some jumps back, and what it looks into.
        assert!(s.runs < 200_000 / 80 / 4, "compiled code ran {} times", s.runs);
    }

    /// Loops that do not poll, a block move among them, hardly leave compiled code, though the
    /// finder of polling loops looks into them, and the polling loop between them is found.
    #[test]
    fn loops_run_on_without_the_engine() {
        // REP #$30 / LDA #$02FF / LDX #$3000 / LDY #$6000 / MVN $00,$00 / LDX #$0300 / DEX / BNE to
        // it / SEP #$20 / LDA $3000 / BPL to it / STZ $3000 / BRA to $8000
        let code = [
            0xC2, 0x30, 0xA9, 0xFF, 0x02, 0xA2, 0x00, 0x30, 0xA0, 0x00, 0x60, 0x54, 0x00, 0x00, 0xA2, 0x00, 0x03, 0xCA,
            0xD0, 0xFD, 0xE2, 0x20, 0xAD, 0x00, 0x30, 0x10, 0xFB, 0x9C, 0x00, 0x30, 0x80, 0xE0,
        ];
        assert_runs_alike(&[(0x8000, &code)], |step, sa1| {
            if step % 3 == 0 {
                sa1.iram[0] = (step / 3) as u8;
            }
        });
        let mut rom = vec![0; 0x10_0000];
        rom[..code.len()].copy_from_slice(&code);
        let mut sa1 = Sa1::new(rom.len(), 262);
        sa1.r.held = false;
        restart(&mut sa1, &mut Rng(1));
        let mut engine = X64Sa1Jit::new(true, true).unwrap();
        for _ in 0..50 {
            sa1.run_compiled(sa1.r.clock + 40_000, &rom, &mut [0; 0x4000], &mut engine);
            assert!(sa1.cpu.pc >= 0x8014, "waiting for $3000: {:?}", sa1.cpu);
            sa1.iram[0] = 0x80;
        }
        // 50 times 768 jumps back of each of the loops that do not poll.
        let s = engine.stats();
        assert!(s.runs < 500, "compiled code ran {} times", s.runs);
    }

    /// Code that a block goes through with a REP before it is entered with 8-bit A too.
    #[test]
    fn code_runs_in_the_widths_it_is_entered_with() {
        // SEP #$30 / JSR $8020 / JSR $8022 / BRA $8002
        let main = [0xE2, 0x30, 0x20, 0x20, 0x80, 0x20, 0x22, 0x80, 0x80, 0xF8];
        // REP #$20 / LDA #$EAEA, or LDA #$EA / NOP / STA $3010 / SEP #$30 / RTS
        let sub = [0xC2, 0x20, 0xA9, 0xEA, 0xEA, 0x8D, 0x10, 0x30, 0xE2, 0x30, 0x60];
        assert_runs_alike(&[(0x8000, &main), (0x8020, &sub)], |_, _| ());
    }

    /// Running ahead, a jump or call through a pointer to the head of the polling loop is undone,
    /// with the byte on the bus, and for JSR (abs,X) with what it wrote on the stack.
    #[test]
    fn jumps_through_pointers_to_a_polling_loop_are_undone() {
        // Loops at $8010: LDA $3000 / BNE to STZ / JMP $8010 or JML $008010, which leaves $80 or
        // $00 on the bus as the pointer does / STZ $3000 / JMP $9000 or RTS
        let near = [0xAD, 0x00, 0x30, 0xD0, 0x03, 0x4C, 0x10, 0x80, 0x9C, 0x00, 0x30, 0x4C, 0x00, 0x90];
        let far = [0xAD, 0x00, 0x30, 0xD0, 0x04, 0x5C, 0x10, 0x80, 0x00, 0x9C, 0x00, 0x30, 0x4C, 0x00, 0x90];
        let routine = [0xAD, 0x00, 0x30, 0xD0, 0x03, 0x4C, 0x10, 0x80, 0x9C, 0x00, 0x30, 0x60];
        // REP #$10 / LDX #$0000 / LDA #$55 / PHA / PHA / PLA / PLA / LDA #$00 / NOP, then the jump
        // or call / JMP $9000
        let main = |op: u8| {
            let start = [0xC2, 0x10, 0xA2, 0x00, 0x00, 0xA9, 0x55, 0x48, 0x48, 0x68, 0x68, 0xA9, 0x00, 0xEA];
            [&start[..], &[op, 0x00, 0x81, 0x4C, 0x00, 0x90]].concat()
        };
        let programs = [(0x6C, &near[..]), (0x7C, &near), (0xDC, &far), (0xFC, &routine)];
        for (op, wait) in programs {
            let code: [(usize, &[u8]); 4] =
                [(0x8000, &[0x4C, 0x00, 0x90]), (0x8010, wait), (0x8100, &[0x10, 0x80, 0x00]), (0x9000, &main(op))];
            assert_runs_alike(&code, |step, sa1| {
                if step % 7 == 0 {
                    sa1.iram[0] = 1;
                }
            });
        }
    }

    /// The SA-1 run by the interpreter and with compiled code, from the same state, in steps
    /// of a few hundred master cycles, catching up or running ahead: they stay alike.
    #[test]
    fn compiled_code_runs_the_sa1_as_the_interpreter() {
        let ops = opcodes();
        let (mut runs, mut compiled) = (0, 0);
        for seed in 1..=32u64 {
            let rng = &mut Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            // Code in ROM at $00:8000, routines in I-RAM at $00:3400 and in BW-RAM at $00:6400
            // (with BMAP 0, else data).
            let calls = [0x3400, 0x6400];
            let mut rom: Vec<u8> = (0..0x10_0000).map(|_| rng.byte()).collect();
            let code = program(rng, &ops, 0x00_8000, 0x2000, &calls, &[0x4C, 0x00, 0x80]);
            rom[..code.len()].copy_from_slice(&code);
            let mut a = Sa1::new(rom.len(), 262);
            a.iram.iter_mut().for_each(|b| *b = rng.byte());
            let code = program(rng, &ops, 0x00_3400, 0x1C0, &calls, &[0x60]);
            a.iram[0x400..0x400 + code.len()].copy_from_slice(&code);
            let mut bwram: Vec<u8> = (0..0x4000).map(|_| rng.byte()).collect();
            let code = program(rng, &ops, 0x00_6400, 0x1C0, &calls, &[0x60]);
            bwram[0x400..0x400 + code.len()].copy_from_slice(&code);
            a.r.held = false;
            restart(&mut a, rng);
            let mut b = a.clone();
            let mut bw_b = bwram.clone();
            // Half of them have their code compiled once it has run a few times, as games do.
            let mut engine = X64Sa1Jit::new(true, seed % 2 == 0).unwrap();
            let mut target = 0;
            for step in 0..2000 {
                if step % 100 == 0 {
                    engine.frame();
                }
                // Gone astray (in emulation mode, stopped, or out of the code): from the
                // start again, both alike.
                let pc = a.cpu.pc24();
                let astray = a.cpu.e || a.cpu.stopped || a.cpu.waiting;
                if astray
                    || !(0x8000..0xA003).contains(&pc)
                        && !(0x3400..0x35C1).contains(&pc)
                        && !(0x6400..0x65C1).contains(&pc)
                {
                    restart(&mut a, rng);
                    (b.cpu, b.r) = (a.cpu.clone(), a.r.clone());
                }
                target = target.max(a.r.clock) + u64::from(rng.below(600)) + 1;
                if rng.below(4) == 0 {
                    a.run_ahead(target, &rom, &mut bwram, None);
                    b.run_ahead(target, &rom, &mut bw_b, Some(&mut engine));
                } else {
                    a.run_until(target, &rom, &mut bwram);
                    b.run_compiled(target, &rom, &mut bw_b, &mut engine);
                }
                assert!(
                    a == b && bwram == bw_b,
                    "seed {seed}, step {step} to master cycle {target}:\n  interpreter: {:?} at {}\n  compiled:    {:?} at {}{}{}",
                    a.cpu,
                    a.r.clock,
                    b.cpu,
                    b.r.clock,
                    if a.iram != b.iram { "; I-RAM differs" } else { "" },
                    if bwram != bw_b { "; BW-RAM differs" } else { "" },
                );
            }
            let s = engine.stats();
            (runs, compiled) = (runs + s.runs, compiled + s.blocks_compiled);
        }
        assert!(runs > 10_000 && compiled > 1000, "compiled code ran {runs} times, of {compiled} blocks");
    }
}
