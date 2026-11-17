//! The counts of the work that emulating took, for `ok-emu bench` ([`ok_api::Work`]).

use crate::Emulator;

/// Counts of the work done over a stretch of emulation (the difference of two snapshots).
#[derive(Debug, Clone, Copy, Default)]
pub struct Work {
    /// Master cycles, which the S-CPU's cycles take 6, 8 or 12 of.
    cycles: u64,
    /// S-SMP cycles.
    smp_cycles: u64,
}

impl Work {
    /// The work `emu` did since power-on.
    pub fn of(emu: &Emulator) -> Self {
        Self { cycles: emu.snes.bus.clock, smp_cycles: emu.snes.bus.apu.mem.cycles }
    }
}

/// A count per frame.
fn per_frame(count: u64, frames: u64) -> String {
    format!("{:.0}", count as f64 / frames.max(1) as f64)
}

impl ok_api::Work for Work {
    const SLOWEST_COLUMNS: &'static str = "  S-SMP cycles";

    fn cycles(&self) -> u64 {
        self.cycles
    }

    fn since(self, earlier: Self) -> Self {
        Self { cycles: self.cycles - earlier.cycles, smp_cycles: self.smp_cycles - earlier.smp_cycles }
    }

    fn fields(&self) -> Vec<(&'static str, u64)> {
        vec![("cycles", self.cycles), ("smp_cycles", self.smp_cycles)]
    }

    fn report(&self, frames: u64) -> String {
        format!(
            "per frame :\n  S-CPU   : {} master cycles\n  S-SMP   : {} cycles\n",
            per_frame(self.cycles, frames),
            per_frame(self.smp_cycles, frames)
        )
    }

    fn slowest_row(&self) -> String {
        format!("{:>14}", self.smp_cycles)
    }
}
