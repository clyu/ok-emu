//! OK-PS as the machine that ok-emu's shared code runs: sessions, input movies, the emulation
//! thread, the window, headless runs and benchmarks are `ok_run`'s, for any core.

use std::path::Path;

use ok_api::{Machine, Picture, Pressed, Video};
use okps_core::gpu::STRIDE;
use okps_core::pad::{PadInput, button};
use okps_core::spu::SAMPLE_RATE;

use crate::movie::{self, FrameInput};
use crate::views::rgb;
use crate::work::Work;
use crate::{BreakInfo, Cheat, Config, EmuError, Emulator, RunOutcome, loading};

/// Why a frame stopped before its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// A breakpoint (see [`RunOutcome::Break`]).
    Break(BreakInfo),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Break(b) => write!(f, "breakpoint #{} at ${:08X}", b.breakpoint, b.pc),
        }
    }
}

/// What is held on the controllers of ports 1 and 2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pads(pub [PadInput; 2]);

impl ok_api::Input for Pads {
    /// The buttons that either holds, and of each stick's axes the place farther from the middle.
    fn merge(mut self, other: Self) -> Self {
        for (a, b) in self.0.iter_mut().zip(other.0) {
            a.buttons |= b.buttons;
            for (a, b) in a.sticks.iter_mut().zip(b.sticks) {
                if b.abs_diff(0x80) > a.abs_diff(0x80) {
                    *a = b;
                }
            }
        }
        self
    }
}

/// Something done to the drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveEvent {
    /// Its lid opens.
    Open,
    /// It closes over the disc after the last one, the first after the last of all.
    Next,
    /// It closes over the disc of this number, from 0 on.
    Insert(u8),
}

/// What is held where `names` joins buttons with `+` (`cross+right`), and places of the sticks'
/// axes from 0 to 255 (`lx=0`; `ly`, `rx`, `ry`).
pub fn parse_pad(names: &str) -> Result<PadInput, String> {
    names.split('+').try_fold(PadInput::default(), |mut pad, name| {
        let name = name.trim().to_ascii_lowercase();
        if let Some((axis, place)) = name.split_once('=') {
            let n = ["rx", "ry", "lx", "ly"].iter().position(|&a| a == axis);
            let n = n.ok_or_else(|| format!("unknown axis '{axis}' (lx, ly, rx, ry)"))?;
            pad.sticks[n] = place.parse().map_err(|_| format!("'{place}' is no place from 0 to 255"))?;
            return Ok(pad);
        }
        let known = button::NAMES.iter().find(|(n, _)| *n == name);
        let (_, bit) = known.ok_or_else(|| format!("unknown button '{name}'"))?;
        pad.buttons |= bit;
        Ok(pad)
    })
}

impl Machine for Emulator {
    const NAME: &'static str = "okps";
    const SYSTEM: &'static str = "PlayStation";
    const EXTENSIONS: &'static [&'static str] = &["cue", "chd", "m3u", "iso", "img", "exe", "psexe", "ps-exe", "psx"];
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const MOVIE_MAGIC: &'static [u8; 8] = movie::MAGIC;
    const MOVIE_VERSION: u32 = movie::VERSION;
    const SAMPLE_RATE: u32 = SAMPLE_RATE;
    const CHANNELS: u32 = 2;

    type Config = Config;
    type Input = Pads;
    type Event = DriveEvent;
    type Stop = Stop;
    type Work = Work;
    type Shared = ();
    type Error = EmuError;

    fn load(path: &Path, config: &Config) -> Result<Self, EmuError> {
        Emulator::new(loading::setup(path, config)?, config.engine)
    }

    fn rom_id(&self) -> String {
        self.ps.sha1.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Pictures of 320 dots and 240 lines, or 288 of a PAL picture; of 256 to 640 dots, as a
    /// program sets the GPU, and with both fields' lines if it is interlaced.
    fn video() -> Video {
        Video {
            width: 320,
            height: 240,
            max_scale: [2, 2],
            other_widths: &[256, 368, 512],
            other_heights: &[288, 576],
            palette: (0..0x8000).map(rgb).collect(),
            deep: true,
        }
    }

    fn engine(&self) -> &'static str {
        Emulator::engine(self).name()
    }

    fn frame_rate(&self) -> f64 {
        self.ps.bus.gpu.video.frame_rate()
    }

    fn frames_run(&self) -> u64 {
        Emulator::frames_run(self)
    }

    fn set_input(&mut self, input: Pads) {
        for (pad, held) in self.ps.bus.controllers.pads.iter_mut().zip(input.0) {
            pad.hold(held);
        }
    }

    fn accepts(&self, event: &DriveEvent) -> Result<(), EmuError> {
        let discs = self.ps.discs().0.len();
        match *event {
            _ if discs == 0 => Err(EmuError::Invalid("there is no disc to put into it".into())),
            DriveEvent::Insert(n) if usize::from(n) >= discs => {
                Err(EmuError::Invalid(format!("there is no disc {}: the game has {discs}", u32::from(n) + 1)))
            }
            _ => Ok(()),
        }
    }

    fn deliver(&mut self, event: DriveEvent) {
        match event {
            DriveEvent::Open => self.ps.open_drive(),
            DriveEvent::Next => self.ps.close_drive(self.ps.next_disc()),
            DriveEvent::Insert(n) => self.ps.close_drive(Some(n.into())),
        }
    }

    fn reset(&mut self, hard: bool) {
        if let Err(e) = if hard { self.power_cycle() } else { Emulator::reset(self) } {
            tracing::error!("cannot start the console again: {e}");
        }
    }

    fn run_frame(&mut self) -> Result<(), Stop> {
        match Emulator::run_frame(self) {
            RunOutcome::Break(b) => Err(Stop::Break(b)),
            _ => Ok(()),
        }
    }

    fn picture(&self) -> Picture<'_> {
        let (pixels, size) = self.ps.bus.gpu.picture();
        let mut picture =
            Picture { pixels, width: size.width, height: size.height, stride: STRIDE as u32, deep: size.deep };
        picture.pixels = &pixels[..((size.height - 1) * picture.stride + picture.line_words()) as usize];
        picture
    }

    fn take_audio(&mut self) -> Vec<f32> {
        self.ps.bus.spu.samples.drain(..).map(|v| f32::from(v) / 32768.0).collect()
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

    /// Buttons of controller 1 joined by `+` ([`parse_pad`]), `open` for the drive's lid, or `disc2`
    /// for a disc that goes in as it closes.
    fn parse_press(what: &str) -> Result<Pressed<Pads, DriveEvent>, String> {
        if what == "open" {
            return Ok(Pressed::Event(DriveEvent::Open));
        }
        if let Some(n) = what.strip_prefix("disc") {
            let n: Option<u8> = n.parse().ok().filter(|n| (1..=253).contains(n));
            return n.map(|n| Pressed::Event(DriveEvent::Insert(n - 1))).ok_or_else(|| format!("'{what}' is no disc"));
        }
        Ok(Pressed::Input(Pads([parse_pad(what)?, PadInput::default()])))
    }

    fn work(&self) -> Work {
        Work::of(self)
    }

    fn publish(_machine: Option<&Self>, (): &()) {}
}

#[cfg(test)]
mod tests {
    use ok_api::Input as _;

    use super::*;

    #[test]
    fn presses_name_buttons_sticks_and_the_drive() {
        let press = <Emulator as Machine>::parse_press;
        let pad = |buttons, sticks| Ok(Pressed::Input(Pads([PadInput { buttons, sticks }, PadInput::default()])));
        assert_eq!(press("cross+Right"), pad(button::CROSS | button::RIGHT, [0x80; 4]));
        assert_eq!(press("lx=0+ly=255+l1"), pad(button::L1, [0x80, 0x80, 0, 255]));
        assert_eq!(press("open"), Ok(Pressed::Event(DriveEvent::Open)));
        assert_eq!(press("disc2"), Ok(Pressed::Event(DriveEvent::Insert(1))));
        assert!(press("disc0").is_err() && press("a").is_err() && press("lx=256").is_err());
    }

    #[test]
    fn held_input_adds_up() {
        let pad = |buttons, sticks| Pads([PadInput { buttons, sticks }, PadInput::default()]);
        let merged = pad(1, [0x80, 0x10, 0x90, 0x80]).merge(pad(2, [0xFF, 0x70, 0x60, 0x80]));
        assert_eq!(merged, pad(3, [0xFF, 0x10, 0x60, 0x80]));
    }
}
