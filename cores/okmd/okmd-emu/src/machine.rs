//! OK-MD as the machine that ok-emu's shared code runs: sessions, input movies, the emulation
//! thread, the window, headless runs and benchmarks are `ok_run`'s, for any core.

use std::path::Path;

use ok_api::{Machine, Picture, Pressed, Video};
use okmd_core::cart::Cartridge;
use okmd_core::clock;
use okmd_core::io::buttons;
use okmd_core::sound::SAMPLE_RATE;
use okmd_core::vdp::render::{COLOURS, ROWS, STRIDE};

use crate::movie::{self, FrameInput};
use crate::views::rgb;
use crate::work::Work;
use crate::{BreakInfo, Cheat, Config, EmuError, Emulator, RunOutcome};

/// Why a frame stopped before its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// A breakpoint (see [`RunOutcome::Break`]).
    Break(BreakInfo),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Break(b) => write!(f, "breakpoint #{} at ${:06X}", b.breakpoint, b.pc),
        }
    }
}

/// Nothing is done to the console as a frame starts but its buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoEvent {}

/// The mask of the controller buttons that `names` joins with `+` (`a+right`).
pub fn parse_buttons(names: &str) -> Result<u16, String> {
    names.split('+').try_fold(0, |mask, name| {
        let name = name.trim().to_ascii_lowercase();
        let known = buttons::NAMES.iter().find(|(n, _)| *n == name);
        known.map(|(_, bit)| mask | bit).ok_or_else(|| format!("unknown button '{name}'"))
    })
}

impl Machine for Emulator {
    const NAME: &'static str = "okmd";
    const SYSTEM: &'static str = "Mega Drive/Genesis";
    const EXTENSIONS: &'static [&'static str] = &["md", "gen", "smd", "bin"];
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const MOVIE_MAGIC: &'static [u8; 8] = movie::MAGIC;
    const MOVIE_VERSION: u32 = movie::VERSION;
    const SAMPLE_RATE: u32 = SAMPLE_RATE;
    const CHANNELS: u32 = 2;

    type Config = Config;
    /// The buttons held on controllers 1 and 2 (`okmd_core::io::buttons`).
    type Input = [u16; 2];
    type Event = NoEvent;
    type Stop = Stop;
    type Work = Work;
    type Shared = ();
    type Error = EmuError;

    fn load(path: &Path, config: &Config) -> Result<Self, EmuError> {
        let invalid = |e: &dyn std::fmt::Display| EmuError::Invalid(format!("cannot load {}: {e}", path.display()));
        let image = std::fs::read(path).map_err(|e| invalid(&e))?;
        let cart = Cartridge::parse(&image).map_err(|e| invalid(&e))?;
        if cart.rom.len() > 0x40_0000 && !cart.header.console.starts_with("SEGA SSF") {
            tracing::warn!("the ROM is larger than the 4 MiB that the console sees; assuming bank registers");
        }
        Emulator::new(cart, *config)
    }

    fn rom_id(&self) -> String {
        self.cartridge().sha1.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Pictures of 320 × 240, or of 256 columns where a line has 32 cells; one of 224 lines has
    /// borders above and below. Interlaced ones have twice the lines.
    fn video() -> Video {
        Video {
            width: STRIDE as u32,
            height: ROWS as u32,
            max_scale: [1, 2],
            other_widths: &[256],
            other_heights: &[],
            palette: (0..COLOURS as u16).map(rgb).collect(),
            deep: false,
        }
    }

    fn engine(&self) -> &'static str {
        Emulator::engine(self).name()
    }

    fn frame_rate(&self) -> f64 {
        clock::frame_rate(self.md.bus.region.pal())
    }

    fn frames_run(&self) -> u64 {
        Emulator::frames_run(self)
    }

    fn set_input(&mut self, input: [u16; 2]) {
        self.md.bus.io.held = input;
    }

    fn accepts(&self, event: &NoEvent) -> Result<(), EmuError> {
        match *event {}
    }

    fn deliver(&mut self, event: NoEvent) {
        match event {}
    }

    fn reset(&mut self, hard: bool) {
        if !hard {
            Emulator::reset(self);
        } else if let Err(e) = self.power_cycle() {
            tracing::error!("cannot switch the console on again: {e}");
        }
    }

    fn run_frame(&mut self) -> Result<(), Stop> {
        match Emulator::run_frame(self) {
            RunOutcome::Break(b) => Err(Stop::Break(b)),
            _ => Ok(()),
        }
    }

    fn picture(&self) -> Picture<'_> {
        let (pixels, width, height) = self.md.bus.vdp.renderer.picture();
        Picture { pixels, width, height, stride: STRIDE as u32, deep: false }
    }

    fn take_audio(&mut self) -> Vec<f32> {
        self.md.bus.sound.take(self.md.bus.region.pal())
    }

    fn save_state(&self) -> Vec<u8> {
        Emulator::save_state(self)
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        Emulator::load_state(self, data)
    }

    fn battery(&self) -> Vec<u8> {
        Emulator::battery(self)
    }

    fn load_battery(&mut self, data: &[u8]) {
        Emulator::load_battery(self, data);
    }

    fn add_cheat(&mut self, code: &str) -> Result<(), EmuError> {
        Emulator::add_cheat(self, code, "").map(|_| ())
    }

    fn cheats_json(&self) -> String {
        serde_json::to_string_pretty(self.cheats()).expect("cheats are plain data")
    }

    fn load_cheats(&mut self, json: &str) -> Result<usize, String> {
        let list: Vec<Cheat> = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let n = list.len();
        self.set_cheats(list).map_err(|e| format!("cannot apply its cheats: {e}"))?;
        Ok(n)
    }

    fn enabled_cheats(&self) -> Vec<String> {
        let mut codes: Vec<String> = self.cheats().iter().filter(|c| c.enabled).map(|c| c.code.clone()).collect();
        codes.sort();
        codes
    }

    fn encode_frame(frame: &FrameInput, out: &mut Vec<u8>) {
        movie::encode_frame(frame, out);
    }

    fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput, usize)>, String> {
        movie::decode_frame(data)
    }

    /// Buttons of controller 1 joined by `+`: a, b, c, x, y, z, start, mode and the directions.
    fn parse_press(what: &str) -> Result<Pressed<[u16; 2], NoEvent>, String> {
        Ok(Pressed::Input([parse_buttons(what)?, 0]))
    }

    fn work(&self) -> Work {
        Work::of(self)
    }

    fn publish(_: Option<&Self>, (): &()) {}
}
