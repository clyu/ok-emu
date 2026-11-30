//! `ok-emu bench`: emulation speed over a run from power-on or over an input movie. It
//! measures how fast a core can emulate, so the frame loop does what the window's does and
//! nothing more; checks that would slow it belong in other commands. It only notes the time
//! and the counts of the work done ([`Work`]) after each frame, which added 0.1% to the
//! instructions of a run, and reports them per frame and for the slowest frames.
//!
//! The frames it reports in all are the machine's ([`Machine::frames_run`]), as many as the
//! records of a movie it plays to the end. Those it times, numbers and limits with `--frames`
//! are the loop's, as `ok-emu run --frames` counts them: [`Machine::run_frame`] ends with
//! the instruction in which the frame ends, which can run past the end of the next one.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use ok_api::{Machine, Work};

use crate::setup::{self, MovieStart};
use crate::{Outcome, Session};

/// Frames listed as the slowest.
const SLOWEST: usize = 5;

/// Options of a benchmark.
#[derive(Debug, Clone)]
pub struct BenchOptions<C> {
    pub rom: PathBuf,
    /// What the machine is built with.
    pub config: C,
    /// Frames per run (`None`: 3000, or the whole movie).
    pub frames: Option<u64>,
    pub play: Option<PathBuf>,
    pub repeat: u32,
    /// CSV file to write each frame's time and work into.
    pub frame_log: Option<PathBuf>,
}

/// What one run took.
struct Run<W> {
    /// The machine's frames.
    frames: u64,
    /// Frames of the loop, calls of [`Machine::run_frame`].
    loop_frames: u64,
    cycles: u64,
    wall: Duration,
    user: Duration,
    sys: Duration,
    /// The work of the whole run.
    work: W,
    /// Each frame's wall time and work.
    per_frame: Vec<(Duration, W)>,
}

/// Run the benchmark and print its report.
pub fn run<M: Machine>(opts: &BenchOptions<M::Config>) -> anyhow::Result<()> {
    if opts.frames == Some(0) {
        bail!("--frames must be at least 1");
    }
    let mut runs = Vec::new();
    let mut last = None;
    for i in 0..opts.repeat {
        // Every run starts as the first one does, without an earlier session's memory and
        // compiled code beside it.
        drop(last.take());
        let (run, session) = run_once::<M>(opts)?;
        if opts.repeat > 1 {
            println!(
                "run {}/{}   : {:.3} s ({:.1} fps), user {:.3} s, sys {:.3} s",
                i + 1,
                opts.repeat,
                run.wall.as_secs_f64(),
                run.frames as f64 / run.wall.as_secs_f64(),
                run.user.as_secs_f64(),
                run.sys.as_secs_f64()
            );
        }
        runs.push(run);
        last = Some(session);
    }
    let mut session = last.expect("at least one run");
    let machine = session.machine()?;
    let best = (0..runs.len()).min_by_key(|&i| runs[i].wall).expect("at least one run");
    // Emulation is deterministic, so every run did the same work, frame by frame; the
    // fastest time of each frame is the one least disturbed by the rest of the machine.
    let mut frames = std::mem::take(&mut runs[best].per_frame);
    for run in &runs {
        for (frame, &(time, _)) in frames.iter_mut().zip(&run.per_frame) {
            frame.0 = frame.0.min(time);
        }
    }
    let best = &runs[best];
    let secs = best.wall.as_secs_f64();
    println!("engine    : {}", machine.engine());
    let fastest = if runs.len() > 1 { format!(", fastest of {} runs", runs.len()) } else { String::new() };
    println!("frames    : {} in {secs:.3} s ({:.1} fps){fastest}", best.frames, best.frames as f64 / secs);
    if best.loop_frames != best.frames {
        println!(
            "            in {} frames of the loop, which the slowest frames and the frame log number: {} more \
             of the machine's ended within them, as one ends with the instruction in which the machine's \
             ends, which a long one (a DMA, say) takes past the end of the next",
            best.loop_frames,
            best.frames - best.loop_frames
        );
    }
    println!("CPU time  : user {:.3} s, sys {:.3} s", best.user.as_secs_f64(), best.sys.as_secs_f64());
    println!(
        "CPU speed : {:.1} MHz ({:.1}x real time)",
        best.cycles as f64 / secs / 1e6,
        best.frames as f64 / secs / machine.frame_rate()
    );
    print!("{}", best.work.report(best.frames));
    print!("{}", slowest_report(&frames, runs.len()));
    if let Some(path) = &opts.frame_log {
        write_frame_log(path, &frames).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// One run from a fresh session, compiled code included.
fn run_once<M: Machine>(opts: &BenchOptions<M::Config>) -> anyhow::Result<(Run<M::Work>, Session<M>)> {
    // No data directory, as for headless runs: the benchmark neither uses nor changes saved
    // cheats, states and battery saves.
    let mut session = Session::<M>::new(opts.config.clone(), None);
    session.load_rom(&opts.rom)?;
    let movie = opts.play.as_ref().map(|path| MovieStart::Play(path.clone()));
    setup::start_movie(&mut session, movie.as_ref())?;
    let frames = opts.frames.unwrap_or(if opts.play.is_some() { u64::MAX } else { 3000 });
    session.machine()?.take_audio();
    let start = session.machine()?.work();
    let frames0 = session.machine()?.frames_run();
    // Each frame's end: the time since the start and the counts so far, turned into those of
    // the frame itself after the run.
    let mut per_frame = Vec::with_capacity(frames.min(1 << 16) as usize);
    let (user0, sys0) = cpu_times();
    let t0 = Instant::now();
    let mut done = 0;
    while done < frames {
        if session.run_frame()? == Outcome::MovieEnd {
            break;
        }
        done += 1;
        // Taken every frame, as the window does: left alone, the full buffer would be
        // shifted every frame.
        let machine = session.machine()?;
        machine.take_audio();
        per_frame.push((t0.elapsed(), machine.work()));
    }
    let wall = t0.elapsed();
    let (user1, sys1) = cpu_times();
    if done == 0 {
        bail!("the movie has no frames");
    }
    let machine_frames = session.machine()?.frames_run() - frames0;
    let work = per_frame[per_frame.len() - 1].1.since(start);
    for i in (0..per_frame.len()).rev() {
        let (t, w) = if i == 0 { (Duration::ZERO, start) } else { per_frame[i - 1] };
        per_frame[i] = (per_frame[i].0 - t, per_frame[i].1.since(w));
    }
    let run = Run {
        frames: machine_frames,
        loop_frames: done,
        cycles: work.cycles(),
        wall,
        user: user1 - user0,
        sys: sys1 - sys0,
        work,
        per_frame,
    };
    Ok((run, session))
}

/// The slowest of `frames` (each with its wall time and work) in a table.
fn slowest_report<W: Work>(frames: &[(Duration, W)], runs: usize) -> String {
    let mut times: Vec<Duration> = frames.iter().map(|f| f.0).collect();
    times.sort_unstable();
    let median = times[times.len() / 2];
    let mut order: Vec<usize> = (0..frames.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(frames[i].0));
    let of_runs = if runs > 1 { format!(", the fastest of {runs} runs each") } else { String::new() };
    let mut out = format!(
        "slowest   : frames by wall time{of_runs}; the median took {:.3} ms (frame n ends where `ok-emu run \
         --frames n` stops)\n",
        median.as_secs_f64() * 1e3
    );
    let _ = writeln!(out, "    frame       ms{}", W::SLOWEST_COLUMNS);
    for &i in order.iter().take(SLOWEST) {
        let (time, w) = &frames[i];
        let _ = writeln!(out, "{:>9} {:>8.3}{}", i + 1, time.as_secs_f64() * 1e3, w.slowest_row());
    }
    out
}

/// Write each frame's number, wall time in microseconds and work as CSV.
fn write_frame_log<W: Work>(path: &PathBuf, frames: &[(Duration, W)]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let names: Vec<&str> = W::default().fields().into_iter().map(|(name, _)| name).collect();
    writeln!(f, "frame,us,{}", names.join(","))?;
    for (i, (time, w)) in frames.iter().enumerate() {
        write!(f, "{},{:.1}", i + 1, time.as_secs_f64() * 1e6)?;
        for (_, value) in w.fields() {
            write!(f, ",{value}")?;
        }
        writeln!(f)?;
    }
    f.flush()
}

/// User and system CPU time of the process so far.
fn cpu_times() -> (Duration, Duration) {
    // SAFETY: an all-zero rusage is valid, and getrusage only writes into it.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `usage` is a valid rusage to write into.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    (time(usage.ru_utime), time(usage.ru_stime))
}
