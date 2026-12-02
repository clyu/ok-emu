//! OK-SFC as the machine that ok-emu's shared code runs: sessions, input movies, the
//! emulation thread, the window, headless runs and benchmarks are `ok_run`'s, for any core.

use std::path::Path;

use ok_api::{Machine, Picture, Pressed, Video};
use oksfc_core::cart::Cartridge;
use oksfc_core::clock::DSP_RATE;
use oksfc_core::io::buttons;
use oksfc_core::ppu::render::LINE_STRIDE;
use oksfc_core::ppu::{HEIGHT, WIDTH};

use crate::movie::{self, FrameInput};
use crate::views::rgb;
use crate::work::Work;
use crate::{BreakInfo, Cheat, Config, EmuError, Emulator, Processor, RunOutcome};

/// Why a frame stopped before its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// A breakpoint (see [`RunOutcome::Break`]).
    Break(BreakInfo),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Break(b) => {
                let of = if b.processor == Processor::Sa1 { "the SA-1's " } else { "" };
                write!(f, "{of}breakpoint #{} at ${:02X}:{:04X}", b.breakpoint, b.pc >> 16, b.pc & 0xFFFF)
            }
        }
    }
}

/// Nothing is done to the console as a frame starts but its buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoEvent {}

/// What the window's thread knows about the console: nothing yet.
#[derive(Debug, Default)]
pub struct SnesShared {}

/// The mask of the controller buttons that `names` joins with `+` (`a+right`).
pub fn parse_buttons(names: &str) -> Result<u16, String> {
    let mut mask = 0;
    for name in names.split('+') {
        mask |= match name.trim().to_ascii_lowercase().as_str() {
            "a" => buttons::A,
            "b" => buttons::B,
            "x" => buttons::X,
            "y" => buttons::Y,
            "l" => buttons::L,
            "r" => buttons::R,
            "select" => buttons::SELECT,
            "start" => buttons::START,
            "up" => buttons::UP,
            "down" => buttons::DOWN,
            "left" => buttons::LEFT,
            "right" => buttons::RIGHT,
            other => return Err(format!("unknown button '{other}'")),
        };
    }
    Ok(mask)
}

impl Machine for Emulator {
    const NAME: &'static str = "oksfc";
    const SYSTEM: &'static str = "SNES/Super Famicom";
    const EXTENSIONS: &'static [&'static str] = &["sfc", "smc"];
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const MOVIE_MAGIC: &'static [u8; 8] = movie::MAGIC;
    const MOVIE_VERSION: u32 = movie::VERSION;
    const SAMPLE_RATE: u32 = DSP_RATE;
    const CHANNELS: u32 = 2;

    type Config = Config;
    /// The buttons held on controllers 1 and 2 (`oksfc_core::io::buttons`).
    type Input = [u16; 2];
    type Event = NoEvent;
    type Stop = Stop;
    type Work = Work;
    type Shared = SnesShared;
    type Error = EmuError;

    fn load(path: &Path, config: &Config) -> Result<Self, EmuError> {
        let cart =
            Cartridge::load(path).map_err(|e| EmuError::Invalid(format!("cannot load {}: {e}", path.display())))?;
        if let Some(dsp) = &cart.dsp
            && let Some((chip, _)) = &dsp.firmware
            && *chip != dsp.chip
        {
            tracing::warn!(
                "the game came with a {}, whose firmware {}.bin is not next to the ROM: running the {}'s",
                dsp.chip,
                dsp.chip.file_stem(),
                chip
            );
        }
        Emulator::new(cart, *config)
    }

    fn rom_id(&self) -> String {
        self.cartridge().sha1_hex()
    }

    /// Pictures of 256 × 240 (line 0 is never drawn), BGR555 pixels with the brightness
    /// applied; frames of the hi-res modes and of interlace have twice the columns or lines.
    fn video() -> Video {
        Video { width: WIDTH as u32, height: HEIGHT as u32, max_scale: [2, 2], palette: (0..0x8000).map(rgb).collect() }
    }

    fn engine(&self) -> &'static str {
        Emulator::engine(self).name()
    }

    fn frame_rate(&self) -> f64 {
        self.snes.bus.timing.frame_rate()
    }

    fn frames_run(&self) -> u64 {
        Emulator::frames_run(self)
    }

    fn set_input(&mut self, input: [u16; 2]) {
        self.snes.set_pads(input);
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
        let (pixels, width, height) = self.snes.bus.ppu.picture();
        Picture { pixels, width: width as u32, height: height as u32, stride: LINE_STRIDE as u32 }
    }

    fn take_audio(&mut self) -> Vec<f32> {
        let samples = std::mem::take(&mut self.snes.bus.apu.mem.samples);
        samples.into_iter().map(|s| f32::from(s) / 32768.0).collect()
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

    /// Buttons of controller 1 joined by `+`: a, b, x, y, l, r, select, start and the
    /// directions.
    fn parse_press(what: &str) -> Result<Pressed<[u16; 2], NoEvent>, String> {
        Ok(Pressed::Input([parse_buttons(what)?, 0]))
    }

    fn work(&self) -> Work {
        Work::of(self)
    }

    fn publish(_: Option<&Self>, _: &SnesShared) {}
}
