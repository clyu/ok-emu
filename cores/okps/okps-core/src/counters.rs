//! Counts of the GPU's work, for finding where the time of emulation goes: `ok-emu bench`
//! reports them per frame. Emulation never reads them, and power cycles and state loads leave
//! them as they are.

/// What the GPU drew.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuCounters {
    /// Triangles, two of them for a quadrilateral.
    pub polygons: u64,
    pub rectangles: u64,
    pub lines: u64,
    /// Dots drawn or filled.
    pub dots: u64,
}

impl GpuCounters {
    /// What was counted after `earlier`.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            polygons: self.polygons - earlier.polygons,
            rectangles: self.rectangles - earlier.rectangles,
            lines: self.lines - earlier.lines,
            dots: self.dots - earlier.dots,
        }
    }
}
