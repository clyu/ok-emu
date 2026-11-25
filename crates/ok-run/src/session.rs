//! A running emulation session shared by the frontends (window loop, MCP server): the
//! machine (if a ROM is loaded) plus run state, remote-controlled input and persistence.

use std::io::Write;
use std::path::{Path, PathBuf};

use ok_api::{FrameCommand, Input, Machine};
use serde::Serialize;

use crate::movie::{Begin, Movie, MovieHeader, MovieRun, MovieStatus};
use crate::{Error, media, paths};

/// How running a frame ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome<S> {
    /// The frame completed.
    Frame,
    /// Something stopped it (what, is the machine's to say: a breakpoint, a CPU that hangs);
    /// execution paused.
    Stopped(S),
    /// The movie being played has no more frames; nothing ran and execution paused. Input
    /// comes from the controllers again.
    MovieEnd,
}

/// Input held by remote control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held<I> {
    pub input: I,
    /// Frames left; `None` holds it until changed.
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

/// Machine plus run state.
pub struct Session<M: Machine> {
    pub machine: Option<M>,
    pub rom: Option<PathBuf>,
    /// What identifies the loaded ROM ([`Machine::rom_id`]), empty without one.
    pub rom_id: String,
    /// What the next ROM's machine is built with.
    pub config: M::Config,
    /// The frontend loop does not run frames while paused.
    pub paused: bool,
    /// Why execution last stopped by itself.
    pub last_stop: Option<Outcome<M::Stop>>,
    /// What the local controllers (keyboard, gamepads) hold.
    pub local: M::Input,
    /// Input held by remote control, in slots that the core numbers (its controller ports,
    /// say); combined with `local`.
    held: Vec<Held<M::Input>>,
    /// Persist cheats and save states under this directory. `None` turns off all
    /// persistence, including the battery saves kept next to the ROM.
    pub data_dir: Option<PathBuf>,
    /// Incremented whenever a ROM is loaded.
    pub generation: u64,
    /// The movie last recorded or played with the loaded ROM.
    pub last_movie: Option<PathBuf>,
    /// Set by the window frontend; `None` when headless.
    pub display: Option<DisplayInfo>,
    /// Battery-backed memory as last read from or written to the save file; empty if the
    /// machine has none.
    battery_saved: Vec<u8>,
    /// Movie being recorded or played.
    movie: Option<MovieRun<M>>,
    /// Event to perform when the next frame starts.
    event: Option<M::Event>,
}

impl<M: Machine> std::fmt::Debug for Session<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("rom", &self.rom)
            .field("config", &self.config)
            .field("paused", &self.paused)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl<M: Machine> Session<M> {
    pub fn new(config: M::Config, data_dir: Option<PathBuf>) -> Self {
        Self {
            machine: None,
            rom: None,
            rom_id: String::new(),
            config,
            paused: false,
            last_stop: None,
            local: M::Input::default(),
            held: Vec::new(),
            data_dir,
            generation: 0,
            last_movie: None,
            display: None,
            battery_saved: Vec::new(),
            movie: None,
            event: None,
        }
    }

    /// Load a ROM with its saved cheats and battery-backed memory, replacing the current one.
    ///
    /// The current machine's battery-backed memory is written first; if that fails it stays
    /// loaded, since replacing it would lose the game's saves.
    pub fn load_rom(&mut self, path: &Path) -> Result<&mut M, Error> {
        let mut machine = M::load(path, &self.config).map_err(Error::machine)?;
        self.save_battery()
            .map_err(|e| Error::Invalid(format!("cannot write the save file of the loaded ROM, keeping it: {e}")))?;
        if let Err(e) = self.stop_movie() {
            tracing::warn!("{e}");
        }
        self.last_movie = None;
        self.event = None;
        let rom_id = machine.rom_id();
        if let Some(dir) = &self.data_dir {
            load_cheats(&mut machine, &paths::cheats_path(dir, &rom_id));
            load_battery(&mut machine, &paths::battery_path(path));
        }
        self.battery_saved = machine.battery();
        self.rom = Some(path.to_owned());
        self.rom_id = rom_id;
        self.last_stop = None;
        self.held.clear();
        self.generation += 1;
        Ok(self.machine.insert(machine))
    }

    /// The machine, or an error if no ROM is loaded.
    pub fn machine(&mut self) -> Result<&mut M, Error> {
        self.machine.as_mut().ok_or_else(no_rom)
    }

    pub fn machine_ref(&self) -> Result<&M, Error> {
        self.machine.as_ref().ok_or_else(no_rom)
    }

    /// File name of the loaded ROM without extension.
    pub fn rom_name(&self) -> String {
        self.rom.as_ref().and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Hold `input` in `slot` for `frames` frames (`None`: until changed); an empty input
    /// lets go.
    pub fn hold(&mut self, slot: usize, input: M::Input, frames: Option<u64>) {
        if self.held.len() <= slot {
            self.held.resize(slot + 1, Held::default());
        }
        self.held[slot] =
            if input == M::Input::default() || frames == Some(0) { Held::default() } else { Held { input, frames } };
        self.apply_input();
    }

    /// What `slot` holds by remote control.
    pub fn held(&self, slot: usize) -> Held<M::Input> {
        self.held.get(slot).copied().unwrap_or_default()
    }

    /// What the controllers hold: the local ones plus held input.
    pub fn live_input(&self) -> M::Input {
        self.held.iter().fold(self.local, |live, held| live.merge(held.input))
    }

    /// Push the controller state (local plus held input) to the machine. While a movie is
    /// recorded or played, it sets the machine's input instead, frame by frame.
    pub fn apply_input(&mut self) {
        if self.movie.is_some() {
            return;
        }
        let live = self.live_input();
        if let Some(machine) = &mut self.machine {
            machine.set_input(live);
        }
    }

    /// Run one frame. Execution pauses by itself when the machine stops (a breakpoint, say)
    /// or the movie being played ends.
    pub fn run_frame(&mut self) -> Result<Outcome<M::Stop>, Error> {
        if let Some(end) = self.begin_frame()? {
            return Ok(end);
        }
        self.apply_input();
        let out = match self.machine()?.run_frame() {
            Ok(()) => Outcome::Frame,
            Err(stop) => Outcome::Stopped(stop),
        };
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

    /// Pause and remember why, if `out` is the machine stopping or the movie ending. For a
    /// core that runs the machine itself (stepping instructions) after
    /// [`Session::begin_frame`].
    pub fn note_stop(&mut self, out: &Outcome<M::Stop>) {
        if !matches!(out, Outcome::Frame) {
            self.paused = true;
            self.last_stop = Some(out.clone());
        }
    }

    /// Press the reset button, or power cycle with `hard`. A recording stores this; playback
    /// stops, since the movie did not do it.
    pub fn reset(&mut self, hard: bool) -> Result<(), Error> {
        if self.movie.as_ref().is_some_and(MovieRun::is_playing) {
            self.stop_movie()?;
        }
        let machine = self.machine.as_mut().ok_or_else(no_rom)?;
        machine.reset(hard);
        let frames_run = machine.frames_run();
        if let Some(run) = &mut self.movie {
            run.command(if hard { FrameCommand::PowerCycle } else { FrameCommand::Reset }, frames_run);
        }
        self.last_stop = None;
        Ok(())
    }

    /// Do `event` to the console when the next frame starts, which is where a movie being
    /// recorded stores it; a movie being played stops, since it did not do it. Fails if the
    /// console cannot take the event.
    pub fn post_event(&mut self, event: M::Event) -> Result<(), Error> {
        self.machine_ref()?.accepts(&event).map_err(Error::machine)?;
        if self.movie.as_ref().is_some_and(MovieRun::is_playing) {
            self.stop_movie()?;
        }
        self.event = Some(event);
        Ok(())
    }

    /// The event that [`Session::post_event`] left for the next frame.
    pub fn pending_event(&self) -> Option<&M::Event> {
        self.event.as_ref()
    }

    /// Load a save state. A movie being recorded or played stops: the state does not
    /// follow from its input.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), Error> {
        self.machine()?;
        self.stop_movie()?;
        self.machine()?.load_state(data).map_err(Error::machine)?;
        self.last_stop = None;
        Ok(())
    }

    // ------------------------------------------------------------------ movies

    /// Default movie file of the loaded ROM (the F6/F7 hotkeys use it).
    pub fn movie_slot(&self) -> Option<PathBuf> {
        let dir = self.data_dir.as_ref()?;
        self.machine.as_ref().map(|_| paths::movie_path(dir, &self.rom_id))
    }

    /// The movie being recorded or played, if any.
    pub fn movie_status(&self) -> Option<MovieStatus> {
        let run = self.movie.as_ref()?;
        Some(run.status(self.machine.as_ref().map_or(0, M::frames_run)))
    }

    /// File of the movie being recorded or played.
    pub fn movie_path(&self) -> Option<&Path> {
        self.movie.as_ref().map(MovieRun::path)
    }

    /// Record the input from the current state on into `path`, replacing the file. A movie
    /// in progress stops first.
    pub fn start_recording(&mut self, path: &Path) -> Result<(), Error> {
        self.machine()?;
        self.stop_movie()?;
        let machine = self.machine.as_ref().ok_or_else(no_rom)?;
        let header = MovieHeader::new::<M>(self.rom_name(), self.rom_id.clone(), machine.enabled_cheats());
        self.movie = Some(MovieRun::record(path, &header, &machine.save_state(), machine.frames_run())?);
        self.last_movie = Some(path.to_owned());
        Ok(())
    }

    /// Load the start state of the movie in `path` and play its input from the next frame
    /// on; local and held input are ignored until it ends. A movie in progress stops first
    /// (so a recording can be played right away).
    ///
    /// The save file is not written while a movie plays, nor afterwards with the
    /// battery-backed memory the movie left: the movie's saves are not the player's.
    pub fn start_playback(&mut self, path: &Path) -> Result<Playback, Error> {
        self.machine()?;
        self.stop_movie()?;
        let movie = Movie::<M>::read(path)?;
        if movie.header.rom_sha1 != self.rom_id {
            return Err(Error::Invalid(format!(
                "{} was recorded with another ROM ({}, SHA-1 {})",
                path.display(),
                movie.header.rom,
                movie.header.rom_sha1
            )));
        }
        // The player's latest save must reach the file before the start state replaces it.
        self.save_battery()?;
        let machine = self.machine()?;
        machine.load_state(&movie.state).map_err(Error::machine)?;
        let cheats_match = machine.enabled_cheats() == movie.header.cheats;
        let frames = movie.frames.len() as u64;
        self.movie = Some(MovieRun::play(path, movie.frames, machine.frames_run()));
        self.last_movie = Some(path.to_owned());
        self.last_stop = None;
        Ok(Playback { header: movie.header, frames, cheats_match })
    }

    /// Stop recording (completing the file) or playing. Returns where the movie was.
    pub fn stop_movie(&mut self) -> Result<Option<MovieStatus>, Error> {
        let status = self.movie_status();
        let Some(mut run) = self.movie.take() else { return Ok(None) };
        if run.is_playing() {
            // From here on the game saves for the player, starting from the movie's memory.
            if let Some(machine) = &self.machine {
                self.battery_saved = machine.battery();
            }
        } else {
            run.flush().map_err(|e| Error::Invalid(format!("cannot write {}: {e}", run.path().display())))?;
        }
        Ok(status)
    }

    /// Write the recorded input to the movie file; frontends call this regularly so a
    /// crash loses little of a recording.
    pub fn flush_movie(&mut self) -> Result<(), Error> {
        match &mut self.movie {
            Some(run) => run.flush().map_err(|e| Error::Invalid(format!("cannot write {}: {e}", run.path().display()))),
            None => Ok(()),
        }
    }

    /// Let the movie set the input (and perform a recorded reset and event) before the
    /// machine runs, and perform the event that [`Session::post_event`] left. Returns the
    /// outcome when playback has ended instead.
    ///
    /// [`Session::run_frame`] calls it; so does a core that runs the machine itself, to
    /// step instructions.
    pub fn begin_frame(&mut self) -> Result<Option<Outcome<M::Stop>>, Error> {
        let live = self.live_input();
        let Some(machine) = &mut self.machine else { return Ok(None) };
        let Some(run) = &mut self.movie else {
            if let Some(event) = self.event.take() {
                machine.deliver(event);
            }
            return Ok(None);
        };
        let begin = match run.begin(machine.frames_run(), live, &mut self.event) {
            Ok(b) => b,
            Err(e) => {
                // A recording that cannot be written ends; the game goes on.
                let path = run.path().display().to_string();
                self.movie = None;
                return Err(Error::Invalid(format!("recording to {path} stopped: {e}")));
            }
        };
        match begin {
            Begin::Run(input) => {
                match input.command {
                    FrameCommand::None => {}
                    FrameCommand::Reset => machine.reset(false),
                    FrameCommand::PowerCycle => machine.reset(true),
                }
                if let Some(event) = input.event {
                    machine.deliver(event);
                }
                machine.set_input(input.input);
                Ok(None)
            }
            Begin::End => {
                self.stop_movie()?;
                let out = Outcome::MovieEnd;
                self.note_stop(&out);
                Ok(Some(out))
            }
        }
    }

    // ------------------------------------------------------------------ persistence

    /// Default save-state file of the loaded ROM.
    pub fn state_path(&self) -> Option<PathBuf> {
        let dir = self.data_dir.as_ref()?;
        self.machine.as_ref().map(|_| paths::state_path(dir, &self.rom_id))
    }

    /// Save file of the loaded ROM's battery-backed memory (`None` if it has none).
    pub fn battery_path(&self) -> Option<PathBuf> {
        let rom = self.rom.as_ref().filter(|_| self.data_dir.is_some())?;
        (!self.battery_saved.is_empty()).then(|| paths::battery_path(rom))
    }

    /// Write the battery-backed memory to the save file if it changed since it was last
    /// read or written. Returns whether the file was written.
    ///
    /// Frontends call this regularly and before quitting: a real cartridge keeps its saves
    /// the moment the game writes them, so they should survive a crash too.
    pub fn save_battery(&mut self) -> Result<bool, Error> {
        if self.movie.as_ref().is_some_and(MovieRun::is_playing) {
            return Ok(false);
        }
        let (Some(path), Some(machine)) = (self.battery_path(), &self.machine) else { return Ok(false) };
        let ram = machine.battery();
        if ram == self.battery_saved {
            return Ok(false);
        }
        write_replacing(&path, &ram)?;
        tracing::debug!("battery RAM saved to {}", path.display());
        self.battery_saved = ram;
        Ok(true)
    }

    /// Save the machine's picture, all of it, as a PNG image in the data directory, named
    /// after the loaded ROM and the local time now ([`paths::screenshot_path`]). Returns the
    /// file, which is new: no earlier screenshot is replaced.
    pub fn save_screenshot(&self) -> Result<PathBuf, Error> {
        self.save_screenshot_at(&paths::local_stamp())
    }

    /// [`Session::save_screenshot`] with `stamp` (`YYYYMMDD-HHMMSS`) for the time. A file of
    /// that name makes it take the next number ([`paths::screenshot_path`]).
    pub fn save_screenshot_at(&self, stamp: &str) -> Result<PathBuf, Error> {
        let machine = self.machine_ref()?;
        let dir = self
            .data_dir
            .as_ref()
            .ok_or_else(|| Error::Invalid("there is no data directory to keep screenshots in".into()))?;
        let png = media::picture_to_png(&M::video(), machine.picture())?;
        let name = self.rom_name();
        std::fs::create_dir_all(paths::screenshot_dir(dir))?;
        let mut n = 1;
        loop {
            let path = paths::screenshot_path(dir, &name, stamp, n);
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    if let Err(e) = file.write_all(&png) {
                        drop(file);
                        let _ = std::fs::remove_file(&path);
                        return Err(e.into());
                    }
                    return Ok(path);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Write the cheat list of the loaded ROM to the data directory.
    pub fn save_cheats(&self) -> Result<(), Error> {
        let (Some(dir), Some(machine)) = (&self.data_dir, &self.machine) else { return Ok(()) };
        let path = paths::cheats_path(dir, &self.rom_id);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, machine.cheats_json())?;
        Ok(())
    }
}

fn no_rom() -> Error {
    Error::Invalid("no ROM loaded".into())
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

/// Restore the battery-backed memory from a save file, if the machine has some and the file
/// exists. A file of another size (e.g. from a program that sizes the memory differently) is
/// loaded as far as it fits.
fn load_battery<M: Machine>(machine: &mut M, path: &Path) {
    let len = machine.battery().len();
    if len == 0 {
        return;
    }
    match std::fs::read(path) {
        Ok(data) => {
            if data.len() != len {
                tracing::warn!("{} has {} bytes, the cartridge's battery RAM {len}", path.display(), data.len());
            }
            machine.load_battery(&data);
            tracing::info!("loaded battery RAM from {}", path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!("cannot read {}: {e}", path.display()),
    }
}

/// Apply a saved cheat list, if the file exists.
fn load_cheats<M: Machine>(machine: &mut M, path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    match machine.load_cheats(&text) {
        Ok(n) => tracing::info!("loaded {n} cheats from {}", path.display()),
        Err(e) => tracing::warn!("ignoring {}: {e}", path.display()),
    }
}
