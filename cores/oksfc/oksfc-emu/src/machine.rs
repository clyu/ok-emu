//! OK-SFC as the machine that ok-emu's shared code runs: sessions, input movies, the
//! emulation thread, the window, headless runs and benchmarks are `ok_run`'s, for any core.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use ok_api::{Input, Machine, Picture, Pressed, Video};
use oksfc_core::cart::Cartridge;
use oksfc_core::clock::DSP_RATE;
use oksfc_core::io::buttons;
use oksfc_core::ppu::render::LINE_STRIDE;
use oksfc_core::ppu::{HEIGHT, WIDTH};
use oksfc_core::scope::{self, ScopeInput};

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

/// What the window's thread knows about the console.
#[derive(Debug, Default)]
pub struct SnesShared {
    /// Port 2 has the Super Scope, not a controller: the game is played with it alone, or
    /// the player plugged it in.
    pub scope: AtomicBool,
}

/// What the controllers in ports 1 and 2 hold.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnesInput {
    /// The buttons held on controllers 1 and 2 (`oksfc_core::io::buttons`); with the Super
    /// Scope in port 2 the second has none.
    pub pads: [u16; 2],
    /// What the Super Scope in port 2 does, if it is in place of controller 2.
    pub scope: Option<ScopeInput>,
}

impl SnesInput {
    /// Buttons held on the controllers.
    pub fn pads(pads: [u16; 2]) -> Self {
        Self { pads, scope: None }
    }
}

impl Input for SnesInput {
    /// The buttons of the Super Scope that either holds, aimed where `other` aims if it aims
    /// at the picture: what a remote control holds is `other`.
    fn merge(self, other: Self) -> Self {
        let scope = match (self.scope, other.scope) {
            (Some(a), Some(b)) => Some(ScopeInput { aim: b.aim.or(a.aim), buttons: a.buttons | b.buttons }),
            (a, b) => a.or(b),
        };
        Self { pads: self.pads.merge(other.pads), scope }
    }
}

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
    type Input = SnesInput;
    type Event = NoEvent;
    type Stop = Stop;
    type Work = Work;
    type Shared = SnesShared;
    type Error = EmuError;

    fn load(path: &Path, config: &Config) -> Result<Self, EmuError> {
        let cart = Cartridge::load(path, &config.firmware_dirs)
            .map_err(|e| EmuError::Invalid(format!("cannot load {}: {e}", path.display())))?;
        if let Some(dsp) = &cart.dsp
            && let Some((chip, _)) = &dsp.firmware
            && *chip != dsp.chip
        {
            tracing::warn!(
                "the game came with a {}, whose firmware {}.bin was not found: running the {}'s",
                dsp.chip,
                dsp.chip.file_stem(),
                chip
            );
        }
        Emulator::new(cart, config.clone())
    }

    fn rom_id(&self) -> String {
        self.cartridge().sha1_hex()
    }

    /// Pictures of 256 × 240 (line 0 is never drawn), BGR555 pixels with the brightness
    /// applied; frames of the hi-res modes and of interlace have twice the columns or lines.
    fn video() -> Video {
        Video {
            width: WIDTH as u32,
            height: HEIGHT as u32,
            max_scale: [2, 2],
            other_widths: &[],
            other_heights: &[],
            palette: (0..0x8000).map(rgb).collect(),
            deep: false,
        }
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

    fn set_input(&mut self, input: SnesInput) {
        self.snes.set_pads(input.pads);
        self.snes.set_scope(input.scope);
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
        Picture { pixels, width: width as u32, height: height as u32, stride: LINE_STRIDE as u32, deep: false }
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
    fn parse_press(what: &str) -> Result<Pressed<SnesInput, NoEvent>, String> {
        Ok(Pressed::Input(SnesInput::pads([parse_buttons(what)?, 0])))
    }

    fn work(&self) -> Work {
        Work::of(self)
    }

    fn publish(machine: Option<&Self>, shared: &SnesShared) {
        let scope = machine.is_some_and(|emu| scope::is_scope_game(&emu.cartridge().header.title));
        shared.scope.store(scope, Ordering::Relaxed);
    }
}
