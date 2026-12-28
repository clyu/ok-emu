//! The macroblock decoder (MDEC), which makes pictures from run-length coded blocks of 8 by 8
//! coefficients.
//!
//! What it is sent goes through a buffer that holds 32 words. A block is worked out when its last
//! coefficient has come, and a macroblock (two blocks of colour differences and four of
//! brightness, or one of brightness alone) comes out once it is complete and the one before has
//! been read.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::sched::NEVER;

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
            _ => return self.run_on(now),
        }
        if last {
            self.job = Job::None;
        }
    }

    /// Writes words that come together, as those of DMA do.
    pub fn write_all(&mut self, mut words: &[u32], now: u64) {
        while let Some((&first, rest)) = words.split_first() {
            // This does all that can be done at `now` without more words, or starts a command.
            self.write(first, now);
            // The work on the command's other words can thus wait until all of them are there.
            let count = if self.job == Job::Decode { usize::from(self.remaining.wrapping_add(1)) } else { 0 };
            let (together, rest) = rest.split_at(count.min(rest.len()));
            if !together.is_empty() {
                if self.input.is_empty() {
                    self.free = now;
                }
                self.input.extend(together.iter().flat_map(|&v| [v as u16, (v >> 16) as u16]));
                self.remaining = self.remaining.wrapping_sub(together.len() as u16);
                self.run_on(now);
            }
            words = rest;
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
        self.peek_status()
    }

    /// [`Mdec::status`], as of the last [`Mdec::run`].
    pub fn peek_status(&self) -> u32 {
        let block = if self.coloured() { (self.block as u32 + 4) % 6 } else { 4 };
        let full = self.input.len() >= 2 * INPUT_WORDS;
        u32::from(self.output.is_empty()) << 31
            | u32::from(full) << 30
            | u32::from(self.job != Job::None) << 29
            | u32::from(self.has_space()) << 28
            | u32::from(self.has_words(25) || self.requests.1 && self.complete && !self.output.is_empty()) << 27
            | self.format << 23
            | block << 16
            | u32::from(self.remaining)
    }

    /// Whether DMA is to send 32 words.
    pub fn wants_input(&mut self, now: u64) -> bool {
        self.run(now);
        self.has_space()
    }

    /// [`Mdec::wants_input`], as of the last [`Mdec::run`].
    fn has_space(&self) -> bool {
        self.requests.0 && self.job != Job::None && self.input.len() < INPUT_WORDS
    }

    /// Whether DMA is to fetch `words` words.
    pub fn has_output(&mut self, now: u64, words: usize) -> bool {
        self.run(now);
        self.has_words(words)
    }

    /// [`Mdec::has_output`], as of the last [`Mdec::run`].
    fn has_words(&self, words: usize) -> bool {
        let last = self.job == Job::None && !self.complete && !self.output.is_empty();
        self.requests.1 && (last || self.output.len() >= words.min(INPUT_WORDS))
    }

    /// When the next block is worked out, if one that has come is not yet.
    pub fn next_output(&self) -> Option<u64> {
        self.complete.then_some(self.ready)
    }

    /// From when on the status register may have something else than [`Mdec::peek_status`], unless words come
    /// or go.
    pub fn steady_until(&self) -> u64 {
        if self.complete && self.has_room() { self.ready } else { NEVER }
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

    /// Reads the next words that come out at `now`, up to as many as `words` holds, and gives how many
    /// they are. The rest gets 0, as each word does that is read while there is none.
    pub fn read_all(&mut self, words: &mut [u32], now: u64) -> usize {
        let mut done = 0;
        loop {
            // The next block may come out once there is room for it.
            self.run(now);
            let words = &mut words[done..];
            let count = words.len().min(self.output.len());
            if count == 0 {
                words.fill(0);
                return done;
            }
            let (first, second) = self.output.as_slices();
            let (start, end) = words[..count].split_at_mut(first.len().min(count));
            start.copy_from_slice(&first[..start.len()]);
            end.copy_from_slice(&second[..end.len()]);
            self.output.drain(..count);
            self.read = (self.read + count) % (4 * self.block_words());
            self.free = now;
            done += count;
        }
    }

    /// Where DMA puts the next words.
    pub fn places(&self) -> Places {
        Places { depth: self.depth(), at: self.read }
    }

    /// Words of a block that comes out.
    fn block_words(&self) -> usize {
        [8, 16, 48, 32][self.depth() as usize]
    }

    /// Has the block that waits come out, if its time has come and there is room, and works on what
    /// came behind it. There is nothing else to work on: [`Mdec::run_on`] did that when the last words came.
    #[inline]
    fn run(&mut self, now: u64) {
        if self.complete && now >= self.ready && self.has_room() {
            self.work(now);
        }
    }

    /// [`Mdec::run`], after words came.
    #[inline]
    fn run_on(&mut self, now: u64) {
        if self.complete { self.run(now) } else { self.work(now) }
    }

    /// Whether there is room for another block among what comes out.
    #[inline]
    fn has_room(&self) -> bool {
        let left = self.output.len();
        left <= OUTPUT_LEFT || left + self.block_words() <= INPUT_WORDS
    }

    /// Works on what has come, as far as the time and the room for what comes out allow.
    fn work(&mut self, now: u64) {
        loop {
            if self.complete {
                if now < self.ready || !self.has_room() {
                    return;
                }
                self.put_out();
                self.end_block();
            }
            if self.job != Job::Decode {
                return;
            }
            if !self.take_block() {
                if self.remaining == u16::MAX {
                    self.job = Job::None;
                }
                return;
            }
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

    fn end_block(&mut self) {
        self.complete = false;
        self.block = if self.coloured() { (self.block + 1) % 6 } else { 0 };
    }

    /// Takes halfwords up to the last of a block; whether that came.
    fn take_block(&mut self) -> bool {
        let colour = self.coloured() && self.block < 2;
        let quant: &[u8; 64] = &self.quant.as_chunks().0[usize::from(colour)];
        let (first, second) = self.input.as_slices();
        let mut taken = 0;
        let mut last = false;
        for &v in first.iter().chain(second) {
            taken += 1;
            let level = i32::from((v << 6) as i16 >> 6);
            let (k, v) = match self.next {
                None if v == END => continue,
                None => {
                    self.coefficients = [0; 64];
                    self.factor = i32::from(v >> 10);
                    (0, if self.factor == 0 { 4 * level } else { 2 * level * i32::from(quant[0]) })
                }
                Some(k) => {
                    let k = usize::from(k) + usize::from(v >> 10);
                    if k > 63 {
                        self.next = None;
                        last = true;
                        break;
                    }
                    (k, if self.factor == 0 { 4 * level } else { (level * i32::from(quant[k]) * self.factor) >> 2 })
                }
            };
            let place = if self.factor == 0 { k } else { usize::from(PLACES[k]) };
            self.coefficients[place] = v.clamp(-0x800, 0x7FF) as i16;
            self.next = (k < 63).then_some(k as u8 + 1);
            if k == 63 {
                last = true;
                break;
            }
        }
        self.input.drain(..taken);
        last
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
        let dots = self.colours().map(|rgb| rgb ^ (u32::from(flip) * 0x01_0101));
        if self.depth() == 3 {
            let bit15 = if self.format & 1 != 0 { 0x8000 } else { 0 };
            let halves = dots.map(|rgb| {
                let [r, g, b] = [0, 8, 16].map(|shift| upper::<5>((rgb >> shift) as u8, signed));
                r | g << 5 | b << 10 | bit15
            });
            self.output.extend(halves.chunks_exact(2).map(|h| h[0] | h[1] << 16));
        } else {
            let mut words = [[0; 3]; 16];
            for (words, &[a, b, c, d]) in words.iter_mut().zip(dots.as_chunks().0) {
                *words = [a | b << 24, b >> 8 | c << 16, c >> 16 | d << 8];
            }
            self.output.extend(words.as_flattened());
        }
    }

    /// The dots of the block that came in last, one of brightness, with the two of colour: red in the
    /// lowest byte, then green and blue, all signed.
    fn colours(&self) -> [u32; 64] {
        let (cr, rest) = self.blocks.split_at(64);
        let (cb, y) = rest.split_at(64);
        let part = self.block - 2;
        let y = &y[part * 64..][..64];
        let mut dots = [0; 64];
        // A colour is that of two dots of two lines.
        for (pair, (dots, y)) in dots.chunks_exact_mut(16).zip(y.chunks_exact(16)).enumerate() {
            let at = (part / 2 * 4 + pair) * 8 + part % 2 * 4;
            let twice = |c: &[i16]| [0, 0, 1, 1, 2, 2, 3, 3].map(|i| i32::from(c[at..][..4][i]));
            let (cb, cr) = (twice(cb), twice(cr));
            let red = cr.map(|cr| (359 * cr + 0x80) >> 8);
            let green: [i32; 8] = std::array::from_fn(|i| (-88 * cb[i] - 183 * cr[i] + 0x80) >> 8);
            let blue = cb.map(|cb| (454 * cb + 0x80) >> 8);
            for (dots, y) in dots.chunks_exact_mut(8).zip(y.chunks_exact(8)) {
                for (i, (dot, &y)) in dots.iter_mut().zip(y).enumerate() {
                    let channel = |c: i32| (i32::from(y) + c).clamp(-128, 127) as u32 & 0xFF;
                    *dot = channel(red[i]) | channel(green[i]) << 8 | channel(blue[i]) << 16;
                }
            }
        }
        dots
    }
}

/// Where DMA puts the words of a macroblock, whose four blocks it puts together.
#[derive(Debug, Clone, Copy)]
pub struct Places {
    depth: u32,
    /// The number of the next word in its macroblock, or behind it, where the next one's are.
    at: usize,
}

impl Places {
    /// How many of the next `most` words lie behind each other, and how many words from the next address
    /// on the first one's place is.
    #[inline]
    pub fn run(self, most: usize) -> (usize, i32) {
        let (length, place) = match self.depth {
            2 => run_of::<6>(self.at),
            3 => run_of::<4>(self.at),
            _ => return (most, 0),
        };
        (most.min(length), place as i32 - self.at as i32)
    }

    /// After `count` words, no more than a run.
    #[inline]
    pub fn after(self, count: usize) -> Self {
        Self { at: self.at + count, ..self }
    }
}

/// How many words from word `at` of a macroblock on lie behind each other when its four blocks are put
/// together, and the place of the first one then. A line of a block has `HALF` words.
#[inline]
fn run_of<const HALF: usize>(at: usize) -> (usize, usize) {
    let (block, line, word) = (at / (8 * HALF), at / HALF % 8, at % HALF);
    (HALF - word, ((block / 2 * 8 + line) * 2 + block % 2) * HALF + word)
}

/// The inverse cosine transform with the matrix `scale`: along the lines, then down the columns.
/// The rounding is what comes closest to what a console decoded, which it is a unit off in some
/// of the dots.
fn transform(block: &[i16; 64], scale: &[i16; 64]) -> [i16; 64] {
    let scale: [[i32; 8]; 8] = std::array::from_fn(|u| std::array::from_fn(|x| i32::from(scale[u * 8 + x] >> 3)));
    let mut out = [[1 << 15; 8]; 8];
    for (coefficients, down) in block.as_chunks::<8>().0.iter().zip(&scale) {
        // Many blocks have nothing in the lines of the higher frequencies.
        if *coefficients == [0; 8] {
            continue;
        }
        let mut line = [0; 8];
        for (&c, along) in coefficients.iter().zip(&scale) {
            line.iter_mut().zip(along).for_each(|(v, s)| *v += i32::from(c) * s);
        }
        let line = line.map(|v| v / (1 << 11));
        for (out, s) in out.iter_mut().zip(down) {
            out.iter_mut().zip(&line).for_each(|(out, v)| *out += v * s);
        }
    }
    std::array::from_fn(|i| (out[i / 8][i % 8] >> 16) as i16)
}

/// The upper `BITS` bits of a channel, rounded.
fn upper<const BITS: u32>(c: u8, signed: bool) -> u32 {
    let (half, mask) = (1 << (7 - BITS), (1 << BITS) - 1);
    let c = if signed { i32::from(c as i8).min(0x7F - half) } else { i32::from(c).min(0xFF - half) };
    ((c + half) >> (8 - BITS)) as u32 & mask
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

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

    /// The sums of the transform one by one.
    fn transform_by_sums(block: &[i16; 64], scale: &[i16; 64]) -> [i16; 64] {
        let factor = |frequency: usize, x: usize| i32::from(scale[frequency * 8 + x] >> 3);
        std::array::from_fn(|i| {
            let line = |v: usize| (0..8).map(|u| i32::from(block[v * 8 + u]) * factor(u, i % 8)).sum::<i32>();
            let sum: i32 = (0..8).map(|v| line(v) / 0x800 * factor(v, i / 8)).sum();
            ((sum + 0x8000) >> 16) as i16
        })
    }

    #[test]
    fn the_transform_is_its_sums() {
        let mut rng = Rng(1);
        for n in 0..2000 {
            let scale = if n % 2 == 0 { matrix() } else { std::array::from_fn(|_| rng.next() as i16) };
            // Few coefficients or many, up to the largest.
            let share = rng.next() % 64;
            let block = std::array::from_fn(|_| {
                if rng.next() % 64 <= share { (rng.next() as i32 % 0x1000).clamp(-0x800, 0x7FF) as i16 } else { 0 }
            });
            assert_eq!(transform(&block, &scale), transform_by_sums(&block, &scale), "{block:?} {scale:?}");
        }
        let (block, scale) = ([-0x800; 64], [i16::MIN; 64]);
        assert_eq!(transform(&block, &scale), transform_by_sums(&block, &scale), "the largest sums");
    }

    /// A dot of the macroblock in `blocks`, worked out alone: its channels, signed.
    fn dot(blocks: &[i16; 6 * 64], x: usize, y: usize) -> [i32; 3] {
        let colour = y / 2 * 8 + x / 2;
        let [cr, cb] = [0, 64].map(|block| i32::from(blocks[block + colour]));
        let brightness = i32::from(blocks[(2 + y / 8 * 2 + x / 8) * 64 + y % 8 * 8 + x % 8]);
        [359 * cr, -88 * cb - 183 * cr, 454 * cb].map(|c| (brightness + ((c + 0x80) >> 8)).clamp(-128, 127))
    }

    #[test]
    fn colours_are_those_of_each_dot() {
        let mut rng = Rng(2);
        for n in 0..400 {
            let range = [0x80, 0x200][n % 2];
            let blocks = std::array::from_fn(|_| (rng.next() as i32 % range) as i16);
            for format in 8..16 {
                let (signed, bit15) = (format & 2 != 0, format & 1);
                for block in 2..6 {
                    let mut m = Mdec { format, block, blocks, ..Mdec::default() };
                    m.put_out();
                    let dots = (0..64).map(|i| dot(&blocks, i % 8 + block % 2 * 8, i / 8 + (block - 2) / 2 * 8));
                    // As they come out: signed, or with 128 as the middle.
                    let dots = dots.map(|dot| dot.map(|c| if signed { c as u8 } else { (c + 0x80) as u8 }));
                    let bytes: Vec<u8> = if format & 4 == 0 {
                        dots.flatten().collect()
                    } else {
                        let half = |[r, g, b]: [u8; 3]| {
                            let [r, g, b] = [r, g, b].map(|c| upper::<5>(c, signed));
                            ((r | g << 5 | b << 10 | bit15 << 15) as u16).to_le_bytes()
                        };
                        dots.flat_map(half).collect()
                    };
                    let words = bytes.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
                    assert!(words.eq(m.output.iter().copied()), "format {format}, block {block}");
                }
            }
        }
    }

    /// Reads a word as DMA places it: also its place, in words from the next address on.
    fn read_placed(m: &mut Mdec, now: u64) -> (u32, i32) {
        let at = m.read as i32;
        let place = match m.depth() {
            // Lines of two blocks, each with 8 dots of 24 or 16 bits.
            depth @ 2.. => {
                let half = if depth == 2 { 6 } else { 4 };
                let (block, line, word) = (at / (8 * half), at / half % 8, at % half);
                (block / 2 * 8 + line) * 2 * half + block % 2 * half + word - at
            }
            _ => 0,
        };
        (m.read(now), place)
    }

    /// Reads as many words as `words` holds, one by one and at once.
    fn read_alike(alone: &mut Mdec, together: &mut Mdec, words: &mut [u32], now: u64) {
        let mut places = together.places();
        let came = together.read_all(words, now);
        let mut done = 0;
        while done < words.len() {
            let (length, place) = places.run(if done < came { came - done } else { 1 });
            for &w in &words[done..][..length] {
                assert_eq!((w, place), read_placed(alone, now));
            }
            if done < came {
                places = places.after(length);
            }
            done += length;
        }
    }

    #[test]
    fn smaller_macroblocks_may_follow_before_the_last_words_are_read() {
        let (mut alone, mut together) = (ready(), ready());
        let mut now = 0;
        for (read, format, left) in [(150, 2 << 27, 0), (40, 3 << 27, 42)] {
            assert_eq!((alone.job, alone.output.len()), (Job::None, left));
            for m in [&mut alone, &mut together] {
                // Six blocks of one level each.
                m.write(1 << 29 | format | 6, now);
                (1..7).for_each(|level| m.write(u32::from(END) << 16 | 1 << 10 | (level * 40), now));
            }
            for _ in 0..read / 10 {
                now += 10_000;
                read_alike(&mut alone, &mut together, &mut [0; 10], now);
            }
            assert_eq!(alone, together);
        }
    }

    #[test]
    fn a_block_comes_out_when_its_time_has_passed() {
        let mut m = ready();
        m.write(1 << 29 | 1 << 27 | 1, 100);
        m.write(u32::from(END) << 16 | 1 << 10 | 80, 100);
        assert_eq!(m.next_output(), Some(100 + BLOCK_CYCLES));
        assert_eq!(m.status(100 + BLOCK_CYCLES - 1) >> 31, 1);
        assert_eq!(m.status(100 + BLOCK_CYCLES) >> 31, 0);
    }

    #[test]
    fn the_status_says_what_dma_is_told() {
        let mut rng = Rng(5);
        let (mut m, mut now) = (ready(), 0);
        let mut seen = [0; 32];
        for _ in 0..40_000 {
            match rng.next() % 200 {
                0 => m.write_control(rng.next() & 7 << 29),
                1 => now += u64::from(rng.next() % 4) * BLOCK_CYCLES,
                2..60 if m.job == Job::None => {
                    let (depth, words) = (rng.next() % 4, rng.next() % 60);
                    m.write(1 << 29 | depth << 27 | words, now);
                }
                // Blocks of a coefficient each, no more than the command has and there is room for.
                2..60 if m.remaining != u16::MAX && m.input.len() < 2 * INPUT_WORDS => {
                    m.write(u32::from(END) << 16 | rng.next() & 0x7FF, now);
                }
                60..150 => _ = m.read(now),
                _ => now += u64::from(rng.next() % 100),
            }
            let (mut told, mut shown) = (m.clone(), m.clone());
            let status = shown.status(now);
            let (wants, has) = (told.wants_input(now), told.has_output(now, 25));
            let has = has || told.requests.1 && told.complete && !told.output.is_empty();
            let block = if told.coloured() { [4, 5, 0, 1, 2, 3][told.block] } else { 4 };
            assert_eq!(status >> 27 & 3, u32::from(wants) << 1 | u32::from(has), "{told:?}");
            assert_eq!(status >> 16 & 7, block, "{told:?}");
            assert_eq!(shown, told);
            (0..32).for_each(|bit| seen[bit] += status >> bit & 1);
        }
        assert!((16..19).chain([27, 28, 29, 31]).all(|bit| (100..39_900).contains(&seen[bit])), "{seen:?}");
    }

    /// The coefficients of the blocks that `halfwords` hold whole.
    fn blocks_in(halfwords: &[u16], quant: &[u8]) -> Vec<[i16; 64]> {
        let mut blocks = Vec::new();
        let mut halfwords = halfwords.iter().copied();
        while let Some(head) = halfwords.by_ref().find(|&v| v != END) {
            let factor = i32::from(head >> 10);
            let mut block = [0; 64];
            let mut put = |k: usize, v: u16| {
                let level = i32::from(v & 0x3FF) - i32::from(v & 0x200) * 2;
                let level = match (factor, k) {
                    (0, _) => 4 * level,
                    (_, 0) => 2 * level * i32::from(quant[0]),
                    _ => (level * i32::from(quant[k]) * factor).div_euclid(4),
                };
                block[if factor == 0 { k } else { PLACES[k].into() }] = level.clamp(-0x800, 0x7FF) as i16;
            };
            put(0, head);
            let mut k = 0;
            while k < 63 {
                let Some(v) = halfwords.next() else { return blocks };
                k += usize::from(v >> 10) + 1;
                if k <= 63 {
                    put(k, v);
                }
            }
            blocks.push(block);
        }
        blocks
    }

    #[test]
    fn blocks_are_found_in_what_came() {
        let mut rng = Rng(4);
        for n in 0..300 {
            let quant = std::array::from_fn(|_| rng.next() as u8);
            // One of brightness, or of colour, whose table is another.
            let (format, block, table) = [(4, 0, 0), (8, 1, 64), (12, 2, 0)][n % 3];
            let mut m = Mdec { format, block, quant, ..Mdec::default() };
            let halfwords: Vec<u16> = (0..400)
                .map(|_| match rng.next() % 16 {
                    0 => END,
                    1 => rng.next() as u16,
                    2 => rng.next() as u16 & 0x3FF,
                    _ => rng.next() as u16 & 0x0FFF,
                })
                .collect();
            let mut found = Vec::new();
            let mut left = &halfwords[..];
            while !left.is_empty() {
                let (part, rest) = left.split_at(left.len().min(rng.next() as usize % 50));
                m.input.extend(part);
                while m.take_block() {
                    found.push(m.coefficients);
                }
                assert!(m.input.is_empty());
                left = rest;
            }
            assert!(found.len() > 3 && found == blocks_in(&halfwords, &quant[table..]));
        }
    }

    #[test]
    fn words_that_come_together_do_as_they_do_alone() {
        let mut rng = Rng(3);
        let mut came_out = 0;
        for _ in 0..200 {
            let (mut alone, mut together) = (ready(), ready());
            let mut now = 0;
            for _ in 0..400 {
                now += [0, 0, 1, 40, 300, 512, 4000][rng.next() as usize % 7];
                match rng.next() % 16 {
                    0 => {
                        // Among them commands that come while there still is output of another depth.
                        let command = 1 << 29 | (rng.next() & 0xF) << 25 | (rng.next() % 100);
                        [&mut alone, &mut together].into_iter().for_each(|m| m.write(command, now));
                    }
                    1 => {
                        let v = (rng.next() % 4) << 29 | u32::from(rng.next().is_multiple_of(8)) << 31;
                        [&mut alone, &mut together].into_iter().for_each(|m| m.write_control(v));
                    }
                    2..9 => {
                        let words: Vec<u32> = (0..=rng.next() % 40)
                            .map(|_| match rng.next() % 4 {
                                0 => rng.next(),
                                1 => u32::from(END) << 16 | rng.next() & 0xFFF,
                                _ => rng.next() & 0x07FF_07FF,
                            })
                            .collect();
                        words.iter().for_each(|&w| alone.write(w, now));
                        together.write_all(&words, now);
                    }
                    _ => {
                        let mut words = [0; 40];
                        let count = 1 + rng.next() as usize % 40;
                        read_alike(&mut alone, &mut together, &mut words[..count], now);
                    }
                }
                assert_eq!(alone, together);
                // Later, a look at it does all that is left to do.
                let later = now + u64::from(rng.next() % 1000);
                let (mut looked_at, mut worked) = (alone.clone(), alone.clone());
                looked_at.run(later);
                worked.work(later);
                assert_eq!(looked_at, worked);
                came_out += u32::from(worked != alone);
            }
        }
        assert!(came_out > 1000, "{came_out}");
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
