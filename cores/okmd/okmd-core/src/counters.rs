//! Counts of the VDP's work, for finding where the time of emulation goes: `ok-emu bench`
//! reports them per frame. Emulation never reads them, and power cycles and state loads leave
//! them as they are.
//!
//! Only builds with the `counters` feature or debug assertions keep them ([`ENABLED`]);
//! elsewhere they stay 0.

/// Whether this build keeps the counters.
pub const ENABLED: bool = cfg!(any(feature = "counters", debug_assertions));

/// What the VDP did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VdpCounters {
    /// Lines drawn.
    pub lines: u64,
    /// Parts of lines drawn, up to where something changed that shows.
    pub line_parts: u64,
    /// Of both, those with the display switched off.
    pub blank_draws: u64,
    /// Pairs of cells fetched, of either plane or of the window.
    pub cell_pairs: u64,
    /// Sprites on the lines, each as often as it is on one.
    pub sprites: u64,
    /// Words that DMA took from the 68000's memory.
    pub dma_words: u64,
}

impl VdpCounters {
    /// Each counter with its name.
    pub fn fields(&self) -> [(&'static str, u64); 6] {
        [
            ("lines", self.lines),
            ("line_parts", self.line_parts),
            ("blank_draws", self.blank_draws),
            ("cell_pairs", self.cell_pairs),
            ("sprites", self.sprites),
            ("dma_words", self.dma_words),
        ]
    }

    /// What was counted after `earlier`.
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            lines: self.lines - earlier.lines,
            line_parts: self.line_parts - earlier.line_parts,
            blank_draws: self.blank_draws - earlier.blank_draws,
            cell_pairs: self.cell_pairs - earlier.cell_pairs,
            sprites: self.sprites - earlier.sprites,
            dma_words: self.dma_words - earlier.dma_words,
        }
    }
}
