//! The emulation thread: owns the session (the machine and what a core keeps with it), runs
//! frames at the console's frame rate, executes jobs (MCP tool calls, a core's window code),
//! publishes finished frames and feeds the audio stream with dynamic rate control.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvError, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ok_api::Machine;
use ok_ui::{AudioOut, Waker};

use crate::movie::{MovieMode, MovieStatus};
use crate::session::{DisplayInfo, Outcome, Session};

/// Requests from the UI and the MCP server.
pub enum Command<M: Machine> {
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
    /// Save the picture as a PNG image in the data directory ([`Session::save_screenshot`]).
    Screenshot,
    /// The window takes keys in a box over the picture: run no frames until `Hold(false)`.
    Hold(bool),
    FastForward(bool),
    /// The renderer's device or present mode changed (reported by `get_status`).
    Display(DisplayInfo),
    /// Run arbitrary work on the session (MCP tool calls, what a core's window code does to
    /// its machine).
    Job(ok_mcp::Job<Session<M>>),
    Quit,
}

impl<M: Machine> std::fmt::Debug for Command<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::TogglePause => f.write_str("TogglePause"),
            Command::Reset => f.write_str("Reset"),
            Command::PowerCycle => f.write_str("PowerCycle"),
            Command::SaveState => f.write_str("SaveState"),
            Command::LoadState => f.write_str("LoadState"),
            Command::ToggleRecord => f.write_str("ToggleRecord"),
            Command::TogglePlay => f.write_str("TogglePlay"),
            Command::Screenshot => f.write_str("Screenshot"),
            Command::Hold(on) => write!(f, "Hold({on})"),
            Command::FastForward(on) => write!(f, "FastForward({on})"),
            Command::Display(d) => write!(f, "Display({d:?})"),
            Command::Job(_) => f.write_str("Job"),
            Command::Quit => f.write_str("Quit"),
        }
    }
}

/// The most recent finished frame: `width`×`height` pixels (see [`ok_api::Picture`]).
#[derive(Debug)]
pub struct FrameSlot {
    pub seq: u64,
    pub pixels: Vec<u16>,
    pub width: u32,
    pub height: u32,
    pub deep: bool,
}

/// State shared between the UI and the emulation thread. The emulation thread wakes the
/// window ([`Shared::wake`]) when it changes what the window shows.
#[derive(Debug)]
pub struct Shared<M: Machine> {
    /// What the local controllers hold.
    pub input: Mutex<M::Input>,
    pub frame: Mutex<FrameSlot>,
    pub paused: AtomicBool,
    pub running: AtomicBool,
    /// Frames emulated in real time.
    pub frames: AtomicU64,
    /// Frames a second, as last measured; None until then.
    pub fps: Mutex<Option<f64>>,
    /// Status message for the window title (e.g. "state saved").
    pub message: Mutex<Option<(String, Instant)>>,
    /// ROM name and engine for the window title.
    pub title: Mutex<String>,
    /// Input movie being recorded or played.
    pub movie: Mutex<Option<MovieStatus>>,
    /// What the core tells its window code about the machine.
    pub core: M::Shared,
    /// Wakes the window's thread, if there is a window.
    waker: Option<Waker>,
}

impl<M: Machine> Shared<M> {
    /// For a run without a window.
    pub fn new() -> Arc<Self> {
        Self::build(None)
    }

    /// For the window that `waker` wakes.
    pub fn with_waker(waker: Waker) -> Arc<Self> {
        Self::build(Some(waker))
    }

    fn build(waker: Option<Waker>) -> Arc<Self> {
        let video = M::video();
        Arc::new(Self {
            input: Mutex::new(M::Input::default()),
            frame: Mutex::new(FrameSlot {
                seq: 0,
                pixels: vec![0; (video.width * video.height) as usize],
                width: video.width,
                height: video.height,
                deep: false,
            }),
            paused: AtomicBool::new(false),
            running: AtomicBool::new(true),
            frames: AtomicU64::new(0),
            fps: Mutex::new(None),
            message: Mutex::new(None),
            title: Mutex::new(String::new()),
            movie: Mutex::new(None),
            core: M::Shared::default(),
            waker,
        })
    }

    /// Show `msg` in the window title for a while.
    pub fn notify(&self, msg: impl Into<String>) {
        let msg = msg.into();
        tracing::info!("{msg}");
        *self.message.lock().unwrap() = Some((msg, Instant::now()));
        self.wake();
    }

    /// Make the window look at what changed: it sleeps until an event of its own or this.
    pub fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }
}

/// Audio queue target: about three frames of audio.
const AUDIO_TARGET_SECS: f64 = 0.05;
/// Maximum playback-rate adjustment for dynamic rate control.
const MAX_RATE_ADJUST: f64 = 0.005;
/// How often changed battery-backed RAM is written to the save file and a recording to its
/// movie file, also while no frames run. Games save the moment they write it, so this bounds
/// what a crash or a killed process can lose.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);
/// How long the emulation speed is measured for, at least.
const SPEED_INTERVAL: Duration = Duration::from_millis(500);

/// Measures the emulation speed from the start of a frame to that of another, which the pacing
/// places exactly: over a time that starts or ends inside a frame, the count is off by up to
/// one, which is 2 fps in half a second.
#[derive(Debug, Default)]
struct Speed {
    /// When the first frame of the measurement started, and the frames run since.
    since: Option<(Instant, u32)>,
}

impl Speed {
    /// A frame starts `now`. Returns the frames a second when that ends a measurement; the
    /// next one starts with the same frame.
    fn frame(&mut self, now: Instant) -> Option<f64> {
        let Some((start, frames)) = &mut self.since else {
            self.since = Some((now, 0));
            return None;
        };
        *frames += 1;
        let time = now - *start;
        if time < SPEED_INTERVAL {
            return None;
        }
        let fps = f64::from(*frames) / time.as_secs_f64();
        self.since = Some((now, 0));
        Some(fps)
    }

    /// No frames run until the next call of `frame`: measure anew from there.
    fn stop(&mut self) {
        self.since = None;
    }
}

pub struct EmuThread<M: Machine> {
    pub session: Session<M>,
    pub audio: Option<Box<dyn AudioOut>>,
    pub shared: Arc<Shared<M>>,
    pub commands: Receiver<Command<M>>,
    /// Stop after this many frames (smoke tests).
    pub exit_after: Option<u64>,
}

/// Loop state of the emulation thread.
#[derive(Debug)]
struct Pacing {
    next: Instant,
    fast_forward: bool,
    /// The window holds emulation (see [`Command::Hold`]).
    held: bool,
    generation: u64,
}

impl<M: Machine> std::fmt::Debug for EmuThread<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmuThread").field("session", &self.session).finish_non_exhaustive()
    }
}

impl<M: Machine> EmuThread<M> {
    pub fn run(mut self) {
        let mut pacing = Pacing { next: Instant::now(), fast_forward: false, held: false, generation: u64::MAX };
        self.sync(&mut pacing);
        let mut count = 0u64;
        let mut saved_at = Instant::now();
        // A frame or a command has run since the last save, which may have changed what it
        // writes.
        let mut unsaved = false;
        let mut speed = Speed::default();
        while self.shared.running.load(Ordering::Relaxed) {
            if unsaved && saved_at.elapsed() >= SAVE_INTERVAL {
                saved_at = Instant::now();
                unsaved = false;
                self.save_battery();
                if let Err(e) = self.session.flush_movie() {
                    self.shared.notify(e.to_string());
                }
            }

            // Commands. With no frames to run, sleep until one comes, or until the save is
            // due if something is unsaved.
            let idle = self.session.paused || pacing.held || self.session.machine.is_none();
            self.set_playing(!idle);
            if idle {
                speed.stop();
            }
            let cmd = if !idle {
                self.commands.try_recv().ok()
            } else if unsaved {
                match self.commands.recv_timeout((saved_at + SAVE_INTERVAL).saturating_duration_since(Instant::now())) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match self.commands.recv() {
                    Ok(c) => Some(c),
                    Err(RecvError) => break,
                }
            };
            if let Some(cmd) = cmd {
                unsaved = true;
                if !self.handle(cmd, &mut pacing) {
                    break;
                }
                continue;
            }
            if idle {
                continue;
            }

            // One frame.
            if let Some(fps) = speed.frame(Instant::now()) {
                *self.shared.fps.lock().unwrap() = Some(fps);
            }
            self.session.local = *self.shared.input.lock().unwrap();
            let result = self.session.run_frame();
            unsaved = true;
            self.publish_movie();
            let out = match result {
                Ok(Outcome::MovieEnd) => {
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
            let samples = self.session.machine.as_mut().map(M::take_audio).unwrap_or_default();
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
            if let Outcome::Stopped(stop) = out {
                self.shared.notify(stop.to_string());
                self.sync(&mut pacing);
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
            let rate = self.session.machine.as_ref().map(M::frame_rate);
            pacing.next += rate.map_or(Duration::ZERO, |rate| Duration::from_secs_f64(1.0 / rate));
            let now = Instant::now();
            if now > pacing.next + Duration::from_millis(100) {
                pacing.next = now; // We fell behind (e.g. a stall); don't try to catch up.
            } else if pacing.next > now {
                let wait = pacing.next - now;
                if wait > Duration::from_millis(2) {
                    std::thread::sleep(wait - Duration::from_millis(1));
                }
                // The window reads the gamepads when it wakes, which they cannot make it do:
                // now, so that the frame gets what they hold.
                self.shared.wake();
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
        self.shared.wake();
    }

    /// Write changed battery-backed RAM to the save file; failures show in the window title.
    fn save_battery(&mut self) {
        if let Err(e) = self.session.save_battery() {
            self.shared.notify(format!("battery save failed: {e}"));
        }
    }

    /// Start the audio output, or stop it while no frames run: it would only play silence,
    /// which keeps the system's audio threads waking.
    fn set_playing(&mut self, on: bool) {
        if let Some(audio) = &mut self.audio
            && let Err(e) = audio.set_playing(on)
        {
            tracing::warn!("no audio: {e}");
        }
    }

    /// Execute one command; `false` means quit.
    fn handle(&mut self, cmd: Command<M>, pacing: &mut Pacing) -> bool {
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
                let (Some(path), Some(machine)) = (s.state_path(), &s.machine) else { return true };
                let result = path
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| std::fs::write(&path, machine.save_state()));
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
            Command::Screenshot => match s.save_screenshot() {
                Ok(path) => self.shared.notify(format!("screenshot saved to {}", path.display())),
                Err(e) => self.shared.notify(format!("screenshot failed: {e}")),
            },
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
                if let Some(machine) = &mut s.machine {
                    machine.take_audio();
                }
                self.publish_frame();
                self.sync(pacing);
                pacing.next = Instant::now();
            }
            Command::Quit => return false,
        }
        self.shared.paused.store(self.session.paused, Ordering::Relaxed);
        self.publish_movie();
        self.shared.wake();
        true
    }

    fn publish_movie(&self) {
        *self.shared.movie.lock().unwrap() = self.session.movie_status();
    }

    /// Mirror session state into `Shared`, and what `pacing` follows of it.
    fn sync(&mut self, pacing: &mut Pacing) {
        self.shared.paused.store(self.session.paused, Ordering::Relaxed);
        if pacing.generation != self.session.generation {
            pacing.generation = self.session.generation;
            let machine = self.session.machine.as_ref();
            let engine = machine.map_or("none", M::engine);
            let rom = self.session.rom_name();
            *self.shared.title.lock().unwrap() =
                if rom.is_empty() { "no ROM".into() } else { format!("{rom} [{engine}]") };
            M::publish(machine, &self.shared.core);
        }
        self.shared.wake();
    }

    fn publish_frame(&self) {
        if let Some(machine) = &self.session.machine {
            let picture = machine.picture();
            let mut slot = self.shared.frame.lock().unwrap();
            slot.pixels.clear();
            picture.lines().for_each(|line| slot.pixels.extend_from_slice(line));
            (slot.width, slot.height, slot.deep) = (picture.width, picture.height, picture.deep);
            slot.seq += 1;
            drop(slot);
            self.shared.wake();
        }
    }
}

/// Start the emulation thread for `session`; returns the command sender and its handle.
pub fn spawn<M: Machine>(
    session: Session<M>,
    audio: Option<Box<dyn AudioOut>>,
    shared: &Arc<Shared<M>>,
    exit_after: Option<u64>,
) -> std::io::Result<(std::sync::mpsc::Sender<Command<M>>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let emu = EmuThread { session, audio, shared: shared.clone(), commands: rx, exit_after };
    let handle = std::thread::Builder::new().name("emu".into()).spawn(move || emu.run())?;
    Ok((tx, handle))
}

/// An MCP handle that delivers jobs to the emulation thread.
pub fn mcp_handle<M: Machine>(tx: &std::sync::mpsc::Sender<Command<M>>) -> ok_mcp::Handle<Session<M>> {
    let tx = tx.clone();
    ok_mcp::Handle::new(move |job| tx.send(Command::Job(job)).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The speeds measured over `frames` frames that start `period` apart from `start` on.
    fn measure(speed: &mut Speed, start: Instant, period: Duration, frames: u32) -> Vec<f64> {
        (0..frames).filter_map(|n| speed.frame(start + period * n)).collect()
    }

    /// Whether the interval is a little shorter or longer than a number of frames makes no
    /// difference.
    #[test]
    fn a_steady_speed_measures_the_same_every_time() {
        for rate in [60.0988, 59.9228, 59.817, 50.007] {
            let period = Duration::from_secs_f64(1.0 / rate);
            let measured = measure(&mut Speed::default(), Instant::now(), period, 1000);
            assert!(measured.len() >= 30, "{rate}: {}", measured.len());
            assert!(measured.iter().all(|fps| (fps - rate).abs() < 1e-4), "{rate}: {measured:?}");
        }
    }

    #[test]
    fn a_pause_is_in_no_measurement() {
        let (period, start) = (Duration::from_millis(20), Instant::now());
        let mut speed = Speed::default();
        assert!(measure(&mut speed, start, period, 20).is_empty());
        speed.stop();
        let measured = measure(&mut speed, start + Duration::from_secs(60), period, 26);
        assert_eq!(measured, [50.0]);
    }
}
