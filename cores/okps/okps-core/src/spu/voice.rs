//! A voice: samples of 4 bits, predicted from the two before, that play at any pitch.

use serde::{Deserialize, Serialize};

use super::envelope::{Level, Rate, Volume};
use super::tables::GAUSS;
use super::{AT_ONCE, Memory, RAM_SIZE, Written, clamp, times};

/// The part of its envelope that a voice is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Phase {
    Attack,
    Decay,
    Sustain,
    Release,
    #[default]
    Off,
}

/// Samples in a block of 8 halfwords.
const BLOCK: usize = 28;
/// Samples of the block before that the interpolation needs.
const KEPT: usize = 3;
/// Samples whose levels are written together.
const SHORT: usize = 8;

/// [`GAUSS`] by the place's fraction, for the four samples in their order.
static WEIGHTS: [[i16; 4]; 0x100] = {
    let mut weights = [[0; 4]; 0x100];
    let mut i = 0;
    while i < 0x100 {
        weights[i] = [GAUSS[0xFF - i], GAUSS[0x1FF - i], GAUSS[0x100 + i], GAUSS[i]];
        i += 1;
    }
    weights
};

/// A voice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Voice {
    pub volumes: [Volume; 2],
    phase: Phase,
    envelope: Level,
    /// The block that plays, as a halfword of RAM.
    block: usize,
    /// It has not been read yet.
    fresh: bool,
    /// The block's flags.
    flags: u8,
    /// Its samples, after the last ones of the block before.
    #[serde(with = "crate::arrays::items")]
    decoded: [i16; KEPT + BLOCK],
    /// The place in the block, with 12 bits of fraction.
    place: u32,
    /// The last sample, with the envelope.
    pub last: i32,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            volumes: Default::default(),
            phase: Phase::Off,
            envelope: Level::default(),
            block: 0,
            fresh: true,
            flags: 0,
            decoded: [0; KEPT + BLOCK],
            place: 0,
            last: 0,
        }
    }
}

/// How far samples are shifted down for the shift that a block has.
#[inline(always)]
fn shift_of(shift: u8) -> u8 {
    if shift > 12 { 9 } else { shift }
}

/// Decodes samples, each in the upper bits of 16, with the two samples before them.
#[inline(always)]
pub fn decode_block(
    shift: u8,
    filter: u8,
    samples: impl Iterator<Item = i32>,
    before: &mut [i32; 2],
    mut out: impl FnMut(i16),
) {
    const FILTERS: [(i32, i32); 5] = [(0, 0), (60, 0), (115, -52), (98, -55), (122, -60)];
    let shift = shift_of(shift);
    let (first, second) = FILTERS[usize::from(filter)];
    for v in samples {
        let v = clamp((v >> shift) + ((before[0] * first + before[1] * second + 32) >> 6));
        *before = [v, before[0]];
        out(v as i16);
    }
}

impl Voice {
    /// Starts the sample that the registers `r` name.
    pub fn start(&mut self, r: &[u16]) {
        self.phase = Phase::Attack;
        self.envelope = Level::default();
        self.block = (usize::from(r[3]) * 4) & !7;
        self.fresh = true;
        self.decoded = [0; KEPT + BLOCK];
        self.place = 0;
    }

    pub fn release(&mut self) {
        if self.phase != Phase::Off {
            self.phase = Phase::Release;
            self.envelope.restart();
        }
    }

    pub fn silence(&mut self) {
        self.phase = Phase::Off;
        self.envelope = Level::default();
    }

    pub fn level(&self) -> i32 {
        self.envelope.level
    }

    pub fn set_level(&mut self, v: i16) {
        self.envelope.level = i32::from(v);
    }

    /// Its samples are 0 until it starts.
    #[inline]
    pub fn is_off(&self) -> bool {
        self.phase == Phase::Off && self.envelope.level == 0
    }

    /// The halfword of RAM that it plays.
    pub fn address(&self) -> usize {
        self.block
    }

    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Attack => "attack",
            Phase::Decay => "decay",
            Phase::Sustain => "sustain",
            Phase::Release => "release",
            Phase::Off => "off",
        }
    }

    fn read_block(&mut self, r: &mut [u16], memory: &mut Memory) {
        let block = self.block;
        memory.touch(block);
        memory.touch(block + 4);
        let data = &memory.ram[block..][..8];
        let header = data[0];
        self.flags = (header >> 8) as u8;
        if self.flags & 4 != 0 {
            r[7] = (block / 4) as u16;
        }
        self.decoded.copy_within(BLOCK.., 0);
        self.fresh = false;
        let mut before = [self.decoded[KEPT - 1], self.decoded[KEPT - 2]].map(i32::from);
        let (shift, filter) = ((header & 0xF) as u8, (header >> 4 & 7).min(4) as u8);
        let decoded = &mut self.decoded[KEPT..];
        let samples = |&h: &u16| [h << 12, h << 8 & 0xF000, h << 4 & 0xF000, h & 0xF000].map(|v| v as i16);
        if filter == 0 {
            // None depends on those before it. Voices that play nothing mostly go around in such a block.
            let shift = shift_of(shift);
            for (out, h) in decoded.as_chunks_mut().0.iter_mut().zip(&data[1..]) {
                *out = samples(h).map(|v| v >> shift);
            }
            return;
        }
        let mut out = decoded.iter_mut();
        decode_block(shift, filter, data[1..].iter().flat_map(samples).map(i32::from), &mut before, |v| {
            *out.next().expect("as many as there are") = v;
        });
    }

    /// Makes `samples` samples, with the envelope but not the volumes, those of a block at a time;
    /// whether the sample's end was reached. `modulator` is the voice before, if it changes the pitch.
    ///
    /// It stops where it is to read RAM that `written` has, with the number of the sample.
    #[expect(clippy::too_many_arguments)]
    pub fn play<const N: usize>(
        &mut self,
        r: &mut [u16; 8],
        memory: &mut Memory,
        written: &Written,
        modulator: Option<&[i32; N]>,
        noise: Option<&[i32; N]>,
        out: &mut [i32; N],
        samples: usize,
    ) -> Result<bool, usize> {
        const END: u32 = (BLOCK as u32) << 12;
        let samples = if N == 1 { 1 } else { samples.min(N) };
        let mut ended = false;
        let mut done = 0;
        while done < samples {
            if self.fresh {
                if done > 0 && written.has(self.block) {
                    return Err(done);
                }
                self.read_block(r, memory);
            }
            let step = match modulator {
                Some(v) => ((i32::from(r[2] as i16) * (v[done] + 0x8000)) >> 15) as u32 & 0xFFFF,
                None => u32::from(r[2]),
            };
            let step = step.min(0x4000);
            let mut count = if N == 1 || modulator.is_some() { 1 } else { (samples - done) as u32 };
            if N > 1 && self.place + step * (count - 1) >= END {
                count = (END - self.place).div_ceil(step);
            }
            let out = &mut out[done..][..count as usize];
            if self.is_off() {
                // Voices that are off go on reading, which can request interrupts, but nothing is heard.
                out.fill(0);
            } else {
                match noise {
                    Some(noise) => out.copy_from_slice(&noise[done..][..count as usize]),
                    None => self.interpolate(step, out),
                }
                self.fade(r, out);
            }
            self.place += step * count;
            done += count as usize;
            if self.place >= END {
                self.place -= END;
                self.block = (self.block + 8) % RAM_SIZE;
                self.fresh = true;
                if self.flags & 1 != 0 {
                    ended = true;
                    self.block = (usize::from(r[7]) * 4) & !7;
                    if self.flags & 2 == 0 {
                        self.phase = Phase::Off;
                        self.envelope.level = 0;
                    }
                }
            }
        }
        Ok(ended)
    }

    /// Multiplies samples by the envelope, which goes on with each of them.
    #[inline(always)]
    fn fade(&mut self, r: &[u16; 8], samples: &mut [i32]) {
        let mut level = self.envelope.level;
        let mut done = self.go_on(r, samples.len());
        if done == samples.len() {
            samples.iter_mut().for_each(|v| *v = times(*v, level));
            return;
        }
        // The level often changes every few samples: first where, then all products together.
        let mut levels = [level; AT_ONCE + SHORT];
        while done < samples.len() {
            level = self.envelope.level;
            let count = self.go_on(r, samples.len() - done);
            // Chance has it how many of a few there are: all of them are written.
            levels[done..][..SHORT].fill(level);
            if count > SHORT {
                levels[done + SHORT..done + count].fill(level);
            }
            done += count;
        }
        for (v, level) in samples.iter_mut().zip(levels) {
            *v = times(*v, level);
        }
    }

    /// Has the envelope go on by samples up to the one after which its level changes, or by `most`,
    /// above 0: how many.
    #[inline(always)]
    fn go_on(&mut self, r: &[u16; 8], most: usize) -> usize {
        let Some(rate) = self.rate(r) else { return most };
        // A register that was written may have ended the part: that is noticed after a sample.
        let most = if self.next_phase(r).is_some() { 1 } else { most };
        let count = self.envelope.go_on(rate, most as u32);
        if let Some(next) = self.next_phase(r) {
            self.phase = next;
            self.envelope.restart();
        }
        count as usize
    }

    /// Samples of the block from the place on, `step` apart, between those that it has.
    #[inline(always)]
    fn interpolate(&self, step: u32, out: &mut [i32]) {
        let mut place = self.place;
        for v in out {
            let (at, weights) = ((place >> 12) as usize, &WEIGHTS[(place >> 4 & 0xFF) as usize]);
            let samples: &[i16; 4] = self.decoded[at..].first_chunk().expect("the block's last");
            let weighed: [i32; 4] = std::array::from_fn(|i| times(weights[i].into(), samples[i].into()));
            *v = weighed.iter().sum();
            place += step;
        }
    }

    /// Has the volumes go on for `samples` samples without any.
    #[inline(always)]
    pub fn pass(&mut self, r: &[u16], samples: usize) {
        for (volume, &register) in self.volumes.iter_mut().zip(r) {
            for _ in 0..if Volume::sweeps(register) { samples } else { 1 } {
                volume.step(register);
            }
        }
    }

    /// Adds the samples `v`, with the voice's volumes, to `dry` and to `wet`, left and right, where
    /// they are heard.
    #[inline(always)]
    pub fn add_to<const N: usize>(
        &mut self,
        r: &[u16],
        v: &[i32],
        dry: &mut [[i32; N]; 2],
        wet: &mut [[i32; N]; 2],
        heard: (bool, bool),
    ) {
        let mask = |heard: bool| -i32::from(heard);
        let (is_dry, is_wet) = (mask(heard.0), mask(heard.1));
        for side in 0..2 {
            let (volume, register) = (&mut self.volumes[side], r[side]);
            let sums = dry[side].iter_mut().zip(&mut wet[side]).zip(v);
            if Volume::sweeps(register) {
                for ((dry, wet), &v) in sums {
                    let v = times(v, volume.step(register));
                    *dry += v & is_dry;
                    *wet += v & is_wet;
                }
            } else {
                let volume = volume.step(register);
                for ((dry, wet), &v) in sums {
                    let v = times(v, volume);
                    *dry += v & is_dry;
                    *wet += v & is_wet;
                }
            }
        }
    }

    /// How the envelope changes in its part, if it does.
    fn rate(&self, r: &[u16]) -> Option<Rate> {
        let (attack, sustain) = (r[4], r[5]);
        Some(match self.phase {
            Phase::Attack => Rate {
                bits: attack >> 8 & 0x7F,
                mask: 0x7F,
                exponential: attack & 0x8000 != 0,
                down: false,
                negative: false,
            },
            Phase::Decay => {
                Rate { bits: attack >> 2 & 0x3C, mask: 0x7F, exponential: true, down: true, negative: false }
            }
            Phase::Sustain => Rate {
                bits: sustain >> 6 & 0x7F,
                mask: 0x7F,
                exponential: sustain & 0x8000 != 0,
                down: sustain & 0x4000 != 0,
                negative: false,
            },
            Phase::Release => Rate {
                bits: sustain << 2 & 0x7C,
                mask: 0x7C,
                exponential: sustain & 0x20 != 0,
                down: true,
                negative: false,
            },
            Phase::Off => return None,
        })
    }

    /// The envelope's part after this one, if the level has got there.
    fn next_phase(&self, r: &[u16]) -> Option<Phase> {
        match self.phase {
            Phase::Attack if self.envelope.level >= 0x7FFF => Some(Phase::Decay),
            Phase::Decay if self.envelope.level <= (i32::from(r[4] & 0xF) + 1) * 0x800 => Some(Phase::Sustain),
            Phase::Release if self.envelope.level == 0 => Some(Phase::Off),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn samples_fade_together_as_they_do_alone() {
        let mut rng = Rng(1);
        let (mut parts, mut unheard) = (0, 0);
        for _ in 0..500 {
            let mut together = Voice::default();
            let mut r = [0; 8];
            together.start(&r);
            for _ in 0..60 {
                // Mostly rates at which the level changes every few samples, in one part after the other.
                match rng.next() % 16 {
                    0..4 => {
                        r[4] = rng.next() as u16 & if rng.next().is_multiple_of(4) { 0xFFFF } else { 0xBFFF };
                        r[5] = rng.next() as u16 & if rng.next().is_multiple_of(4) { 0xFFFF } else { 0xEFEF };
                    }
                    4 => together.set_level(rng.next() as i16),
                    5 => together.release(),
                    6 => together.start(&r),
                    _ => {}
                }
                let mut alone = together.clone();
                let mut samples = [0; AT_ONCE];
                samples.fill_with(|| i32::from(rng.next() as i16));
                let samples = &mut samples[..1 + rng.next() as usize % AT_ONCE];
                let expected: Vec<i32> = samples
                    .iter()
                    .map(|&v| {
                        let v = (v * alone.envelope.level) >> 15;
                        if let Some(rate) = alone.rate(&r) {
                            alone.envelope.step(rate);
                            if let Some(next) = alone.next_phase(&r) {
                                alone.phase = next;
                                alone.envelope.restart();
                                parts += 1;
                            }
                        }
                        v
                    })
                    .collect();
                together.fade(&r, samples);
                assert_eq!((&*samples, &together), (&expected[..], &alone), "{r:X?}");
                unheard += u32::from(together.is_off());
            }
        }
        assert!(parts > 3000 && (300..15_000).contains(&unheard), "{parts}, {unheard}");
    }

    #[test]
    fn blocks_are_decoded_as_sample_by_sample() {
        let mut rng = Rng(1);
        let mut memory = Memory { ram: Box::new([0; RAM_SIZE]), irq_address: u32::MAX, hit: false };
        let mut voice = Voice { block: 0x1238, ..Voice::default() };
        let (mut clamped, mut unfiltered) = (0, 0);
        for n in 0..5000 {
            memory.ram[voice.block..][..8].fill_with(|| rng.next() as u16);
            // The numbers from 5 on, of which there are no filters, stand for the last one.
            let (shift, filter) = (n % 16, (rng.next() % 5) as i32);
            memory.ram[voice.block] = (shift | (filter + i32::from(filter == 4 && n % 3 == 0) * 3) << 4) as u16;
            let data = &memory.ram[voice.block + 1..][..7];
            let [mut older, mut last] = [1, 0].map(|i| i32::from(voice.decoded[KEPT + BLOCK - 1 - i]));
            let expected: Vec<i32> = (0..BLOCK)
                .map(|i| {
                    let v =
                        i32::from((data[i / 4] >> (4 * (i % 4)) << 12) as i16) >> if shift > 12 { 9 } else { shift };
                    let (first, second) = [(0, 0), (60, 0), (115, -52), (98, -55), (122, -60)][filter as usize];
                    let v = v + ((last * first + older * second + 32) >> 6);
                    clamped += u32::from(clamp(v) != v);
                    (last, older) = (clamp(v), last);
                    last
                })
                .collect();
            let kept = voice.decoded[BLOCK..].to_vec();
            voice.read_block(&mut [0; 8], &mut memory);
            assert_eq!(voice.decoded[..KEPT], kept);
            assert!(voice.decoded[KEPT..].iter().map(|&v| i32::from(v)).eq(expected), "shift {shift}, filter {filter}");
            unfiltered += u32::from(filter == 0);
        }
        assert!(clamped > 1000 && unfiltered > 500, "{clamped}, {unfiltered}");
    }
}
