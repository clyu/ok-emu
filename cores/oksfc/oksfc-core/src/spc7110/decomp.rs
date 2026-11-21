//! The SPC7110's decompression unit.
//!
//! A stream is a run of binary decisions under an adaptive arithmetic code. Each decision has
//! a model, which holds a rung of the probability ladder ([`LADDER`]) and which value is the
//! likely one; a stream starts with all of them at rung 0 and likely 0.
//!
//! - 1 bit a pixel: a row is a byte of two nibbles, each read down a binary tree of models of
//!   its own and XORed with the same nibble two bytes earlier. The games keep tilemaps in
//!   this mode, whose 16-bit entries that suits, as well as pictures of a byte a pixel.
//! - 2 and 4 bits a pixel: a pixel is read as its rank in a list of the colours that puts the
//!   neighbouring pixels first and the others most recently seen first, so that a picture of
//!   few colours is mostly rank 0. How alike the neighbours are selects the models.
//!
//! Reference: fullsnes, "SNES Cart SPC7110 Decompression Algorithm", and the example it gives
//! of each mode in "SNES Cart SPC7110 Notes", which the tests decode. Its pseudocode takes
//! `top-1` from the code after an unlikely decision; its three examples, and the streams in
//! the three games' ROMs, decode only with `top+1`, the start of the unlikely part of the
//! interval.

use serde::{Deserialize, Serialize};

/// For each rung: the width of the unlikely part of the interval, and the rungs that follow
/// an unlikely and a likely decision.
#[rustfmt::skip]
const LADDER: [(u8, u8, u8); 53] = [
    (90,  1,  1), (37,  6,  2), (17,  8,  3), ( 8, 10,  4), ( 3, 12,  5), ( 1, 15,  5),
    (90,  7,  7), (63, 19,  8), (44, 21,  9), (32, 22, 10), (23, 23, 11), (17, 25, 12),
    (12, 26, 13), ( 9, 28, 14), ( 7, 29, 15), ( 5, 31, 16), ( 4, 32, 17), ( 3, 34, 18),
    ( 2, 35,  5), (90, 20, 20), (72, 39, 21), (58, 40, 22), (46, 42, 23), (38, 44, 24),
    (31, 45, 25), (25, 46, 26), (21, 25, 27), (17, 26, 28), (14, 26, 29), (11, 27, 30),
    ( 9, 28, 31), ( 8, 29, 32), ( 7, 30, 33), ( 5, 31, 34), ( 4, 33, 35), ( 4, 33, 36),
    ( 3, 34, 37), ( 2, 35, 38), ( 2, 36,  5), (88, 39, 40), (77, 47, 41), (67, 48, 42),
    (59, 49, 43), (52, 50, 44), (46, 51, 45), (41, 44, 46), (37, 45, 24), (86, 47, 48),
    (79, 47, 49), (71, 48, 50), (65, 49, 51), (60, 50, 52), (55, 51, 43),
];

/// An unlikely decision whose part of the interval is wider than this makes its value the
/// likely one from then on.
const SWAP_ABOVE: u8 = 80;

/// The interval is doubled until its top is at least this.
const MIN_TOP: u8 = 127;

/// What the decoder has learned about one kind of decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Model {
    rung: u8,
    likely: bool,
}

/// The arithmetic decoder over the compressed bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Arithmetic {
    /// The next byte to load.
    next: u32,
    /// The code: its high byte is compared with the interval, its low byte holds the bits
    /// still to come in.
    code: u16,
    /// The interval is 0 to `top`, both included.
    top: u8,
    /// Bits left in the code's low byte.
    loaded: u8,
}

impl Default for Arithmetic {
    fn default() -> Self {
        Self { next: 0, code: 0, top: 0xFF, loaded: 0 }
    }
}

impl Arithmetic {
    fn new(source: u32, byte: &mut impl FnMut(u32) -> u8) -> Self {
        let first = byte(source);
        Self { next: source.wrapping_add(1) & 0xFF_FFFF, code: u16::from(first) << 8, ..Self::default() }
    }

    /// One decision under `model`, which it updates. The likely value owns the low part of
    /// the interval.
    fn decide(&mut self, model: &mut Model, byte: &mut impl FnMut(u32) -> u8) -> bool {
        let (width, after_unlikely, after_likely) = LADDER[usize::from(model.rung)];
        let split = self.top - width;
        let value = if (self.code >> 8) as u8 > split {
            self.code -= (u16::from(split) + 1) << 8;
            self.top = width - 1;
            let value = !model.likely;
            if width > SWAP_ABOVE {
                model.likely = value;
            }
            model.rung = after_unlikely;
            value
        } else {
            self.top = split;
            if split < MIN_TOP {
                model.rung = after_likely;
            }
            model.likely
        };
        while self.top < MIN_TOP {
            if self.loaded == 0 {
                self.code |= u16::from(byte(self.next));
                self.next = self.next.wrapping_add(1) & 0xFF_FFFF;
                self.loaded = 8;
            }
            self.top = self.top << 1 | 1;
            self.code <<= 1;
            self.loaded -= 1;
        }
        value
    }
}

/// How the three neighbours compare, 0 (all alike) to 4 (all different).
fn likeness(near: u8, above: u8, corner: u8) -> usize {
    if near == above {
        usize::from(above != corner)
    } else if above == corner {
        2
    } else if near == corner {
        3
    } else {
        4
    }
}

/// Move the colour `value` to the front of `list`, the ones before it going back one place.
fn to_front(list: &mut [u8; 16], value: u8) {
    if let Some(at) = list.iter().position(|&v| v == value) {
        list[..=at].rotate_right(1);
    }
}

/// The decoder, between two rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decoder {
    /// Bits a pixel: 1, 2 or 4.
    bpp: u8,
    arithmetic: Arithmetic,
    models: [Model; 32],
    /// The colours, most recently seen as the near neighbour first.
    recent: [u8; 16],
    /// What was decoded, the newest in the lowest bits: nibbles at 1 bit a pixel, else pixels.
    /// It holds a row and the pixel before it, the corner neighbour of the next one.
    history: u64,
}

const COLOURS: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

impl Default for Decoder {
    fn default() -> Self {
        Self { bpp: 1, arithmetic: Arithmetic::default(), models: [Model::default(); 32], recent: COLOURS, history: 0 }
    }
}

impl Decoder {
    /// A decoder of `1 << mode` bits a pixel at `source` of the data ROM, which `byte` reads.
    pub fn new(mode: u8, source: u32, mut byte: impl FnMut(u32) -> u8) -> Self {
        Self { bpp: 1 << mode, arithmetic: Arithmetic::new(source, &mut byte), ..Self::default() }
    }

    /// Bits a pixel.
    pub fn bpp(&self) -> u8 {
        self.bpp
    }

    /// The last row: 1 bit a pixel in the low byte; 2 bits in the low two bytes, a plane
    /// each; 4 bits in the four bytes, a plane each.
    ///
    /// The first plane holds the highest bit of each pixel, and the leftmost pixel is bit 7.
    pub fn row(&self) -> u32 {
        if self.bpp == 1 {
            return u32::from(self.history as u8);
        }
        let width = u32::from(self.bpp);
        (0..width).fold(0, |row, plane| {
            let bits = (0..8).fold(0, |bits, pixel| bits << 1 | self.history >> (width * (8 - pixel) - 1 - plane) & 1);
            row | (bits as u32) << (8 * plane)
        })
    }

    /// Decode the next row of 8 pixels.
    pub fn decode_row(&mut self, mut byte: impl FnMut(u32) -> u8) {
        match self.bpp {
            1 => {
                self.decode_nibble(0, &mut byte);
                self.decode_nibble(15, &mut byte);
            }
            _ => {
                for _ in 0..8 {
                    self.decode_pixel(&mut byte);
                }
            }
        }
    }

    /// One decision under model `index`, as 0 or 1.
    fn bit(&mut self, index: usize, byte: &mut impl FnMut(u32) -> u8) -> usize {
        usize::from(self.arithmetic.decide(&mut self.models[index], byte))
    }

    /// Half of a row at 1 bit a pixel: its four bits go down a tree of 15 models from `tree`,
    /// in which the children of node `n` are `2n + 1` and `2n + 2`.
    fn decode_nibble(&mut self, tree: usize, byte: &mut impl FnMut(u32) -> u8) {
        let mut node = 0;
        for _ in 0..4 {
            node = 2 * node + 1 + self.bit(tree + node, byte);
        }
        // The leaves are 15 to 30, in the order of the values.
        let nibble = (node - 15) as u64;
        self.history = self.history << 4 | (self.history >> 12 ^ nibble) & 0xF;
    }

    /// One pixel at 2 or 4 bits. Its neighbours are the pixel above it, the one left of that
    /// (the corner), and a near one: the previous pixel at 4 bits, and at 2 bits the one
    /// before the previous, as fullsnes has it and as its example and the games' streams of
    /// that mode require.
    fn decode_pixel(&mut self, byte: &mut impl FnMut(u32) -> u8) {
        let width = u32::from(self.bpp);
        let colour = |shift: u32| (self.history >> shift) as u8 & ((1 << width) - 1);
        let near = colour(if width == 2 { 2 } else { 0 });
        let (above, corner) = (colour(7 * width), colour(8 * width));
        let alike = likeness(near, above, corner);

        let rank = if width == 2 { self.rank_of_4(alike, byte) } else { self.rank_of_16(alike, byte) };

        to_front(&mut self.recent, near);
        let mut order = self.recent;
        to_front(&mut order, corner);
        to_front(&mut order, above);
        to_front(&mut order, near);
        self.history = self.history << width | u64::from(order[rank]);
    }

    /// A rank of 2 bits: the first decision's model depends on the likeness alone, the
    /// second's on it and the first decision.
    fn rank_of_4(&mut self, alike: usize, byte: &mut impl FnMut(u32) -> u8) -> usize {
        let high = self.bit(alike, byte);
        high << 1 | self.bit(5 + 2 * alike + high, byte)
    }

    /// A rank of 4 bits, whose first two decisions tell how far down the list it is. The
    /// likeness selects the third decision's model for ranks below 8, and the fourth's too
    /// for ranks below 4.
    fn rank_of_16(&mut self, alike: usize, byte: &mut impl FnMut(u32) -> u8) -> usize {
        let b3 = self.bit(0, byte);
        let b2 = self.bit(1 + b3, byte);
        let (third, fourth) = match (b3, b2) {
            (0, 0) => (3 + alike, 15 + 2 * alike),
            (0, _) => (8 + alike, 25),
            (_, _) => (13 + b2, 27 + 2 * b2),
        };
        let b1 = self.bit(third, byte);
        let b0 = self.bit(fourth + b1, byte);
        b3 << 3 | b2 << 2 | b1 << 1 | b0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the three examples of fullsnes compress.
    const PLAIN: &[u8; 64] = b"Test123.ABCDABCDAAAAAAAAaaaabbbbccccdddd7654321076543210.Test123";

    const MODE_0: &[u8] = &[
        0x68, 0x91, 0x36, 0x15, 0xF8, 0xBF, 0x42, 0x35, 0x2F, 0x67, 0x3D, 0xB7, 0xAA, 0x05, 0xB4, 0xF7, 0x70, 0x7A,
        0x26, 0x20, 0xEA, 0x58, 0x2C, 0x09, 0x61, 0x00, 0xC5, 0x00, 0x8C, 0x6F, 0xFF, 0xD1, 0x42, 0x9D, 0xEE, 0x7F,
        0x72, 0x87, 0xDF, 0xD6, 0x5F, 0x92, 0x65, 0x00, 0x00,
    ];
    const MODE_1: &[u8] = &[
        0x4B, 0xF6, 0x80, 0x1E, 0x3A, 0x4C, 0x42, 0x6C, 0xDA, 0x16, 0x0F, 0xC6, 0x44, 0xED, 0x64, 0x10, 0x77, 0xAF,
        0x50, 0x00, 0x05, 0xC0, 0x01, 0x27, 0x22, 0xB0, 0x83, 0x51, 0x05, 0x32, 0x4A, 0x1E, 0x74, 0x93, 0x08, 0x76,
        0x07, 0xE5, 0x32, 0x12, 0xB4, 0x99, 0x9E, 0x55, 0xA3, 0xF8, 0x00,
    ];
    const MODE_2: &[u8] = &[
        0x13, 0xB3, 0x27, 0xA6, 0xF4, 0x5C, 0xD8, 0xED, 0x6C, 0x6D, 0xF8, 0x76, 0x80, 0xA7, 0x87, 0x20, 0x39, 0x4B,
        0x37, 0x1A, 0xCC, 0x3F, 0xE4, 0x3D, 0xBE, 0x65, 0x2D, 0x89, 0x7E, 0x0B, 0x0A, 0xD3, 0x46, 0xD5, 0x0C, 0x1F,
        0xD3, 0x81, 0xF3, 0xAD, 0xDD, 0xE8, 0x5C, 0xC0, 0xBD, 0x62, 0xAA, 0xCB, 0xF8, 0xB5, 0x38, 0x00,
    ];

    /// A byte of `data` placed at `base`, zero past its end.
    fn reader(data: &[u8], base: u32) -> impl FnMut(u32) -> u8 + '_ {
        move |a| data.get(a.wrapping_sub(base) as usize).copied().unwrap_or(0)
    }

    /// The bytes that `mode` gives, in the order in which the chip's port hands them out.
    fn unpack(mode: u8, data: &[u8]) -> Vec<u8> {
        let mut decoder = Decoder::new(mode, 0x1234, reader(data, 0x1234));
        let rows = 64 >> mode;
        let mut planes = Vec::new();
        for _ in 0..rows {
            decoder.decode_row(reader(data, 0x1234));
            planes.push(decoder.row().to_le_bytes());
        }
        match mode {
            0 => planes.iter().map(|p| p[0]).collect(),
            1 => planes.iter().flat_map(|p| [p[0], p[1]]).collect(),
            _ => planes
                .chunks(8)
                .flat_map(|tile| {
                    let low = tile.iter().flat_map(|p| [p[0], p[1]]);
                    low.chain(tile.iter().flat_map(|p| [p[2], p[3]])).collect::<Vec<_>>()
                })
                .collect(),
        }
    }

    #[test]
    fn decodes_the_example_of_1_bit() {
        assert_eq!(unpack(0, MODE_0), PLAIN);
    }

    #[test]
    fn decodes_the_example_of_2_bits() {
        assert_eq!(unpack(1, MODE_1), PLAIN);
    }

    #[test]
    fn decodes_the_example_of_4_bits() {
        assert_eq!(unpack(2, MODE_2), PLAIN);
    }

    #[test]
    fn says_its_depth() {
        for (mode, bpp) in [(0, 1), (1, 2), (2, 4)] {
            assert_eq!(Decoder::new(mode, 0, |_| 0).bpp(), bpp);
        }
        assert_eq!(Decoder::default().bpp(), 1);
        assert_eq!(Decoder::default().row(), 0);
        Decoder::default().decode_row(|_| 0);
    }

    #[test]
    fn a_copy_goes_on_alike() {
        let mut decoder = Decoder::new(2, 0, reader(MODE_2, 0));
        for _ in 0..5 {
            decoder.decode_row(reader(MODE_2, 0));
        }
        let mut copy = decoder.clone();
        assert_eq!(copy, decoder);
        for _ in 0..5 {
            decoder.decode_row(reader(MODE_2, 0));
            copy.decode_row(reader(MODE_2, 0));
            assert_eq!(copy.row(), decoder.row());
        }
    }

    #[test]
    fn a_saved_decoder_goes_on_alike() {
        let mut decoder = Decoder::new(1, 0, reader(MODE_1, 0));
        for _ in 0..7 {
            decoder.decode_row(reader(MODE_1, 0));
        }
        let saved = postcard::to_extend(&decoder, Vec::new()).unwrap();
        let mut loaded: Decoder = postcard::from_bytes(&saved).unwrap();
        assert_eq!(loaded, decoder);
        for _ in 7..32 {
            decoder.decode_row(reader(MODE_1, 0));
            loaded.decode_row(reader(MODE_1, 0));
            assert_eq!(loaded.row(), decoder.row());
        }
    }

    #[test]
    fn the_source_address_wraps_at_24_bits() {
        let mut read = Vec::new();
        let mut decoder = Decoder::new(0, 0xFF_FFFF, |a| {
            read.push(a);
            0x5A
        });
        for _ in 0..8 {
            decoder.decode_row(|a| {
                read.push(a);
                0x5A
            });
        }
        assert_eq!(read[..2], [0xFF_FFFF, 0]);
    }

    #[test]
    fn the_ladder_stays_on_itself() {
        for &(width, after_unlikely, after_likely) in &LADDER {
            assert!((1..=90).contains(&width));
            assert!(usize::from(after_unlikely) < LADDER.len());
            assert!(usize::from(after_likely) < LADDER.len());
        }
    }

    #[test]
    fn moving_to_the_front_keeps_the_others_in_order() {
        let mut list = COLOURS;
        to_front(&mut list, 3);
        assert_eq!(list[..5], [3, 0, 1, 2, 4]);
        to_front(&mut list, 3);
        assert_eq!(list[..5], [3, 0, 1, 2, 4]);
    }

    #[test]
    fn likeness_of_the_neighbours() {
        assert_eq!(likeness(1, 1, 1), 0);
        assert_eq!(likeness(1, 1, 2), 1);
        assert_eq!(likeness(2, 1, 1), 2);
        assert_eq!(likeness(1, 2, 1), 3);
        assert_eq!(likeness(1, 2, 3), 4);
    }
}
