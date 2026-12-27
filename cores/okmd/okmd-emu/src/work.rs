//! The counts of the work that emulating took, for `ok-emu bench` ([`ok_api::Work`]): the 68000's
//! cycles, the VDP's drawing and DMA (`okmd_core::counters`) and the JIT's counts ([`JitStats`]).

use std::fmt::Write as _;

use okmd_core::counters::{self, VdpCounters};

use crate::{Emulator, JitStats};

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
pub struct Work {
    /// Cycles of the 68000.
    cycles: u64,
    /// Zero in builds that keep no counters.
    vdp: VdpCounters,
    /// Zero with the interpreter.
    jit: JitStats,
    /// The JIT ran the 68000 and the Z80.
    jit_on: bool,
}

impl Work {
    /// The work `emu` did since it was built.
    pub fn of(emu: &Emulator) -> Self {
        let jit = emu.engine().stats();
        Self {
            cycles: emu.cycles_run(),
            vdp: emu.md.bus.vdp.renderer.counters,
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
    // Blocks compiled, entries into compiled code and instructions interpreted by the JIT, parts of
    // lines drawn up to a change in their middle (counters).
    const SLOWEST_COLUMNS: &'static str = "  compiled  entries  interpreted  line parts";

    fn cycles(&self) -> u64 {
        self.cycles
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            cycles: self.cycles - earlier.cycles,
            vdp: self.vdp.since(&earlier.vdp),
            jit: self.jit - earlier.jit,
            jit_on: self.jit_on,
        }
    }

    /// Each count that the build keeps, with its name: without [`counters::ENABLED`], none of
    /// the VDP's.
    fn fields(&self) -> Vec<(&'static str, u64)> {
        let j = &self.jit;
        let mut fields = vec![("cycles", self.cycles)];
        if counters::ENABLED {
            fields.extend(self.vdp.fields());
        }
        fields.extend([
            ("blocks_compiled", j.blocks_compiled),
            ("inner_entries", j.inner_entries),
            ("stopping_blocks", j.stopping_blocks),
            ("code_bytes", j.code_bytes),
            ("dispatches", j.dispatches),
            ("interpreted", j.interpreted),
            ("skipped", j.skipped),
            ("devices", j.devices),
            ("events", j.events),
            ("links", j.links),
            ("fastmem_faults", j.fastmem_faults),
            ("self_modified", j.self_modified),
            ("flushes", j.flushes),
            ("z80_blocks_compiled", j.z80.blocks_compiled),
            ("z80_code_bytes", j.z80.code_bytes),
            ("z80_entries", j.z80.entries),
            ("z80_accesses", j.z80.accesses),
            ("z80_changes", j.z80.changes),
            ("z80_flushes", j.z80.flushes),
        ]);
        fields
    }

    fn report(&self, frames: u64) -> String {
        let n = |count| per_frame(count, frames);
        let (j, v) = (&self.jit, &self.vdp);
        let mut out = format!("per frame :\n  68000   : {} cycles\n", n(self.cycles));
        if self.jit_on {
            let _ = writeln!(
                out,
                "  JIT     : {} entries into compiled code, {} accesses of devices from it and {} stops for events in \
                 it, {} instructions interpreted, {} skipped in polling loops or done at once in loops that fill VRAM",
                n(j.dispatches),
                n(j.devices),
                n(j.events),
                n(j.interpreted),
                n(j.skipped)
            );
            let _ = writeln!(
                out,
                "  Z80     : {} entries into compiled code, {} accesses from it that the bus does",
                n(j.z80.entries),
                n(j.z80.accesses)
            );
        }
        if counters::ENABLED {
            let _ = writeln!(
                out,
                "  VDP     : {} lines and {} parts of lines drawn (up to a change in the middle), {} of them with \
                 the display off; {} pairs of cells fetched, {} sprites on lines, {} words of DMA",
                n(v.lines),
                n(v.line_parts),
                n(v.blank_draws),
                n(v.cell_pairs),
                n(v.sprites),
                n(v.dma_words)
            );
        } else {
            out.push_str(
                "  counts  : this build keeps no others; builds with `--features counters` (and dev builds) add the \
                 VDP's lines and parts of lines, cells, sprites and DMA: `cargo build` builds a dev one in \
                 target/debug/ok-emu\n",
            );
        }
        if self.jit_on {
            let _ = writeln!(
                out,
                "in all    : {} blocks compiled, {} entries inside them, and {} of the blocks once more to stop for \
                 events ({} bytes), {} dropped as the program changed their code in RAM, {} fastmem faults, {} flushes \
                 of compiled code",
                j.blocks_compiled,
                j.inner_entries,
                j.stopping_blocks,
                j.code_bytes,
                j.self_modified,
                j.fastmem_faults,
                j.flushes
            );
            let _ = writeln!(
                out,
                "  Z80     : {} blocks compiled ({} bytes), {} bytes of their code found changed, {} flushes",
                j.z80.blocks_compiled, j.z80.code_bytes, j.z80.changes, j.z80.flushes
            );
        }
        out
    }

    fn slowest_row(&self) -> String {
        let j = &self.jit;
        let shown = |kept: bool, count: u64| if kept { count.to_string() } else { "-".to_string() };
        format!(
            "{:>10}{:>9}{:>13}{:>12}",
            shown(self.jit_on, j.blocks_compiled),
            shown(self.jit_on, j.dispatches),
            shown(self.jit_on, j.interpreted),
            shown(counters::ENABLED, self.vdp.line_parts)
        )
    }
}
