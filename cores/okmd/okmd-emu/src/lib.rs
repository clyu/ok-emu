//! OK-MD as the machine that ok-emu's shared code runs ([`machine`]): [`Emulator`] owns a console
//! and the engine that runs its processors, powers it on again with its cartridge, and adds a
//! debugger ([`debug`]), the reading, writing, searching and watching of its memories ([`memory`]) and
//! cheats ([`cheat`]). While breakpoints or a trace are on, frames run an instruction at a time in
//! the interpreter; otherwise on the engine at full speed.

pub mod cheat;
pub mod debug;
pub mod engine;
pub mod machine;
pub mod memory;
pub mod movie;
pub mod session;
pub mod views;
pub mod work;

use okmd_core::cart::{Cartridge, Region};
use okmd_core::io::Pad;
use okmd_core::m68k::State;
use okmd_core::patch::RomPatch;
use okmd_core::system::MegaDrive;
use serde::Serialize;
use thiserror::Error;

pub use cheat::{Cheat, CheatEffect};
pub use debug::{BreakInfo, BreakKind, Breakpoint, Debugger};
pub use engine::{Engine, EngineKind};
pub use machine::Stop;
pub use memory::{MemSearch, MemSpace, Space, Watch};
pub use ok_debug::{Candidate, Filter, ValueType};
pub use ok_run::{DisplayInfo, Held, MovieMode, MovieStatus, Outcome};
pub use okmd_jit::{BlockInfo, Dispatched, JitStats};
pub use session::{Session, SessionExt, Until};

/// What goes wrong.
#[derive(Debug, Error)]
pub enum EmuError {
    #[error(transparent)]
    State(#[from] okmd_core::savestate::SaveStateError),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "stop", rename_all = "snake_case")]
pub enum RunOutcome {
    /// A frame's picture is done.
    Frame,
    /// The instructions asked for ran, or the 68000 has none to run ([`Emulator::step`]).
    Stepped,
    /// A breakpoint stopped it: before the instruction at an exec breakpoint, after the one
    /// that made the access of a read or write breakpoint.
    Break(BreakInfo),
    /// What a run-until asked for happened.
    Reached,
    /// The movie being played has no more frames; nothing ran and execution paused. Input
    /// comes from the controllers again.
    MovieEnd,
}

impl From<Outcome<Stop>> for RunOutcome {
    fn from(out: Outcome<Stop>) -> Self {
        match out {
            Outcome::Frame => RunOutcome::Frame,
            Outcome::Stopped(Stop::Break(b)) => RunOutcome::Break(b),
            Outcome::MovieEnd => RunOutcome::MovieEnd,
        }
    }
}

/// How to build a console, besides its cartridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Config {
    pub engine: EngineKind,
    /// The console's region; by default one that the cartridge's header names.
    pub region: Option<Region>,
    /// The controllers in ports 1 and 2.
    pub pads: [Pad; 2],
}

/// A console with its engine.
#[derive(Debug)]
pub struct Emulator {
    pub md: MegaDrive,
    engine: Engine,
    pub debugger: Debugger,
    pub search: Option<MemSearch>,
    watches: Vec<Watch>,
    cheats: Vec<Cheat>,
    next_id: u32,
    /// What a power cycle builds the console from again.
    cart: Cartridge,
    /// The console's count of frames when the last one ended for whoever runs it. It is ahead by
    /// one where a breakpoint stopped between the end of a picture and the instruction with which
    /// the frame ends.
    frame: u64,
    frames_run: u64,
    /// What the 68000's cycles since the emulator was built exceed its clock by, wrapping: power
    /// cycles and state loads set the clock back.
    cycles_offset: u64,
}

impl Emulator {
    pub fn new(cart: Cartridge, config: Config) -> Result<Self, EmuError> {
        let md = MegaDrive::new(&cart, config.region, config.pads)?;
        Ok(Self {
            engine: Engine::new(config.engine),
            md,
            debugger: Debugger::default(),
            search: None,
            watches: Vec::new(),
            cheats: Vec::new(),
            next_id: 0,
            cart,
            frame: 0,
            frames_run: 0,
            cycles_offset: 0,
        })
    }

    pub fn cartridge(&self) -> &Cartridge {
        &self.cart
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The 68000's cycles since the emulator was built, which power cycles and state loads do not
    /// set back, unlike the console's clock.
    pub fn cycles_run(&self) -> u64 {
        self.cycles_offset.wrapping_add(self.md.bus.clock)
    }

    /// Frames finished since the emulator was built, which power cycles and state loads do not
    /// set back, unlike the console's count (`md.bus.vdp.frames`).
    pub fn frames_run(&self) -> u64 {
        self.frames_run
    }

    /// Run `change`, which sets the console's counts to other values.
    fn keep_run<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
        let cycles = self.cycles_run();
        let out = change(self);
        self.cycles_offset = cycles.wrapping_sub(self.md.bus.clock);
        self.frame = self.md.bus.vdp.frames;
        out
    }

    /// Whether a frame ended, which then counts.
    fn end_frame(&mut self) -> bool {
        let frames = self.md.bus.vdp.frames;
        let ended = frames - self.frame;
        self.frames_run += ended;
        self.frame = frames;
        ended != 0
    }

    /// Switch engines (compiled code is dropped).
    pub fn set_engine(&mut self, kind: EngineKind) {
        self.engine = Engine::new(kind);
    }

    /// Drop the JIT's compiled code.
    pub fn flush_code(&mut self) {
        self.engine.flush();
    }

    /// What the JIT does with the code at `pc`: `None` with the interpreter, or if the first
    /// instruction there is the interpreter's.
    pub fn jit_block_info(&self, pc: u32) -> Option<BlockInfo> {
        match &self.engine {
            Engine::Jit(jit) => jit.block_info(&self.md, pc),
            Engine::Interp => None,
        }
    }

    /// Run until the picture of a frame is done, or a breakpoint stops it.
    pub fn run_frame(&mut self) -> RunOutcome {
        self.apply_freezes();
        if self.debugger.active() || self.md.bus.vdp.frames != self.frame {
            return self.run_debug(None);
        }
        self.engine.run_frame(&mut self.md);
        self.end_frame();
        RunOutcome::Frame
    }

    /// Run `n` instructions in the interpreter (breakpoints stop them), fewer if a frame ends while
    /// the 68000 waits for an interrupt or is halted.
    pub fn step(&mut self, n: u64) -> RunOutcome {
        self.run_debug(Some(n))
    }

    /// Run until the next instruction is at `addr`, a breakpoint stops it, or `max_frames` frames
    /// have passed.
    pub fn run_to(&mut self, addr: u32, max_frames: u64) -> RunOutcome {
        let id = self.debugger.add(BreakKind::Exec, addr, addr, None).expect("a valid breakpoint");
        let mut out = RunOutcome::Frame;
        for _ in 0..max_frames.max(1) {
            out = self.run_debug(None);
            if out != RunOutcome::Frame {
                break;
            }
        }
        self.debugger.remove(id);
        self.debugger.forget_resume();
        out
    }

    /// Run an instruction at a time, checking breakpoints, up to the end of the frame or for
    /// `steps` instructions.
    fn run_debug(&mut self, steps: Option<u64>) -> RunOutcome {
        let mut done = 0;
        loop {
            // It has none to run after taking an interrupt, or while the 68000 waits for one.
            if self.md.prepare() {
                if let Some(b) = self.debugger.check_exec(&self.md) {
                    return RunOutcome::Break(b);
                }
                self.debugger.record(&self.md);
                self.md.cpu.step(&mut self.md.bus);
                done += 1;
            }
            // Before a breakpoint is seen: where it stops, the frame has ended all the same.
            let frame = self.md.bus.vdp.frames != self.frame;
            let hits = self.md.bus.take_watch_hits();
            if !hits.is_empty()
                && let Some(b) = self.debugger.check_accesses(&self.md, &hits)
            {
                return RunOutcome::Break(b);
            }
            if frame {
                self.md.bus.end_frame();
                self.end_frame();
                if steps.is_none() {
                    return RunOutcome::Frame;
                }
                if self.md.cpu.regs.state != State::Running {
                    // It may wait forever.
                    return RunOutcome::Stepped;
                }
            }
            if steps.is_some_and(|n| done >= n) {
                return RunOutcome::Stepped;
            }
        }
    }

    /// Trace the last `capacity` instructions (0: none).
    pub fn set_trace(&mut self, capacity: usize) {
        self.debugger.set_trace(capacity);
    }

    /// Add a breakpoint on the addresses `start` to `end`.
    pub fn add_breakpoint(
        &mut self,
        kind: BreakKind,
        start: u32,
        end: u32,
        condition: Option<&str>,
    ) -> Result<u32, EmuError> {
        let id = self.debugger.add(kind, start, end, condition).map_err(EmuError::Invalid)?;
        self.sync_watch()?;
        Ok(id)
    }

    pub fn remove_breakpoint(&mut self, id: u32) -> Result<bool, EmuError> {
        let removed = self.debugger.remove(id);
        self.sync_watch()?;
        Ok(removed)
    }

    pub fn set_breakpoint_enabled(&mut self, id: u32, enabled: bool) -> Result<bool, EmuError> {
        let found = self.debugger.set_enabled(id, enabled);
        self.sync_watch()?;
        Ok(found)
    }

    /// Have the bus watch what the read and write breakpoints need.
    fn sync_watch(&mut self) -> Result<(), EmuError> {
        Ok(self.md.bus.set_watch(self.debugger.bus_watch())?)
    }

    /// Have the 68000 go on at `pc`, an even address.
    pub fn set_pc(&mut self, pc: u32) {
        let words = [0, 2].map(|i| self.md.bus.peek16((pc + i) & 0xFF_FFFE));
        let regs = &mut self.md.cpu.regs;
        regs.pc = pc;
        // It has prefetched these.
        [regs.ir, regs.irc] = words;
        self.debugger.forget_resume();
    }

    // ------------------------------------------------------------------ memory

    /// Check that `len` bytes from `addr` lie in `space`.
    fn check_range(&self, space: MemSpace, addr: u32, len: usize) -> Result<(), EmuError> {
        let size = space.size(&self.md);
        if addr as usize + len > size {
            return Err(EmuError::Invalid(format!("the range exceeds the {size}-byte {space:?} space")));
        }
        Ok(())
    }

    /// Read memory; the VDP's as it is at the 68000's moment.
    pub fn read_memory(&mut self, space: MemSpace, addr: u32, len: usize) -> Result<Vec<u8>, EmuError> {
        self.check_range(space, addr, len)?;
        self.md.bus.catch_up_vdp();
        Ok((0..len).map(|i| memory::peek(&self.md, space, addr as usize + i)).collect())
    }

    /// Write memory; the VDP's at the 68000's moment.
    pub fn write_memory(&mut self, space: MemSpace, addr: u32, data: &[u8]) -> Result<(), EmuError> {
        self.check_range(space, addr, data.len())?;
        self.md.bus.catch_up_vdp();
        if memory::poke(&mut self.md, space, addr as usize, data) {
            // The copies of patched pages take the change too.
            self.sync_cheats()?;
        }
        Ok(())
    }

    /// Start a search of the values of type `ty` in `space`, over `range` or the space's
    /// usual one ([`memory::search_ranges`]); how many candidates it has.
    pub fn search_start(&mut self, space: MemSpace, ty: ValueType, range: Option<(u32, u32)>) -> usize {
        self.md.bus.catch_up_vdp();
        let ranges = range.map_or_else(|| memory::search_ranges(&self.md, space), |r| vec![r]);
        let s = MemSearch::start(space, &Space(&self.md, space), ty, &ranges);
        let n = s.count();
        self.search = Some(s);
        n
    }

    pub fn search_filter(&mut self, filter: Filter) -> Result<usize, EmuError> {
        self.md.bus.catch_up_vdp();
        let s = self.search.as_mut().ok_or_else(|| EmuError::Invalid("no search in progress".into()))?;
        s.filter(&Space(&self.md, s.space), filter);
        Ok(s.count())
    }

    /// Up to `limit` candidates of the search, with their values now and at the last step.
    pub fn search_results(&mut self, limit: usize) -> Vec<Candidate> {
        self.md.bus.catch_up_vdp();
        self.search.as_ref().map_or_else(Vec::new, |s| s.results(&Space(&self.md, s.space), limit))
    }

    /// Watch a value; with `freeze`, write it there before every frame.
    pub fn add_watch(&mut self, label: &str, space: MemSpace, addr: u32, ty: ValueType, freeze: Option<i64>) -> u32 {
        self.next_id += 1;
        self.watches.push(Watch { id: self.next_id, label: label.into(), space, addr, ty, freeze });
        self.next_id
    }

    pub fn remove_watch(&mut self, id: u32) -> bool {
        let n = self.watches.len();
        self.watches.retain(|w| w.id != id);
        n != self.watches.len()
    }

    pub fn watch_count(&self) -> usize {
        self.watches.len()
    }

    /// The watches with their values now.
    pub fn watches(&mut self) -> Vec<(Watch, i64)> {
        self.md.bus.catch_up_vdp();
        self.watches.iter().map(|w| (w.clone(), w.ty.read(&Space(&self.md, w.space), w.addr as usize))).collect()
    }

    /// Write the frozen values again (of watches and cheats); before every frame.
    fn apply_freezes(&mut self) {
        for cheat in self.cheats.iter().filter(|c| c.enabled) {
            let CheatEffect::Freeze(code) = cheat.effect else { continue };
            let bytes = code.value.to_be_bytes();
            let bytes = if code.word { &bytes[..] } else { &bytes[1..] };
            let held = |bus: &okmd_core::bus::Bus| {
                (0..bytes.len() as u32).fold(0, |v, i| v << 8 | u16::from(bus.peek(code.addr + i).unwrap_or(0)))
            };
            if code.compare.is_some_and(|compare| compare != held(&self.md.bus)) {
                continue;
            }
            for (i, &b) in bytes.iter().enumerate() {
                self.md.bus.poke(code.addr + i as u32, b);
            }
        }
        for w in &self.watches {
            if let Some(v) = w.freeze {
                let bytes = w.ty.encode(&Space(&self.md, w.space), v);
                let end = w.space.size(&self.md).saturating_sub(w.addr as usize).min(bytes.len());
                memory::poke(&mut self.md, w.space, w.addr as usize, &bytes[..end]);
            }
        }
    }

    // ------------------------------------------------------------------ cheats

    /// Add and enable a cheat (see [`cheat::parse_code`]).
    pub fn add_cheat(&mut self, code: &str, description: &str) -> Result<u32, EmuError> {
        let bus = &self.md.bus;
        let effect = CheatEffect::of(code, |a| bus.rom_offset(a).is_some()).map_err(EmuError::Invalid)?;
        if let CheatEffect::Freeze(c) = effect
            && bus.peek(c.addr).is_none_or(|_| (0xA1_0000..0xE0_0000).contains(&c.addr))
        {
            return Err(EmuError::Invalid(format!("there is no memory at ${:06X} to change", c.addr)));
        }
        self.next_id += 1;
        self.cheats.push(Cheat {
            id: self.next_id,
            code: code.trim().to_ascii_uppercase(),
            effect,
            enabled: true,
            description: description.into(),
        });
        if let Err(e) = self.sync_cheats() {
            self.cheats.pop();
            self.sync_cheats()?;
            return Err(e);
        }
        Ok(self.next_id)
    }

    pub fn remove_cheat(&mut self, id: u32) -> Result<bool, EmuError> {
        let n = self.cheats.len();
        self.cheats.retain(|c| c.id != id);
        self.sync_cheats()?;
        Ok(n != self.cheats.len())
    }

    pub fn set_cheat_enabled(&mut self, id: u32, enabled: bool) -> Result<bool, EmuError> {
        let found = self.cheats.iter_mut().find(|c| c.id == id).map(|c| c.enabled = enabled).is_some();
        self.sync_cheats()?;
        Ok(found)
    }

    pub fn cheats(&self) -> &[Cheat] {
        &self.cheats
    }

    /// Replace the cheat list (e.g. one saved with the ROM); their ids are given again.
    pub fn set_cheats(&mut self, cheats: Vec<Cheat>) -> Result<(), EmuError> {
        self.cheats = cheats;
        for c in &mut self.cheats {
            self.next_id += 1;
            c.id = self.next_id;
        }
        self.sync_cheats()
    }

    /// Show the enabled cheats' words in ROM.
    fn sync_cheats(&mut self) -> Result<(), EmuError> {
        let patches: Vec<RomPatch> =
            self.cheats.iter().filter(|c| c.enabled).filter_map(|c| c.effect.rom_patch()).collect();
        self.md.bus.set_rom_patches(&patches)?;
        self.engine.flush();
        Ok(())
    }

    // ------------------------------------------------------------------ the console

    /// Press the reset button.
    pub fn reset(&mut self) {
        self.md.reset();
        self.debugger.forget_resume();
    }

    /// Switch the console off and on: everything starts over but what the battery keeps.
    pub fn power_cycle(&mut self) -> Result<(), EmuError> {
        self.keep_run(|emu| emu.md.power_cycle(&emu.cart))?;
        self.debugger.forget_resume();
        self.sync_watch()?;
        // This drops the code compiled for the old console, too.
        self.sync_cheats()
    }

    pub fn save_state(&self) -> Vec<u8> {
        self.md.save_state()
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        self.keep_run(|emu| emu.md.load_state(data))?;
        self.debugger.forget_resume();
        Ok(())
    }

    /// What a battery keeps: the bytes of the SRAM from its first address to its last.
    pub fn battery(&self) -> Vec<u8> {
        if self.has_battery() { self.md.bus.board.sram_bytes.clone() } else { Vec::new() }
    }

    fn has_battery(&self) -> bool {
        self.cart.header.sram.is_some_and(|s| s.battery)
    }

    /// Restore what a battery keeps, as far as `data` fits it.
    pub fn load_battery(&mut self, data: &[u8]) {
        if self.has_battery() {
            let sram = &mut self.md.bus.board.sram_bytes;
            let n = sram.len().min(data.len());
            sram[..n].copy_from_slice(&data[..n]);
        }
    }
}
