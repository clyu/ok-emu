//! `okfc bench`: emulation speed over a run from power-on or over an input movie. It measures
//! how fast okfc can emulate, so the frame loop does what the window's does and nothing more;
//! checks that would slow it belong in other commands.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::bail;
use okfc_emu::{EngineKind, RunOutcome, Session};

use crate::app;

/// Options of a benchmark.
#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub rom: PathBuf,
    pub engine: EngineKind,
    /// Frames per run (`None`: 3000, or the whole movie).
    pub frames: Option<u64>,
    pub play: Option<PathBuf>,
    pub repeat: u32,
}

/// What one run took.
struct Run {
    frames: u64,
    cycles: u64,
    wall: Duration,
    user: Duration,
    sys: Duration,
}

/// Run the benchmark and print its report.
pub fn run(opts: &BenchOptions) -> anyhow::Result<()> {
    if opts.frames == Some(0) {
        bail!("--frames must be at least 1");
    }
    let mut runs = Vec::new();
    let mut last = None;
    for i in 0..opts.repeat {
        // Every run starts as the first one does, without an earlier session's memory and
        // compiled code beside it.
        drop(last.take());
        let (run, session) = run_once(opts)?;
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
    let emu = session.emu()?;
    let best = runs.iter().min_by_key(|r| r.wall).expect("at least one run");
    let secs = best.wall.as_secs_f64();
    println!("engine    : {}", emu.engine().name());
    if let Some(stats) = emu.engine().stats() {
        println!("jit stats : {stats:?}");
    }
    let fastest = if runs.len() > 1 { format!(", fastest of {} runs", runs.len()) } else { String::new() };
    println!("frames    : {} in {secs:.3} s ({:.1} fps){fastest}", best.frames, best.frames as f64 / secs);
    println!("CPU time  : user {:.3} s, sys {:.3} s", best.user.as_secs_f64(), best.sys.as_secs_f64());
    println!(
        "CPU speed : {:.1} MHz ({:.1}x real time)",
        best.cycles as f64 / secs / 1e6,
        best.frames as f64 / secs / emu.nes.bus.timing.frame_rate()
    );
    Ok(())
}

/// One run from a fresh session, compiled code included.
fn run_once(opts: &BenchOptions) -> anyhow::Result<(Run, Session)> {
    // No data directory, as for headless runs: the benchmark neither uses nor changes saved
    // cheats, states and battery saves.
    let mut session = Session::new(opts.engine, None);
    session.load_rom(&opts.rom)?;
    let movie = opts.play.as_ref().map(|path| app::MovieStart::Play(path.clone()));
    app::start_movie(&mut session, movie.as_ref())?;
    let frames = opts.frames.unwrap_or(if opts.play.is_some() { u64::MAX } else { 3000 });
    session.emu()?.nes.take_audio();
    let start_cycles = session.emu()?.nes.cycles();
    let (user0, sys0) = cpu_times();
    let t0 = Instant::now();
    let mut done = 0;
    while done < frames {
        if session.run_frame()? == RunOutcome::MovieEnd {
            break;
        }
        done += 1;
        // Taken every frame, as the window does: left alone, the full buffer would be
        // shifted every frame.
        session.emu()?.nes.take_audio();
    }
    let wall = t0.elapsed();
    let (user1, sys1) = cpu_times();
    if done == 0 {
        bail!("the movie has no frames");
    }
    let cycles = session.emu()?.nes.cycles() - start_cycles;
    Ok((Run { frames: done, cycles, wall, user: user1 - user0, sys: sys1 - sys0 }, session))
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
