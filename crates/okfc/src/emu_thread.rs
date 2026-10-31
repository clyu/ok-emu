//! The emulation thread: owns the console and the CPU engine, runs frames at the console's
//! frame rate, publishes finished frames and feeds the audio stream with dynamic rate control.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use okfc_core::Nes;
use okfc_core::ppu::{HEIGHT, WIDTH};

use crate::Engine;
use crate::sdl::AudioOut;

/// Requests from the UI (and later the MCP server).
#[derive(Debug)]
pub enum Command {
    TogglePause,
    Reset,
    PowerCycle,
    SaveState(PathBuf),
    LoadState(PathBuf),
    FastForward(bool),
    Quit,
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
    /// Emulated frames (for the FPS counter).
    pub frames: AtomicU64,
    /// Status message for the window title (e.g. "state saved").
    pub message: Mutex<Option<(String, Instant)>>,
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
        })
    }

    fn notify(&self, msg: impl Into<String>) {
        let msg = msg.into();
        tracing::info!("{msg}");
        *self.message.lock().unwrap() = Some((msg, Instant::now()));
    }
}

/// Audio queue target: about three frames of audio.
const AUDIO_TARGET_SECS: f64 = 0.05;
/// Maximum playback-rate adjustment for dynamic rate control.
const MAX_RATE_ADJUST: f64 = 0.005;

pub struct EmuThread {
    pub nes: Nes,
    pub engine: Engine,
    pub audio: Option<AudioOut>,
    pub shared: Arc<Shared>,
    pub commands: Receiver<Command>,
    /// Stop after this many frames (smoke tests).
    pub exit_after: Option<u64>,
}

impl EmuThread {
    pub fn run(mut self) {
        let frame_time = Duration::from_secs_f64(1.0 / self.nes.bus.timing.frame_rate());
        let mut next = Instant::now();
        let mut fast_forward = false;
        let mut count = 0u64;
        while self.shared.running.load(Ordering::Relaxed) {
            // Commands.
            let paused = self.shared.paused.load(Ordering::Relaxed);
            let cmd = if paused {
                match self.commands.recv_timeout(Duration::from_millis(50)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                self.commands.try_recv().ok()
            };
            if let Some(cmd) = cmd {
                match cmd {
                    Command::TogglePause => {
                        let now_paused = !self.shared.paused.load(Ordering::Relaxed);
                        self.shared.paused.store(now_paused, Ordering::Relaxed);
                        self.shared.notify(if now_paused { "paused" } else { "resumed" });
                        next = Instant::now();
                    }
                    Command::Reset => {
                        self.nes.reset();
                        self.shared.notify("reset");
                    }
                    Command::PowerCycle => {
                        self.nes.power_on();
                        self.shared.notify("power cycle");
                    }
                    Command::SaveState(path) => {
                        let result = path
                            .parent()
                            .map_or(Ok(()), std::fs::create_dir_all)
                            .and_then(|()| std::fs::write(&path, self.nes.save_state()));
                        match result {
                            Ok(()) => self.shared.notify(format!("state saved to {}", path.display())),
                            Err(e) => self.shared.notify(format!("save failed: {e}")),
                        }
                    }
                    Command::LoadState(path) => {
                        let result = std::fs::read(&path)
                            .map_err(|e| e.to_string())
                            .and_then(|data| self.nes.load_state(&data).map_err(|e| e.to_string()));
                        match result {
                            Ok(()) => {
                                if let Some(a) = &self.audio {
                                    a.clear();
                                }
                                self.shared.notify("state loaded");
                            }
                            Err(e) => self.shared.notify(format!("load failed: {e}")),
                        }
                    }
                    Command::FastForward(on) => {
                        fast_forward = on;
                        next = Instant::now();
                    }
                    Command::Quit => break,
                }
                continue;
            }
            if paused {
                continue;
            }

            // One frame.
            self.nes.set_buttons(0, self.shared.buttons[0].load(Ordering::Relaxed));
            self.nes.set_buttons(1, self.shared.buttons[1].load(Ordering::Relaxed));
            self.engine.run_frame(&mut self.nes);
            {
                let mut slot = self.shared.frame.lock().unwrap();
                slot.pixels.copy_from_slice(self.nes.frame_buffer());
                slot.seq += 1;
            }
            self.shared.frames.fetch_add(1, Ordering::Relaxed);
            let samples = self.nes.take_audio();
            if let Some(audio) = &self.audio
                && !fast_forward
            {
                audio.push(&samples);
                // Dynamic rate control: nudge the playback rate to keep the queue near the
                // target, absorbing the drift between the emulated and the audio clock.
                let target = AUDIO_TARGET_SECS * f64::from(audio.sample_rate());
                let error = ((audio.queued() as f64 - target) / target).clamp(-1.0, 1.0);
                audio.set_ratio((1.0 + error * MAX_RATE_ADJUST) as f32);
            }
            count += 1;
            if self.exit_after.is_some_and(|n| count >= n) {
                break;
            }

            // Pacing.
            if fast_forward {
                next = Instant::now();
                continue;
            }
            next += frame_time;
            let now = Instant::now();
            if now > next + Duration::from_millis(100) {
                next = now; // We fell behind (e.g. a stall); don't try to catch up.
            } else if next > now {
                let wait = next - now;
                if wait > Duration::from_millis(2) {
                    std::thread::sleep(wait - Duration::from_millis(1));
                }
                while Instant::now() < next {
                    std::thread::yield_now();
                }
            }
        }
        self.shared.running.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EngineKind;
    use okfc_core::cart::Cartridge;

    fn wait_until(what: &str, f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn commands_save_load_pause_and_quit() {
        let rom = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");
        if !std::path::Path::new(rom).exists() {
            eprintln!("skipping: {rom} not found (run scripts/fetch-test-roms.sh)");
            return;
        }
        let cart = Cartridge::load(rom).unwrap();
        let shared = Shared::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let emu = EmuThread {
            nes: Nes::new(&cart).unwrap(),
            engine: Engine::new(EngineKind::Jit).unwrap(),
            audio: None,
            shared: shared.clone(),
            commands: rx,
            exit_after: None,
        };
        let handle = std::thread::spawn(move || emu.run());

        tx.send(Command::FastForward(true)).unwrap();
        wait_until("30 frames", || shared.frames.load(Ordering::Relaxed) >= 30);
        assert!(shared.frame.lock().unwrap().seq >= 30);

        let path = std::env::temp_dir().join(format!("okfc-test-{}.okst", std::process::id()));
        tx.send(Command::SaveState(path.clone())).unwrap();
        wait_until("save", || path.exists());
        tx.send(Command::LoadState(path.clone())).unwrap();
        wait_until("load", || shared.message.lock().unwrap().as_ref().is_some_and(|(m, _)| m == "state loaded"));

        tx.send(Command::TogglePause).unwrap();
        wait_until("pause", || shared.paused.load(Ordering::Relaxed));
        let frozen = shared.frames.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(shared.frames.load(Ordering::Relaxed), frozen, "no frames while paused");

        tx.send(Command::Quit).unwrap();
        handle.join().unwrap();
        assert!(!shared.running.load(Ordering::Relaxed));

        let mut fresh = Nes::new(&cart).unwrap();
        fresh.load_state(&std::fs::read(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).ok();
    }
}
