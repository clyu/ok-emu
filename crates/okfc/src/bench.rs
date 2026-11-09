//! `okfc bench`: emulation speed over a run from power-on or over an input movie. It measures
//! how fast okfc can emulate, so the frame loop does what the window's does and nothing more;
//! checks that would slow it belong in other commands. It only notes the time and the counts
//! of the work done ([`Counters`], [`JitStats`]) after each frame, which added 0.1% to the
//! instructions of a run, and reports them per frame and for the slowest frames.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use okfc_core::counters::{self, Counters};
use okfc_core::ppu::DOTS;
use okfc_emu::{Emulator, EngineKind, JitStats, RunOutcome, Session};

use crate::app;

/// Frames listed as the slowest.
const SLOWEST: usize = 5;

/// Options of a benchmark.
#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub rom: PathBuf,
    pub engine: EngineKind,
    /// Frames per run (`None`: 3000, or the whole movie).
    pub frames: Option<u64>,
    pub play: Option<PathBuf>,
    pub repeat: u32,
    /// CSV file to write each frame's time and work into.
    pub frame_log: Option<PathBuf>,
}

/// What one run took.
struct Run {
    frames: u64,
    cycles: u64,
    wall: Duration,
    user: Duration,
    sys: Duration,
    /// The work of the whole run.
    work: Work,
    /// Each frame's wall time and work.
    per_frame: Vec<(Duration, Work)>,
}

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
struct Work {
    cycles: u64,
    counters: Counters,
    /// Zero with the interpreter.
    jit: JitStats,
}

impl Work {
    fn snapshot(emu: &Emulator) -> Self {
        Self { cycles: emu.nes.cycles(), counters: emu.nes.counters(), jit: emu.engine().stats().unwrap_or_default() }
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            cycles: self.cycles - earlier.cycles,
            counters: self.counters - earlier.counters,
            jit: self.jit - earlier.jit,
        }
    }

    /// Each count that the build keeps, with its name: without [`counters::ENABLED`], the CPU
    /// cycles, the fastmem remaps and the JIT's counts but its cycles.
    fn fields(&self) -> Vec<(&'static str, u64)> {
        let c = &self.counters;
        let mut fields = vec![("cycles", self.cycles)];
        if counters::ENABLED {
            fields.extend(c.ppu.fields().chain(c.bus.fields()));
        } else {
            fields.push(("remaps", c.bus.remaps));
        }
        fields.extend(self.jit.kept());
        fields
    }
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
    let jit = emu.engine().stats().is_some();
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
    println!("engine    : {}", emu.engine().name());
    let fastest = if runs.len() > 1 { format!(", fastest of {} runs", runs.len()) } else { String::new() };
    println!("frames    : {} in {secs:.3} s ({:.1} fps){fastest}", best.frames, best.frames as f64 / secs);
    println!("CPU time  : user {:.3} s, sys {:.3} s", best.user.as_secs_f64(), best.sys.as_secs_f64());
    println!(
        "CPU speed : {:.1} MHz ({:.1}x real time)",
        best.cycles as f64 / secs / 1e6,
        best.frames as f64 / secs / emu.nes.bus.timing.frame_rate()
    );
    print!("{}", work_report(&best.work, best.frames, jit));
    print!("{}", slowest_report(&frames, runs.len(), jit));
    if let Some(path) = &opts.frame_log {
        write_frame_log(path, &frames).with_context(|| format!("writing {}", path.display()))?;
    }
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
    let start = Work::snapshot(session.emu()?);
    // Each frame's end: the time since the start and the counts so far, turned into those of
    // the frame itself after the run.
    let mut per_frame = Vec::with_capacity(frames.min(1 << 16) as usize);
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
        let emu = session.emu()?;
        emu.nes.take_audio();
        per_frame.push((t0.elapsed(), Work::snapshot(emu)));
    }
    let wall = t0.elapsed();
    let (user1, sys1) = cpu_times();
    if done == 0 {
        bail!("the movie has no frames");
    }
    let work = per_frame[per_frame.len() - 1].1.since(start);
    for i in (0..per_frame.len()).rev() {
        let (t, w) = if i == 0 { (Duration::ZERO, start) } else { per_frame[i - 1] };
        per_frame[i] = (per_frame[i].0 - t, per_frame[i].1.since(w));
    }
    let run = Run { frames: done, cycles: work.cycles, wall, user: user1 - user0, sys: sys1 - sys0, work, per_frame };
    Ok((run, session))
}

/// A count per frame, with fewer decimals the larger it is.
fn per_frame(count: u64, frames: u64) -> String {
    let x = count as f64 / frames as f64;
    if x >= 100.0 {
        format!("{x:.0}")
    } else if x >= 10.0 {
        format!("{x:.1}")
    } else {
        format!("{x:.2}")
    }
}

/// `part` as a percentage of `whole`.
fn percent(part: u64, whole: u64) -> String {
    format!("{:.1}%", part as f64 * 100.0 / whole.max(1) as f64)
}

/// Where the work of `frames` frames went, per frame.
fn work_report(w: &Work, frames: u64, jit: bool) -> String {
    let n = |count| per_frame(count, frames);
    let (b, j) = (&w.counters.bus, &w.jit);
    let mut out = String::from("per frame :\n");
    if !counters::ENABLED {
        let _ = writeln!(out, "  CPU     : {} cycles", n(w.cycles));
        if jit {
            let _ = writeln!(
                out,
                "  JIT     : {} entries into compiled code, {} instructions interpreted",
                n(j.dispatches),
                n(j.interpreted)
            );
        }
        let _ = writeln!(out, "  CPU bus : {} fastmem remaps", n(b.remaps));
        out.push_str(
            "  counts  : this build keeps no others; builds with `--features okfc-core/counters` (and dev builds) \
             add where the CPU cycles went, the PPU's catch-ups and their paths, forecasts and bus accesses, but \
             run 0.5% more instructions on average: `cargo build --profile quick --features okfc-core/counters` \
             builds one in target/quick/okfc, in seconds after a change, and leaves target/release/okfc to time\n",
        );
    } else if jit {
        let _ = writeln!(
            out,
            "  CPU     : {} cycles: {} in compiled code, {} in the interpreter, {} in skipped polling loops",
            n(w.cycles),
            percent(j.compiled_cycles, w.cycles),
            percent(w.cycles - j.compiled_cycles - j.skipped_cycles, w.cycles),
            percent(j.skipped_cycles, w.cycles)
        );
        let _ = writeln!(
            out,
            "  JIT     : {} entries into compiled code, {} instructions interpreted",
            n(j.dispatches),
            n(j.interpreted)
        );
    } else {
        let _ = writeln!(out, "  CPU     : {} cycles, all in the interpreter", n(w.cycles));
    }
    if counters::ENABLED {
        work_counts(&mut out, w, frames);
    }
    if jit {
        let _ = writeln!(
            out,
            "in all    : {} blocks compiled ({} bytes), {} dropped as the game wrote to their code, {} fastmem \
             faults, {} flushes of compiled code",
            j.blocks_compiled, j.code_bytes, j.self_modified, j.fastmem_faults, j.flushes
        );
    }
    out
}

/// The lines of [`work_report`] from counters that only some builds keep.
fn work_counts(out: &mut String, w: &Work, frames: u64) {
    let n = |count| per_frame(count, frames);
    let (p, b) = (&w.counters.ppu, &w.counters.bus);
    let dots = p.line_dots + p.span_dots + p.idle_dots + p.ticked_dots;
    let _ = writeln!(
        out,
        "  PPU     : {} catch-ups, {} dots: {} in whole lines, {} in parts of lines, {} idle, {} one by one",
        n(p.catch_ups),
        n(dots),
        percent(p.line_dots, dots),
        percent(p.span_dots, dots),
        percent(p.idle_dots, dots),
        percent(p.ticked_dots, dots)
    );
    let _ = writeln!(
        out,
        "  $2002   : {} reads, {} forecasts, {} catch-ups",
        n(p.status_reads),
        n(p.status_forecasts),
        n(p.status_catch_ups)
    );
    let _ = write!(out, "  events  : {} PPU events, {} schedules of them", n(b.ppu_events), n(b.ppu_schedules));
    if b.a12_forecasts + b.a12_forecasts_kept > 0 {
        let lines = b.a12_forecast_dots as f64 / f64::from(DOTS) / b.a12_forecasts.max(1) as f64;
        let _ = write!(
            out,
            "; A12 IRQ forecasts: {} replayed ({lines:.1} lines each), {} kept",
            n(b.a12_forecasts),
            n(b.a12_forecasts_kept)
        );
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "  CPU bus : {} PPU register reads, {} writes, {} board writes, {} fastmem remaps",
        n(b.ppu_reads),
        n(b.ppu_writes),
        n(b.board_writes),
        n(b.remaps)
    );
}

/// The slowest of `frames` (each with its wall time and work) in a table.
fn slowest_report(frames: &[(Duration, Work)], runs: usize, jit: bool) -> String {
    let mut times: Vec<Duration> = frames.iter().map(|f| f.0).collect();
    times.sort_unstable();
    let median = times[times.len() / 2];
    let mut order: Vec<usize> = (0..frames.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(frames[i].0));
    let of_runs = if runs > 1 { format!(", the fastest of {runs} runs each") } else { String::new() };
    let mut out = format!(
        "slowest   : frames by wall time{of_runs}; the median took {:.3} ms (frame n ends where `okfc run \
         --frames n` stops)\n",
        median.as_secs_f64() * 1e3
    );
    // Blocks compiled and instructions interpreted by the JIT, catch-ups, dots one by one and
    // lines replayed by A12 forecasts (counters), fastmem remaps.
    out.push_str("    frame       ms  compiled  interpreted  catch-ups  one by one  A12 lines  remaps\n");
    let shown = |kept: bool, count: u64| if kept { count.to_string() } else { "-".to_string() };
    for &i in order.iter().take(SLOWEST) {
        let (time, w) = &frames[i];
        let (p, b, j) = (&w.counters.ppu, &w.counters.bus, &w.jit);
        let _ = writeln!(
            out,
            "{:>9} {:>8.3} {:>9} {:>12} {:>10} {:>11} {:>10} {:>7}",
            i + 1,
            time.as_secs_f64() * 1e3,
            shown(jit, j.blocks_compiled),
            shown(jit, j.interpreted),
            shown(counters::ENABLED, p.catch_ups),
            shown(counters::ENABLED, p.ticked_dots),
            shown(counters::ENABLED, b.a12_forecast_dots / u64::from(DOTS)),
            b.remaps
        );
    }
    out
}

/// Write each frame's number, wall time in microseconds and work as CSV.
fn write_frame_log(path: &PathBuf, frames: &[(Duration, Work)]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    let names: Vec<&str> = Work::default().fields().into_iter().map(|(name, _)| name).collect();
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
