//! A running emulation session shared by the frontends (window loop, MCP server): the
//! emulator (if a ROM is loaded) plus run state, remote-controlled input and persistence.

use std::path::{Path, PathBuf};

use okfc_core::cart::Cartridge;
use serde::Serialize;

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
    /// Battery-backed RAM as last read from or written to the save file; empty if the
    /// cartridge has none.
    battery_saved: Vec<u8>,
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
            battery_saved: Vec::new(),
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

    /// Push the controller state (local pads plus held buttons) to the console.
    pub fn apply_buttons(&mut self) {
        if let Some(emu) = &mut self.emu {
            for port in 0..2 {
                emu.nes.set_buttons(port, self.pads[port] | self.held[port].buttons);
            }
        }
    }

    /// Run one frame. Execution pauses by itself on a breakpoint or a CPU jam.
    pub fn run_frame(&mut self) -> Result<RunOutcome, EmuError> {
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
        if matches!(out, RunOutcome::Break(_) | RunOutcome::Jammed) {
            self.paused = true;
            self.last_stop = Some(out.clone());
        }
    }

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
