//! The palettes' memory, with its colours as the dots of BGs take them made as each is written.
//!
//! BGs look their dots' colours up in tables made from CGRAM: [`SplitPalettes`] for tiles of 2
//! and 4 bits, one of all 256 colours for tiles of 8. A game draws 300 to 600 lines of BGs a
//! frame and writes far fewer colours, so [`Cgram::set`] puts each into the tables it is part
//! of, and a line takes them as they are. Comparing CGRAM for each line of tiles of 2 or 4 bits
//! with what the tables were made from, and making the table of each line of tiles of 8, took
//! games 1.4-2.3% more cycles.

use std::ops::Deref;

use serde::{Deserialize, Deserializer, Serialize};

use super::render::{SplitPalettes, opaque};
use crate::savestate::words;

/// Colours of CGRAM.
pub const COLOURS: usize = 256;

/// 256 colours, BGR555, which read as an array of them, and the tables that BGs take them from.
/// Colours are written with [`Cgram::set`]. The tables are not part of the PPU's state, which
/// the colours are: they are made again from them as a state loads.
#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct Cgram {
    #[serde(with = "words")]
    colours: Box<[u16; COLOURS]>,
    #[serde(skip)]
    tables: Box<Tables>,
}

#[derive(Clone)]
struct Tables {
    /// For BGs of 8-bit tiles, by the dot's colour: the colour as their dots take it
    /// ([`opaque`]), 0 for colour 0, which is transparent.
    of_8_bits: [u32; COLOURS],
    /// For BGs of 2-bit tiles, from colours 0, 32, 64 and 96 on, 8 palettes of 4 each.
    of_2_bits: [SplitPalettes; 4],
    /// For BGs of 4-bit tiles, 8 palettes of 16.
    of_4_bits: SplitPalettes,
}

impl Cgram {
    /// All 0, black.
    pub fn new() -> Cgram {
        Cgram::from_colours(&[0; COLOURS])
    }

    fn from_colours(colours: &[u16; COLOURS]) -> Cgram {
        let tables = Tables {
            of_8_bits: [0; COLOURS],
            of_2_bits: [SplitPalettes::TRANSPARENT; 4],
            of_4_bits: SplitPalettes::TRANSPARENT,
        };
        let mut cgram = Cgram { colours: Box::new([0; COLOURS]), tables: Box::new(tables) };
        for (i, &c) in colours.iter().enumerate() {
            cgram.set(i, c);
        }
        cgram
    }

    /// Write colour `i`, below 256.
    pub fn set(&mut self, i: usize, c: u16) {
        self.colours[i] = c;
        let dot = opaque(c);
        let t = &mut *self.tables;
        // The first colour of each palette stays transparent.
        if i != 0 {
            t.of_8_bits[i] = dot;
        }
        let ((pal16, c16), (pal4, c4)) = ((i / 16, i % 16), (i / 4, i % 4));
        if pal16 < 8 && c16 != 0 {
            t.of_4_bits.set(pal16, c16, dot);
        }
        if pal4 < 32 && c4 != 0 {
            t.of_2_bits[pal4 / 8].set(pal4 % 8, c4, dot);
        }
    }

    /// The palettes of a BG of 2-bit tiles whose first colour is `first`: 0, 32, 64 or 96.
    pub(super) fn of_2_bits(&self, first: u16) -> &SplitPalettes {
        &self.tables.of_2_bits[usize::from(first / 32)]
    }

    /// The palettes of a BG of 4-bit tiles.
    pub(super) fn of_4_bits(&self) -> &SplitPalettes {
        &self.tables.of_4_bits
    }

    /// The colours of a BG of 8-bit tiles.
    pub(super) fn of_8_bits(&self) -> &[u32; COLOURS] {
        &self.tables.of_8_bits
    }
}

impl Default for Cgram {
    fn default() -> Self {
        Cgram::new()
    }
}

impl Deref for Cgram {
    type Target = [u16; COLOURS];

    fn deref(&self) -> &[u16; COLOURS] {
        &self.colours
    }
}

impl PartialEq for Cgram {
    fn eq(&self, other: &Self) -> bool {
        self.colours == other.colours
    }
}

impl Eq for Cgram {}

impl std::fmt::Debug for Cgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.colours.fmt(f)
    }
}

impl<'de> Deserialize<'de> for Cgram {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let colours: Box<[u16; COLOURS]> = words::deserialize(d)?;
        Ok(Cgram::from_colours(&colours))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each table's colours are those of CGRAM where its palettes are, 0 for the first of each.
    fn check(cgram: &Cgram) {
        let want = |first: usize, colours: usize, pal: usize, c: usize| {
            if c == 0 { 0 } else { opaque(cgram[first + pal * colours + c]) }
        };
        for c in 0..256 {
            assert_eq!(cgram.of_8_bits()[c], want(0, 256, 0, c), "8 bits, colour {c}");
        }
        for pal in 0..8 {
            for c in 0..16 {
                assert_eq!(cgram.of_4_bits().look_up(pal, c as u8), want(0, 16, pal, c), "4 bits, {pal}, {c}");
            }
            for (first, c) in [0, 32, 64, 96].into_iter().flat_map(|first| (0..4).map(move |c| (first, c))) {
                let got = cgram.of_2_bits(first as u16).look_up(pal, c as u8);
                assert_eq!(got, want(first, 4, pal, c), "2 bits from {first}, {pal}, {c}");
            }
        }
    }

    #[test]
    fn tables_follow_the_colours() {
        let mut cgram = Cgram::new();
        check(&cgram);
        // Colours that differ from each other, the second time written over the first's.
        for factor in [0x9E37u16, 0x6A95] {
            for i in 0..COLOURS {
                cgram.set(i, (i as u16 + 1).wrapping_mul(factor) & 0x7FFF);
            }
            check(&cgram);
        }
    }

    #[test]
    fn a_loaded_state_s_tables_are_of_its_colours() {
        let mut cgram = Cgram::new();
        for i in 0..COLOURS {
            cgram.set(i, 0x7FFF - i as u16);
        }
        let loaded: Cgram = postcard::from_bytes(&postcard::to_allocvec(&cgram).unwrap()).unwrap();
        assert_eq!(loaded, cgram);
        check(&loaded);
    }
}
