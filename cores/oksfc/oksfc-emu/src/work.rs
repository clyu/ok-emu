//! The counts of the work that emulating took, for `ok-emu bench` ([`ok_api::Work`]): the
//! S-CPU's and the S-SMP's cycles, and the JIT's counts ([`JitStats`]).

use std::fmt::Write as _;

use crate::{Emulator, JitStats};

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
pub struct Work {
    /// Master cycles, which the S-CPU's cycles take 6, 8 or 12 of.
    cycles: u64,
    /// S-SMP cycles.
    smp_cycles: u64,
    /// Zero with the interpreter.
    jit: JitStats,
    /// The JIT ran the S-CPU.
    jit_on: bool,
}

impl Work {
    /// The work `emu` did since power-on.
    pub fn of(emu: &Emulator) -> Self {
        let jit = emu.engine().stats();
        Self {
            cycles: emu.snes.bus.clock,
            smp_cycles: emu.snes.bus.apu.mem.cycles,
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

impl ok_api::Work for Work {
    // Blocks compiled, entries into compiled code and instructions interpreted by the JIT.
    const SLOWEST_COLUMNS: &'static str = "  S-SMP cycles  compiled  entries  interpreted";

    fn cycles(&self) -> u64 {
        self.cycles
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            cycles: self.cycles - earlier.cycles,
            smp_cycles: self.smp_cycles - earlier.smp_cycles,
            jit: self.jit - earlier.jit,
            jit_on: self.jit_on,
        }
    }

    fn fields(&self) -> Vec<(&'static str, u64)> {
        let j = &self.jit;
        vec![
            ("cycles", self.cycles),
            ("smp_cycles", self.smp_cycles),
            ("blocks_compiled", j.blocks_compiled),
            ("code_bytes", j.code_bytes),
            ("dispatches", j.dispatches),
            ("interpreted", j.interpreted),
            ("skipped", j.skipped),
            ("links", j.links),
            ("fastmem_faults", j.fastmem_faults),
            ("self_modified", j.self_modified),
            ("flushes", j.flushes),
        ]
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
            let _ = writeln!(
                out,
                "in all    : {} blocks compiled ({} bytes), {} dropped as the program changed their code in RAM, {} \
                 fastmem faults, {} flushes of compiled code",
                j.blocks_compiled, j.code_bytes, j.self_modified, j.fastmem_faults, j.flushes
            );
        }
        out
    }

    fn slowest_row(&self) -> String {
        let j = &self.jit;
        let shown = |count: u64| if self.jit_on { count.to_string() } else { "-".to_string() };
        format!(
            "{:>14}{:>10}{:>9}{:>13}",
            self.smp_cycles,
            shown(j.blocks_compiled),
            shown(j.dispatches),
            shown(j.interpreted)
        )
    }
}
