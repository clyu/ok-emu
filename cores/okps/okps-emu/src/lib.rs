//! OK-PS as the machine that ok-emu's shared code runs ([`machine`]): [`Emulator`] owns a console
//! and the engine that runs its processor, and adds a debugger ([`debug`]), the reading, writing,
//! searching and watching of its memories ([`memory`]) and cheats ([`cheat`]). While breakpoints or
//! a trace are on, frames run an instruction at a time in the interpreter; otherwise on the engine
//! at full speed.

pub mod cheat;
pub mod debug;
pub mod engine;
pub mod loading;
pub mod machine;
pub mod memory;
pub mod movie;
pub mod session;
pub mod views;
pub mod work;

use std::path::PathBuf;

use okps_core::cdrom::Region;
use okps_core::memcard;
use okps_core::pad::PadKind;
use okps_core::system::{PlayStation, Setup};
use serde::Serialize;
use thiserror::Error;

pub use cheat::Cheat;
pub use debug::{BreakInfo, BreakKind, Breakpoint, Debugger};
pub use engine::{Engine, EngineKind};
pub use machine::{DriveEvent, Pads, Stop};
pub use memory::{MemSearch, MemSpace, Space, Watch};
pub use ok_debug::{Candidate, Filter, ValueType};
pub use ok_run::{DisplayInfo, Held, MovieMode, MovieStatus, Outcome};
pub use okps_jit::{BlockInfo, Dispatched, JitStats};
pub use session::{Session, SessionExt, Until};

/// What goes wrong.
#[derive(Debug, Error)]
pub enum EmuError {
    #[error(transparent)]
    State(#[from] okps_core::savestate::SaveStateError),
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

/// Which BIOS a console has, unless what it runs is one itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Bios {
    /// A dump of one of the console's region next to the game, in the directory `bios` there or in
    /// one of [`Config::bios_dirs`], or else the replacement.
    #[default]
    Search,
    /// okps's own replacement.
    Replacement,
    /// The dump in this file.
    File(PathBuf),
}

/// How to build a console, besides the game.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub engine: EngineKind,
    /// The console's region; by default the game's.
    pub region: Option<Region>,
    pub bios: Bios,
    /// The file with the characters of okps's own BIOS; by default one in the places where
    /// [`Bios::Search`] looks, or else each is a question mark.
    pub font: Option<PathBuf>,
    /// The directories in which to look for a dump and a font after those of the game.
    pub bios_dirs: Vec<PathBuf>,
    /// Leave out what a dumped BIOS shows before it starts the disc.
    pub fast_boot: bool,
    /// The controllers in ports 1 and 2.
    pub pads: [PadKind; 2],
    /// How many memory cards are plugged in, the first in slot 1.
    pub cards: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            engine: EngineKind::default(),
            region: None,
            bios: Bios::default(),
            font: None,
            bios_dirs: Vec::new(),
            fast_boot: false,
            pads: [PadKind::default(); 2],
            cards: 1,
        }
    }
}

/// A console with its engine.
#[derive(Debug)]
pub struct Emulator {
    pub ps: PlayStation,
    engine: Engine,
    pub debugger: Debugger,
    pub search: Option<MemSearch>,
    watches: Vec<Watch>,
    cheats: Vec<Cheat>,
    next_id: u32,
    /// The end of what the program printed.
    output: String,
    /// The console's count of frames when the last one ended for whoever runs it. It is ahead by
    /// one where a breakpoint stopped between the end of a picture and the end of the instruction
    /// with which the frame ends.
    frame: u64,
    frames_run: u64,
    /// What the cycles since the emulator was built exceed the console's clock by, wrapping: power
    /// cycles and state loads set the clock back.
    cycles_offset: u64,
    /// What the save file has of the memory cards that are not plugged in; empty if nothing.
    unplugged: [Vec<u8>; 2],
}

/// How much of what programs print is kept.
const OUTPUT_KEPT: usize = 1 << 16;

/// Appends the text `printed` to `output`, of which the end is kept. Of a text longer than that, only the
/// end is decoded: programs that print all the time print some times as much in a frame.
fn append_output(output: &mut String, printed: &[u8]) {
    // A byte that does not go on with a character begins one, whatever comes before it; and decoding
    // makes no text shorter.
    let last = printed.len().saturating_sub(OUTPUT_KEPT);
    let first = (1..=last).rev().find(|&at| printed[at] & 0xC0 != 0x80);
    let printed = &printed[first.unwrap_or(0)..];
    match std::str::from_utf8(printed) {
        Ok(text) => output.push_str(text),
        Err(_) => output.push_str(&String::from_utf8_lossy(printed)),
    }
    if output.len() > OUTPUT_KEPT {
        let cut = (output.len() - OUTPUT_KEPT..).find(|&at| output.is_char_boundary(at));
        output.drain(..cut.unwrap_or(0));
    }
}

impl Emulator {
    pub fn new(setup: Setup, engine: EngineKind) -> Result<Self, EmuError> {
        let mut ps = PlayStation::new(setup)?;
        ps.populate();
        Ok(Self {
            engine: Engine::new(engine),
            ps,
            debugger: Debugger::default(),
            search: None,
            watches: Vec::new(),
            cheats: Vec::new(),
            next_id: 0,
            output: String::new(),
            frame: 0,
            frames_run: 0,
            cycles_offset: 0,
            unplugged: Default::default(),
        })
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// The processor's cycles since the emulator was built, which power cycles and state loads do
    /// not set back, unlike the console's clock.
    pub fn cycles_run(&self) -> u64 {
        self.cycles_offset.wrapping_add(self.ps.bus.clock)
    }

    /// Frames finished since the emulator was built, which power cycles and state loads do not
    /// set back, unlike the console's count (`ps.bus.gpu.frames`).
    pub fn frames_run(&self) -> u64 {
        self.frames_run
    }

    /// What the program printed by way of the kernel, the last of it.
    pub fn output(&self) -> &str {
        &self.output
    }

    /// Runs `change`, which sets the console's counts to other values and its memory to other
    /// contents or places.
    fn keep_run<T>(&mut self, change: impl FnOnce(&mut Self) -> T) -> T {
        let cycles = self.cycles_run();
        let out = change(self);
        self.cycles_offset = cycles.wrapping_sub(self.ps.bus.clock);
        self.frame = self.ps.bus.gpu.frames;
        self.debugger.forget_resume();
        self.engine.flush();
        out
    }

    /// Takes what the program printed, whose memory stays for what it prints next.
    fn take_output(&mut self) {
        let printed = &mut self.ps.bus.tty;
        if tracing::enabled!(target: "okps::output", tracing::Level::DEBUG) {
            let text = String::from_utf8_lossy(printed);
            text.lines().for_each(|line| tracing::debug!(target: "okps::output", "{line}"));
        }
        append_output(&mut self.output, printed);
        printed.clear();
    }

    /// Whether a frame ended, which then counts.
    fn end_frame(&mut self) -> bool {
        if !self.ps.bus.tty.is_empty() {
            self.take_output();
        }
        let frames = self.ps.bus.gpu.frames;
        let ended = frames - self.frame;
        self.frames_run += ended;
        self.frame = frames;
        ended != 0
    }

    /// Switches engines (compiled code is dropped).
    pub fn set_engine(&mut self, kind: EngineKind) {
        self.engine = Engine::new(kind);
    }

    /// Discard the compiled code: it is compiled again as it runs.
    pub fn flush_code(&mut self) {
        self.engine.flush();
    }

    /// What the JIT does with the code at `pc`: `None` with the interpreter, or if the first
    /// instruction there is the interpreter's.
    pub fn jit_block_info(&self, pc: u32) -> Option<BlockInfo> {
        match &self.engine {
            Engine::Jit(jit) => jit.block_info(&self.ps, pc),
            Engine::Interp => None,
        }
    }

    /// Runs until the picture of a frame is done, or a breakpoint stops it.
    pub fn run_frame(&mut self) -> RunOutcome {
        self.apply_freezes();
        if self.debugger.active() || self.ps.bus.gpu.frames != self.frame {
            return self.run_debug(None);
        }
        self.engine.run_frame(&mut self.ps);
        self.end_frame();
        RunOutcome::Frame
    }

    /// Runs `n` instructions in the interpreter; breakpoints stop them.
    pub fn step(&mut self, n: u64) -> RunOutcome {
        self.run_debug(Some(n))
    }

    /// Runs until the next instruction is at `addr`, a breakpoint stops it, or `max_frames` frames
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

    /// Runs an instruction at a time, checking breakpoints, up to the end of the frame or for
    /// `steps` instructions.
    fn run_debug(&mut self, steps: Option<u64>) -> RunOutcome {
        for n in 0.. {
            if steps == Some(n) {
                break;
            }
            let hold = self.ps.cpu.hold;
            self.ps.prepare();
            if let Some(b) = self.debugger.check_exec(&self.ps) {
                // This comes before the instruction once more when it runs.
                self.ps.cpu.hold = hold;
                return RunOutcome::Break(b);
            }
            self.debugger.record(&self.ps);
            self.ps.execute();
            // Before a breakpoint is seen: where it stops, the frame has ended all the same.
            let frame = self.ps.bus.gpu.frames != self.frame;
            let hits = self.ps.bus.take_watch_hits();
            if !hits.is_empty()
                && let Some(b) = self.debugger.check_accesses(&self.ps, &hits)
            {
                return RunOutcome::Break(b);
            }
            if frame {
                self.ps.end_frame();
                self.end_frame();
                if steps.is_none() {
                    return RunOutcome::Frame;
                }
            }
        }
        RunOutcome::Stepped
    }

    /// Traces the last `capacity` instructions (0: none).
    pub fn set_trace(&mut self, capacity: usize) {
        self.debugger.set_trace(capacity);
    }

    /// Adds a breakpoint on the addresses `start` to `end`.
    pub fn add_breakpoint(
        &mut self,
        kind: BreakKind,
        start: u32,
        end: u32,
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

    pub fn set_breakpoint_enabled(&mut self, id: u32, enabled: bool) -> bool {
        let found = self.debugger.set_enabled(id, enabled);
        self.sync_watch();
        found
    }

    /// Has the bus watch what the read and write breakpoints need.
    fn sync_watch(&mut self) {
        self.ps.bus.set_watch(self.debugger.bus_watch());
    }

    /// Has the processor go on at `pc`.
    pub fn set_pc(&mut self, pc: u32) {
        self.ps.cpu.jump(pc);
        self.debugger.forget_resume();
    }

    // ------------------------------------------------------------------ memory

    /// Checks that `len` bytes from `addr` lie in `space`.
    fn check_range(&self, space: MemSpace, addr: u32, len: usize) -> Result<(), EmuError> {
        let size = space.size(&self.ps);
        if addr as usize + len > size {
            return Err(EmuError::Invalid(format!("the range exceeds the {size}-byte {space:?} space")));
        }
        Ok(())
    }

    /// Reads memory; the SPU's as it is at the processor's moment.
    pub fn read_memory(&mut self, space: MemSpace, addr: u32, len: usize) -> Result<Vec<u8>, EmuError> {
        self.check_range(space, addr, len)?;
        self.ps.bus.run_spu();
        Ok((0..len).map(|i| memory::peek(&self.ps, space, addr as usize + i)).collect())
    }

    /// Writes memory; the SPU's at the processor's moment.
    pub fn write_memory(&mut self, space: MemSpace, addr: u32, data: &[u8]) -> Result<(), EmuError> {
        self.check_range(space, addr, data.len())?;
        self.ps.bus.run_spu();
        memory::poke(&mut self.ps, space, addr as usize, data);
        // No program did this.
        self.ps.bus.take_watch_hits();
        Ok(())
    }

    /// Starts a search of the values of type `ty` in `space`, over `range` or the space's
    /// usual one ([`memory::search_ranges`]); how many candidates it has.
    pub fn search_start(&mut self, space: MemSpace, ty: ValueType, range: Option<(u32, u32)>) -> usize {
        self.ps.bus.run_spu();
        let ranges = range.map_or_else(|| memory::search_ranges(&self.ps, space), |r| vec![r]);
        let s = MemSearch::start(space, &Space(&self.ps, space), ty, &ranges);
        let n = s.count();
        self.search = Some(s);
        n
    }

    pub fn search_filter(&mut self, filter: Filter) -> Result<usize, EmuError> {
        self.ps.bus.run_spu();
        let s = self.search.as_mut().ok_or_else(|| EmuError::Invalid("no search in progress".into()))?;
        s.filter(&Space(&self.ps, s.space), filter);
        Ok(s.count())
    }

    /// Up to `limit` candidates of the search, with their values now and at the last step.
    pub fn search_results(&mut self, limit: usize) -> Vec<Candidate> {
        self.ps.bus.run_spu();
        self.search.as_ref().map_or_else(Vec::new, |s| s.results(&Space(&self.ps, s.space), limit))
    }

    /// Watches a value; with `freeze`, it is written there before every frame.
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
        self.ps.bus.run_spu();
        self.watches.iter().map(|w| (w.clone(), w.ty.read(&Space(&self.ps, w.space), w.addr as usize))).collect()
    }

    /// Does what the cheats say, and writes the frozen values again; before every frame.
    fn apply_freezes(&mut self) {
        for cheat in self.cheats.iter().filter(|c| c.enabled) {
            cheat::apply(&mut self.ps, &cheat.steps);
        }
        for w in &self.watches {
            if let Some(v) = w.freeze {
                let bytes = w.ty.encode(&Space(&self.ps, w.space), v);
                let end = w.space.size(&self.ps).saturating_sub(w.addr as usize).min(bytes.len());
                memory::poke(&mut self.ps, w.space, w.addr as usize, &bytes[..end]);
            }
        }
    }

    // ------------------------------------------------------------------ cheats

    /// Adds and enables a cheat ([`cheat::parse_code`]).
    pub fn add_cheat(&mut self, code: &str, description: &str) -> Result<u32, EmuError> {
        let steps = cheat::parse_code(code).map_err(EmuError::Invalid)?;
        self.next_id += 1;
        let lines: Vec<&str> = code.split(['\n', '+', ',', ';']).map(str::trim).filter(|l| !l.is_empty()).collect();
        self.cheats.push(Cheat {
            id: self.next_id,
            code: lines.join("+").to_ascii_uppercase(),
            enabled: true,
            description: description.into(),
            steps,
        });
        Ok(self.next_id)
    }

    pub fn remove_cheat(&mut self, id: u32) -> bool {
        let n = self.cheats.len();
        self.cheats.retain(|c| c.id != id);
        n != self.cheats.len()
    }

    pub fn set_cheat_enabled(&mut self, id: u32, enabled: bool) -> bool {
        self.cheats.iter_mut().find(|c| c.id == id).map(|c| c.enabled = enabled).is_some()
    }

    pub fn cheats(&self) -> &[Cheat] {
        &self.cheats
    }

    /// Replaces the cheat list (e.g. one saved with the game); their ids are given again.
    pub fn set_cheats(&mut self, mut cheats: Vec<Cheat>) -> Result<(), EmuError> {
        for c in &mut cheats {
            c.steps = cheat::parse_code(&c.code).map_err(EmuError::Invalid)?;
            self.next_id += 1;
            c.id = self.next_id;
        }
        self.cheats = cheats;
        Ok(())
    }

    // ------------------------------------------------------------------ the console

    /// Presses the reset button.
    pub fn reset(&mut self) -> Result<(), EmuError> {
        Ok(self.keep_run(|emu| emu.ps.reset())?)
    }

    /// Switches the console off and on: everything starts over but the memory cards.
    pub fn power_cycle(&mut self) -> Result<(), EmuError> {
        Ok(self.keep_run(|emu| emu.ps.power_cycle())?)
    }

    pub fn save_state(&self) -> Vec<u8> {
        self.ps.save_state()
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        Ok(self.keep_run(|emu| emu.ps.load_state(data))?)
    }

    /// The memory cards' contents, slot 1's and then slot 2's, with what
    /// [`Emulator::load_battery`] had for a slot that is empty now.
    pub fn battery(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (card, unplugged) in self.ps.bus.controllers.cards.iter().zip(&self.unplugged) {
            out.extend_from_slice(card.as_ref().map_or(unplugged, |card| &card.data[..]));
        }
        out
    }

    /// Puts the contents of memory cards back, as far as `data` has whole ones.
    pub fn load_battery(&mut self, data: &[u8]) {
        let slots = self.ps.bus.controllers.cards.iter_mut().zip(&mut self.unplugged);
        for ((card, unplugged), data) in slots.zip(data.chunks_exact(memcard::SIZE)) {
            match card {
                Some(card) => card.data.copy_from_slice(data),
                None => *unplugged = data.to_vec(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_output_kept_is_the_end_of_all_of_it() {
        // Characters of all lengths, and then bytes that are none.
        let pieces = [
            "a\n".as_bytes(),
            "é".as_bytes(),
            "あ".as_bytes(),
            "😀".as_bytes(),
            b"\xE3\x81",
            b"\xF0\x9F\x98",
            b"\xFF",
            b"\x80",
        ];
        let mut seed = 1u32;
        let mut random = |below: usize| {
            seed = seed.wrapping_mul(0x41C6_4E6D).wrapping_add(0x3039);
            (seed >> 8) as usize % below
        };
        for n in 0..60 {
            let pieces = [&pieces[..], &pieces[..4], &pieces[3..4], &pieces[7..]][n % 4];
            let (mut output, mut all) = (String::new(), String::new());
            for _ in 0..4 {
                let len = random(3 * OUTPUT_KEPT);
                let mut printed = Vec::new();
                while printed.len() < len {
                    printed.extend_from_slice(pieces[random(pieces.len())]);
                }
                append_output(&mut output, &printed);
                all.push_str(&String::from_utf8_lossy(&printed));
                let end = (all.len().saturating_sub(OUTPUT_KEPT)..).find(|&at| all.is_char_boundary(at)).unwrap();
                assert!(output == all[end..], "{len} bytes of the pieces {}", n % 4);
            }
        }
    }
}
