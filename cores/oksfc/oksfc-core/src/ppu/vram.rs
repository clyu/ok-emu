//! Video memory, with the rows of its tiles of 4 and 8 bits per dot decoded as each word is
//! written.
//!
//! A row of a tile is 8 dots in 2, 4 or 8 bit planes, a pair of them in each of 1, 2 or 4
//! words 8 words apart ([`plane_pair`]). BGs and sprites draw a row a byte a dot, which put
//! together from the planes at each sliver of a line takes two lookups of a table for each
//! word. VRAM changes only in vblank and forced blank, while the same rows are drawn on many
//! lines and frames, so [`Vram::set`] puts the word into the rows it is part of as it is
//! written, and a sliver of 4 or 8 bits is one load: games ran 0.1-4.9% faster, 1.5-3.3% in
//! play for those of the SA-1. A tile of 4 bits is 64 bytes, one cache line, decoded (32 in
//! VRAM), one of 8 bits 64 as in VRAM. Tiles of 2 bits are put together from their one word as
//! they are drawn: decoded too, in 256 KiB, they made no game measurably faster.

use std::ops::Deref;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::savestate::words;

/// Words of video memory.
pub const WORDS: usize = 0x8000;

/// 32K words of video memory, which read as an array of them, and the rows of its tiles of 4
/// and 8 bits as a line draws them: the 8 dots of each a byte a dot from the left, the first
/// in the low byte. Words are written with [`Vram::set`]. The rows are not part of the PPU's
/// state, which the words are: they are made again from them as a state loads.
#[derive(Clone)]
pub struct Vram {
    words: Box<[u16; WORDS]>,
    /// The 8 rows of each of the 2K tiles of 4 bits, by tile ([`row4`]).
    rows4: Box<[u64; WORDS / 2]>,
    /// Of the 1K tiles of 8 bits ([`row8`]).
    rows8: Box<[u64; WORDS / 4]>,
}

/// The row of a tile of 4 bits in [`Vram::rows4`] that word `a` is part of: the tile's 16
/// words hold its rows' first plane pairs in the first 8, the second ones in the next 8.
#[inline]
fn row4(a: usize) -> usize {
    a >> 1 & 0x3FF8 | a & 7
}

/// The row of a tile of 8 bits in [`Vram::rows8`] that word `a` is part of: the tile's 32 words
/// hold its rows' 4 plane pairs, 8 words for each.
#[inline]
fn row8(a: usize) -> usize {
    a >> 2 & 0x1FF8 | a & 7
}

/// Bits 0-1 of each byte: a plane pair's place in a row of a tile.
const PAIR: u64 = 0x0303_0303_0303_0303;

fn zeroed<const N: usize>() -> Box<[u64; N]> {
    vec![0; N].into_boxed_slice().try_into().expect("N words")
}

impl Vram {
    /// All 0.
    pub fn new() -> Vram {
        // The rows of words of 0 are 0.
        Vram { words: Box::new([0; WORDS]), rows4: zeroed(), rows8: zeroed() }
    }

    fn from_words(words: &[u16; WORDS]) -> Vram {
        let mut vram = Vram::new();
        for (a, &w) in words.iter().enumerate() {
            vram.set(a, w);
        }
        vram
    }

    /// Write word `a`, below 32K.
    #[inline]
    pub fn set(&mut self, a: usize, w: u16) {
        self.words[a] = w;
        let dots = plane_pair(w);
        let place = |row: &mut u64, pair: usize| {
            let shift = 2 * pair;
            *row = *row & !(PAIR << shift) | dots << shift;
        };
        place(&mut self.rows4[row4(a)], a >> 3 & 1);
        place(&mut self.rows8[row8(a)], a >> 3 & 3);
    }

    /// The 8 dots, a byte each from the left, of a row of a tile of `bpp` bits (2, 4 or 8)
    /// whose first word is at `a`, of which bits 0-14 count.
    #[inline]
    pub fn sliver(&self, a: u16, bpp: u16) -> u64 {
        let a = usize::from(a & 0x7FFF);
        match bpp {
            2 => plane_pair(self.words[a]),
            4 => self.rows4[row4(a)],
            _ => self.rows8[row8(a)],
        }
    }
}

impl Default for Vram {
    fn default() -> Self {
        Vram::new()
    }
}

impl Deref for Vram {
    type Target = [u16; WORDS];

    fn deref(&self) -> &[u16; WORDS] {
        &self.words
    }
}

impl PartialEq for Vram {
    fn eq(&self, other: &Self) -> bool {
        self.words == other.words
    }
}

impl Eq for Vram {}

impl std::fmt::Debug for Vram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.words.fmt(f)
    }
}

impl Serialize for Vram {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        words::serialize(&self.words, s)
    }
}

impl<'de> Deserialize<'de> for Vram {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let words: Box<[u16; WORDS]> = words::deserialize(d)?;
        Ok(Vram::from_words(&words))
    }
}

/// A byte of a bit plane spread over the 8 dots of a sliver, a dot a byte from the left:
/// byte i of `SPREAD[b]` is bit 7 - i of `b`.
const SPREAD: [u64; 256] = {
    let mut t = [0; 256];
    let mut b = 0;
    while b < 256 {
        let mut i = 0;
        while i < 8 {
            t[b] |= (b as u64 >> (7 - i) & 1) << (8 * i);
            i += 1;
        }
        b += 1;
    }
    t
};

/// The 8 dots of a word of two bit planes, a dot a byte from the left: bit 0 of each from
/// the low byte, bit 1 from the high byte.
#[inline]
fn plane_pair(w: u16) -> u64 {
    SPREAD[usize::from(w as u8)] | SPREAD[usize::from(w >> 8)] << 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plane_pair_gives_each_dot_its_bits_of_both_planes() {
        for w in 0..=u16::MAX {
            let [lo, hi] = w.to_le_bytes();
            let dots = plane_pair(w).to_le_bytes();
            for (i, &d) in dots.iter().enumerate() {
                let bit = 7 - i;
                assert_eq!(d, (lo >> bit & 1) | (hi >> bit & 1) << 1, "word {w:04X}, dot {i}");
            }
        }
    }

    /// Each row as its words give it, a pair of planes from each.
    fn sliver_of_words(vram: &Vram, a: u16, bpp: u16) -> u64 {
        (0..bpp / 2).fold(0, |row, pair| row | plane_pair(vram[usize::from(a + 8 * pair)]) << (2 * pair))
    }

    #[test]
    fn rows_follow_their_words() {
        let mut vram = Vram::new();
        // Words that differ from each other, written twice over, the second time over the
        // first's.
        let mut x = 0x1234_5678u32;
        for _ in 0..2 {
            for a in 0..WORDS {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                vram.set(a, x as u16);
            }
            for bpp in [2u16, 4, 8] {
                let tile_words = 4 * bpp;
                for tile in 0..WORDS as u16 / tile_words {
                    for row in 0..8 {
                        let a = tile * tile_words + row;
                        assert_eq!(vram.sliver(a, bpp), sliver_of_words(&vram, a, bpp), "{bpp} bits, word {a:04X}");
                    }
                }
            }
        }
        assert_eq!(Vram::from_words(&vram.words).rows4, vram.rows4);
        assert_eq!(Vram::from_words(&vram.words).rows8, vram.rows8);
    }
}
