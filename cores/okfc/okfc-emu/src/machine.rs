//! OK-FC as the machine that ok-emu's shared code runs: sessions, input movies, the
//! emulation thread, the window, headless runs and benchmarks are `ok_run`'s, for any core.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use ok_api::{Machine, Picture, Pressed, Video};
use okfc_core::cart::Cartridge;
use okfc_core::input::buttons;
use okfc_core::mapper::barcode::{self, BarcodeError};
use okfc_core::palette::{self, PaletteParams};
use okfc_core::ppu::{HEIGHT, WIDTH};
use okfc_core::system::DEFAULT_SAMPLE_RATE;

use crate::movie::{self, Barcode, FrameInput};
use crate::work::Work;
use crate::{BreakInfo, Cheat, EmuError, Emulator, EngineKind, RunOutcome};

/// Why a frame stopped before its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// A breakpoint fired (see [`RunOutcome::Break`]).
    Break(BreakInfo),
    /// The CPU executed a JAM opcode.
    Jammed,
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Break(b) => write!(f, "breakpoint #{} at ${:04X}", b.breakpoint, b.pc),
            Stop::Jammed => f.write_str("CPU jammed"),
        }
    }
}

/// What the window's thread knows about the console.
#[derive(Debug, Default)]
pub struct NesShared {
    /// The cartridge has a barcode reader (the Datach's).
    pub barcode_reader: AtomicBool,
}

/// The mask of the controller buttons that `names` joins with `+` (`a+right`).
pub fn parse_buttons(names: &str) -> Result<u8, String> {
    let mut mask = 0u8;
    for name in names.split('+') {
        mask |= match name.trim().to_ascii_lowercase().as_str() {
            "a" => buttons::A,
            "b" => buttons::B,
            "select" => buttons::SELECT,
            "start" => buttons::START,
            "up" => buttons::UP,
            "down" => buttons::DOWN,
            "left" => buttons::LEFT,
            "right" => buttons::RIGHT,
            "reset" | "power" => return Err(format!("{name} cannot be combined with buttons")),
            other => return Err(format!("unknown button '{other}'")),
        };
    }
    Ok(mask)
}

impl Machine for Emulator {
    const NAME: &'static str = "okfc";
    const SYSTEM: &'static str = "NES/Famicom";
    const EXTENSIONS: &'static [&'static str] = &["nes"];
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const MOVIE_MAGIC: &'static [u8; 8] = movie::MAGIC;
    const MOVIE_VERSION: u32 = movie::VERSION;
    const SAMPLE_RATE: u32 = DEFAULT_SAMPLE_RATE;
    const CHANNELS: u32 = 1;

    type Config = EngineKind;
    /// The buttons held on controllers 1 and 2 (`okfc_core::input::buttons`).
    type Input = [u8; 2];
    /// A barcode card swiped past the Datach's reader.
    type Event = Barcode;
    type Stop = Stop;
    type Work = Work;
    type Shared = NesShared;
    type Error = EmuError;

    fn load(path: &Path, config: &EngineKind) -> Result<Self, EmuError> {
        let cart =
            Cartridge::load(path).map_err(|e| EmuError::Invalid(format!("cannot load {}: {e}", path.display())))?;
        Emulator::new(&cart, *config)
    }

    fn rom_id(&self) -> String {
        self.nes.bus.cart_sha1.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn video() -> Video {
        Video {
            width: WIDTH as u32,
            height: HEIGHT as u32,
            max_scale: [1, 1],
            other_widths: &[],
            other_heights: &[],
            palette: palette::generate(&PaletteParams::default()),
            deep: false,
        }
    }

    fn engine(&self) -> &'static str {
        Emulator::engine(self).name()
    }

    fn frame_rate(&self) -> f64 {
        self.nes.bus.timing.frame_rate()
    }

    fn frames_run(&self) -> u64 {
        Emulator::frames_run(self)
    }

    fn set_input(&mut self, input: [u8; 2]) {
        for (port, buttons) in input.into_iter().enumerate() {
            self.nes.set_buttons(port, buttons);
        }
    }

    fn accepts(&self, _card: &Barcode) -> Result<(), EmuError> {
        match self.nes.bus.mapper.barcode_reader() {
            Some(_) => Ok(()),
            None => Err(EmuError::Invalid(BarcodeError::NoReader.to_string())),
        }
    }

    fn deliver(&mut self, card: Barcode) {
        // The session or the movie checked the card.
        if let Err(e) = self.nes.swipe_barcode(card.as_str()) {
            tracing::warn!("cannot swipe {}: {e}", card.as_str());
        }
    }

    fn reset(&mut self, hard: bool) {
        if hard { self.power_cycle() } else { Emulator::reset(self) }
    }

    fn run_frame(&mut self) -> Result<(), Stop> {
        match Emulator::run_frame(self) {
            RunOutcome::Break(b) => Err(Stop::Break(b)),
            RunOutcome::Jammed => Err(Stop::Jammed),
            _ => Ok(()),
        }
    }

    fn picture(&self) -> Picture<'_> {
        Picture::packed(self.nes.frame_buffer(), WIDTH as u32, HEIGHT as u32)
    }

    fn take_audio(&mut self) -> Vec<f32> {
        self.nes.take_audio()
    }

    fn save_state(&self) -> Vec<u8> {
        Emulator::save_state(self)
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        Emulator::load_state(self, data)
    }

    fn battery(&self) -> Vec<u8> {
        self.nes.battery_ram()
    }

    fn load_battery(&mut self, data: &[u8]) {
        self.nes.load_battery_ram(data);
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

    /// Buttons of controller 1 joined by `+`, or `barcode:CODE`: a card of 13 or 8 digits, or
    /// of 12 or 7 without the check digit.
    fn parse_press(what: &str) -> Result<Pressed<[u8; 2], Barcode>, String> {
        if let Some(code) = what.trim().strip_prefix("barcode:") {
            let code = barcode::complete(code).map_err(|e| e.to_string())?;
            return Ok(Pressed::Event(Barcode::new(&code).expect("a completed number has 8 or 13 digits")));
        }
        Ok(Pressed::Input([parse_buttons(what)?, 0]))
    }

    fn work(&self) -> Work {
        Work::of(self)
    }

    fn publish(machine: Option<&Self>, shared: &NesShared) {
        let reader = machine.is_some_and(|emu| emu.nes.bus.mapper.barcode_reader().is_some());
        shared.barcode_reader.store(reader, Ordering::Relaxed);
    }
}
