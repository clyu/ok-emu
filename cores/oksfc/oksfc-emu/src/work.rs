//! The counts of the work that emulating took, for `ok-emu bench` ([`ok_api::Work`]): the
//! S-CPU's and the S-SMP's cycles, the PPU's drawing (`oksfc_core::counters`) and the JIT's
//! counts ([`JitStats`]).

use std::fmt::Write as _;

use oksfc_core::counters::{self, PpuCounters};

use crate::{Emulator, JitStats};

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
pub struct Work {
    /// Master cycles, which the S-CPU's cycles take 6, 8 or 12 of.
    cycles: u64,
    /// S-SMP cycles.
    smp_cycles: u64,
    /// Zero in builds that keep no counters.
    ppu: PpuCounters,
    /// Zero with the interpreter.
    jit: JitStats,
    /// The JIT ran the S-CPU.
    jit_on: bool,
}

impl Work {
    /// The work `emu` did since it was built.
    pub fn of(emu: &Emulator) -> Self {
        let jit = emu.engine().stats();
        let [cycles, smp_cycles] = emu.cycles_run();
        Self {
            cycles,
            smp_cycles,
            ppu: emu.snes.bus.ppu.counters(),
            jit: jit.unwrap_or_default(),
            jit_on: jit.is_some(),
        }
    }
}

/// A count per frame, with fewer decimals the larger it is.
fn per_frame(count: u64, frames: u64) -> String {
    let x = count as f64 / frames.max(1) as f64;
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
    // The S-CPU's blocks compiled and the cartridge's processor's, the S-CPU's entries into
    // compiled code and instructions interpreted by the JIT, parts of lines drawn up to a
    // register written in their middle (counters).
    const SLOWEST_COLUMNS: &'static str =
        "  S-SMP cycles  compiled  SA-1/GSU compiled  entries  interpreted  line parts";

    fn cycles(&self) -> u64 {
        self.cycles
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            cycles: self.cycles - earlier.cycles,
            smp_cycles: self.smp_cycles - earlier.smp_cycles,
            ppu: self.ppu - earlier.ppu,
            jit: self.jit - earlier.jit,
            jit_on: self.jit_on,
        }
    }

    /// Each count that the build keeps, with its name: without [`counters::ENABLED`], none of
    /// the PPU's.
    fn fields(&self) -> Vec<(&'static str, u64)> {
        let j = &self.jit;
        let mut fields = vec![("cycles", self.cycles), ("smp_cycles", self.smp_cycles)];
        if counters::ENABLED {
            fields.extend(self.ppu.fields());
        }
        fields.extend([
            ("blocks_compiled", j.blocks_compiled),
            ("code_bytes", j.code_bytes),
            ("dispatches", j.dispatches),
            ("interpreted", j.interpreted),
            ("skipped", j.skipped),
            ("links", j.links),
            ("fastmem_faults", j.fastmem_faults),
            ("self_modified", j.self_modified),
            ("flushes", j.flushes),
            ("sa1_blocks_compiled", j.sa1.blocks_compiled),
            ("sa1_code_bytes", j.sa1.code_bytes),
            ("sa1_runs", j.sa1.runs),
            ("sa1_links", j.sa1.links),
            ("sa1_self_modified", j.sa1.self_modified),
            ("sa1_flushes", j.sa1.flushes),
            ("sa1_remaps", j.sa1.remaps),
            ("gsu_blocks_compiled", j.gsu.blocks_compiled),
            ("gsu_code_bytes", j.gsu.code_bytes),
            ("gsu_runs", j.gsu.runs),
            ("gsu_entries_failed", j.gsu.entries_failed),
            ("gsu_declined", j.gsu.declined),
            ("gsu_links", j.gsu.links),
            ("gsu_flushes", j.gsu.flushes),
        ]);
        fields
    }

    fn report(&self, frames: u64) -> String {
        let n = |count| per_frame(count, frames);
        let j = &self.jit;
        let mut out = format!(
            "per frame :\n  S-CPU   : {} master cycles\n  S-SMP   : {} cycles\n",
            n(self.cycles),
            n(self.smp_cycles)
        );
        if self.jit_on {
            let _ = writeln!(
                out,
                "  JIT     : {} entries into compiled code, {} instructions interpreted, {} skipped in polling loops",
                n(j.dispatches),
                n(j.interpreted),
                n(j.skipped)
            );
            if j.sa1.runs > 0 {
                let _ = writeln!(
                    out,
                    "  SA-1 JIT: {} entries into compiled code, {} layouts of its space worked out",
                    n(j.sa1.runs),
                    n(j.sa1.remaps)
                );
            }
            if j.gsu.runs > 0 {
                let _ = writeln!(
                    out,
                    "  GSU JIT : {} entries into compiled code, {} of them left at once as the code was not as \
                     compiled, {} instructions interpreted",
                    n(j.gsu.runs),
                    n(j.gsu.entries_failed),
                    n(j.gsu.declined)
                );
            }
        }
        if counters::ENABLED {
            self.ppu_counts(&mut out, frames);
        } else {
            out.push_str(
                "  counts  : this build keeps no others; builds with `--features counters` (and dev builds) add \
                 the PPU's lines and parts of lines drawn, with what (forced blank, BG modes, hi-res, colour math, \
                 windows, BG and sprite tiles): `cargo build` builds a dev one in target/debug/ok-emu, which counts \
                 the same at about 55% of release's speed, and leaves target/release/ok-emu to time\n",
            );
        }
        if self.jit_on {
            let _ = writeln!(
                out,
                "in all    : {} blocks compiled ({} bytes), {} dropped as the program changed their code in RAM, {} \
                 fastmem faults, {} flushes of compiled code",
                j.blocks_compiled, j.code_bytes, j.self_modified, j.fastmem_faults, j.flushes
            );
            if j.sa1.runs > 0 {
                let s = &j.sa1;
                let _ = writeln!(
                    out,
                    "SA-1      : {} blocks compiled ({} bytes), {} dropped as the program changed their code in \
                     I-RAM or BW-RAM, {} flushes of compiled code",
                    s.blocks_compiled, s.code_bytes, s.self_modified, s.flushes
                );
            }
            if j.gsu.runs > 0 {
                let g = &j.gsu;
                let _ = writeln!(
                    out,
                    "GSU       : {} blocks compiled ({} bytes), {} flushes of compiled code",
                    g.blocks_compiled, g.code_bytes, g.flushes
                );
            }
        }
        out
    }

    fn slowest_row(&self) -> String {
        let j = &self.jit;
        let shown = |kept: bool, count: u64| if kept { count.to_string() } else { "-".to_string() };
        format!(
            "{:>14}{:>10}{:>19}{:>9}{:>13}{:>12}",
            self.smp_cycles,
            shown(self.jit_on, j.blocks_compiled),
            shown(self.jit_on, j.sa1.blocks_compiled + j.gsu.blocks_compiled),
            shown(self.jit_on, j.dispatches),
            shown(self.jit_on, j.interpreted),
            shown(counters::ENABLED, self.ppu.line_parts)
        )
    }
}

impl Work {
    /// The lines of the report from the PPU's counters, which only some builds keep.
    fn ppu_counts(&self, out: &mut String, frames: u64) {
        let n = |count| per_frame(count, frames);
        let p = &self.ppu;
        let draws = p.lines + p.line_parts;
        let _ = writeln!(
            out,
            "  PPU     : {} lines and {} parts of lines drawn (up to a register written in the middle), each \
             working the whole line out; of these draws, {} in forced blank, {} hi-res, {} with colour math, {} \
             below full brightness",
            n(p.lines),
            n(p.line_parts),
            percent(p.blank_draws, draws),
            percent(p.hires_draws, draws),
            percent(p.math_draws, draws),
            percent(p.dim_draws, draws)
        );
        let shown = draws - p.blank_draws;
        let modes: Vec<String> = (0..8)
            .zip(p.modes())
            .filter(|&(_, count)| count > 0)
            .map(|(mode, count)| format!("{} in mode {mode}", percent(count, shown)))
            .collect();
        if !modes.is_empty() {
            let _ = writeln!(out, "  modes   : of the draws out of forced blank, {}", modes.join(", "));
        }
        if p.window_draws > 0 {
            let _ = writeln!(
                out,
                "  windows : in {} of the draws, {:.1} layers' masks each",
                percent(p.window_draws, draws),
                p.window_masks as f64 / p.window_draws as f64
            );
        }
        let _ = writeln!(out, "  BGs     : {} lines, {} slivers of 8 dots of tiles", n(p.bg_lines), n(p.bg_slivers));
        let _ = writeln!(
            out,
            "  sprites : found on {} lines: {} sprites, {} slivers of their tiles; {} layouts of the sprites on \
             each line",
            n(p.obj_draws),
            n(p.sprites),
            n(p.obj_slivers),
            n(p.sprite_layouts)
        );
    }
}
