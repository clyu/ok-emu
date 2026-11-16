//! The emulation thread: owns the session (console, engine, debugger), runs frames at the
//! console's frame rate, executes MCP jobs, publishes finished frames and feeds the audio
//! stream with dynamic rate control.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use okfc_core::ppu::{HEIGHT, WIDTH};
use okfc_emu::{DisplayInfo, MovieMode, MovieStatus, RunOutcome, Session};

use crate::sdl::AudioOut;

/// Requests from the UI and the MCP server.
pub enum Command {
    TogglePause,
    Reset,
    PowerCycle,
    /// Save to / load from the ROM's state slot.
    SaveState,
    LoadState,
    /// Start recording an input movie into the ROM's movie slot, or stop recording.
    ToggleRecord,
    /// Play the last movie (else the ROM's slot), or stop playing.
    TogglePlay,
    /// Swipe this barcode card past the Datach's reader when the next frame starts.
    SwipeBarcode(String),
    /// The window takes keys in a box over the picture: run no frames until `Hold(false)`.
    Hold(bool),
    FastForward(bool),
    /// The renderer's device or present mode changed (reported by `get_status`).
    Display(DisplayInfo),
    /// Run arbitrary work on the session (MCP tool calls).
    Job(okfc_mcp::Job),
    Quit,
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::TogglePause => f.write_str("TogglePause"),
            Command::Reset => f.write_str("Reset"),
            Command::PowerCycle => f.write_str("PowerCycle"),
            Command::SaveState => f.write_str("SaveState"),
            Command::LoadState => f.write_str("LoadState"),
            Command::ToggleRecord => f.write_str("ToggleRecord"),
            Command::TogglePlay => f.write_str("TogglePlay"),
            Command::SwipeBarcode(code) => write!(f, "SwipeBarcode({code})"),
            Command::Hold(on) => write!(f, "Hold({on})"),
            Command::FastForward(on) => write!(f, "FastForward({on})"),
            Command::Display(d) => write!(f, "Display({d:?})"),
            Command::Job(_) => f.write_str("Job"),
            Command::Quit => f.write_str("Quit"),
        }
    }
}

/// The most recent finished frame.
#[derive(Debug)]
pub struct FrameSlot {
    pub seq: u64,
    pub pixels: Vec<u16>,
}

/// State shared between the UI and the emulation thread.
#[derive(Debug)]
pub struct Shared {
    pub buttons: [AtomicU8; 2],
    pub frame: Mutex<FrameSlot>,
    pub paused: AtomicBool,
    pub running: AtomicBool,
    /// Frames emulated in real time (for the FPS counter).
    pub frames: AtomicU64,
    /// Status message for the window title (e.g. "state saved").
    pub message: Mutex<Option<(String, Instant)>>,
    /// ROM name and engine for the window title.
    pub title: Mutex<String>,
    /// Input movie being recorded or played.
    pub movie: Mutex<Option<MovieStatus>>,
    /// The cartridge has a barcode reader (the Datach's).
    pub barcode_reader: AtomicBool,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            buttons: [AtomicU8::new(0), AtomicU8::new(0)],
            frame: Mutex::new(FrameSlot { seq: 0, pixels: vec![0; WIDTH * HEIGHT] }),
            paused: AtomicBool::new(false),
            running: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            message: Mutex::new(None),
            title: Mutex::new(String::new()),
            movie: Mutex::new(None),
            barcode_reader: AtomicBool::new(false),
        })
    }

    /// Show `msg` in the window title for a while.
    pub fn notify(&self, msg: impl Into<String>) {
        let msg = msg.into();
        tracing::info!("{msg}");
        *self.message.lock().unwrap() = Some((msg, Instant::now()));
    }
}

/// Audio queue target: about three frames of audio.
const AUDIO_TARGET_SECS: f64 = 0.05;
/// Maximum playback-rate adjustment for dynamic rate control.
const MAX_RATE_ADJUST: f64 = 0.005;
/// NTSC frame rate, used while no ROM is loaded.
const NTSC_FRAME_RATE: f64 = 60.098_8;
/// How often changed battery-backed RAM is written to the save file and a recording to its
/// movie file. Games save the moment they write it, so this bounds what a crash or a killed
/// process can lose.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

pub struct EmuThread {
    pub session: Session,
    pub audio: Option<AudioOut>,
    pub shared: Arc<Shared>,
    pub commands: Receiver<Command>,
    /// Stop after this many frames (smoke tests).
    pub exit_after: Option<u64>,
}

/// Loop state of the emulation thread.
#[derive(Debug)]
struct Pacing {
    frame_time: Duration,
    next: Instant,
    fast_forward: bool,
    /// The window holds emulation (see [`Command::Hold`]).
    held: bool,
    generation: u64,
}

impl EmuThread {
    pub fn run(mut self) {
        let mut pacing = Pacing {
            frame_time: Duration::ZERO,
            next: Instant::now(),
            fast_forward: false,
            held: false,
            generation: u64::MAX,
        };
        self.sync(&mut pacing);
        let mut count = 0u64;
        let mut saved_at = Instant::now();
        while self.shared.running.load(Ordering::Relaxed) {
            if saved_at.elapsed() >= SAVE_INTERVAL {
                saved_at = Instant::now();
                self.save_battery();
                if let Err(e) = self.session.flush_movie() {
                    self.shared.notify(e.to_string());
                }
            }

            // Commands.
            let idle = self.session.paused || pacing.held || self.session.emu.is_none();
            let cmd = if idle {
                match self.commands.recv_timeout(Duration::from_millis(50)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                self.commands.try_recv().ok()
            };
            if let Some(cmd) = cmd {
                if !self.handle(cmd, &mut pacing) {
                    break;
                }
                continue;
            }
            if idle {
                continue;
            }

            // One frame.
            self.session.pads = [0, 1].map(|p| self.shared.buttons[p].load(Ordering::Relaxed));
            let result = self.session.run_frame();
            self.publish_movie();
            let out = match result {
                Ok(RunOutcome::MovieEnd) => {
                    self.shared.notify("replay finished, paused (P continues with your input)");
                    self.sync(&mut pacing);
                    continue;
                }
                Ok(out) => out,
                Err(e) => {
                    self.shared.notify(e.to_string());
                    continue;
                }
            };
            self.publish_frame();
            self.shared.frames.fetch_add(1, Ordering::Relaxed);
            let samples = self.session.emu.as_mut().map(|e| e.nes.take_audio()).unwrap_or_default();
            if let Some(audio) = &self.audio
                && !pacing.fast_forward
            {
                audio.push(&samples);
                // Dynamic rate control: nudge the playback rate to keep the queue near the
                // target, absorbing the drift between the emulated and the audio clock.
                let target = AUDIO_TARGET_SECS * f64::from(audio.sample_rate());
                let error = ((audio.queued() as f64 - target) / target).clamp(-1.0, 1.0);
                audio.set_ratio((1.0 + error * MAX_RATE_ADJUST) as f32);
            }
            match out {
                RunOutcome::Break(b) => {
                    self.shared.notify(format!("breakpoint #{} at ${:04X}", b.breakpoint, b.pc));
                    self.sync(&mut pacing);
                }
                RunOutcome::Jammed => {
                    self.shared.notify("CPU jammed");
                    self.sync(&mut pacing);
                }
                _ => {}
            }
            count += 1;
            if self.exit_after.is_some_and(|n| count >= n) {
                break;
            }

            // Pacing.
            if pacing.fast_forward {
                pacing.next = Instant::now();
                continue;
            }
            pacing.next += pacing.frame_time;
            let now = Instant::now();
            if now > pacing.next + Duration::from_millis(100) {
                pacing.next = now; // We fell behind (e.g. a stall); don't try to catch up.
            } else if pacing.next > now {
                let wait = pacing.next - now;
                if wait > Duration::from_millis(2) {
                    std::thread::sleep(wait - Duration::from_millis(1));
                }
                while Instant::now() < pacing.next {
                    std::thread::yield_now();
                }
            }
        }
        self.save_battery();
        match self.session.stop_movie() {
            Ok(Some(m)) if m.mode == MovieMode::Recording => {
                tracing::info!(frames = m.frames, "recording saved");
            }
            Ok(_) => {}
            Err(e) => tracing::error!("{e}"),
        }
        self.shared.running.store(false, Ordering::Relaxed);
    }

    /// Write changed battery-backed RAM to the save file; failures show in the window title.
    fn save_battery(&mut self) {
        if let Err(e) = self.session.save_battery() {
            self.shared.notify(format!("battery save failed: {e}"));
        }
    }

    /// Execute one command; `false` means quit.
    fn handle(&mut self, cmd: Command, pacing: &mut Pacing) -> bool {
        let s = &mut self.session;
        match cmd {
            Command::TogglePause => {
                s.paused = !s.paused;
                if !s.paused {
                    s.last_stop = None;
                }
                self.shared.notify(if s.paused { "paused" } else { "resumed" });
                pacing.next = Instant::now();
            }
            Command::Reset | Command::PowerCycle => {
                let hard = matches!(cmd, Command::PowerCycle);
                let replaying = s.movie_status().is_some_and(|m| m.mode == MovieMode::Playing);
                if s.reset(hard).is_ok() {
                    let what = if hard { "power cycle" } else { "reset" };
                    self.shared.notify(if replaying { format!("{what}, replay stopped") } else { what.into() });
                }
            }
            Command::SaveState => {
                let (Some(path), Some(emu)) = (s.state_path(), &s.emu) else { return true };
                let result = path
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::write(&path, emu.save_state()));
                match result {
                    Ok(()) => self.shared.notify(format!("state saved to {}", path.display())),
                    Err(e) => self.shared.notify(format!("save failed: {e}")),
                }
            }
            Command::LoadState => {
                let Some(path) = s.state_path() else { return true };
                let movie = s.movie_status().map(|m| m.mode);
                let result = std::fs::read(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|data| s.load_state(&data).map_err(|e| e.to_string()));
                match result {
                    Ok(()) => {
                        if let Some(a) = &self.audio {
                            a.clear();
                        }
                        self.publish_frame();
                        self.shared.notify(match movie {
                            Some(MovieMode::Recording) => "state loaded, recording stopped",
                            Some(MovieMode::Playing) => "state loaded, replay stopped",
                            None => "state loaded",
                        });
                    }
                    Err(e) => self.shared.notify(format!("load failed: {e}")),
                }
            }
            Command::ToggleRecord => {
                if s.movie_status().is_some_and(|m| m.mode == MovieMode::Recording) {
                    let path = s.movie_path().map(|p| p.display().to_string()).unwrap_or_default();
                    match s.stop_movie() {
                        Ok(m) => self
                            .shared
                            .notify(format!("recording saved to {path} ({} frames)", m.map_or(0, |m| m.frames))),
                        Err(e) => self.shared.notify(e.to_string()),
                    }
                } else if let Some(path) = s.movie_slot() {
                    // While replaying, this takes over: the new movie starts here.
                    match s.start_recording(&path) {
                        Ok(()) => self.shared.notify(format!("recording to {}", path.display())),
                        Err(e) => self.shared.notify(format!("cannot record: {e}")),
                    }
                }
            }
            Command::TogglePlay => {
                if s.movie_status().is_some_and(|m| m.mode == MovieMode::Playing) {
                    match s.stop_movie() {
                        Ok(m) => self
                            .shared
                            .notify(format!("replay stopped at frame {}, you have control", m.map_or(0, |m| m.frame))),
                        Err(e) => self.shared.notify(e.to_string()),
                    }
                } else if let Some(path) = s.last_movie.clone().or_else(|| s.movie_slot()) {
                    // While recording, this completes the recording and plays it.
                    match s.start_playback(&path) {
                        Ok(p) => {
                            s.paused = false;
                            if let Some(a) = &self.audio {
                                a.clear();
                            }
                            self.publish_frame();
                            let warning = if p.cheats_match { "" } else { " (other cheats than when recorded)" };
                            self.shared.notify(format!("replaying {} ({} frames){warning}", path.display(), p.frames));
                        }
                        Err(e) => self.shared.notify(format!("cannot replay: {e}")),
                    }
                }
            }
            Command::SwipeBarcode(code) => {
                let replaying = s.movie_status().is_some_and(|m| m.mode == MovieMode::Playing);
                match s.swipe_barcode(&code) {
                    Ok(code) if replaying => self.shared.notify(format!("barcode card {code} swiped, replay stopped")),
                    Ok(code) => self.shared.notify(format!("barcode card {code} swiped")),
                    Err(e) => self.shared.notify(format!("cannot swipe {code}: {e}")),
                }
            }
            Command::Hold(on) => {
                pacing.held = on;
                pacing.next = Instant::now();
            }
            Command::FastForward(on) => {
                pacing.fast_forward = on;
                pacing.next = Instant::now();
            }
            Command::Display(d) => s.display = Some(d),
            Command::Job(job) => {
                job(s);
                // Audio produced while a job ran frames would arrive as a burst; drop it.
                if let Some(emu) = &mut s.emu {
                    emu.nes.take_audio();
                }
                self.publish_frame();
                self.sync(pacing);
                pacing.next = Instant::now();
            }
            Command::Quit => return false,
        }
        self.shared.paused.store(self.session.paused, Ordering::Relaxed);
        self.publish_movie();
        true
    }

    fn publish_movie(&self) {
        *self.shared.movie.lock().unwrap() = self.session.movie_status();
    }

    /// Mirror session state into `Shared` and the pacing parameters.
    fn sync(&mut self, pacing: &mut Pacing) {
        self.shared.paused.store(self.session.paused, Ordering::Relaxed);
        if pacing.generation != self.session.generation {
            pacing.generation = self.session.generation;
            let rate = self.session.emu.as_ref().map_or(NTSC_FRAME_RATE, |e| e.nes.bus.timing.frame_rate());
            pacing.frame_time = Duration::from_secs_f64(1.0 / rate);
            let engine = self.session.emu.as_ref().map_or("none", |e| e.engine().name());
            let rom = self.session.rom_name();
            *self.shared.title.lock().unwrap() =
                if rom.is_empty() { "no ROM".into() } else { format!("{rom} [{engine}]") };
            let reader = self.session.emu.as_ref().is_some_and(|e| e.nes.bus.mapper.barcode_reader().is_some());
            self.shared.barcode_reader.store(reader, Ordering::Relaxed);
        }
    }

    fn publish_frame(&self) {
        if let Some(emu) = &self.session.emu {
            let mut slot = self.shared.frame.lock().unwrap();
            slot.pixels.copy_from_slice(emu.nes.frame_buffer());
            slot.seq += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn commands_save_load_pause_jobs_and_quit() {
        let rom = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");
        if !std::path::Path::new(rom).exists() {
            eprintln!("skipping: {rom} not found (run scripts/fetch-test-roms.sh)");
            return;
        }
        let data = std::env::temp_dir().join(format!("okfc-test-{}", std::process::id()));
        let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(data.clone()));
        session.load_rom(std::path::Path::new(rom)).unwrap();
        let state = session.state_path().unwrap();
        let shared = Shared::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
        let handle = std::thread::spawn(move || emu.run());

        tx.send(Command::FastForward(true)).unwrap();
        wait_until("30 frames", || shared.frames.load(Ordering::Relaxed) >= 30);
        assert!(shared.frame.lock().unwrap().seq >= 30);
        assert_eq!(*shared.title.lock().unwrap(), "nestest [jit]");

        tx.send(Command::SaveState).unwrap();
        wait_until("save", || state.exists());
        tx.send(Command::LoadState).unwrap();
        wait_until("load", || shared.message.lock().unwrap().as_ref().is_some_and(|(m, _)| m == "state loaded"));

        tx.send(Command::TogglePause).unwrap();
        wait_until("pause", || shared.paused.load(Ordering::Relaxed));
        let frozen = shared.frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(shared.frames.load(Ordering::Relaxed), frozen, "no frames while paused");

        // Jobs run while paused and can resume execution.
        let (rtx, rrx) = std::sync::mpsc::channel();
        tx.send(Command::Job(Box::new(move |s: &mut Session| {
            let before = s.emu.as_ref().unwrap().nes.bus.ppu.frame;
            s.run_frame().unwrap();
            rtx.send(s.emu.as_ref().unwrap().nes.bus.ppu.frame - before).unwrap();
            s.paused = false;
        })))
        .unwrap();
        assert_eq!(rrx.recv_timeout(Duration::from_secs(10)).unwrap(), 1);
        wait_until("resume", || !shared.paused.load(Ordering::Relaxed));
        wait_until("frames after resume", || shared.frames.load(Ordering::Relaxed) > frozen);

        tx.send(Command::Quit).unwrap();
        handle.join().unwrap();
        assert!(!shared.running.load(Ordering::Relaxed));
        std::fs::remove_dir_all(&data).ok();
    }

    #[test]
    fn jobs_see_the_display_reported_by_the_window() {
        let shared = Shared::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let session = Session::new(okfc_emu::EngineKind::Jit, None);
        let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
        let handle = std::thread::spawn(move || emu.run());
        let info = DisplayInfo {
            device: "Test GPU".into(),
            present_mode: Some("fifo".into()),
            requested_present_mode: "mailbox".into(),
        };
        tx.send(Command::Display(info.clone())).unwrap();
        let (rtx, rrx) = std::sync::mpsc::channel();
        tx.send(Command::Job(Box::new(move |s: &mut Session| rtx.send(s.display.clone()).unwrap()))).unwrap();
        assert_eq!(rrx.recv_timeout(Duration::from_secs(10)).unwrap(), Some(info));
        tx.send(Command::Quit).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn hotkeys_record_and_replay_the_rom_slot() {
        let dir = std::env::temp_dir().join(format!("okfc-test-movie-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // NROM full of NOPs (the vectors too): it runs frames forever.
        let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
        img.resize(16, 0);
        img.resize(16 + 0x4000, 0xEA);
        img.resize(16 + 0x6000, 0);
        let rom = dir.join("nops.nes");
        std::fs::write(&rom, img).unwrap();

        let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(dir.join("data")));
        session.load_rom(&rom).unwrap();
        let slot = session.movie_slot().unwrap();
        let shared = Shared::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
        let handle = std::thread::spawn(move || emu.run());
        let movie = || *shared.movie.lock().unwrap();
        let message = || shared.message.lock().unwrap().as_ref().map(|(m, _)| m.clone()).unwrap_or_default();

        tx.send(Command::FastForward(true)).unwrap();
        tx.send(Command::ToggleRecord).unwrap();
        wait_until("recording", || movie().is_some_and(|m| m.mode == MovieMode::Recording && m.frames >= 20));
        assert!(!shared.barcode_reader.load(Ordering::Relaxed), "NROM has no barcode reader");
        tx.send(Command::ToggleRecord).unwrap();
        wait_until("recording saved", || message().starts_with("recording saved"));
        assert!(movie().is_none());
        let frames = okfc_emu::movie::Movie::read(&slot).unwrap().frames.len() as u64;
        assert!(frames >= 20);

        tx.send(Command::TogglePause).unwrap();
        tx.send(Command::TogglePlay).unwrap();
        wait_until("replay finished", || message().starts_with("replay finished"));
        assert!(shared.paused.load(Ordering::Relaxed), "paused at the end");
        assert!(movie().is_none());

        // F7 again replays the same movie, and a second F7 stops it.
        tx.send(Command::FastForward(false)).unwrap();
        tx.send(Command::TogglePlay).unwrap();
        wait_until("replaying", || movie().is_some_and(|m| m.mode == MovieMode::Playing && m.frames == frames));
        tx.send(Command::TogglePlay).unwrap();
        wait_until("replay stopped", || message().starts_with("replay stopped"));
        assert!(!shared.paused.load(Ordering::Relaxed), "the player has control");

        tx.send(Command::Quit).unwrap();
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn quitting_writes_the_battery_save() {
        let dir = std::env::temp_dir().join(format!("okfc-test-battery-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // MMC1 with 8 KiB of battery-backed PRG-RAM; $C000: LDA #$5A; STA $6000; JMP $C005.
        let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 0, 0x12, 0x08, 0, 0, 0x70, 0x07, 0, 0, 0, 0];
        let mut prg = vec![0xEA; 0x8000];
        prg[0x4000..0x4008].copy_from_slice(&[0xA9, 0x5A, 0x8D, 0x00, 0x60, 0x4C, 0x05, 0xC0]);
        prg[0x7FFA..].copy_from_slice(&[0x05, 0xC0, 0x00, 0xC0, 0x05, 0xC0]);
        img.extend(prg);
        let rom = dir.join("battery.nes");
        std::fs::write(&rom, img).unwrap();

        let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(dir.join("data")));
        session.load_rom(&rom).unwrap();
        let sav = session.battery_path().unwrap();
        let shared = Shared::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
        let handle = std::thread::spawn(move || emu.run());
        tx.send(Command::FastForward(true)).unwrap();
        wait_until("2 frames", || shared.frames.load(Ordering::Relaxed) >= 2);
        tx.send(Command::Quit).unwrap();
        handle.join().unwrap();
        assert_eq!(std::fs::read(&sav).unwrap()[0], 0x5A);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_hold_keeps_back_the_frame_that_takes_a_swiped_card() {
        let dir = std::env::temp_dir().join(format!("okfc-test-barcode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // NES 2.0 mapper 157 (the Datach) with 8 KiB of CHR-RAM, full of NOPs.
        let mut img = b"NES\x1A\x01\x00\xD0\x98\x00\x00\x00\x07".to_vec();
        img.resize(16, 0);
        img.resize(16 + 0x4000, 0xEA);
        let rom = dir.join("datach.nes");
        std::fs::write(&rom, img).unwrap();

        let mut session = Session::new(okfc_emu::EngineKind::Jit, Some(dir.join("data")));
        session.load_rom(&rom).unwrap();
        let shared = Shared::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let emu = EmuThread { session, audio: None, shared: shared.clone(), commands: rx, exit_after: None };
        let handle = std::thread::spawn(move || emu.run());
        let message = || shared.message.lock().unwrap().as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
        // What the emulation thread sees, once it has handled the commands sent before.
        let ask = |f: fn(&mut Session) -> (Option<String>, Option<String>)| {
            let (rtx, rrx) = std::sync::mpsc::channel();
            tx.send(Command::Job(Box::new(move |s: &mut Session| rtx.send(f(s)).unwrap()))).unwrap();
            rrx.recv_timeout(Duration::from_secs(10)).unwrap()
        };
        let cards = |s: &mut Session| {
            let reader = s.emu.as_ref().unwrap().nes.bus.mapper.barcode_reader().unwrap();
            (s.pending_swipe().map(str::to_owned), reader.swipe_state().map(|c| c.code.clone()))
        };

        wait_until("a frame", || shared.frames.load(Ordering::Relaxed) >= 1);
        assert!(shared.barcode_reader.load(Ordering::Relaxed));
        tx.send(Command::Hold(true)).unwrap();
        ask(cards);
        let held = shared.frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(shared.frames.load(Ordering::Relaxed), held, "no frames while held");

        tx.send(Command::SwipeBarcode("73513537".into())).unwrap();
        assert_eq!(ask(cards), (Some("73513537".into()), None), "the card waits for the next frame");
        assert_eq!(message(), "barcode card 73513537 swiped");
        tx.send(Command::Hold(false)).unwrap();
        wait_until("frames after the hold", || shared.frames.load(Ordering::Relaxed) > held);
        assert_eq!(ask(cards), (None, Some("73513537".into())));

        tx.send(Command::Quit).unwrap();
        handle.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }
}
