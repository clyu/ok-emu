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

impl Reverb {
    /// Has it work in RAM from `v` times 8 bytes on.
    pub fn start_at(&mut self, v: u16) {
        self.start = usize::from(v) * 4;
        self.at = self.start;
    }

    /// Takes a sample, and gives what comes out.
    pub fn sample(&mut self, r: &[u16; 32], input: [i32; 2], writes: bool, memory: &mut Memory) -> [i32; 2] {
        let now = self.count % HISTORY;
        let side = self.count % 2;
        self.count += 1;
        self.input[now] = input.map(|v| v as i16);
        self.output[now] = [0; 2];
        let v = filter(&self.input, now, side);
        self.output[now][side] = self.echo(r, side, v, writes, memory) as i16;
        if side == 1 {
            self.at += 1;
            if self.at >= RAM_SIZE {
                self.at = self.start;
            }
        }
        // Every second sample is 0: the filter gives half the level.
        [0, 1].map(|side| clamp(2 * filter(&self.output, now, side)))
    }

    fn echo(&mut self, r: &[u16; 32], side: usize, input: i32, writes: bool, memory: &mut Memory) -> i32 {
        let size = RAM_SIZE - self.start;
        // The halfword `back` before the one that is `offset` units of 8 bytes from the place where
        // it works.
        let place =
            |offset: usize, back: usize| self.start + (self.at - self.start + offset * 4 + size * 4 - back) % size;
        let address = |register: usize| usize::from(r[register]);
        let volume = |register: usize| i32::from(r[register] as i16);
        let input = times(volume(reg::INPUT + side), input);

        for (to, from) in
            [(reg::SAME + side, reg::SAME_SOURCE + side), (reg::DIFFERENT + side, reg::DIFFERENT_SOURCE + (side ^ 1))]
        {
            let source = memory.read(place(address(from), 0));
            let before = memory.read(place(address(to), 1));
            let v = clamp(input + times(source, volume(reg::WALL)));
            let v = clamp(times(v - before, volume(reg::IIR)) + before);
            if writes {
                memory.write(place(address(to), 0), v);
            } else {
                memory.touch(place(address(to), 0));
            }
        }
        let mut out: i32 = reg::COMB_ADDRESS
            .iter()
            .enumerate()
            .map(|(i, &from)| times(memory.read(place(address(from + side), 0)), volume(reg::COMB + i)))
            .sum();
        out = clamp(out);
        for i in 0..2 {
            let (at, gain) = (address(reg::APF[i] + side), volume(reg::APF_VOLUME[i]));
            // The older sample is the register's units of 8 bytes before.
            let old = memory.read(place(at, address(reg::APF_OFFSET[i]) * 4 % size));
            out = clamp(out - times(gain, old));
            if writes {
                memory.write(place(at, 0), out);
            } else {
                memory.touch(place(at, 0));
            }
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
