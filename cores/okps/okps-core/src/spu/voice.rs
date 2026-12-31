//! A voice: samples of 4 bits, predicted from the two before, that play at any pitch.

use serde::{Deserialize, Serialize};

use super::envelope::{Level, Rate, SHORT, Volume};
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

impl Phase {
    /// The part after this one, if `level` ends it.
    fn after(self, level: i32, r: &[u16; 8]) -> Option<Phase> {
        match self {
            Phase::Attack if level >= 0x7FFF => Some(Phase::Decay),
            Phase::Decay if level <= Self::sustained(r) => Some(Phase::Sustain),
            Phase::Release if level == 0 => Some(Phase::Off),
            _ => None,
        }
    }

    /// The level that decay ends at.
    fn sustained(r: &[u16; 8]) -> i32 {
        (i32::from(r[4] & 0xF) + 1) * 0x800
    }

    /// The levels, both left out, between which each step leaves the voice in it.
    fn within(self, r: &[u16; 8]) -> (i32, i32) {
        match self {
            Phase::Attack => (i32::MIN, 0x7FFF),
            Phase::Decay => (Self::sustained(r), i32::MAX),
            // No step leads below 0.
            Phase::Release => (0, i32::MAX),
            Phase::Sustain | Phase::Off => (i32::MIN, i32::MAX),
        }
    }
}

/// Samples in a block of 8 halfwords.
const BLOCK: usize = 28;
/// The end of the places in a block, with 12 bits of fraction.
const END: u32 = (BLOCK as u32) << 12;
/// Samples of the block before that the interpolation needs.
const KEPT: usize = 3;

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
        let samples = if N == 1 { 1 } else { samples.min(N) };
        if self.is_off() && modulator.is_none() {
            out[..samples].fill(0);
            return self.play_unheard(r, memory, written, samples as u32);
        }
        // First the samples and the envelope's levels of all, then their products.
        let (mut plain, mut levels) = ([0; N], [0; AT_ONCE + SHORT]);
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
            let next = done + count as usize;
            if self.is_off() {
                // Voices that are off go on reading, which can request interrupts, but nothing is heard.
                plain[done..next].fill(0);
            } else {
                match noise {
                    Some(noise) => plain[done..next].copy_from_slice(&noise[done..next]),
                    None => self.interpolate(step, &mut plain[done..next]),
                }
                if N == 1 {
                    levels[0] = self.envelope.level;
                    self.step(r);
                } else {
                    self.levels(r, &mut levels, done, next);
                }
            }
            self.place += step * count;
            done = next;
            if self.place >= END {
                self.place -= END;
                ended |= self.end_block(r);
            }
        }
        for (out, (v, level)) in out.iter_mut().zip(plain.into_iter().zip(levels)) {
            *out = times(v, level);
        }
        Ok(ended)
    }

    /// The block is over, and the next one is to be read; whether it was the sample's last.
    #[inline(always)]
    fn end_block(&mut self, r: &[u16; 8]) -> bool {
        self.block = (self.block + 8) % RAM_SIZE;
        self.fresh = true;
        let ended = self.flags & 1 != 0;
        if ended {
            self.block = (usize::from(r[7]) * 4) & !7;
            if self.flags & 2 == 0 {
                self.phase = Phase::Off;
                self.envelope.level = 0;
            }
        }
        ended
    }

    /// [`Voice::play`] for a voice that is off, as most of them are most of the time. It goes on reading, which can
    /// request interrupts, but nothing is heard: only the blocks that it comes to matter.
    #[inline(always)]
    fn play_unheard(
        &mut self,
        r: &mut [u16; 8],
        memory: &mut Memory,
        written: &Written,
        samples: u32,
    ) -> Result<bool, usize> {
        if self.fresh {
            self.read_block(r, memory);
        }
        let step = u32::from(r[2]).min(0x4000);
        // Where the last sample is, from the start of the block.
        let mut last = self.place + step * (samples - 1);
        let (mut ended, mut blocks) = (false, 0);
        while last >= END {
            last -= END;
            blocks += 1;
            ended |= self.end_block(r);
            if written.has(self.block) {
                return Err((blocks * END - self.place).div_ceil(step) as usize);
            }
            self.read_block(r, memory);
        }
        self.place = last + step;
        if self.place >= END {
            self.place -= END;
            ended |= self.end_block(r);
        }
        Ok(ended)
    }

    /// Has the envelope go on by a sample.
    #[inline(always)]
    fn step(&mut self, r: &[u16; 8]) {
        if let Some(rate) = self.rate(r) {
            self.envelope.step(rate);
            self.end_part(r);
        }
    }

    /// Goes on to the next part of the envelope if this one is over.
    fn end_part(&mut self, r: &[u16; 8]) {
        if let Some(next) = self.phase.after(self.envelope.level, r) {
            self.phase = next;
            self.envelope.restart();
        }
    }

    /// Has the envelope go on by the samples from `done` to `count`, and puts the level of each into
    /// `levels`, where [`SHORT`] more may change.
    fn levels(&mut self, r: &[u16; 8], levels: &mut [i32; AT_ONCE + SHORT], mut done: usize, count: usize) {
        while done < count {
            let Some(rate) = self.rate(r) else {
                return levels[done..count].fill(self.envelope.level);
            };
            // A register that was written may have ended the part: that is noticed after a sample.
            let most = if self.phase.after(self.envelope.level, r).is_some() { done + 1 } else { count };
            done = self.envelope.run(rate, self.phase.within(r), levels, done, most);
            self.end_part(r);
        }
    }

    /// Samples of the block from the place on, `step` apart, between those that it has.
    #[inline(always)]
    fn interpolate(&self, step: u32, out: &mut [i32]) {
        let place = |i: usize| self.place + step * i as u32;
        if out.len() < 8 {
            out.iter_mut().enumerate().for_each(|(i, v)| *v = self.sample(place(i)));
            return;
        }
        let last = out.len() - 8;
        for i in (0..last).step_by(8) {
            *out[i..].first_chunk_mut().expect("the last 8 come after them") = self.eight_samples(place(i), step);
        }
        *out.last_chunk_mut().expect("8 or more") = self.eight_samples(place(last), step);
    }

    /// The sample at `place`.
    #[inline(always)]
    fn sample(&self, place: u32) -> i32 {
        let (at, weights) = ((place >> 12) as usize, &WEIGHTS[(place >> 4 & 0xFF) as usize]);
        let samples: &[i16; 4] = self.decoded[at..].first_chunk().expect("the block's last");
        (0..4).map(|i| times(weights[i].into(), samples[i].into())).sum()
    }

    /// The samples from `place` on, `step` apart.
    #[inline(always)]
    fn eight_samples(&self, place: u32, step: u32) -> [i32; 8] {
        let places: [u32; 8] = std::array::from_fn(|i| place + step * i as u32);
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            use std::arch::x86_64::{
                __m128i, __m256i, _mm_castpd_si128, _mm_castsi128_pd, _mm_loadh_pd, _mm_loadl_epi64, _mm256_and_si256,
                _mm256_hadd_epi32, _mm256_madd_epi16, _mm256_mullo_epi16, _mm256_set_m128i, _mm256_set1_epi16,
                _mm256_srai_epi32, _mm256_storeu_si256, _mm256_sub_epi32,
            };
            assert!(step <= 0x4000 && place + 7 * step < END, "{place:X}, {step:X}");
            // SAFETY: the build enables AVX2 (see the cfg above). Each load reads 4 numbers with no alignment:
            // weights, or decoded samples from one of a block on, all places being in it, after whose last there
            // are KEPT more.
            unsafe {
                let two = |a: *const i16, b: *const i16| -> __m128i {
                    let a = _mm_castsi128_pd(_mm_loadl_epi64(a.cast()));
                    _mm_castpd_si128(_mm_loadh_pd(a, b.cast()))
                };
                let samples = |i: usize| self.decoded.as_ptr().add((places[i] >> 12) as usize);
                let weights = |i: usize| WEIGHTS[(places[i] >> 4 & 0xFF) as usize].as_ptr();
                // Of each sample two sums of two products each, times $8000, of which the lower 15 bits are lost.
                let sums = |i: usize| -> __m256i {
                    let v = _mm256_set_m128i(two(samples(i + 4), samples(i + 5)), two(samples(i), samples(i + 1)));
                    let w = _mm256_set_m128i(two(weights(i + 4), weights(i + 5)), two(weights(i), weights(i + 1)));
                    let lost = _mm256_and_si256(_mm256_mullo_epi16(v, w), _mm256_set1_epi16(0x7FFF));
                    _mm256_sub_epi32(_mm256_madd_epi16(v, w), _mm256_madd_epi16(lost, _mm256_set1_epi16(1)))
                };
                let sums = _mm256_srai_epi32::<15>(_mm256_hadd_epi32(sums(0), sums(2)));
                let mut out = [0; 8];
                _mm256_storeu_si256(out.as_mut_ptr().cast(), sums);
                out
            }
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        places.map(|place| self.sample(place))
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
}

#[cfg(test)]
mod tests {
    use super::super::CAPTURED;
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn levels_go_on_together_as_they_do_alone() {
        let mut rng = Rng(1);
        let (mut parts, mut unheard) = (0, 0);
        for _ in 0..600 {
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
                let mut levels = [0; AT_ONCE + SHORT];
                let from = rng.next() as usize % AT_ONCE;
                let count = from + 1 + rng.next() as usize % (AT_ONCE - from);
                let expected: Vec<i32> = (from..count)
                    .map(|_| {
                        let (level, phase) = (alone.envelope.level, alone.phase);
                        alone.step(&r);
                        parts += u32::from(alone.phase != phase);
                        level
                    })
                    .collect();
                together.levels(&r, &mut levels, from, count);
                assert_eq!((&levels[from..count], &together), (&expected[..], &alone), "{r:X?}");
                assert_eq!(levels[..from], [0; AT_ONCE][..from]);
                unheard += u32::from(together.is_off());
            }
        }
        assert!(parts > 3000 && (300..15_000).contains(&unheard), "{parts}, {unheard}");
    }

    #[test]
    fn samples_lie_between_four_of_the_block() {
        let mut rng = Rng(5);
        let mut last = 0;
        for n in 0..20_000 {
            let mut to = |most: u32| rng.next() % most;
            let mut voice = Voice { place: to(END), ..Voice::default() };
            // Loud ones have the largest sums.
            voice
                .decoded
                .fill_with(|| if n % 2 == 0 { to(0x1_0000) as i16 } else { [i16::MIN, i16::MAX][to(2) as usize] });
            let step = [0, 0x4000, to(0x400), to(0x4001)][to(4) as usize];
            let most = (END - 1 - voice.place).checked_div(step).unwrap_or(u32::MAX).min(AT_ONCE as u32 - 1);
            let count = 1 + if to(2) == 0 { most } else { to(most + 1) };
            let expected: Vec<i32> = (0..count)
                .map(|i| {
                    let place = voice.place + step * i;
                    let (at, fraction) = ((place >> 12) as usize, (place >> 4 & 0xFF) as usize);
                    let weights =
                        [GAUSS[0xFF - fraction], GAUSS[0x1FF - fraction], GAUSS[0x100 + fraction], GAUSS[fraction]];
                    weights.iter().zip(&voice.decoded[at..]).map(|(&w, &v)| (i32::from(w) * i32::from(v)) >> 15).sum()
                })
                .collect();
            let mut out = vec![0; count as usize];
            voice.interpolate(step, &mut out);
            assert_eq!(out, expected, "{:X} by {step:X}", voice.place);
            last += u32::from(voice.place + step * (count - 1) >= END - 0x1000);
        }
        assert!(last > 1000, "{last}");
    }

    #[test]
    fn a_voice_that_is_off_goes_on_as_sample_by_sample() {
        let mut rng = Rng(3);
        let mut memory = Memory { ram: Box::new([0; RAM_SIZE]), irq_address: u32::MAX, hit: false };
        memory.ram.fill_with(|| rng.next() as u16);
        let mut voice = Voice::default();
        let mut r = [0; 8];
        let (mut hits, mut ends, mut stopped) = (0, 0, 0);
        for n in 0..20_000 {
            let mut to = |most: u32| rng.next() % most;
            if to(8) == 0 {
                r[2] = [0, 1, 0x1000, 0x4000, to(0x1000) as u16, to(0x1_0000) as u16][to(6) as usize];
                r[7] = to(0x1_0000) as u16;
                voice.block = (to(RAM_SIZE as u32) & !7) as usize;
            }
            // Some samples repeat a block, as those do that make voices silent.
            if to(4) == 0 {
                memory.ram[voice.block] = (to(8) << 8) as u16;
            }
            // The interrupt's address, and what is written meanwhile, are often in the next block.
            let near = (voice.block as u32 + 8 * to(3)) % RAM_SIZE as u32;
            (memory.irq_address, memory.hit) = (if to(2) == 0 { u32::MAX } else { near / 4 + to(2) }, false);
            let at = if to(2) == 0 { CAPTURED } else { near as usize % CAPTURED };
            let written =
                Written { captured: (at, if to(4) == 0 { to(AT_ONCE as u32 + 1) as usize } else { 0 }), echoes: None };
            if to(16) == 0 {
                voice.block = (to(4 * CAPTURED as u32) & !7) as usize;
                voice.fresh = true;
            }

            let samples = 1 + to(AT_ONCE as u32) as usize;
            let (mut alone, mut registers) = (voice.clone(), r);
            let (mut out, mut silence) = ([1; AT_ONCE], [1; AT_ONCE]);
            // With a voice before it that changes no pitch, one sample is made after the other.
            let still = Some(&[0; AT_ONCE]);
            r[2] &= 0x7FFF;
            registers[2] = r[2];
            let expected = alone.play(&mut registers, &mut memory, &written, still, None, &mut silence, samples);
            let hit = std::mem::take(&mut memory.hit);
            let ended = voice.play(&mut r, &mut memory, &written, None, None, &mut out, samples);
            assert_eq!(ended, expected, "round {n}: {samples} samples");
            if ended.is_err() {
                // All start again then, for fewer.
                stopped += 1;
                (voice, r) = (alone, registers);
                continue;
            }
            assert!(voice == alone && r == registers && memory.hit == hit, "round {n}: {samples} samples");
            assert_eq!(out[..samples], silence[..samples]);
            hits += u32::from(memory.hit);
            ends += u32::from(ended == Ok(true));
        }
        assert!(hits > 500 && ends > 500 && stopped > 100, "{hits}, {ends}, {stopped}");
    }

    #[test]
    fn a_voice_that_is_off_follows_the_one_before_it() {
        let mut rng = Rng(7);
        // None of the blocks is a sample's last.
        let mut memory = Memory { ram: Box::new([0; RAM_SIZE]), irq_address: u32::MAX, hit: false };
        let before: [i32; AT_ONCE] = std::array::from_fn(|_| i32::from(rng.next() as i16));
        let (mut voice, mut r) = (Voice::default(), [0; 8]);
        r[2] = 0x1800;
        let written = Written { captured: (CAPTURED, 0), echoes: None };
        let ended = voice.play(&mut r, &mut memory, &written, Some(&before), None, &mut [1; AT_ONCE], AT_ONCE);
        assert_eq!(ended, Ok(false));
        let way: i32 = before.iter().map(|v| (0x1800 * (v + 0x8000)) >> 15).sum();
        assert_eq!(voice.block as u32 / 8 * END + voice.place, way as u32);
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
