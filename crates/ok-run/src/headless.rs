//! Headless runner: run a ROM for a number of frames without a window, optionally scripting
//! controller input, resets, power cycles and the core's events (or playing an input movie)
//! and dumping a screenshot, the audio and hashes of every frame.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

use anyhow::{Context, bail};
use ok_api::{Input, Machine, Pressed};

use crate::frame_hash::FrameHashes;
use crate::media::{self, WavWriter};
use crate::{MovieMode, Outcome, Session};

/// Input given with `--press`; frame numbers count the frames of the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press<I, E> {
    /// Buttons held on the first controller from frame `first` to frame `last`.
    Hold { input: I, first: u64, last: u64 },
    /// The reset button pressed before frame `frame` runs, or with `hard` the power switched
    /// off and on, which keeps the battery-backed saves as a cartridge does.
    Reset { frame: u64, hard: bool },
    /// Something the core does to the console as frame `frame` starts.
    Event { frame: u64, event: E },
}

/// The presses of a machine `M`.
pub type PressOf<M> = Press<<M as Machine>::Input, <M as Machine>::Event>;

/// Parse `BUTTONS@FRAME[-FRAME]`, e.g. `start@60`, `a+right@100-160`, `reset@FRAME`,
/// `power@FRAME`, or an event of the core's with its frame.
pub fn parse_press<M: Machine>(s: &str) -> Result<PressOf<M>, String> {
    let (names, frames) = s.split_once('@').ok_or_else(|| format!("expected BUTTONS@FRAME[-FRAME], got '{s}'"))?;
    let parse = |v: &str| v.trim().parse::<u64>().map_err(|e| format!("bad frame number '{v}': {e}"));
    let console = names.trim().to_ascii_lowercase();
    if let hard @ ("reset" | "power") = console.as_str() {
        if frames.contains('-') {
            return Err(format!("{console} happens at one frame: {console}@FRAME, got '{s}'"));
        }
        return Ok(Press::Reset { frame: parse(frames)?, hard: hard == "power" });
    }
    let input = match M::parse_press(names)? {
        Pressed::Event(event) => return Ok(Press::Event { frame: parse(frames)?, event }),
        Pressed::Input(input) => input,
    };
    let (first, last) = match frames.split_once('-') {
        Some((a, b)) => (parse(a)?, parse(b)?),
        None => {
            let f = parse(frames)?;
            // A single frame number means a short tap.
            (f, f + 4)
        }
    };
    if last < first {
        return Err(format!("frame range {first}-{last} is reversed"));
    }
    Ok(Press::Hold { input, first, last })
}

/// Options for a headless run.
#[derive(Debug, Clone)]
pub struct HeadlessOptions<I, E> {
    pub frames: u64,
    pub screenshot: Option<PathBuf>,
    pub wav: Option<PathBuf>,
    pub presses: Vec<Press<I, E>>,
    /// Print hashes of the picture and audio of every frame.
    pub hash: bool,
}

/// Run the session's ROM for the requested number of frames, or until the movie being
/// played ends. A movie being recorded is completed.
pub fn run<M: Machine>(session: &mut Session<M>, opts: &HeadlessOptions<M::Input, M::Event>) -> anyhow::Result<()> {
    if opts.frames == 0 {
        bail!("--frames must be at least 1");
    }
    session.machine()?;
    let mut wav = match &opts.wav {
        Some(path) => {
            let f = File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
            Some(WavWriter::new(BufWriter::new(f), M::SAMPLE_RATE, M::CHANNELS as u16)?)
        }
        None => None,
    };
    // A core builds its palette anew each time.
    let video = M::video();
    let mut hashes = opts.hash.then(FrameHashes::new);
    session.machine()?.take_audio();
    let t0 = std::time::Instant::now();
    let mut frames = 0;
    while frames < opts.frames {
        let mut held = M::Input::default();
        for press in &opts.presses {
            match *press {
                Press::Hold { input, first, last } if (first..=last).contains(&frames) => held = held.merge(input),
                Press::Reset { frame, hard } if frame == frames => session.reset(hard)?,
                Press::Event { frame, event } if frame == frames => session.post_event(event)?,
                _ => {}
            }
        }
        session.local = held;
        if session.run_frame()? == Outcome::MovieEnd {
            break;
        }
        frames += 1;
        let machine = session.machine()?;
        let audio = machine.take_audio();
        if let Some(w) = wav.as_mut() {
            w.write(&audio)?;
        }
        if let Some(h) = hashes.as_mut() {
            h.add_frame(&video, machine.picture(), &audio);
        }
    }
    let secs = t0.elapsed().as_secs_f64();
    tracing::info!(frames, secs = format_args!("{secs:.3}"), "headless run finished");
    if let Some(m) = session.stop_movie()?
        && m.mode == MovieMode::Recording
    {
        tracing::info!(frames = m.frames, "input movie recorded");
    }

    if let Some(w) = wav {
        w.finish()?;
    }
    if let Some(path) = &opts.screenshot {
        let png = media::picture_to_png(&video, session.machine()?.picture())?;
        std::fs::write(path, png).with_context(|| format!("cannot write {}", path.display()))?;
    }
    if let Some(h) = hashes {
        let (video, audio) = h.finish();
        println!("frames    : {frames}");
        println!("video hash: {video:016x}");
        println!("audio hash: {audio:016x}");
    }
    Ok(())
}
