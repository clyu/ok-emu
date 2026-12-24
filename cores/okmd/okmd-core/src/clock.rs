//! The clocks: all of the console's chips run at divisions of one.

use crate::vdp::timing::LINE;

/// Hz of the master clock with 60 frames a second,
pub const NTSC_CLOCK: u64 = 53_693_175;
/// and with 50.
pub const PAL_CLOCK: u64 = 53_203_424;

/// Master clocks of a 68000 cycle,
pub const CPU_DIVIDER: u64 = 7;
/// and of a Z80 cycle.
pub const Z80_DIVIDER: u64 = 15;

/// Frames a second.
pub fn frame_rate(pal: bool) -> f64 {
    let (clock, lines) = if pal { (PAL_CLOCK, 313) } else { (NTSC_CLOCK, 262) };
    clock as f64 / (LINE * lines) as f64
}
