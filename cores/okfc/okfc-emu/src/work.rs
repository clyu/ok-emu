//! The counts of the work that emulating took, for `ok-emu bench` ([`ok_api::Work`]): where
//! the CPU cycles went, how the PPU caught up, forecasts and bus accesses
//! (`okfc_core::counters`), and the JIT's ([`JitStats`]).

use std::fmt::Write as _;

use okfc_core::counters::{self, Counters};
use okfc_core::ppu::DOTS;

use crate::{Emulator, JitStats};

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
pub struct Work {
    cycles: u64,
    counters: Counters,
    /// Zero with the interpreter.
    jit: JitStats,
    /// The JIT ran the CPU.
    jit_on: bool,
}

impl Work {
    /// The work `emu` did since it was built.
    pub fn of(emu: &Emulator) -> Self {
        let jit = emu.engine().stats();
        Self {
            cycles: emu.cycles_run(),
            counters: emu.nes.counters(),
            jit: jit.unwrap_or_default(),
            jit_on: jit.is_some(),
        }
    }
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

impl ok_api::Work for Work {
    // Blocks compiled and instructions interpreted by the JIT, catch-ups, dots one by one and
    // lines replayed by A12 forecasts (counters), fastmem remaps.
    const SLOWEST_COLUMNS: &'static str = "  compiled  interpreted  catch-ups  one by one  A12 lines  remaps";

    fn cycles(&self) -> u64 {
        self.cycles
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            cycles: self.cycles - earlier.cycles,
            counters: self.counters - earlier.counters,
            jit: self.jit - earlier.jit,
            jit_on: self.jit_on,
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

    fn report(&self, frames: u64) -> String {
        let n = |count| per_frame(count, frames);
        let (b, j, jit) = (&self.counters.bus, &self.jit, self.jit_on);
        let mut out = String::from("per frame :\n");
        if !counters::ENABLED {
            let _ = writeln!(out, "  CPU     : {} cycles", n(self.cycles));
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
                "  counts  : this build keeps no others; builds with `--features counters` (and dev builds) add \
                 where the CPU cycles went, the PPU's catch-ups and their paths, forecasts and bus accesses, but \
                 run 0.5% more instructions on average: `cargo build` builds a dev one in target/debug/ok-emu, \
                 which counts the same at about 55% of release's speed, and leaves target/release/ok-emu to time\n",
            );
        } else if jit {
            let _ = writeln!(
                out,
                "  CPU     : {} cycles: {} in compiled code, {} in the interpreter, {} in skipped waiting loops",
                n(self.cycles),
                percent(j.compiled_cycles, self.cycles),
                percent(self.cycles - j.compiled_cycles - j.skipped_cycles, self.cycles),
                percent(j.skipped_cycles, self.cycles)
            );
            let _ = writeln!(
                out,
                "  JIT     : {} entries into compiled code, {} instructions interpreted",
                n(j.dispatches),
                n(j.interpreted)
            );
        } else {
            let _ = writeln!(out, "  CPU     : {} cycles, all in the interpreter", n(self.cycles));
        }
        if counters::ENABLED {
            self.counts(&mut out, frames);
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

    fn slowest_row(&self) -> String {
        let shown = |kept: bool, count: u64| if kept { count.to_string() } else { "-".to_string() };
        let (p, b, j, jit) = (&self.counters.ppu, &self.counters.bus, &self.jit, self.jit_on);
        format!(
            " {:>9} {:>12} {:>10} {:>11} {:>10} {:>7}",
            shown(jit, j.blocks_compiled),
            shown(jit, j.interpreted),
            shown(counters::ENABLED, p.catch_ups),
            shown(counters::ENABLED, p.ticked_dots),
            shown(counters::ENABLED, b.a12_forecast_dots / u64::from(DOTS)),
            b.remaps
        )
    }
}

impl Work {
    /// The lines of the report from counters that only some builds keep.
    fn counts(&self, out: &mut String, frames: u64) {
        let n = |count| per_frame(count, frames);
        let (p, b) = (&self.counters.ppu, &self.counters.bus);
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
}
