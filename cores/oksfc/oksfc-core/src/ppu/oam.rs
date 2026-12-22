//! The sprites' memory, with the lines of the picture that it places each sprite on.
//!
//! Each line draws the first 32 sprites on it. Looking at each of the 128 for each line made
//! games about 6% slower than looking the line up in [`SpriteLines`], which are worked out
//! when OAM has changed since, usually once a frame at most. [`Oam::set`] marks them so:
//! comparing OAM for each line with what they were worked out from took games 0.3-0.8% more
//! cycles.

use std::ops::Deref;

use serde::{Deserialize, Serialize};

use super::HEIGHT;
use super::render::OBJ_SIZES;
use crate::savestate::bytes;

/// Bytes of OAM, and of its low table.
pub const BYTES: usize = 0x220;
const LOW: usize = 0x200;

/// 544 bytes, which read as an array of them: 128 sprites of 4 bytes, then 2 bits more of each.
/// Bytes are written with [`Oam::set`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Oam {
    #[serde(with = "bytes")]
    bytes: Box<[u8; BYTES]>,
    #[serde(skip)]
    lines: Box<SpriteLines>,
}

/// The sprites on each line, as OAM and the sprite sizes place them. Not part of the PPU's
/// state, which OAM and the registers are: PPUs in the same state are equal whatever they have
/// worked out.
#[derive(Debug, Clone)]
struct SpriteLines {
    /// The sizes (OBSEL bits 5-7) with OBJ interlace (bit 3) that `lines` was made for, or
    /// `STALE` if OAM has changed since.
    form: u8,
    /// By line, a bit for each sprite on it.
    lines: [u128; HEIGHT],
}

/// No form of sprites.
const STALE: u8 = 0xFF;

impl Default for SpriteLines {
    fn default() -> Self {
        Self { form: STALE, lines: [0; HEIGHT] }
    }
}

impl PartialEq for SpriteLines {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SpriteLines {}

impl Oam {
    /// All 0.
    pub fn new() -> Oam {
        Oam { bytes: Box::new([0; BYTES]), lines: Box::default() }
    }

    /// Write byte `a`, below 544.
    #[inline]
    pub fn set(&mut self, a: usize, v: u8) {
        // Games copy all of OAM each frame, whether their sprites moved or not.
        if self.bytes[a] != v {
            self.bytes[a] = v;
            self.lines.form = STALE;
        }
    }

    /// Sprite `s`'s 4 bytes in the low table.
    pub(super) fn entry(&self, s: usize) -> [u8; 4] {
        let o = &self.bytes[s * 4..s * 4 + 4];
        [o[0], o[1], o[2], o[3]]
    }

    /// Sprite `s`'s X (9 bits), Y and size, of the small and the large one in `sizes`.
    pub(super) fn place(&self, s: usize, sizes: [(u16, u16); 2]) -> (u16, u16, (u16, u16)) {
        let [x, y, ..] = self.entry(s);
        let high = self.bytes[LOW + s / 4] >> (2 * (s % 4));
        (u16::from(x) | u16::from(high & 1) << 8, u16::from(y), sizes[usize::from(high >> 1 & 1)])
    }

    /// Whether the sprites' lines are worked out for OAM as it is and sprites of `form`: their
    /// sizes (OBSEL bits 5-7), with OBJ interlace in bit 3.
    #[inline]
    pub(super) fn laid_out(&self, form: u8) -> bool {
        self.lines.form == form
    }

    /// Work the sprites' lines out for sprites of `form` ([`Oam::laid_out`]).
    pub(super) fn lay_out(&mut self, form: u8) {
        let sizes = OBJ_SIZES[usize::from(form & 7)];
        let obj_interlace = form & 8 != 0;
        let mut lines = [0; HEIGHT];
        for s in 0..128 {
            let (x, y, (w, h)) = self.place(s, sizes);
            // Entirely off the left of the screen, but for X = -256, which counts.
            if x > 256 && x + w - 1 < 512 {
                continue;
            }
            // Sprites show a line below their Y, line 0 after line 255.
            for dy in 0..h >> u8::from(obj_interlace) {
                if let Some(line) = lines.get_mut(usize::from((y + 1 + dy) & 0xFF)) {
                    *line |= 1 << s;
                }
            }
        }
        *self.lines = SpriteLines { form, lines };
    }

    /// The sprites on line `v`, a bit each, as last worked out.
    #[inline]
    pub(super) fn on_line(&self, v: u16) -> u128 {
        self.lines.lines[usize::from(v)]
    }
}

impl Default for Oam {
    fn default() -> Self {
        Oam::new()
    }
}

impl Deref for Oam {
    type Target = [u8; BYTES];

    fn deref(&self) -> &[u8; BYTES] {
        &self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_that_changes_oam_makes_the_lines_stale() {
        let mut oam = Oam::new();
        assert!(!oam.laid_out(0));
        oam.lay_out(0);
        assert!(oam.laid_out(0) && !oam.laid_out(1));
        assert_eq!([0, 1, 8, 9].map(|v| oam.on_line(v)), [0, u128::MAX, u128::MAX, 0], "8×8 at Y 0");
        // Sprite 5 at Y 40, then made 16×16, then moved off the left of the screen.
        let bit = 1 << 5;
        for (a, v, want) in [
            (5 * 4 + 1, 40, [0, bit, bit, 0, 0]),
            (LOW + 1, 0b10 << 2, [0, bit, bit, bit, 0]),
            (LOW + 1, 0b11 << 2, [0, bit, bit, bit, 0]),
            (5 * 4, 1, [0, 0, 0, 0, 0]),
        ] {
            oam.set(a, v);
            assert!(!oam.laid_out(0), "byte {a:03X} made {v:02X}");
            oam.lay_out(0);
            assert_eq!([40, 41, 48, 56, 57].map(|v| oam.on_line(v) & bit), want, "byte {a:03X} made {v:02X}");
            oam.set(a, v);
            assert!(oam.laid_out(0), "written as it was");
        }
    }

    #[test]
    fn a_loaded_state_s_lines_are_not_worked_out() {
        let mut oam = Oam::new();
        for a in 0..BYTES {
            oam.set(a, a as u8);
        }
        oam.lay_out(0);
        let loaded: Oam = postcard::from_bytes(&postcard::to_allocvec(&oam).unwrap()).unwrap();
        assert_eq!(loaded, oam);
        assert!(!loaded.laid_out(0));
    }
}
