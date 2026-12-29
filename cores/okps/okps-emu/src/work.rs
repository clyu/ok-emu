//! The counts of the work that emulating took, for `ok-emu bench` ([`ok_api::Work`]): the
//! processor's cycles, what the GPU drew ([`GpuCounters`]) and the JIT's counts ([`JitStats`]).

use std::fmt::Write as _;

use okps_core::counters::GpuCounters;

use crate::{Emulator, JitStats};

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
pub struct Work {
    cycles: u64,
    gpu: GpuCounters,
    /// Zero with the interpreter.
    jit: JitStats,
    /// The JIT ran the processor.
    jit_on: bool,
}

impl Work {
    /// The work `emu` did since it was built.
    pub fn of(emu: &Emulator) -> Self {
        let jit = emu.engine().stats();
        Self {
            cycles: emu.cycles_run(),
            gpu: emu.ps.bus.gpu.counters,
            jit: jit.unwrap_or_default(),
            jit_on: jit.is_some(),
        }
    }
}

/// A count per frame, with fewer decimals the larger it is.
fn per_frame(count: u64, frames: u64) -> String {
    let x = count as f64 / frames.max(1) as f64;
    let decimals = if x >= 100.0 { 0 } else { 1 };
    format!("{x:.decimals$}")
}

impl ok_api::Work for Work {
    // Blocks compiled, entries into compiled code and instructions interpreted by the JIT,
    // thousands of dots drawn.
    const SLOWEST_COLUMNS: &'static str = "  compiled  entries  interpreted  kdots";

    fn cycles(&self) -> u64 {
        self.cycles
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            cycles: self.cycles - earlier.cycles,
            gpu: self.gpu.since(&earlier.gpu),
            jit: self.jit - earlier.jit,
            jit_on: self.jit_on,
        }
    }

    fn fields(&self) -> Vec<(&'static str, u64)> {
        let (j, g) = (&self.jit, &self.gpu);
        vec![
            ("cycles", self.cycles),
            ("polygons", g.polygons),
            ("rectangles", g.rectangles),
            ("lines", g.lines),
            ("dots", g.dots),
            ("blocks_compiled", j.blocks_compiled),
            ("stopping_blocks", j.stopping_blocks),
            ("code_bytes", j.code_bytes),
            ("dispatches", j.dispatches),
            ("interpreted", j.interpreted),
            ("skipped", j.skipped),
            ("links", j.links),
            ("fastmem_faults", j.fastmem_faults),
            ("self_modified", j.self_modified),
            ("moved", j.moved),
            ("evicted", j.evicted),
            ("flushes", j.flushes),
        ]
    }

    fn report(&self, frames: u64) -> String {
        let n = |count| per_frame(count, frames);
        let (j, g) = (&self.jit, &self.gpu);
        let mut out = format!("per frame :\n  CPU     : {} cycles\n", n(self.cycles));
        if self.jit_on {
            let _ = writeln!(
                out,
                "  JIT     : {} entries into compiled code, {} instructions interpreted, {} skipped in loops that wait",
                n(j.dispatches),
                n(j.interpreted),
                n(j.skipped)
            );
        }
        let _ = writeln!(
            out,
            "  GPU     : {} triangles, {} rectangles, {} lines, {} dots",
            n(g.polygons),
            n(g.rectangles),
            n(g.lines),
            n(g.dots)
        );
        if self.jit_on {
            let _ = writeln!(
                out,
                "in all    : {} blocks compiled, {} of them once more to stop for events ({} bytes), {} dropped as the \
                 program changed their code, {} fastmem faults; to make room for others, {} blocks compiled once \
                 more and {} dropped; {} flushes of compiled code",
                j.blocks_compiled,
                j.stopping_blocks,
                j.code_bytes,
                j.self_modified,
                j.fastmem_faults,
                j.moved,
                j.evicted,
                j.flushes
            );
        }
        out
    }

    fn slowest_row(&self) -> String {
        let j = &self.jit;
        let shown = |count: u64| if self.jit_on { count.to_string() } else { "-".to_string() };
        format!(
            "{:>10}{:>9}{:>13}{:>7}",
            shown(j.blocks_compiled),
            shown(j.dispatches),
            shown(j.interpreted),
            self.gpu.dots / 1000
        )
    }
}
