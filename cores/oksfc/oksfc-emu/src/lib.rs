//! OK-SFC as the machine that ok-emu's shared code runs ([`machine`]): [`Emulator`] owns a
//! console and the engine that runs its S-CPU, powers it on again with its cartridge, and
//! adds a debugger ([`debug`]), the reading, writing, searching and watching of its memories
//! ([`memory`]) and cheats ([`cheat`]). While breakpoints or a trace are on, frames run an
//! instruction at a time in the interpreter; otherwise on the engine at full speed. While the
//! SA-1 is traced or has breakpoints, it catches up with the S-CPU before each instruction
//! (without taking its IRQ, which leaves the game as it runs:
//! [`oksfc_core::bus::SysBus::catch_up_sa1`]), so that the trace has the instructions of the
//! two in the order in which they started, and a breakpoint stops it there. With breakpoints,
//! it then runs ahead of the S-CPU up to where the S-CPU's next instruction may have it catch
//! up ([`oksfc_core::bus::SysBus::earliest_sa1_sync`]), stopping there too. Within an
//! instruction of the S-CPU, which may have it catch up and runs to its end, it meets
//! breakpoints without stopping: execution stops after that instruction, the SA-1 where the
//! instruction left it ([`BreakInfo::ran_on`]). Stepping the SA-1 runs the same way, counting
//! its instructions ([`Emulator::step_sa1`]). Stopped at a breakpoint or step of its own, the
//! SA-1 stays where it stopped until execution goes on ([`Emulator::catch_up`]).

pub mod cheat;
pub mod debug;
pub mod engine;
pub mod machine;
pub mod memory;
pub mod movie;
pub mod session;
pub mod views;
pub mod work;

use std::path::PathBuf;

use oksfc_core::Snes;
use oksfc_core::arena::Region as Memory;
use oksfc_core::cart::{CartTarget, Cartridge, Region};
use oksfc_core::cpu::Cpu;
use oksfc_core::patch::RomPatch;
use oksfc_core::sa1::Sa1Steps;
use serde::Serialize;
use thiserror::Error;

pub use cheat::{Cheat, CheatEffect};
pub use debug::{BreakInfo, BreakKind, Breakpoint, Debugger, Processor, Traced};
pub use engine::{Engine, EngineKind};
pub use machine::{SnesInput, SnesShared, Stop};
pub use memory::{MemSearch, MemSpace, Space, Watch};
pub use ok_debug::{Candidate, Filter, ValueType};
pub use ok_run::{DisplayInfo, Held, MovieMode, MovieStatus, Outcome};
pub use oksfc_jit::{BlockInfo, Dispatched, JitStats};
pub use session::{SCOPE_SLOTS, Session, SessionExt, Until};

/// What goes wrong.
#[derive(Debug, Error)]
pub enum EmuError {
    #[error(transparent)]
    Snes(#[from] oksfc_core::SnesError),
    #[error(transparent)]
    State(#[from] oksfc_core::savestate::SaveStateError),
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
    /// The instructions asked for ran.
    Stepped,
    /// The SA-1 ran `instructions` of its own ([`Emulator::step_sa1`]): those asked for, more
    /// with `ran_on` (they ended within an instruction of the S-CPU, which had the SA-1 catch
    /// up and needed it to run on to the instruction's end), fewer if it ran none for a whole
    /// frame.
    Sa1Stepped { instructions: u64, ran_on: bool },
    /// A breakpoint stopped it: before the instruction at an exec breakpoint, after the one
    /// that made the access of a read or write breakpoint.
    Break(BreakInfo),
    /// What a run-until asked for happened.
    Reached,
    /// The SA-1 reached the address that a run-until asked for, stopped as at a breakpoint;
    /// `ran_on`: as an instruction of the S-CPU had it catch up, which needed it to run on to
    /// the instruction's end ([`BreakInfo::ran_on`]).
    Sa1Reached { ran_on: bool },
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

/// Where [`Emulator::run_instructions`] ends, besides at a breakpoint.
#[derive(Debug, Clone, Copy)]
enum Limit {
    /// The frame's picture is done.
    Frame,
    /// This many instructions of the S-CPU ran.
    Cpu(u64),
    /// The SA-1 ran the instructions it steps ([`oksfc_core::sa1::Sa1Watch::steps`]), or a
    /// whole frame passed without any.
    Sa1,
}

/// How to build a console, besides its cartridge.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Config {
    pub engine: EngineKind,
    /// The console's region; by default the one the cartridge's header names.
    pub region: Option<Region>,
    /// The directories in which [`Cartridge::load`] looks for a DSP-n's firmware after those of
    /// the game.
    pub firmware_dirs: Vec<PathBuf>,
}

/// A console with its engine.
#[derive(Debug)]
pub struct Emulator {
    pub snes: Snes,
    engine: Engine,
    pub debugger: Debugger,
    pub search: Option<MemSearch>,
    watches: Vec<Watch>,
    cheats: Vec<Cheat>,
    next_id: u32,
    /// The S-CPU's next step, at its master cycle and address, checked for breakpoints and
    /// traced: the SA-1 stopped at a breakpoint as it ran ahead of it.
    checked: Option<(u64, u32)>,
    /// The SA-1 stopped at a breakpoint or step of its own, and stays there until execution
    /// goes on ([`Self::catch_up`]).
    sa1_stays: bool,
    /// What a power cycle builds the console from again.
    cart: Cartridge,
    /// What the master cycles, S-SMP cycles and frames emulated since the emulator was built
    /// exceed the console's counts of them by, wrapping: power cycles set the counts back to
    /// 0, state loads to the state's.
    run_offsets: [u64; 3],
}

impl Emulator {
    pub fn new(cart: Cartridge, config: Config) -> Result<Self, EmuError> {
        let snes = Snes::new(&cart, config.region)?;
        Ok(Self {
            engine: Engine::new(config.engine, &snes),
            snes,
            debugger: Debugger::default(),
            search: None,
            watches: Vec::new(),
            cheats: Vec::new(),
            next_id: 0,
            checked: None,
            sa1_stays: false,
            cart,
            run_offsets: [0; 3],
        })
    }

    pub fn cartridge(&self) -> &Cartridge {
        &self.cart
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Master and S-SMP cycles emulated since the emulator was built, which power cycles and
    /// state loads do not set back, unlike the console's clocks.
    pub fn cycles_run(&self) -> [u64; 2] {
        let [master, smp, _] = self.run();
        [master, smp]
    }

    /// Frames finished since the emulator was built, which power cycles and state loads do
    /// not set back, unlike the console's count (`snes.bus.frame`).
    pub fn frames_run(&self) -> u64 {
        self.run()[2]
    }

    /// The master cycles, S-SMP cycles and frames emulated since the emulator was built.
    fn run(&self) -> [u64; 3] {
        let counts = self.counts();
        std::array::from_fn(|i| self.run_offsets[i].wrapping_add(counts[i]))
    }

    /// The console's master cycles, S-SMP cycles and frames.
    fn counts(&self) -> [u64; 3] {
        [self.snes.bus.clock, self.snes.bus.apu.cycles(), self.snes.bus.frame]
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

    /// Switch engines (compiled code is dropped).
    pub fn set_engine(&mut self, kind: EngineKind) {
        self.engine = Engine::new(kind, &self.snes);
    }

    /// Drop the JIT's compiled code.
    pub fn flush_code(&mut self) {
        self.engine.flush();
    }

    /// What the JIT does with the code at `pc` (24 bits): `None` with the interpreter, or if
    /// the first instruction there is the interpreter's.
    pub fn jit_block_info(&self, pc: u32) -> Option<BlockInfo> {
        match &self.engine {
            Engine::Jit(jit) => jit.block_info(&self.snes, pc),
            Engine::Interp => None,
        }
    }

    /// Run until the picture of a frame is done, or a breakpoint stops it.
    pub fn run_frame(&mut self) -> RunOutcome {
        self.apply_freezes();
        if self.debugger.active() {
            return self.run_debug(Limit::Frame);
        }
        self.sa1_stays = false;
        self.engine.run_frame(&mut self.snes);
        RunOutcome::Frame
    }

    /// Run `n` instructions in the interpreter (breakpoints stop them).
    pub fn step(&mut self, n: u64) -> RunOutcome {
        self.run_debug(Limit::Cpu(n))
    }

    /// Run `n` instructions of the SA-1, and the S-CPU's as far as they take, in the
    /// interpreter, stopping early at breakpoints. The SA-1 runs as for its breakpoints, ahead
    /// of the S-CPU up to where the S-CPU's next instruction may have it catch up: where the
    /// n-th ends within an instruction of the S-CPU instead, it runs on to that instruction's
    /// end ([`RunOutcome::Sa1Stepped`]). It gives up at the end of a frame in which it ran
    /// none, held in reset or waiting.
    pub fn step_sa1(&mut self, n: u64) -> Result<RunOutcome, EmuError> {
        self.need_sa1()?;
        let watch = self.snes.bus.sa1_watch.get_or_insert_default();
        watch.steps = Some(Sa1Steps { count: n, ran: 0 });
        let out = self.run_debug(Limit::Sa1);
        // Back to what its breakpoints watch, if any.
        self.snes.bus.sa1_watch = self.debugger.sa1_watch().map(Box::new);
        Ok(out)
    }

    /// Change the SA-1's registers with `set`, where it is: caught up with the S-CPU
    /// ([`Self::catch_up`]), or where its breakpoints or a step left it, whence it goes on.
    /// They are left as a 65816 can hold them ([`Cpu::fix_modes`]). Moved to another
    /// instruction, it does not go on from a breakpoint it stopped at.
    pub fn set_sa1_registers(&mut self, set: impl FnOnce(&mut Cpu)) -> Result<(), EmuError> {
        self.need_sa1()?;
        self.catch_up();
        let cpu = &mut self.snes.bus.sa1.as_deref_mut().expect("an SA-1").cpu;
        let pc = cpu.pc24();
        set(cpu);
        cpu.fix_modes();
        if cpu.pc24() != pc {
            self.debugger.forget_resume(Processor::Sa1);
        }
        Ok(())
    }

    /// An error unless the cartridge has an SA-1.
    pub(crate) fn need_sa1(&self) -> Result<(), EmuError> {
        match self.snes.bus.sa1 {
            Some(_) => Ok(()),
            None => Err(EmuError::Invalid("the cartridge has no SA-1".into())),
        }
    }

    /// Run until the next instruction is at `addr` (24 bits), a breakpoint stops it, or
    /// `max_frames` frames have passed.
    pub fn run_to(&mut self, addr: u32, max_frames: u64) -> RunOutcome {
        let id = self.debugger.add(Processor::Cpu, BreakKind::Exec, addr, addr, None).expect("a valid breakpoint");
        let mut out = RunOutcome::Frame;
        for _ in 0..max_frames.max(1) {
            out = self.run_debug(Limit::Frame);
            if out != RunOutcome::Frame {
                break;
            }
        }
        self.debugger.remove(id);
        self.debugger.forget_resume(Processor::Cpu);
        out
    }

    /// Run an instruction at a time, checking breakpoints, up to `limit`. While the SA-1 is
    /// traced, has breakpoints or steps, it catches up before each instruction
    /// ([`Self::run_sa1`]); traced, at the end too ([`Self::trace_sa1`]), but not watched,
    /// which has it run only where the watch is checked: then the trace takes what it ran
    /// within the S-CPU's last instruction.
    fn run_debug(&mut self, limit: Limit) -> RunOutcome {
        let bus = &mut self.snes.bus;
        let sa1 = bus.sa1_trace.is_some() || bus.sa1_watch.is_some();
        if let Some(w) = bus.sa1_watch.as_deref_mut() {
            // Met where nothing checked them, as a reset had the SA-1 catch up.
            w.passed.clear();
        }
        let out = self.run_instructions(limit, sa1);
        if self.snes.bus.sa1_watch.is_none() {
            if self.snes.bus.sa1_trace.is_some() {
                self.trace_sa1();
            }
        } else {
            self.record_sa1();
        }
        self.sa1_stays = match &out {
            RunOutcome::Break(b) => b.processor == Processor::Sa1,
            RunOutcome::Sa1Stepped { .. } => true,
            _ => false,
        };
        out
    }

    fn run_instructions(&mut self, limit: Limit, sa1: bool) -> RunOutcome {
        self.snes.bus.frame_done = false;
        let trace_cpu = self.debugger.traced().is_some_and(Traced::cpu);
        let mut done = 0u64;
        // How many instructions the SA-1 had stepped as the last frame ended.
        let mut stepped_at_frame = None;
        loop {
            if sa1 {
                // Waiting, the S-CPU idles up to the next event, where the SA-1 would catch up
                // within its step: it catches up to there first, where it can stop.
                self.snes.idle();
            }
            let at = (self.snes.bus.clock, self.snes.cpu.pc24());
            if self.checked.take() != Some(at) {
                if sa1 && let Some(out) = self.run_sa1(self.snes.bus.clock) {
                    return out;
                }
                if let Some(b) = self.debugger.check_exec(&self.snes) {
                    return RunOutcome::Break(b);
                }
                if trace_cpu {
                    self.debugger.record(&self.snes);
                }
            }
            if self.snes.bus.sa1_watch.is_some() {
                // Ahead, up to where the step may have it catch up, where it cannot stop.
                let until = self.snes.bus.earliest_sa1_sync(&self.snes.cpu);
                if let Some(out) = self.run_sa1(until) {
                    self.checked = Some(at);
                    return out;
                }
            }
            self.snes.step();
            done += 1;
            if let Some(hit) = self.snes.bus.watch.as_mut().and_then(|w| w.hit.take())
                && let Some(b) = self.debugger.check_access(&self.snes, hit)
            {
                return RunOutcome::Break(b);
            }
            if sa1 && let Some(out) = self.sa1_passed() {
                return out;
            }
            match limit {
                Limit::Cpu(n) if done >= n => return RunOutcome::Stepped,
                Limit::Frame if self.snes.bus.frame_done => {
                    self.snes.bus.sync_apu();
                    return RunOutcome::Frame;
                }
                Limit::Sa1 if self.snes.bus.frame_done => {
                    self.snes.bus.frame_done = false;
                    let ran = self.sa1_steps().ran;
                    if stepped_at_frame.replace(ran) == Some(ran) {
                        return self.sa1_stepped(false);
                    }
                }
                _ => {}
            }
        }
    }

    /// Trace the last `capacity` instructions of the processors `traced` names (0: none).
    pub fn set_trace(&mut self, capacity: usize, traced: Traced) -> Result<(), EmuError> {
        if capacity > 0 && traced.sa1() {
            self.need_sa1()?;
        }
        self.debugger.set_trace(capacity, traced);
        self.sync_sa1_trace();
        Ok(())
    }

    /// Have the SA-1 note its instructions while the debugger traces them.
    fn sync_sa1_trace(&mut self) {
        let on = self.debugger.traced().is_some_and(Traced::sa1);
        if on != self.snes.bus.sa1_trace.is_some() {
            self.snes.bus.sa1_trace = on.then(Vec::new);
        }
    }

    /// Have the SA-1 catch up with the S-CPU, without taking its IRQ ([`Self::catch_up`]),
    /// and move the instructions it noted to the trace: those that started before the S-CPU's
    /// next instruction come before it.
    fn trace_sa1(&mut self) {
        self.snes.bus.catch_up_sa1();
        self.record_sa1();
    }

    fn record_sa1(&mut self) {
        if let Some(steps) = self.snes.bus.sa1_trace.as_mut() {
            self.debugger.record_sa1(steps.drain(..));
        }
    }

    /// [`Self::trace_sa1`] up to master cycle `until`, stopping at the SA-1's first breakpoint
    /// whose condition holds, or where the instructions it steps end.
    fn run_sa1(&mut self, until: u64) -> Option<RunOutcome> {
        let mut skip_exec = false;
        let stop = loop {
            let Some(hit) = self.snes.bus.catch_up_sa1_to_hit(until, skip_exec) else { break None };
            if hit.stepped {
                break Some(self.sa1_stepped(false));
            }
            if let Some(b) = self.debugger.check_sa1(&self.snes, &hit, false) {
                break Some(RunOutcome::Break(b));
            }
            // No breakpoint's condition holds: past it.
            skip_exec = hit.access.is_none();
        };
        self.record_sa1();
        stop
    }

    /// The first breakpoint whose condition holds of those that the SA-1 met within the
    /// S-CPU's last instruction, which had it catch up and needed it to run on (the condition
    /// reads its memory as it is now), or the end of the instructions it steps if it came
    /// first.
    fn sa1_passed(&mut self) -> Option<RunOutcome> {
        let w = self.snes.bus.sa1_watch.as_deref_mut()?;
        if w.passed.is_empty() {
            return None;
        }
        let passed = std::mem::take(&mut w.passed);
        passed.iter().find_map(|hit| {
            if hit.stepped {
                return Some(self.sa1_stepped(true));
            }
            self.debugger.check_sa1(&self.snes, hit, true).map(RunOutcome::Break)
        })
    }

    /// What the SA-1 steps.
    fn sa1_steps(&self) -> Sa1Steps {
        self.snes.bus.sa1_watch.as_ref().and_then(|w| w.steps).expect("stepping the SA-1")
    }

    fn sa1_stepped(&self, ran_on: bool) -> RunOutcome {
        RunOutcome::Sa1Stepped { instructions: self.sa1_steps().ran, ran_on }
    }

    /// Add a breakpoint on the 24-bit addresses `start` to `end` of `processor`.
    pub fn add_breakpoint(
        &mut self,
        processor: Processor,
        kind: BreakKind,
        start: u32,
        end: u32,
        condition: Option<&str>,
    ) -> Result<u32, EmuError> {
        if processor == Processor::Sa1 {
            self.need_sa1()?;
        }
        let id = self.debugger.add(processor, kind, start, end, condition).map_err(EmuError::Invalid)?;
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

    /// Have the bus watch what the S-CPU's read and write breakpoints need, and the SA-1 what
    /// its breakpoints do.
    fn sync_watch(&mut self) -> Result<(), EmuError> {
        self.snes.bus.set_watch(self.debugger.bus_watch())?;
        self.snes.bus.sa1_watch = self.debugger.sa1_watch().map(Box::new);
        self.engine.flush();
        Ok(())
    }

    // ------------------------------------------------------------------ memory

    /// Check that `len` bytes from `addr` lie in `space`.
    fn check_range(&self, space: MemSpace, addr: u32, len: usize) -> Result<(), EmuError> {
        let size = space.size(&self.snes);
        if addr as usize + len > size {
            return Err(EmuError::Invalid(format!("the range exceeds the {size}-byte {space:?} space")));
        }
        Ok(())
    }

    /// Have what runs behind the S-CPU catch up with it, so that its memories read as they are
    /// at the S-CPU's moment, and writes land there rather than in its past: the S-SMP, and the
    /// SA-1 without taking the IRQ it requests, which the S-CPU takes when it would have
    /// anyway; but not an SA-1 with breakpoints, which runs only where they are checked, nor
    /// one stopped at a breakpoint or step of its own: either stays where it stopped. Reads,
    /// writes, searches, watches and freezes do so first.
    fn catch_up(&mut self) {
        self.snes.bus.sync_apu();
        if self.snes.bus.sa1_watch.is_none() && !self.sa1_stays {
            self.snes.bus.catch_up_sa1();
        }
    }

    /// Read memory as it is at the S-CPU's moment ([`Self::catch_up`]).
    pub fn read_memory(&mut self, space: MemSpace, addr: u32, len: usize) -> Result<Vec<u8>, EmuError> {
        self.check_range(space, addr, len)?;
        self.catch_up();
        Ok((0..len).map(|i| memory::peek(&self.snes, space, addr as usize + i)).collect())
    }

    /// Write memory at the S-CPU's moment ([`Self::catch_up`]).
    pub fn write_memory(&mut self, space: MemSpace, addr: u32, data: &[u8]) -> Result<(), EmuError> {
        self.check_range(space, addr, data.len())?;
        self.catch_up();
        let mut code_changed = false;
        for (i, &b) in data.iter().enumerate() {
            code_changed |= memory::poke(&mut self.snes, space, addr as usize + i, b);
        }
        if code_changed {
            // The copies of patched pages take the change too.
            self.sync_cheats()?;
        }
        Ok(())
    }

    /// Start a search of the values of type `ty` in `space`, over `range` or the space's
    /// usual one ([`memory::search_ranges`]); how many candidates it has.
    pub fn search_start(&mut self, space: MemSpace, ty: ValueType, range: Option<(u32, u32)>) -> usize {
        self.catch_up();
        let ranges = range.map_or_else(|| memory::search_ranges(&self.snes, space), |r| vec![r]);
        let s = MemSearch::start(space, &Space(&self.snes, space), ty, &ranges);
        let n = s.count();
        self.search = Some(s);
        n
    }

    pub fn search_filter(&mut self, filter: Filter) -> Result<usize, EmuError> {
        self.catch_up();
        let s = self.search.as_mut().ok_or_else(|| EmuError::Invalid("no search in progress".into()))?;
        s.filter(&Space(&self.snes, s.space), filter);
        Ok(s.count())
    }

    /// Up to `limit` candidates of the search, with their values now and at the last step.
    pub fn search_results(&mut self, limit: usize) -> Vec<Candidate> {
        self.catch_up();
        self.search.as_ref().map_or_else(Vec::new, |s| s.results(&Space(&self.snes, s.space), limit))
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
        self.catch_up();
        self.watches.iter().map(|w| (w.clone(), w.ty.read(&Space(&self.snes, w.space), w.addr as usize))).collect()
    }

    /// Write the frozen values again (of watches and cheats), at the S-CPU's moment
    /// ([`Self::catch_up`]); before every frame.
    fn apply_freezes(&mut self) {
        let frozen = |c: &Cheat| c.enabled && matches!(c.effect, CheatEffect::Freeze { .. });
        if !self.cheats.iter().any(frozen) && self.watches.iter().all(|w| w.freeze.is_none()) {
            // What runs behind the S-CPU then catches up only where the game has it.
            return;
        }
        self.catch_up();
        for c in self.cheats.iter().filter(|c| c.enabled) {
            if let CheatEffect::Freeze { addr, value, compare } = c.effect
                && compare.is_none_or(|cmp| self.snes.bus.peek(addr) == cmp)
            {
                memory::poke(&mut self.snes, MemSpace::Cpu, addr as usize, value);
            }
        }
        for w in &self.watches {
            if let Some(v) = w.freeze {
                for (i, b) in w.ty.encode(&Space(&self.snes, w.space), v).into_iter().enumerate() {
                    memory::poke(&mut self.snes, w.space, w.addr as usize + i, b);
                }
            }
        }
    }

    // ------------------------------------------------------------------ cheats

    /// Add and enable a cheat (see [`cheat::parse_code`]).
    pub fn add_cheat(&mut self, code: &str, description: &str) -> Result<u32, EmuError> {
        let board = self.snes.bus.board;
        let effect = CheatEffect::of(code, |a| matches!(board.target(a), Some(CartTarget::Rom(_))))
            .map_err(EmuError::Invalid)?;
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

    /// Show the enabled cheats' bytes in ROM.
    fn sync_cheats(&mut self) -> Result<(), EmuError> {
        let patches: Vec<RomPatch> =
            self.cheats.iter().filter(|c| c.enabled).filter_map(|c| c.effect.rom_patch()).collect();
        self.snes.bus.set_rom_patches(&patches)?;
        self.engine.flush();
        Ok(())
    }

    // ------------------------------------------------------------------ the console

    /// Press the reset button.
    pub fn reset(&mut self) {
        self.snes.reset();
        self.sa1_moved();
    }

    /// Switch the console off and on: everything starts over but what the battery keeps.
    pub fn power_cycle(&mut self) -> Result<(), EmuError> {
        self.keep_run(|emu| emu.snes.power_cycle(&emu.cart))?;
        self.sa1_moved();
        self.sync_sa1_trace();
        self.sync_watch()?;
        self.sync_cheats()
    }

    pub fn save_state(&self) -> Vec<u8> {
        self.snes.save_state()
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        self.keep_run(|emu| emu.snes.load_state(data))?;
        self.sa1_moved();
        self.engine.flush();
        Ok(())
    }

    /// The SA-1 no longer is where it stopped, if it did: it does not stay there, and does not
    /// go on from a breakpoint there.
    fn sa1_moved(&mut self) {
        self.sa1_stays = false;
        self.debugger.forget_resume(Processor::Sa1);
    }

    /// What a battery keeps: the SRAM and then, on a board with a clock, what it keeps of that
    /// ([`oksfc_core::bus::SysBus::rtc_battery`]): the RTC-4513's 16 registers in index order, a
    /// byte each, or the S-RTC's time, dates and what its reads give
    /// ([`oksfc_core::srtc::Srtc::battery`]); and then the host's time ([`host_time`]) as 8
    /// bytes, little-endian.
    pub fn battery(&self) -> Vec<u8> {
        self.battery_at(host_time())
    }

    /// [`Emulator::battery`] written at host time `now`.
    pub fn battery_at(&self, now: u64) -> Vec<u8> {
        if !self.cart.header.battery {
            return Vec::new();
        }
        let mut kept = self.snes.bus.arena.region(Memory::Sram).to_vec();
        if let Some(clock) = self.snes.bus.rtc_battery() {
            kept.extend_from_slice(&clock);
            kept.extend_from_slice(&now.to_le_bytes());
        }
        kept
    }

    /// Restore what a battery keeps ([`Emulator::battery`]), as far as `data` fits the SRAM;
    /// the clock's if all of it follows, or else the clock stays as it is. The clock
    /// counts the time since the host's time that follows them, as its battery kept it going,
    /// unless that time is later than now (the host's clock went back).
    pub fn load_battery(&mut self, data: &[u8]) {
        self.load_battery_at(data, host_time());
    }

    /// [`Emulator::load_battery`] at host time `now`.
    pub fn load_battery_at(&mut self, data: &[u8], now: u64) {
        if !self.cart.header.battery {
            return;
        }
        let sram = self.snes.bus.arena.region_mut(Memory::Sram);
        let n = sram.len().min(data.len());
        sram[..n].copy_from_slice(&data[..n]);
        let end = sram.len();
        let Some(len) = self.snes.bus.rtc_battery().map(|clock| clock.len()) else { return };
        if let Some(clock) = data.get(end..end + len) {
            let written = data.get(end + len..).and_then(<[u8]>::first_chunk);
            let away = written.map_or(0, |&written| now.saturating_sub(u64::from_le_bytes(written)));
            self.snes.bus.load_rtc_battery(clock, away);
        }
    }
}

/// The host's clock: seconds since 1970 (UTC), which a battery file keeps for the time that
/// goes by with the emulator closed.
pub fn host_time() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
