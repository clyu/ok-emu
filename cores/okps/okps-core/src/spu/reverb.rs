//! Reverb: echoes that go around in a part of the SPU's RAM, at half the sample rate. The left
//! side is worked out with every other sample, the right one with those between.

use serde::{Deserialize, Serialize};

use super::tables::HALF_RATE;
use super::{AT_ONCE, Memory, RAM_SIZE, clamp, times, weighed};

/// Its registers, by their halfwords from $1F801DC0. Those of two sides have the left one's.
mod reg {
    pub const APF_OFFSET: [usize; 2] = [0, 1];
    pub const IIR: usize = 2;
    pub const COMB: usize = 3;
    pub const WALL: usize = 7;
    pub const APF_VOLUME: [usize; 2] = [8, 9];
    pub const SAME: usize = 0xA;
    pub const COMB_ADDRESS: [usize; 4] = [0xC, 0xE, 0x14, 0x16];
    pub const SAME_SOURCE: usize = 0x10;
    pub const DIFFERENT: usize = 0x12;
    pub const DIFFERENT_SOURCE: usize = 0x18;
    pub const APF: [usize; 2] = [0x1A, 0x1C];
    pub const INPUT: usize = 0x1E;
}

const HISTORY: usize = 64;

/// The reverb unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Saved", into = "Saved")]
pub struct Reverb {
    /// The first halfword of its part of RAM, and the one where it works.
    start: usize,
    at: usize,
    /// The last samples that went in and that came out, of each side, the newest at the end. Every
    /// second one that came out is 0: a side has one when it is worked out.
    input: [[i16; HISTORY]; 2],
    output: [[i16; HISTORY]; 2],
    count: usize,
}

impl Default for Reverb {
    fn default() -> Self {
        Self { start: 0, at: 0, input: [[0; HISTORY]; 2], output: [[0; HISTORY]; 2], count: 0 }
    }
}

/// The reverb unit as states hold it: the samples of both sides are in rings, in which each has the
/// place that its number says.
#[derive(Serialize, Deserialize)]
struct Saved {
    start: usize,
    at: usize,
    #[serde(with = "crate::arrays::items")]
    input: [[i16; 2]; HISTORY],
    #[serde(with = "crate::arrays::items")]
    output: [[i16; 2]; HISTORY],
    count: usize,
}

impl From<Saved> for Reverb {
    fn from(Saved { start, at, input, output, count }: Saved) -> Self {
        let line = |ring: [[i16; 2]; HISTORY]| {
            [0, 1].map(|side: usize| std::array::from_fn(|i| ring[count.wrapping_add(i) % HISTORY][side]))
        };
        Self { start, at, input: line(input), output: line(output), count }
    }
}

impl From<Reverb> for Saved {
    fn from(Reverb { start, at, input, output, count }: Reverb) -> Self {
        let ring = |line: [[i16; HISTORY]; 2]| {
            std::array::from_fn(|i| [0, 1].map(|side: usize| line[side][i.wrapping_sub(count) % HISTORY]))
        };
        Self { start, at, input: ring(input), output: ring(output), count }
    }
}

/// The samples of a side that the filter needs: some more than its weights, for whole vectors.
const FILTERED: usize = 48;

/// The filter between the sample rates, whose weights are the same from both ends, for the last of them.
static WEIGHTS: [i16; FILTERED] = {
    let mut weights = [0; FILTERED];
    let mut i = 0;
    while i < HALF_RATE.len() {
        weights[FILTERED - 1 - i] = HALF_RATE[i];
        i += 1;
    }
    weights
};

/// The samples of a side: the last ones before those that are made, and these.
type Line = [i16; HISTORY + AT_ONCE];

/// What the filter makes of the samples up to number `i` of those that are made.
#[inline(always)]
fn filter(line: &Line, i: usize) -> i32 {
    let samples = line[HISTORY + 1 - FILTERED + i..].first_chunk().expect("the last of the line");
    weighed::<FILTERED>(samples, &WEIGHTS) >> 15
}

/// `history`, with room for the samples that come after it.
#[inline(always)]
fn after(history: &[i16; HISTORY]) -> Line {
    let mut line = [0; HISTORY + AT_ONCE];
    line[..HISTORY].copy_from_slice(history);
    line
}

/// The last samples of a line of which `count` were made.
#[inline(always)]
fn last(line: &Line, count: usize) -> [i16; HISTORY] {
    *line[count..].first_chunk().expect("no more than there is room for")
}

/// Halfwords of the reverb's part of RAM, by their distance from the one where it works.
#[derive(Debug, Clone, Copy, Default)]
pub struct Places {
    /// Of the two walls, the one that it hears, the one before the one that it writes, and that.
    walls: [[usize; 3]; 2],
    comb: [usize; 4],
    /// Of the two filters at the end, the older one, and the one that it writes.
    last: [[usize; 2]; 2],
}

/// The halfwords that the reverb writes while it makes some samples.
#[derive(Debug)]
pub struct Echoes {
    start: usize,
    /// How far they are from the start, and how many there are from each on.
    from: [usize; 8],
    count: usize,
}

impl Echoes {
    /// Whether some of the 8 halfwords from `block` on may be among them.
    pub fn has(&self, block: usize) -> bool {
        if block + 8 <= self.start {
            return false;
        }
        let size = RAM_SIZE - self.start;
        let block = (block + size - self.start) % size;
        let near = |&from: &usize| (block + size - from) % size < self.count || (from + size - block) % size < 8;
        self.from.iter().any(near)
    }
}

impl Reverb {
    /// Has it work in RAM from `v` times 8 bytes on.
    pub fn start_at(&mut self, v: u16) {
        self.start = usize::from(v) * 4;
        self.at = self.start;
    }

    /// Where the registers `r` have side `side` read and write.
    pub fn places(&self, r: &[u16; 32], side: usize) -> Places {
        let size = RAM_SIZE - self.start;
        // Registers mostly stay within it, which is sooner seen than divided.
        let within = |distance: usize| if distance < size { distance } else { distance % size };
        // The halfword `back` before the one that is a register's units of 8 bytes away.
        let place = |register: usize, back: usize| {
            let distance = within(usize::from(r[register]) * 4);
            if distance < back { distance + size - back } else { distance - back }
        };
        let wall = |from: usize, to: usize| [place(from, 0), place(to, 1), place(to, 0)];
        // The older sample is the register's units of 8 bytes before.
        let last = |i: usize| {
            let back = within(usize::from(r[reg::APF_OFFSET[i]]) * 4);
            [place(reg::APF[i] + side, back), place(reg::APF[i] + side, 0)]
        };
        Places {
            walls: [
                wall(reg::SAME_SOURCE + side, reg::SAME + side),
                wall(reg::DIFFERENT_SOURCE + (side ^ 1), reg::DIFFERENT + side),
            ],
            comb: reg::COMB_ADDRESS.map(|register| place(register + side, 0)),
            last: [last(0), last(1)],
        }
    }

    /// What it writes for the next `count` samples.
    pub fn echoes(&self, r: &[u16; 32], count: usize) -> Echoes {
        let size = RAM_SIZE - self.start;
        let mut from = [0; 8];
        for (side, from) in from.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let p = self.places(r, side);
            *from = [p.walls[0][2], p.walls[1][2], p.last[0][1], p.last[1][1]]
                .map(|place| (self.at - self.start + place) % size);
        }
        Echoes { start: self.start, from, count: count / 2 + 1 }
    }

    /// Takes `count` samples, `N` at most, and gives what comes out, if it is `heard`; or 0. It calls
    /// `before` before each of them, which may write RAM. `places` are those of the sides that are
    /// worked out.
    #[expect(clippy::too_many_arguments)]
    #[inline(always)]
    pub fn samples<const N: usize>(
        &mut self,
        r: &[u16; 32],
        places: &[Places; 2],
        samples: [[i32; N]; 2],
        count: usize,
        writes: bool,
        heard: bool,
        memory: &mut Memory,
        mut before: impl FnMut(usize, &mut Memory),
    ) -> [[i32; N]; 2] {
        const { assert!(N <= AT_ONCE) }
        let count = count.min(N);
        let mut input = [after(&self.input[0]), after(&self.input[1])];
        for (line, samples) in input.iter_mut().zip(&samples) {
            for (to, &v) in line[HISTORY..].iter_mut().zip(&samples[..count]) {
                *to = clamp(v) as i16;
            }
        }
        let mut output = [after(&self.output[0]), after(&self.output[1])];
        let first = self.side();
        for i in 0..count {
            before(i, memory);
            let side = (first + i) % 2;
            let v = filter(&input[side], i);
            output[side][HISTORY + i] = self.echo(r, &places[side], side, v, writes, memory) as i16;
            if side == 1 {
                self.at += 1;
                if self.at >= RAM_SIZE {
                    self.at = self.start;
                }
            }
        }
        self.count += count;
        for side in 0..2 {
            self.input[side] = last(&input[side], count);
            self.output[side] = last(&output[side], count);
        }
        let mut out = [[0; N]; 2];
        if heard {
            // Every second sample is 0: the filter gives half the level. For the side that is not worked
            // out, only the middle one of the samples with a weight is another, which gets half of it.
            for i in 0..count {
                let side = (first + i) % 2;
                out[side][i] = clamp(2 * filter(&output[side], i));
                out[side ^ 1][i] = i32::from(output[side ^ 1][HISTORY + i - HALF_RATE.len() / 2] & !1);
            }
        }
        out
    }

    /// The side that is worked out with the next sample.
    pub fn side(&self) -> usize {
        self.count % 2
    }

    fn echo(
        &mut self,
        r: &[u16; 32],
        places: &Places,
        side: usize,
        input: i32,
        writes: bool,
        memory: &mut Memory,
    ) -> i32 {
        let place = |distance: usize| {
            let at = self.at + distance;
            if at >= RAM_SIZE { at - RAM_SIZE + self.start } else { at }
        };
        let volume = |register: usize| i32::from(r[register] as i16);
        let put = |memory: &mut Memory, at: usize, v: i32| {
            if writes {
                memory.write(at, v);
            } else {
                memory.touch(at);
            }
        };
        let input = times(volume(reg::INPUT + side), input);
        for [from, last, to] in places.walls {
            let source = memory.read(place(from));
            let before = memory.read(place(last));
            let v = clamp(input + times(source, volume(reg::WALL)));
            put(memory, place(to), clamp(times(v - before, volume(reg::IIR)) + before));
        }
        let mut out = 0;
        for (i, from) in places.comb.into_iter().enumerate() {
            out += times(memory.read(place(from)), volume(reg::COMB + i));
        }
        out = clamp(out);
        for (i, [old, to]) in places.last.into_iter().enumerate() {
            let gain = volume(reg::APF_VOLUME[i]);
            let old = memory.read(place(old));
            out = clamp(out - times(gain, old));
            put(memory, place(to), out);
            out = clamp(times(out, gain) + old);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn places_go_around_in_its_ram() {
        let mut rng = Rng(1);
        for start in [0, 0x1000, 0xE000, 0xFFF0, 0xFFFF] {
            let mut reverb = Reverb::default();
            reverb.start_at(start);
            let size = RAM_SIZE - usize::from(start) * 4;
            for _ in 0..200 {
                // Some of them at its end.
                let r: [u16; 32] = std::array::from_fn(|_| match rng.next() {
                    v if v & 0x1_0000 == 0 => v as u16,
                    v => (size / 4) as u16 ^ (v & 1) as u16,
                });
                let units = |register: usize| usize::from(r[register]) * 4;
                for side in 0..2 {
                    let p = reverb.places(&r, side);
                    let wall =
                        |from: usize, to: usize| [units(from) % size, (units(to) + size - 1) % size, units(to) % size];
                    assert_eq!(p.walls, [wall(0x10 + side, 0xA + side), wall(0x19 - side, 0x12 + side)]);
                    assert_eq!(p.comb, [0xC, 0xE, 0x14, 0x16].map(|register| units(register + side) % size));
                    let last = |offset: usize, at: usize| {
                        [(units(at) + 0x1_0000 * size - units(offset)) % size, units(at) % size]
                    };
                    assert_eq!(p.last, [last(0, 0x1A + side), last(1, 0x1C + side)]);
                }
            }
        }
    }

    /// What the filter makes of the last samples of a side, with all of its weights.
    fn whole(samples: &[[i16; 2]], side: usize) -> i32 {
        let last = samples.iter().rev().zip(HALF_RATE).map(|(v, w)| i32::from(v[side]) * i32::from(w));
        last.sum::<i32>() >> 15
    }

    #[test]
    fn samples_together_are_those_of_whole_filters() {
        let mut rng = Rng(1);
        let mut memory = Memory { ram: Box::new([0; RAM_SIZE]), irq_address: u32::MAX, hit: false };
        memory.ram.fill_with(|| rng.next() as u16);
        let mut reverb = Reverb::default();
        reverb.start_at(0xFFC0);
        let (mut alone, mut ram) = (reverb.clone(), memory.clone());
        let (mut went_in, mut came_out) = (Vec::new(), Vec::new());
        for round in 0..2000 {
            let r: [u16; 32] =
                std::array::from_fn(|i| if (2..0xA).contains(&i) { rng.next() } else { rng.next() % 0x40 } as u16);
            let places = [0, 1].map(|side| reverb.places(&r, side));
            let count = if round % 4 == 0 { 1 } else { 1 + rng.next() as usize % AT_ONCE };
            let (writes, heard) = (!rng.next().is_multiple_of(4), !rng.next().is_multiple_of(4));
            let loud = if rng.next().is_multiple_of(2) { 0 } else { 3 };
            let samples = [(); 2].map(|()| std::array::from_fn(|_| rng.next() as i32 >> (12 + loud)));
            let mut expected = [[0; AT_ONCE]; 2];
            for i in 0..count {
                // What is written before a sample is there for it.
                ram.ram[RAM_SIZE - 0x100 + i] ^= 0x5555;
                went_in.push([0, 1].map(|side: usize| clamp(samples[side][i]) as i16));
                let side = came_out.len() % 2;
                let mut out = [0; 2];
                out[side] = alone.echo(&r, &places[side], side, whole(&went_in, side), writes, &mut ram) as i16;
                came_out.push(out);
                if side == 1 {
                    alone.at = if alone.at + 1 < RAM_SIZE { alone.at + 1 } else { alone.start };
                }
                for side in if heard { 0..2 } else { 0..0 } {
                    expected[side][i] = clamp(2 * whole(&came_out, side));
                }
            }
            let before = |i: usize, memory: &mut Memory| memory.ram[RAM_SIZE - 0x100 + i] ^= 0x5555;
            if count == 1 {
                let samples = samples.map(|v: [i32; AT_ONCE]| [v[0]]);
                let out = reverb.samples::<1>(&r, &places, samples, 1, writes, heard, &mut memory, before);
                assert_eq!(out, expected.map(|v| [v[0]]), "round {round}");
            } else {
                let out = reverb.samples(&r, &places, samples, count, writes, heard, &mut memory, before);
                assert_eq!(out, expected, "round {round}: {count}");
            }
            assert!(memory == ram && reverb.at == alone.at && reverb.count == came_out.len(), "round {round}");
            // A state has the last samples of each side, by their numbers.
            let saved = Saved::from(reverb.clone());
            for (ring, all) in [(&saved.input, &went_in), (&saved.output, &came_out)] {
                for (n, v) in all.iter().enumerate().rev().take(HISTORY) {
                    assert_eq!(ring[n % HISTORY], *v, "round {round}: number {n} of {}", all.len());
                }
            }
            assert_eq!(Reverb::from(saved), reverb);
        }
    }
}
