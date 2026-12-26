//! ConsoleRegion timing parameters and the master clock.
//!
//! All emulated time is expressed in master-clock ticks. The CPU and PPU clocks are integer
//! dividers of the master clock, which keeps NTSC (3 dots per CPU cycle) and PAL (3.2 dots
//! per CPU cycle) exact without fractions.

use serde::{Deserialize, Serialize};

use crate::cart::Timing;

/// Console region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConsoleRegion {
    Ntsc,
    Pal,
    Dendy,
}

impl ConsoleRegion {
    /// ConsoleRegion implied by a cartridge header (multi-region carts default to NTSC).
    pub fn from_timing(t: Timing) -> Self {
        match t {
            Timing::Ntsc | Timing::MultiRegion => ConsoleRegion::Ntsc,
            Timing::Pal => ConsoleRegion::Pal,
            Timing::Dendy => ConsoleRegion::Dendy,
        }
    }

    /// Timing parameters of this region.
    pub const fn params(self) -> TimingParams {
        match self {
            ConsoleRegion::Ntsc => TimingParams {
                master_hz: 236_250_000.0 / 11.0,
                cpu_divider: 12,
                ppu_divider: 4,
                scanlines: 262,
                vblank_scanline: 241,
            },
            ConsoleRegion::Pal => TimingParams {
                master_hz: 26_601_712.5,
                cpu_divider: 16,
                ppu_divider: 5,
                scanlines: 312,
                vblank_scanline: 241,
            },
            ConsoleRegion::Dendy => TimingParams {
                master_hz: 26_601_712.5,
                cpu_divider: 15,
                ppu_divider: 5,
                scanlines: 312,
                vblank_scanline: 291,
            },
        }
    }
}

/// Clock dividers and frame geometry of a region.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimingParams {
    /// Master clock frequency in Hz.
    pub master_hz: f64,
    /// Master ticks per CPU cycle.
    pub cpu_divider: u64,
    /// Master ticks per PPU dot.
    pub ppu_divider: u64,
    /// Scanlines per frame (including pre-render and vblank).
    pub scanlines: u32,
    /// First vblank scanline.
    pub vblank_scanline: u32,
}

impl TimingParams {
    /// Dots per scanline.
    pub const DOTS_PER_SCANLINE: u64 = 341;

    /// Master ticks per (non-shortened) frame.
    pub const fn master_per_frame(&self) -> u64 {
        Self::DOTS_PER_SCANLINE * self.scanlines as u64 * self.ppu_divider
    }

    /// CPU frequency in Hz.
    pub fn cpu_hz(&self) -> f64 {
        self.master_hz / self.cpu_divider as f64
    }

    /// Nominal frame rate in Hz.
    pub fn frame_rate(&self) -> f64 {
        self.master_hz / self.master_per_frame() as f64
    }
}

/// CPU-driven master clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clock {
    /// CPU cycles elapsed since power-on.
    pub cpu_cycles: u64,
    /// Master ticks per CPU cycle.
    pub cpu_divider: u64,
}

impl Clock {
    pub const fn new(cpu_divider: u64) -> Self {
        Self { cpu_cycles: 0, cpu_divider }
    }

    /// Current time in master ticks.
    #[inline(always)]
    pub const fn master(&self) -> u64 {
        self.cpu_cycles * self.cpu_divider
    }

    /// First CPU cycle at or after master time `t`. By a constant, the division is a
    /// multiplication.
    #[inline]
    pub const fn cycle_at_or_after(&self, t: u64) -> u64 {
        match self.cpu_divider {
            12 => t.div_ceil(12),
            15 => t.div_ceil(15),
            16 => t.div_ceil(16),
            divider => t.div_ceil(divider),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ntsc_rates() {
        let p = ConsoleRegion::Ntsc.params();
        assert!((p.cpu_hz() - 1_789_772.727).abs() < 0.01);
        assert!((p.frame_rate() - 60.0988).abs() < 0.001);
        assert_eq!(p.master_per_frame(), 89342 * 4);
    }

    #[test]
    fn pal_rates() {
        let p = ConsoleRegion::Pal.params();
        assert!((p.cpu_hz() - 1_662_607.03).abs() < 0.01);
        assert!((p.frame_rate() - 50.007).abs() < 0.001);
    }

    #[test]
    fn cycles_start_where_the_clock_has_them() {
        for region in [ConsoleRegion::Ntsc, ConsoleRegion::Pal, ConsoleRegion::Dendy] {
            let mut clock = Clock::new(region.params().cpu_divider);
            for cycle in [0, 1, 29_780, 1 << 28, 1 << 40] {
                clock.cpu_cycles = cycle;
                let start = clock.master();
                assert_eq!(clock.cycle_at_or_after(start), cycle, "{region:?}");
                for t in start + 1..=start + clock.cpu_divider {
                    assert_eq!(clock.cycle_at_or_after(t), cycle + 1, "{region:?}: {t}");
                }
            }
        }
    }
}
