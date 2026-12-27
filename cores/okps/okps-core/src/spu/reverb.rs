//! Reverb: echoes that go around in a part of the SPU's RAM, at half the sample rate. The left
//! side is worked out with every other sample, the right one with those between.

use serde::{Deserialize, Serialize};

use super::tables::HALF_RATE;
use super::{Memory, RAM_SIZE, clamp, times};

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
pub struct Reverb {
    /// The first halfword of its part of RAM, and the one where it works.
    start: usize,
    at: usize,
    /// The samples that went in and came out last, of each side, in rings.
    #[serde(with = "crate::arrays::items")]
    input: [[i16; 2]; HISTORY],
    #[serde(with = "crate::arrays::items")]
    output: [[i16; 2]; HISTORY],
    count: usize,
}

impl Default for Reverb {
    fn default() -> Self {
        Self { start: 0, at: 0, input: [[0; 2]; HISTORY], output: [[0; 2]; HISTORY], count: 0 }
    }
}

/// What the filter between the sample rates makes of the last samples of `side` in `ring`, the
/// last of which is number `last`.
#[inline]
fn filter(ring: &[[i16; 2]; HISTORY], last: usize, side: usize) -> i32 {
    // All odd weights but the middle one are 0.
    let weighed = |i: usize| i32::from(HALF_RATE[i]) * i32::from(ring[last.wrapping_sub(i) % HISTORY][side]);
    let sum: i32 = (0..HALF_RATE.len()).step_by(2).map(weighed).sum();
    (sum + weighed(HALF_RATE.len() / 2)) >> 15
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

    /// Takes a sample, and gives what comes out. `places` are those of both sides, of which it needs
    /// that of [`Reverb::side`].
    pub fn sample(
        &mut self,
        r: &[u16; 32],
        places: &[Places; 2],
        input: [i32; 2],
        writes: bool,
        memory: &mut Memory,
    ) -> [i32; 2] {
        let (now, side) = (self.count % HISTORY, self.side());
        self.count += 1;
        self.input[now] = input.map(|v| v as i16);
        self.output[now] = [0; 2];
        let v = filter(&self.input, now, side);
        self.output[now][side] = self.echo(r, &places[side], side, v, writes, memory) as i16;
        if side == 1 {
            self.at += 1;
            if self.at >= RAM_SIZE {
                self.at = self.start;
            }
        }
        // Every second sample is 0: the filter gives half the level.
        [0, 1].map(|side| clamp(2 * filter(&self.output, now, side)))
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

    #[test]
    fn the_filter_has_all_weights_that_are_not_0() {
        let mut rng = Rng(1);
        for last in 0..1000 {
            let ring = std::array::from_fn(|_| [rng.next() as i16, rng.next() as i16]);
            for side in 0..2 {
                let sample = |i: usize| i32::from(ring[(last + HISTORY - i) % HISTORY][side]);
                let sum: i32 = HALF_RATE.iter().enumerate().map(|(i, &w)| i32::from(w) * sample(i)).sum();
                assert_eq!(filter(&ring, last % HISTORY, side), sum >> 15);
            }
        }
    }
}
