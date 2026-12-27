//! The macroblock decoder (MDEC), which makes pictures from run-length coded blocks of 8 by 8
//! coefficients.
//!
//! What it is sent goes through a buffer that holds 32 words. A block is worked out when its last
//! coefficient has come, and a macroblock (two blocks of colour differences and four of
//! brightness, or one of brightness alone) comes out once it is complete and the one before has
//! been read.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Words that the buffer for what it is sent holds.
const INPUT_WORDS: usize = 32;
/// Words that wait to be read at most when another block comes behind them.
const OUTPUT_LEFT: usize = 16;
/// Cycles that a block takes: about 9000 colour macroblocks a second are as fast as it gets.
const BLOCK_CYCLES: u64 = 512;
/// The code that ends a block, and that stands for nothing before one.
const END: u16 = 0xFE00;

/// Where the coefficients, which come in the order of the diagonals, belong.
#[rustfmt::skip]
static PLACES: [u8; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10, 17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// What the words that come in are for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Job {
    #[default]
    None,
    Decode,
    /// The quantization tables, or the matrix of the cosine transform.
    Quant,
    Scale,
}

/// The MDEC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mdec {
    /// The command's bits 25 to 28, for the status.
    format: u32,
    job: Job,
    /// Words of parameters that have not come yet, less one.
    remaining: u16,
    /// Halfwords that came and are not worked on yet.
    input: VecDeque<u16>,
    /// What data requests are enabled: in and out.
    requests: (bool, bool),

    #[serde(with = "crate::arrays::items")]
    quant: [u8; 128],
    #[serde(with = "crate::arrays::items")]
    scale: [i16; 64],
    /// Bytes or halfwords of a table that have come.
    filled: usize,

    /// The number of the block that comes in: Cr, Cb and four of brightness.
    block: usize,
    /// The next coefficient's number, or none before the first one,
    next: Option<u8>,
    /// and the block's quantization factor.
    factor: i32,
    #[serde(with = "crate::arrays::items")]
    coefficients: [i16; 64],
    #[serde(with = "crate::arrays::items")]
    blocks: [i16; 6 * 64],
    /// The block that came in last is worked out, but there is no room for what comes of it.
    complete: bool,
    /// When that block is, or the last one was, worked out.
    ready: u64,
    /// Since when there has been something to work on, and room for the result.
    free: u64,

    /// The blocks that come out,
    output: VecDeque<u32>,
    /// and the place of their first word in its macroblock.
    read: usize,
}

impl Default for Mdec {
    fn default() -> Self {
        Self {
            format: 0,
            job: Job::None,
            remaining: 0,
            input: VecDeque::new(),
            requests: (false, false),
            quant: [0; 128],
            scale: [0; 64],
            filled: 0,
            block: 0,
            next: None,
            factor: 0,
            coefficients: [0; 64],
            blocks: [0; 6 * 64],
            complete: false,
            ready: 0,
            free: 0,
            output: VecDeque::new(),
            read: 0,
        }
    }
}

impl Mdec {
    /// Bits of a dot that comes out: 0 to 3 for 4, 8, 24 and 15.
    fn depth(&self) -> u32 {
        self.format >> 2 & 3
    }

    fn coloured(&self) -> bool {
        self.depth() >= 2
    }

    /// Writes a command, or a word of its parameters, at `now`.
    pub fn write(&mut self, v: u32, now: u64) {
        if self.job == Job::None {
            self.format = v >> 25 & 0xF;
            self.remaining = v as u16;
            self.filled = 0;
            (self.job, self.remaining) = match v >> 29 {
                1 if v as u16 != 0 => (Job::Decode, (v as u16).wrapping_sub(1)),
                2 => (Job::Quant, if v & 1 != 0 { 31 } else { 15 }),
                3 => (Job::Scale, 31),
                _ => (Job::None, v as u16),
            };
            (self.block, self.next, self.complete, self.free) = (0, None, false, now);
            if self.output.is_empty() {
                self.read = 0;
            }
            return;
        }
        if self.input.is_empty() {
            self.free = now;
        }
        self.input.extend([v as u16, (v >> 16) as u16]);
        let last = self.remaining == 0;
        self.remaining = self.remaining.wrapping_sub(1);
        match self.job {
            Job::Quant => {
                while let Some(v) = self.input.pop_front() {
                    self.quant[self.filled..][..2].copy_from_slice(&v.to_le_bytes());
                    self.filled += 2;
                }
            }
            Job::Scale => {
                while let Some(v) = self.input.pop_front() {
                    self.scale[self.filled] = v as i16;
                    self.filled += 1;
                }
            }
            _ => return self.run(now),
        }
        if last {
            self.job = Job::None;
        }
    }

    /// Writes the control register.
    pub fn write_control(&mut self, v: u32) {
        if v & 1 << 31 != 0 {
            *self = Self { quant: self.quant, scale: self.scale, ..Self::default() };
        }
        self.requests = (v & 1 << 30 != 0, v & 1 << 29 != 0);
    }

    /// The status register at `now`.
    pub fn status(&mut self, now: u64) -> u32 {
        self.run(now);
        let block = if self.coloured() { [4, 5, 0, 1, 2, 3][self.block] } else { 4 };
        let full = self.input.len() >= 2 * INPUT_WORDS;
        u32::from(self.output.is_empty()) << 31
            | u32::from(full) << 30
            | u32::from(self.job != Job::None) << 29
            | u32::from(self.wants_input(now)) << 28
            | u32::from(self.has_output(now, 25) || self.requests.1 && self.complete && !self.output.is_empty()) << 27
            | self.format << 23
            | block << 16
            | u32::from(self.remaining)
    }

    /// Whether DMA is to send 32 words.
    pub fn wants_input(&mut self, now: u64) -> bool {
        self.run(now);
        self.requests.0 && self.job != Job::None && self.input.len() < INPUT_WORDS
    }

    /// Whether DMA is to fetch `words` words.
    pub fn has_output(&mut self, now: u64, words: usize) -> bool {
        self.run(now);
        let last = self.job == Job::None && !self.complete && !self.output.is_empty();
        self.requests.1 && (last || self.output.len() >= words.min(INPUT_WORDS))
    }

    /// When the next block is worked out, if one that has come is not yet.
    pub fn next_output(&self) -> Option<u64> {
        self.complete.then_some(self.ready)
    }

    /// Reads the next word that came out.
    pub fn read(&mut self, now: u64) -> u32 {
        self.run(now);
        let Some(v) = self.output.pop_front() else { return 0 };
        self.read = (self.read + 1) % (4 * self.block_words());
        self.free = now;
        self.run(now);
        v
    }

    /// The same for DMA, which puts the four blocks of a macroblock together: also how many words
    /// from the next address on this one's place is.
    pub fn read_placed(&mut self, now: u64) -> (u32, i32) {
        let at = self.read;
        // Words of a line of a block.
        let half = match self.depth() {
            2 => 6,
            3 => 4,
            _ => return (self.read(now), 0),
        };
        let (line, right) = (at / half % 8 + at / (16 * half) * 8, at / (8 * half) % 2);
        let place = (line * 2 + right) * half + at % half;
        (self.read(now), place as i32 - at as i32)
    }

    /// Words of a block that comes out.
    fn block_words(&self) -> usize {
        [8, 16, 48, 32][self.depth() as usize]
    }

    /// Works on what has come, as far as the time and the room for what comes out allow.
    fn run(&mut self, now: u64) {
        loop {
            if self.complete {
                let left = self.output.len();
                let room = left <= OUTPUT_LEFT || left + self.block_words() <= INPUT_WORDS;
                if !room || now < self.ready {
                    return;
                }
                self.put_out();
                self.end_block();
            }
            if self.job != Job::Decode {
                return;
            }
            let Some(v) = self.input.pop_front() else {
                if self.remaining == u16::MAX {
                    self.job = Job::None;
                }
                return;
            };
            if self.take(v) {
                self.ready = self.ready.max(self.free) + BLOCK_CYCLES;
                let at = if self.coloured() { self.block } else { 0 };
                let block = transform(&self.coefficients, &self.scale);
                self.blocks[at * 64..][..64].copy_from_slice(&block);
                self.complete = !self.coloured() || self.block >= 2;
                if !self.complete {
                    self.end_block();
                }
            }
        }
    }

    fn end_block(&mut self) {
        self.complete = false;
        self.block = if self.coloured() { (self.block + 1) % 6 } else { 0 };
    }

    /// Takes a halfword of a block; whether it was the last.
    fn take(&mut self, v: u16) -> bool {
        let level = i32::from((v << 6) as i16 >> 6);
        let (k, v) = match self.next {
            None => {
                if v == END {
                    return false;
                }
                self.coefficients = [0; 64];
                self.factor = i32::from(v >> 10);
                (0, if self.factor == 0 { 4 * level } else { 2 * level * self.quant(0) })
            }
            Some(k) => {
                let k = u32::from(k) + u32::from(v >> 10);
                if k > 63 {
                    self.next = None;
                    return true;
                }
                let k = k as usize;
                (k, if self.factor == 0 { 4 * level } else { (level * self.quant(k) * self.factor) >> 2 })
            }
        };
        let place = if self.factor == 0 { k } else { usize::from(PLACES[k]) };
        self.coefficients[place] = v.clamp(-0x800, 0x7FF) as i16;
        self.next = (k < 63).then_some(k as u8 + 1);
        k == 63
    }

    /// The quantization table's entry for coefficient `k` of the block that comes in.
    fn quant(&self, k: usize) -> i32 {
        let colour = self.coloured() && self.block < 2;
        i32::from(self.quant[k + if colour { 64 } else { 0 }])
    }

    /// Makes the words that come out of the block that came in last.
    fn put_out(&mut self) {
        let signed = self.format & 2 != 0;
        let flip = if signed { 0 } else { 0x80 };
        if !self.coloured() {
            let dots = std::array::from_fn::<u8, 64, _>(|i| {
                let v = (i32::from(self.blocks[i]) << 23 >> 23).clamp(-128, 127) as u8;
                v ^ flip
            });
            if self.depth() == 1 {
                self.output.extend(dots.chunks_exact(4).map(|d| u32::from_le_bytes([d[0], d[1], d[2], d[3]])));
            } else {
                let nibbles = |d: &[u8]| (0..8).fold(0, |w, i| w | upper::<4>(d[i], signed) << (4 * i));
                self.output.extend(dots.chunks_exact(8).map(nibbles));
            }
            return;
        }
        let (cr, rest) = self.blocks.split_at(64);
        let (cb, y) = rest.split_at(64);
        let part = self.block - 2;
        let dots: [[u8; 3]; 64] = std::array::from_fn(|i| {
            let (line, column) = (i / 8 + part / 2 * 8, i % 8 + part % 2 * 8);
            let colour = line / 2 * 8 + column / 2;
            let rgb = to_rgb(i32::from(y[part * 64 + i]), i32::from(cb[colour]), i32::from(cr[colour]));
            rgb.map(|c| c ^ flip)
        });
        if self.depth() == 3 {
            let bit15 = if self.format & 1 != 0 { 0x8000 } else { 0 };
            let halves = dots.map(|rgb| {
                let [r, g, b] = rgb.map(|c| upper::<5>(c, signed));
                r | g << 5 | b << 10 | bit15
            });
            self.output.extend(halves.chunks_exact(2).map(|h| h[0] | h[1] << 16));
        } else {
            let bytes = dots.as_flattened();
            self.output.extend(bytes.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        }
    }
}

/// The inverse cosine transform with the matrix `scale`: along the lines, then down the columns.
/// The rounding is what comes closest to what a console decoded, which it is a unit off in some
/// of the dots.
fn transform(block: &[i16; 64], scale: &[i16; 64]) -> [i16; 64] {
    let mut lines = [0i32; 64];
    let mut out = [0i32; 64];
    for v in 0..8 {
        for u in 0..8 {
            let c = i32::from(block[v * 8 + u]);
            for x in 0..8 {
                lines[v * 8 + x] += c * i32::from(scale[u * 8 + x] >> 3);
            }
        }
    }
    for v in 0..8 {
        for y in 0..8 {
            let s = i32::from(scale[v * 8 + y] >> 3);
            for x in 0..8 {
                out[y * 8 + x] += lines[v * 8 + x] / (1 << 11) * s;
            }
        }
    }
    out.map(|c| ((c + (1 << 15)) >> 16) as i16)
}

/// The upper `BITS` bits of a channel, rounded.
fn upper<const BITS: u32>(c: u8, signed: bool) -> u32 {
    let (half, mask) = (1 << (7 - BITS), (1 << BITS) - 1);
    let c = if signed { i32::from(c as i8).min(0x7F - half) } else { i32::from(c).min(0xFF - half) };
    ((c + half) >> (8 - BITS)) as u32 & mask
}

/// The channels of a dot, signed, from its brightness and its colour differences.
fn to_rgb(y: i32, cb: i32, cr: i32) -> [u8; 3] {
    let r = (359 * cr + 0x80) >> 8;
    let g = (-88 * cb - 183 * cr + 0x80) >> 8;
    let b = (454 * cb + 0x80) >> 8;
    [r, g, b].map(|c| (y + c).clamp(-128, 127) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The matrix that programs set: the cosines, with 14 bits of fraction.
    fn matrix() -> [i16; 64] {
        std::array::from_fn(|i| {
            let (x, z) = ((i % 8) as f64, (i / 8) as f64);
            let c = ((2.0 * x + 1.0) * z * std::f64::consts::PI / 16.0).cos();
            let c = if z == 0.0 { std::f64::consts::FRAC_1_SQRT_2 } else { c };
            (c * 32768.0).clamp(-32768.0, 32767.0) as i16
        })
    }

    fn ready() -> Mdec {
        let mut m = Mdec::default();
        m.write(2 << 29 | 1, 0);
        for _ in 0..32 {
            m.write(0x0101_0101, 0);
        }
        m.write(3 << 29, 0);
        for pair in matrix().chunks_exact(2) {
            m.write(u32::from(pair[0] as u16) | u32::from(pair[1] as u16) << 16, 0);
        }
        assert_eq!(m.job, Job::None);
        m
    }

    #[test]
    fn a_block_of_one_level_is_flat() {
        let mut m = ready();
        // 8 bits a dot: a quantization factor of 1 and a first coefficient of 80, and its end.
        m.write(1 << 29 | 1 << 27 | 1, 0);
        m.write(u32::from(END) << 16 | 1 << 10 | (80 * 4), 0);
        assert_eq!(m.status(0) >> 31, 1, "it takes its time");
        assert_eq!(m.status(10_000) >> 29, 0);
        let words: Vec<u32> = (0..16).map(|_| m.read(10_000)).collect();
        assert!(words.iter().all(|&w| w == words[0]) && words[0] & 0xFF == 0x80 + 40, "{words:08X?}");
        assert_eq!(m.status(10_000) >> 31, 1);
    }

    #[test]
    fn the_places_go_by_diagonals() {
        let mut seen = [false; 64];
        for pair in PLACES.windows(2) {
            let [(x0, y0), (x1, y1)] = [pair[0], pair[1]].map(|p| (p % 8, p / 8));
            assert!((x0 + y0).abs_diff(x1 + y1) <= 1);
            seen[usize::from(pair[1])] = true;
        }
        assert_eq!(seen.iter().filter(|&&s| s).count(), 63);
    }
}
