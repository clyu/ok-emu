//! Emulator facade: engine selection, debugger, memory search/watch/modify, cheats.
//!
//! [`Emulator`] owns a console and its CPU engine and adds the tools a frontend (window, MCP
//! server, CLI) needs. When breakpoints or tracing are active, execution switches to an
//! instruction-by-instruction interpreter loop; otherwise frames run on the selected engine
//! at full speed.
//!
//! It is the machine that ok-emu's shared code runs ([`machine`]): a [`Session`] of it is
//! `ok_run`'s, to which [`SessionExt`] adds what only this console has.

pub mod cheat;
pub mod debug;
pub mod engine;
pub mod machine;
pub mod memory;
pub mod movie;
pub mod session;
pub mod views;
pub mod work;

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::cpu::disasm::Decoded;
use okfc_core::palette::{self, PaletteParams};
use okfc_core::system::RomPatch;
use serde::Serialize;
use thiserror::Error;

pub use cheat::{Cheat, CheatEffect};
pub use debug::{BreakInfo, BreakKind, Breakpoint, Debugger};
pub use engine::{Engine, EngineKind};
pub use machine::{NesShared, Stop};
pub use memory::{MemSearch, MemSpace, Space, Watch};
pub use ok_debug::{Filter, ValueType};
pub use ok_run::{DisplayInfo, Held, MovieMode, MovieStatus, Outcome, Playback};
pub use okfc_jit::{BlockInfo, JitStats};
pub use session::{Session, SessionExt, Until};

/// Facade errors.
#[derive(Debug, Error)]
pub enum EmuError {
    #[error(transparent)]
    Nes(#[from] okfc_core::NesError),
    #[error(transparent)]
    Jit(#[from] okfc_jit::JitError),
    #[error(transparent)]
    State(#[from] okfc_core::savestate::SaveStateError),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// How a run request ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "stop", rename_all = "snake_case")]
pub enum RunOutcome {
    /// A frame completed.
    Frame,
    /// The requested number of instructions ran.
    Stepped,
    /// A breakpoint fired (execution stopped after the instruction that hit a read/write
    /// breakpoint, or before the instruction at an exec breakpoint).
    Break(BreakInfo),
    /// The CPU executed a JAM opcode.
    Jammed,
    /// The target of a run-until request was reached.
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
            Outcome::Stopped(Stop::Jammed) => RunOutcome::Jammed,
            Outcome::MovieEnd => RunOutcome::MovieEnd,
        }
    }
}

/// One disassembled instruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DisasmLine {
    pub addr: u16,
    pub bytes: Vec<u8>,
    pub text: String,
    pub official: bool,
}

/// A console plus engine, debugger, search, watches and cheats.
#[derive(Debug)]
pub struct Emulator {
    pub nes: Nes,
    engine: Engine,
    pub debugger: Debugger,
    pub search: Option<MemSearch>,
    watches: Vec<Watch>,
    cheats: Vec<Cheat>,
    next_id: u32,
    palette: Vec<[u8; 3]>,
    /// What the CPU cycles and frames emulated since the emulator was built exceed the
    /// console's counts of them by, wrapping: power cycles set the counts back to 0, state
    /// loads to the state's.
    run_offsets: [u64; 2],
}

impl Emulator {
    pub fn new(cart: &Cartridge, engine: EngineKind) -> Result<Self, EmuError> {
        let mut nes = Nes::new(cart)?;
        nes.bus.arena.prepare()?;
        Ok(Self {
            nes,
            engine: Engine::new(engine)?,
            debugger: Debugger::default(),
            search: None,
            watches: Vec::new(),
            cheats: Vec::new(),
            next_id: 0,
            palette: palette::generate(&PaletteParams::default()),
            run_offsets: [0; 2],
        })
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// CPU cycles emulated since the emulator was built, which power cycles and state loads
    /// do not set back, unlike the console's clock (`nes.cycles()`).
    pub fn cycles_run(&self) -> u64 {
        self.run()[0]
    }

    /// Frames finished since the emulator was built, which power cycles and state loads do
    /// not set back, unlike the console's count (`nes.frame_count()`).
    pub fn frames_run(&self) -> u64 {
        self.run()[1]
    }

    /// The CPU cycles and frames emulated since the emulator was built.
    fn run(&self) -> [u64; 2] {
        let counts = self.counts();
        std::array::from_fn(|i| self.run_offsets[i].wrapping_add(counts[i]))
    }

    /// The console's CPU cycles and frames.
    fn counts(&self) -> [u64; 2] {
        [self.nes.cycles(), self.nes.frame_count()]
    }

    /// Run `change`, which sets the console's counts to other values, with
    /// [`Self::cycles_run`] and [`Self::frames_run`] staying where they were.
    fn keep_run<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
        let before = self.run();
        let out = change(self);
        let counts = self.counts();
        self.run_offsets = std::array::from_fn(|i| before[i].wrapping_sub(counts[i]));
        out
    }

    /// Discard compiled code.
    pub fn flush_code(&mut self) {
        self.engine.flush();
    }

    /// What the JIT knows about the code at `pc` (`None` with the interpreter or for code
    /// that is not compilable).
    pub fn jit_block_info(&self, pc: u16) -> Option<BlockInfo> {
        match &self.engine {
            Engine::Jit(jit) => jit.block_info(&self.nes, pc),
            Engine::Interp => None,
        }
    }

    /// Switch engines (compiled code is discarded).
    pub fn set_engine(&mut self, kind: EngineKind) -> Result<(), EmuError> {
        self.engine = Engine::new(kind)?;
        Ok(())
    }

    // ------------------------------------------------------------------ running

    /// Run one frame (or until a breakpoint).
    pub fn run_frame(&mut self) -> RunOutcome {
        self.apply_freezes();
        if self.debugger.active() {
            return self.run_debug(None);
        }
        self.engine.run_frame(&mut self.nes);
        if self.nes.cpu.jammed { RunOutcome::Jammed } else { RunOutcome::Frame }
    }

    /// Execute `n` instructions with the interpreter (breakpoints apply).
    pub fn step(&mut self, n: u64) -> RunOutcome {
        self.run_debug(Some(n))
    }

    /// Run until the PC reaches `addr`, a breakpoint fires, or `max_frames` frames pass.
    pub fn run_to(&mut self, addr: u16, max_frames: u64) -> RunOutcome {
        let id = self.debugger.add(BreakKind::Exec, addr, addr, None).expect("valid breakpoint");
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

    fn run_debug(&mut self, limit: Option<u64>) -> RunOutcome {
        self.nes.bus.frame_done = false;
        let mut done = 0u64;
        loop {
            if let Some(b) = self.debugger.check_exec(&self.nes) {
                return RunOutcome::Break(b);
            }
            if self.debugger.tracing() {
                let line = self.nes.trace_line();
                self.debugger.record(line);
            }
            self.nes.step();
            done += 1;
            if let Some(hit) = self.nes.bus.watch.as_mut().and_then(|w| w.hit.take())
                && let Some(b) = self.debugger.check_access(&self.nes, hit)
            {
                return RunOutcome::Break(b);
            }
            if self.nes.cpu.jammed {
                return RunOutcome::Jammed;
            }
            match limit {
                Some(n) if done >= n => return RunOutcome::Stepped,
                None if self.nes.bus.frame_done => return RunOutcome::Frame,
                _ => {}
            }
        }
    }

    pub fn reset(&mut self) {
        self.nes.reset();
    }

    pub fn power_cycle(&mut self) {
        self.keep_run(|emu| emu.nes.power_on());
    }

    pub fn save_state(&self) -> Vec<u8> {
        self.nes.save_state()
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        self.keep_run(|emu| emu.nes.load_state(data))?;
        self.engine.flush();
        Ok(())
    }

    // ------------------------------------------------------------------ breakpoints

    pub fn add_breakpoint(
        &mut self,
        kind: BreakKind,
        start: u16,
        end: u16,
        condition: Option<&str>,
    ) -> Result<u32, EmuError> {
        let id = self.debugger.add(kind, start, end, condition).map_err(EmuError::Invalid)?;
        self.sync_watch();
        Ok(id)
    }

    pub fn remove_breakpoint(&mut self, id: u32) -> bool {
        let removed = self.debugger.remove(id);
        self.sync_watch();
        removed
    }

    fn sync_watch(&mut self) {
        let watch = self.debugger.bus_watch();
        self.nes.set_watch(watch);
    }

    // ------------------------------------------------------------------ memory

    /// Have the PPU and the board's counters, which run lazily behind the CPU, catch up with it
    /// ([`okfc_core::system::SysBus::catch_up`]), so that memory reads as it is at the CPU's
    /// moment, and writes land there rather than in the PPU's past. Reads, writes, searches,
    /// watches and freezes do so first.
    fn catch_up(&mut self) {
        self.nes.bus.catch_up();
    }

    /// Read memory as it is at the CPU's moment ([`Self::catch_up`]).
    pub fn read_memory(&mut self, space: MemSpace, addr: u32, len: usize) -> Result<Vec<u8>, EmuError> {
        let size = space.size(&self.nes);
        if addr as usize + len > size {
            return Err(EmuError::Invalid(format!("range exceeds the {size}-byte {space:?} space")));
        }
        self.catch_up();
        Ok((0..len).map(|i| memory::peek(&self.nes, space, addr as usize + i)).collect())
    }

    /// Write memory at the CPU's moment ([`Self::catch_up`]).
    pub fn write_memory(&mut self, space: MemSpace, addr: u32, data: &[u8]) -> Result<(), EmuError> {
        let size = space.size(&self.nes);
        if addr as usize + data.len() > size {
            return Err(EmuError::Invalid(format!("range exceeds the {size}-byte {space:?} space")));
        }
        self.catch_up();
        let mut code_changed = false;
        for (i, &b) in data.iter().enumerate() {
            code_changed |= memory::poke(&mut self.nes, space, addr as usize + i, b);
        }
        if code_changed {
            self.engine.flush();
        }
        Ok(())
    }

    pub fn disassemble(&self, mut addr: u16, count: usize) -> Vec<DisasmLine> {
        (0..count)
            .map(|_| {
                let d = Decoded::decode(addr, |a| self.nes.bus.peek(a));
                let line = DisasmLine {
                    addr,
                    bytes: d.bytes[..usize::from(d.size())].to_vec(),
                    text: d.text(),
                    official: d.info.official,
                };
                addr = addr.wrapping_add(u16::from(d.size()));
                line
            })
            .collect()
    }

    // ------------------------------------------------------------------ search & watch

    pub fn search_start(&mut self, space: MemSpace, ty: ValueType, range: Option<(u32, u32)>) -> usize {
        self.catch_up();
        let ranges = range.map_or_else(|| memory::search_ranges(&self.nes, space), |r| vec![r]);
        let s = MemSearch::start(space, &Space(&self.nes, space), ty, &ranges);
        let n = s.count();
        self.search = Some(s);
        n
    }

    pub fn search_filter(&mut self, filter: Filter) -> Result<usize, EmuError> {
        self.catch_up();
        let s = self.search.as_mut().ok_or_else(|| EmuError::Invalid("no search in progress".into()))?;
        s.filter(&Space(&self.nes, s.space), filter);
        Ok(s.count())
    }

    /// Up to `limit` candidates of the search in progress, with their current and baseline
    /// values.
    pub fn search_results(&mut self, limit: usize) -> Vec<ok_debug::Candidate> {
        self.catch_up();
        self.search.as_ref().map_or_else(Vec::new, |s| s.results(&Space(&self.nes, s.space), limit))
    }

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

    /// Watches with their current values.
    pub fn watches(&mut self) -> Vec<(Watch, i64)> {
        self.catch_up();
        self.watches.iter().map(|w| (w.clone(), w.ty.read(&Space(&self.nes, w.space), w.addr as usize))).collect()
    }

    // ------------------------------------------------------------------ cheats

    /// Add a cheat code (Game Genie, `AAAA:VV` or `AAAA:CC:VV`).
    pub fn add_cheat(&mut self, code: &str, description: &str) -> Result<u32, EmuError> {
        let effect = cheat::parse_code(code).map_err(EmuError::Invalid)?;
        self.next_id += 1;
        self.cheats.push(Cheat {
            id: self.next_id,
            code: code.trim().to_ascii_uppercase(),
            effect,
            enabled: true,
            description: description.into(),
        });
        self.sync_cheats()?;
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

    /// Replace the cheat list (e.g. loaded from disk); ids are reassigned.
    pub fn set_cheats(&mut self, cheats: Vec<Cheat>) -> Result<(), EmuError> {
        self.cheats = cheats;
        for c in &mut self.cheats {
            self.next_id += 1;
            c.id = self.next_id;
        }
        self.sync_cheats()
    }

    fn sync_cheats(&mut self) -> Result<(), EmuError> {
        let patches: Vec<RomPatch> = self
            .cheats
            .iter()
            .filter(|c| c.enabled)
            .filter_map(|c| match c.effect {
                CheatEffect::RomPatch { addr, value, compare } => Some(RomPatch { addr, value, compare }),
                CheatEffect::Freeze { .. } => None,
            })
            .collect();
        self.nes.set_rom_patches(patches)?;
        Ok(())
    }

    /// Write the frozen values again (of cheats and watches), at the CPU's moment
    /// ([`Self::catch_up`]); before every frame.
    fn apply_freezes(&mut self) {
        let frozen = |c: &Cheat| c.enabled && matches!(c.effect, CheatEffect::Freeze { .. });
        if !self.cheats.iter().any(frozen) && self.watches.iter().all(|w| w.freeze.is_none()) {
            // What runs behind the CPU then catches up only where the game has it.
            return;
        }
        self.catch_up();
        for c in self.cheats.iter().filter(|c| c.enabled) {
            if let CheatEffect::Freeze { addr, value, compare } = c.effect
                && compare.is_none_or(|cmp| self.nes.bus.peek(addr) == cmp)
            {
                self.nes.bus.arena.poke(addr, value);
            }
        }
        for w in &self.watches {
            if let Some(v) = w.freeze {
                for (i, b) in w.ty.encode(&Space(&self.nes, w.space), v).into_iter().enumerate() {
                    memory::poke(&mut self.nes, w.space, w.addr as usize + i, b);
                }
            }
        }
    }

    // ------------------------------------------------------------------ output

    pub fn palette(&self) -> &[[u8; 3]] {
        &self.palette
    }
}
