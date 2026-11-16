//! A running emulation session shared by the frontends (window loop, MCP server): the
//! emulator (if a ROM is loaded) plus run state, remote-controlled input and persistence.

use std::path::{Path, PathBuf};

use okfc_core::cart::Cartridge;
use okfc_core::mapper::barcode::{self, BarcodeError};
use serde::Serialize;

use crate::movie::{self, Barcode, Begin, FrameCommand, Movie, MovieHeader, MovieRun, MovieStatus};
use crate::{BreakKind, Cheat, EmuError, Emulator, EngineKind, RunOutcome, paths};

/// Where [`Session::run_until`] stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    /// The PC reaches this address (before the instruction there executes).
    Pc(u16),
    /// The CPU cycle counter reaches this value.
    Cycle(u64),
    /// The PPU frame counter reaches this value.
    Frame(u64),
    /// A breakpoint fires.
    Break,
}

/// Buttons held on one controller by remote control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Held {
    pub buttons: u8,
    /// Frames left; `None` holds them until changed.
    pub frames: Option<u64>,
}

/// A movie whose playback started.
#[derive(Debug, Clone)]
pub struct Playback {
    pub header: MovieHeader,
    pub frames: u64,
    /// The enabled cheats are those the movie was recorded with. Other cheats can make the
    /// game go differently.
    pub cheats_match: bool,
}

/// How the window frontend shows the picture, so that remote tools can report it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DisplayInfo {
    /// Name of the Vulkan device.
    pub device: String,
    /// Present mode of the current swapchain (`fifo`, `mailbox` or `immediate`); `None`
    /// while there is none, e.g. while the window has been minimized since it opened.
    pub present_mode: Option<String>,
    /// Present mode asked for. The swapchain uses FIFO when the surface lacks it.
    pub requested_present_mode: String,
}

/// Cycles below which `run_until(Cycle)` switches from whole frames to single instructions.
const FINE_STEP_CYCLES: u64 = 40_000;

/// Emulator plus run state.
#[derive(Debug)]
pub struct Session {
    pub emu: Option<Emulator>,
    pub rom: Option<PathBuf>,
    /// SHA-1 of the loaded ROM (hex), empty without one.
    pub sha1: String,
    pub engine: EngineKind,
    /// The frontend loop does not run frames while paused.
    pub paused: bool,
    /// Why execution last stopped by itself (breakpoint or CPU jam).
    pub last_stop: Option<RunOutcome>,
    /// Buttons pressed on the local controllers (keyboard, gamepads).
    pub pads: [u8; 2],
    /// Buttons held by remote control; combined with `pads`.
    pub held: [Held; 2],
    /// Persist cheats and save states under this directory. `None` turns off all
    /// persistence, including the battery saves kept next to the ROM.
    pub data_dir: Option<PathBuf>,
    /// Incremented whenever a ROM is loaded.
    pub generation: u64,
    /// The movie last recorded or played with the loaded ROM.
    pub last_movie: Option<PathBuf>,
    /// Set by the window frontend; `None` when headless.
    pub display: Option<DisplayInfo>,
    /// Battery-backed RAM as last read from or written to the save file; empty if the
    /// cartridge has none.
    battery_saved: Vec<u8>,
    /// Movie being recorded or played.
    movie: Option<MovieRun>,
    /// Card to swipe past the Datach's barcode reader when the next frame starts.
    swipe: Option<Barcode>,
}

impl Session {
    pub fn new(engine: EngineKind, data_dir: Option<PathBuf>) -> Self {
        Self {
            emu: None,
            rom: None,
            sha1: String::new(),
            engine,
            paused: false,
            last_stop: None,
            pads: [0; 2],
            held: [Held::default(); 2],
            data_dir,
            generation: 0,
            last_movie: None,
            display: None,
            battery_saved: Vec::new(),
            movie: None,
            swipe: None,
        }
    }

    /// Load a ROM with its saved cheats and battery-backed RAM, replacing the current one.
    ///
    /// The current cartridge's battery RAM is written first; if that fails it stays loaded,
    /// since replacing it would lose the game's saves.
    pub fn load_rom(&mut self, path: &Path) -> Result<&mut Emulator, EmuError> {
        let cart =
            Cartridge::load(path).map_err(|e| EmuError::Invalid(format!("cannot load {}: {e}", path.display())))?;
        let mut emu = Emulator::new(&cart, self.engine)?;
        self.save_battery()
            .map_err(|e| EmuError::Invalid(format!("cannot write the save file of the loaded ROM, keeping it: {e}")))?;
        if let Err(e) = self.stop_movie() {
            tracing::warn!("{e}");
        }
        self.last_movie = None;
        self.swipe = None;
        let sha1 = cart.sha1_hex();
        if let Some(dir) = &self.data_dir {
            load_cheats(&mut emu, &paths::cheats_path(dir, &sha1));
            load_battery(&mut emu, &battery_path_of(path));
        }
        self.battery_saved = emu.nes.battery_ram();
        self.rom = Some(path.to_owned());
        self.sha1 = sha1;
        self.last_stop = None;
        self.held = [Held::default(); 2];
        self.generation += 1;
        Ok(self.emu.insert(emu))
    }

    /// The emulator, or an error if no ROM is loaded.
    pub fn emu(&mut self) -> Result<&mut Emulator, EmuError> {
        self.emu.as_mut().ok_or_else(no_rom)
    }

    pub fn emu_ref(&self) -> Result<&Emulator, EmuError> {
        self.emu.as_ref().ok_or_else(no_rom)
    }

    /// File name of the loaded ROM without extension.
    pub fn rom_name(&self) -> String {
        self.rom.as_ref().and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    pub fn set_engine(&mut self, kind: EngineKind) -> Result<(), EmuError> {
        self.engine = kind;
        if let Some(emu) = &mut self.emu {
            emu.set_engine(kind)?;
        }
        Ok(())
    }

    /// Hold `buttons` on controller `port` for `frames` frames (`None`: until changed).
    pub fn hold(&mut self, port: usize, buttons: u8, frames: Option<u64>) {
        self.held[port] = if buttons == 0 || frames == Some(0) { Held::default() } else { Held { buttons, frames } };
        self.apply_buttons();
    }

    /// Buttons pressed on each controller: local pads plus held buttons.
    pub fn live_buttons(&self) -> [u8; 2] {
        [0, 1].map(|port| self.pads[port] | self.held[port].buttons)
    }

    /// Push the controller state (local pads plus held buttons) to the console. While a
    /// movie is recorded or played, it sets the console's input instead, frame by frame.
    pub fn apply_buttons(&mut self) {
        if self.movie.is_some() {
            return;
        }
        let live = self.live_buttons();
        if let Some(emu) = &mut self.emu {
            for (port, buttons) in live.into_iter().enumerate() {
                emu.nes.set_buttons(port, buttons);
            }
        }
    }

    /// Run one frame. Execution pauses by itself on a breakpoint, a CPU jam or the end of a
    /// movie being played.
    pub fn run_frame(&mut self) -> Result<RunOutcome, EmuError> {
        if let Some(end) = self.begin_frame()? {
            return Ok(end);
        }
        self.apply_buttons();
        let out = self.emu()?.run_frame();
        for h in &mut self.held {
            if let Some(n) = &mut h.frames {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    *h = Held::default();
                }
            }
        }
        self.note_stop(&out);
        Ok(out)
    }

    /// Pause and execute `n` instructions.
    pub fn step(&mut self, n: u64) -> Result<RunOutcome, EmuError> {
        self.paused = true;
        if let Some(end) = self.begin_frame()? {
            return Ok(end);
        }
        self.apply_buttons();
        let out = self.emu()?.step(n);
        self.note_stop(&out);
        Ok(out)
    }

    /// Pause and run until `until` happens, a breakpoint fires or `max_frames` frames pass
    /// (then the result is [`RunOutcome::Frame`]).
    pub fn run_until(&mut self, until: Until, max_frames: u64) -> Result<RunOutcome, EmuError> {
        self.paused = true;
        let temp = match until {
            Until::Pc(pc) => Some(self.emu()?.add_breakpoint(BreakKind::Exec, pc, pc, None)?),
            _ => None,
        };
        let result = self.run_until_inner(until, max_frames, temp);
        if let (Some(id), Some(emu)) = (temp, self.emu.as_mut()) {
            emu.remove_breakpoint(id);
        }
        result
    }

    fn run_until_inner(&mut self, until: Until, max_frames: u64, temp: Option<u32>) -> Result<RunOutcome, EmuError> {
        let mut frames = 0;
        loop {
            let emu = self.emu()?;
            match until {
                Until::Frame(f) if emu.nes.bus.ppu.frame >= f => return Ok(RunOutcome::Reached),
                Until::Cycle(c) => {
                    let left = c.saturating_sub(emu.nes.cycles());
                    if left == 0 {
                        return Ok(RunOutcome::Reached);
                    }
                    if left < FINE_STEP_CYCLES {
                        if let Some(end) = self.begin_frame()? {
                            return Ok(end);
                        }
                        let emu = self.emu()?;
                        while emu.nes.cycles() < c {
                            let out = emu.step(1);
                            if out != RunOutcome::Stepped {
                                self.note_stop(&out);
                                return Ok(out);
                            }
                        }
                        return Ok(RunOutcome::Reached);
                    }
                }
                _ => {}
            }
            if frames == max_frames {
                return Ok(RunOutcome::Frame);
            }
            frames += 1;
            match self.run_frame()? {
                RunOutcome::Break(b) if Some(b.breakpoint) == temp => {
                    self.last_stop = None;
                    return Ok(RunOutcome::Reached);
                }
                RunOutcome::Frame => {}
                other => return Ok(other),
            }
        }
    }

    fn note_stop(&mut self, out: &RunOutcome) {
        if matches!(out, RunOutcome::Break(_) | RunOutcome::Jammed | RunOutcome::MovieEnd) {
            self.paused = true;
            self.last_stop = Some(out.clone());
        }
    }

    /// Press the reset button, or power cycle with `hard`. A recording stores this; playback
    /// stops, since the movie did not do it.
    pub fn reset(&mut self, hard: bool) -> Result<(), EmuError> {
        if self.movie.as_ref().is_some_and(MovieRun::is_playing) {
            self.stop_movie()?;
        }
        let emu = self.emu.as_mut().ok_or_else(no_rom)?;
        if hard {
            emu.power_cycle();
        } else {
            emu.reset();
        }
        let frame_count = emu.nes.frame_count();
        if let Some(run) = &mut self.movie {
            run.command(if hard { FrameCommand::PowerCycle } else { FrameCommand::Reset }, frame_count);
        }
        self.last_stop = None;
        Ok(())
    }

    /// Swipe a barcode card past the reader of the Datach (mapper 157): `code` is its number,
    /// 13 (EAN-13) or 8 (EAN-8) digits, or 12 or 7, to which the check digit is added. The
    /// card reaches the reader when the next frame starts, which is where a movie being
    /// recorded stores it; a movie being played stops, since it did not swipe it. Returns the
    /// number with its check digit.
    pub fn swipe_barcode(&mut self, code: &str) -> Result<String, EmuError> {
        if self.emu_ref()?.nes.bus.mapper.barcode_reader().is_none() {
            return Err(EmuError::Invalid(BarcodeError::NoReader.to_string()));
        }
        let code = barcode::complete(code).map_err(|e| EmuError::Invalid(e.to_string()))?;
        if self.movie.as_ref().is_some_and(MovieRun::is_playing) {
            self.stop_movie()?;
        }
        self.swipe = Barcode::new(&code);
        Ok(code)
    }

    /// The card that [`Session::swipe_barcode`] swipes when the next frame starts.
    pub fn pending_swipe(&self) -> Option<&str> {
        self.swipe.as_ref().map(Barcode::as_str)
    }

    /// Load a save state. A movie being recorded or played stops: the state does not
    /// follow from its input.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        self.emu()?;
        self.stop_movie()?;
        self.emu()?.load_state(data)?;
        self.last_stop = None;
        Ok(())
    }

    // ------------------------------------------------------------------ movies

    /// Default movie file of the loaded ROM (the F6/F7 hotkeys use it).
    pub fn movie_slot(&self) -> Option<PathBuf> {
        let dir = self.data_dir.as_ref()?;
        self.emu.as_ref().map(|_| paths::movie_path(dir, &self.sha1))
    }

    /// The movie being recorded or played, if any.
    pub fn movie_status(&self) -> Option<MovieStatus> {
        let run = self.movie.as_ref()?;
        Some(run.status(self.emu.as_ref().map_or(0, |e| e.nes.frame_count())))
    }

    /// File of the movie being recorded or played.
    pub fn movie_path(&self) -> Option<&Path> {
        self.movie.as_ref().map(MovieRun::path)
    }

    /// Record the input from the current state on into `path`, replacing the file. A movie
    /// in progress stops first.
    pub fn start_recording(&mut self, path: &Path) -> Result<(), EmuError> {
        self.emu()?;
        self.stop_movie()?;
        let emu = self.emu.as_ref().ok_or_else(no_rom)?;
        let header = MovieHeader {
            rom: self.rom_name(),
            rom_sha1: self.sha1.clone(),
            cheats: movie::enabled_cheats(emu.cheats()),
            emulator: format!("okfc {}", env!("CARGO_PKG_VERSION")),
        };
        self.movie = Some(MovieRun::record(path, &header, &emu.save_state(), emu.nes.frame_count())?);
        self.last_movie = Some(path.to_owned());
        Ok(())
    }

    /// Load the start state of the movie in `path` and play its input from the next frame
    /// on; local and held input are ignored until it ends. A movie in progress stops first
    /// (so a recording can be played right away).
    ///
    /// The save file is not written while a movie plays, nor afterwards with the battery RAM
    /// the movie left: the movie's saves are not the player's.
    pub fn start_playback(&mut self, path: &Path) -> Result<Playback, EmuError> {
        self.emu()?;
        self.stop_movie()?;
        let movie = Movie::read(path)?;
        if movie.header.rom_sha1 != self.sha1 {
            return Err(EmuError::Invalid(format!(
                "{} was recorded with another ROM ({}, SHA-1 {})",
                path.display(),
                movie.header.rom,
                movie.header.rom_sha1
            )));
        }
        // The player's latest save must reach the file before the start state replaces it.
        self.save_battery()?;
        let emu = self.emu()?;
        emu.load_state(&movie.state)?;
        let cheats_match = movie::enabled_cheats(emu.cheats()) == movie.header.cheats;
        let frames = movie.frames.len() as u64;
        self.movie = Some(MovieRun::play(path, movie.frames, emu.nes.frame_count()));
        self.last_movie = Some(path.to_owned());
        self.last_stop = None;
        Ok(Playback { header: movie.header, frames, cheats_match })
    }

    /// Stop recording (completing the file) or playing. Returns where the movie was.
    pub fn stop_movie(&mut self) -> Result<Option<MovieStatus>, EmuError> {
        let status = self.movie_status();
        let Some(mut run) = self.movie.take() else { return Ok(None) };
        if run.is_playing() {
            // From here on the game saves for the player, starting from the movie's RAM.
            if let Some(emu) = &self.emu {
                self.battery_saved = emu.nes.battery_ram();
            }
        } else {
            run.flush().map_err(|e| EmuError::Invalid(format!("cannot write {}: {e}", run.path().display())))?;
        }
        Ok(status)
    }

    /// Write the recorded input to the movie file; frontends call this regularly so a
    /// crash loses little of a recording.
    pub fn flush_movie(&mut self) -> Result<(), EmuError> {
        match &mut self.movie {
            Some(run) => {
                run.flush().map_err(|e| EmuError::Invalid(format!("cannot write {}: {e}", run.path().display())))
            }
            None => Ok(()),
        }
    }

    /// Let the movie set the input (and perform a recorded reset and swipe a card) before the
    /// console runs, and swipe the card that [`Session::swipe_barcode`] left. Returns the
    /// outcome when playback has ended instead.
    fn begin_frame(&mut self) -> Result<Option<RunOutcome>, EmuError> {
        let live = self.live_buttons();
        let Some(emu) = &mut self.emu else { return Ok(None) };
        let Some(run) = &mut self.movie else {
            if let Some(card) = self.swipe.take() {
                swipe(emu, card);
            }
            return Ok(None);
        };
        let begin = match run.begin(emu.nes.frame_count(), live, &mut self.swipe) {
            Ok(b) => b,
            Err(e) => {
                // A recording that cannot be written ends; the game goes on.
                let path = run.path().display().to_string();
                self.movie = None;
                return Err(EmuError::Invalid(format!("recording to {path} stopped: {e}")));
            }
        };
        match begin {
            Begin::Run(input) => {
                match input.command {
                    FrameCommand::None => {}
                    FrameCommand::Reset => emu.reset(),
                    FrameCommand::PowerCycle => emu.power_cycle(),
                }
                if let Some(card) = input.swipe {
                    swipe(emu, card);
                }
                for (port, buttons) in input.pads.into_iter().enumerate() {
                    emu.nes.set_buttons(port, buttons);
                }
                Ok(None)
            }
            Begin::End => {
                self.stop_movie()?;
                let out = RunOutcome::MovieEnd;
                self.note_stop(&out);
                Ok(Some(out))
            }
        }
    }

    // ------------------------------------------------------------------ persistence

    /// Default save-state file of the loaded ROM.
    pub fn state_path(&self) -> Option<PathBuf> {
        let dir = self.data_dir.as_ref()?;
        self.emu.as_ref().map(|_| paths::state_path(dir, &self.sha1))
    }

    /// Save file of the loaded ROM's battery-backed RAM (`None` if it has none).
    pub fn battery_path(&self) -> Option<PathBuf> {
        let rom = self.rom.as_ref().filter(|_| self.data_dir.is_some())?;
        (!self.battery_saved.is_empty()).then(|| battery_path_of(rom))
    }

    /// Write the battery-backed RAM to the save file if it changed since it was last read or
    /// written. Returns whether the file was written.
    ///
    /// Frontends call this regularly and before quitting: a real cartridge keeps its saves
    /// the moment the game writes them, so they should survive a crash too.
    pub fn save_battery(&mut self) -> Result<bool, EmuError> {
        if self.movie.as_ref().is_some_and(MovieRun::is_playing) {
            return Ok(false);
        }
        let (Some(path), Some(emu)) = (self.battery_path(), &self.emu) else { return Ok(false) };
        let ram = emu.nes.battery_ram();
        if ram == self.battery_saved {
            return Ok(false);
        }
        write_replacing(&path, &ram)?;
        tracing::debug!("battery RAM saved to {}", path.display());
        self.battery_saved = ram;
        Ok(true)
    }

    /// Write the cheat list of the loaded ROM to the data directory.
    pub fn save_cheats(&self) -> Result<(), EmuError> {
        let (Some(dir), Some(emu)) = (&self.data_dir, &self.emu) else { return Ok(()) };
        let path = paths::cheats_path(dir, &self.sha1);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(emu.cheats()).map_err(|e| EmuError::Invalid(e.to_string()))?;
        std::fs::write(&path, json)?;
        Ok(())
    }
}

fn no_rom() -> EmuError {
    EmuError::Invalid("no ROM loaded".into())
}

/// Swipe a card past the Datach's reader; the movie or [`Session::swipe_barcode`] checked it.
fn swipe(emu: &mut Emulator, card: Barcode) {
    if let Err(e) = emu.nes.swipe_barcode(card.as_str()) {
        tracing::warn!("cannot swipe {}: {e}", card.as_str());
    }
}

/// Save file of a ROM's battery-backed RAM: the ROM's path with the extension `.sav`, the
/// raw bytes as other emulators keep them. A ROM that is itself named `.sav` gets `.sav.sav`
/// rather than being overwritten.
fn battery_path_of(rom: &Path) -> PathBuf {
    let sav = rom.with_extension("sav");
    if sav == rom {
        let mut name = rom.as_os_str().to_owned();
        name.push(".sav");
        return name.into();
    }
    sav
}

/// Write `data` to `path` through a temporary file, so a crash while writing leaves either
/// the old or the new contents, never a mix.
fn write_replacing(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

/// Restore the battery-backed RAM from a save file, if the cartridge has some and the file
/// exists. A file of another size (e.g. from an emulator that sizes the RAM differently) is
/// loaded as far as it fits.
pub fn load_battery(emu: &mut Emulator, path: &Path) {
    let len = emu.nes.battery_ram().len();
    if len == 0 {
        return;
    }
    match std::fs::read(path) {
        Ok(data) => {
            if data.len() != len {
                tracing::warn!("{} has {} bytes, the cartridge's battery RAM {len}", path.display(), data.len());
            }
            emu.nes.load_battery_ram(&data);
            tracing::info!("loaded battery RAM from {}", path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("cannot read {}: {e}", path.display()),
    }
}

/// Apply a saved cheat list, if the file exists.
pub fn load_cheats(emu: &mut Emulator, path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    match serde_json::from_str::<Vec<Cheat>>(&text) {
        Ok(list) => {
            let n = list.len();
            match emu.set_cheats(list) {
                Ok(()) => tracing::info!("loaded {n} cheats from {}", path.display()),
                Err(e) => tracing::warn!("cannot apply cheats from {}: {e}", path.display()),
            }
        }
        Err(e) => tracing::warn!("ignoring {}: {e}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_save_is_named_after_the_rom() {
        let sav = |rom: &str| battery_path_of(Path::new(rom));
        assert_eq!(sav("roms/Zelda no Densetsu (Japan).nes"), Path::new("roms/Zelda no Densetsu (Japan).sav"));
        assert_eq!(sav("v1.0/game"), Path::new("v1.0/game.sav"));
        assert_eq!(sav("game.sav"), Path::new("game.sav.sav"), "never the ROM itself");
    }
}
