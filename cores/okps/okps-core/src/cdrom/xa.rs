//! Compressed audio in the sectors of a disc (XA-ADPCM), as the controller decodes it and brings it
//! to the SPU's 44100 samples a second.

use serde::{Deserialize, Serialize};

use super::tables::RESAMPLE;
use crate::spu::{clamp, decode_block, weighed};

const RING: usize = 32;

/// The weights of [`RESAMPLE`] for the samples in the ring from the oldest on, the first of which have none.
static WEIGHTS: [[i16; RING]; RESAMPLE.len()] = {
    let mut weights = [[0; RING]; RESAMPLE.len()];
    let mut i = 0;
    while i < RESAMPLE.len() * RESAMPLE[0].len() {
        let (n, last) = (i / RESAMPLE[0].len(), i % RESAMPLE[0].len());
        weights[n][RING - 1 - last] = RESAMPLE[n][last];
        i += 1;
    }
    weights
};

/// The decoder: what it keeps from sector to sector.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Decoder {
    /// The last two samples of each side.
    before: [[i32; 2]; 2],
    /// The last samples of 37800 a second, left and right.
    ring: [[i16; 2]; RING],
    at: usize,
    /// How many of six samples came.
    step: usize,
}

impl Decoder {
    /// Decodes the sector `raw`, whose coding byte says how, and gives its samples to `out`.
    pub fn sector(&mut self, raw: &[u8], out: &mut Vec<[i16; 2]>) {
        let coding = raw[19];
        let stereo = coding & 3 == 1;
        let slow = coding & 0xC == 4;
        let wide = coding & 0x30 == 0x10;
        for portion in raw[24..][..18 * 128].chunks_exact(128) {
            let (headers, data) = portion.split_at(16);
            let mut blocks = [[0i16; 28]; 8];
            let count = if wide { 4 } else { 8 };
            for (n, block) in blocks.iter_mut().enumerate().take(count) {
                let header = headers[4 + n];
                let side = if stereo { n & 1 } else { 0 };
                let (shift, filter) = (header & 0xF, header >> 4 & 3);
                let mut i = 0;
                let mut put = |v| {
                    block[i] = v;
                    i += 1;
                };
                if wide {
                    let samples = (0..28).map(|j| i32::from(data[4 * j + n] as i8) << 8);
                    decode_block(shift, filter, samples, &mut self.before[side], &mut put);
                } else {
                    let samples = (0..28).map(|j| {
                        let nibbles = data[4 * j + n / 2];
                        i32::from((if n & 1 == 0 { nibbles << 4 } else { nibbles & 0xF0 }) as i8) << 8
                    });
                    decode_block(shift, filter, samples, &mut self.before[side], &mut put);
                }
            }
            if stereo {
                for pair in blocks[..count].chunks_exact(2) {
                    for (&l, &r) in pair[0].iter().zip(&pair[1]) {
                        self.put([l, r], slow, out);
                    }
                }
            } else {
                for &v in blocks[..count].iter().flatten() {
                    self.put([v, v], slow, out);
                }
            }
        }
    }

    /// Takes a sample; one of 18900 a second counts twice.
    fn put(&mut self, v: [i16; 2], slow: bool, out: &mut Vec<[i16; 2]>) {
        for _ in 0..if slow { 2 } else { 1 } {
            self.ring[self.at % RING] = v;
            self.at = (self.at + 1) % RING;
            self.step += 1;
            if self.step == 6 {
                self.step = 0;
                let (new, old) = self.ring.split_at(self.at);
                let mut samples = [[0; 2]; RING];
                samples[..old.len()].copy_from_slice(old);
                samples[old.len()..].copy_from_slice(new);
                let mut sides = [[0; RING]; 2];
                for (i, [l, r]) in samples.into_iter().enumerate() {
                    (sides[0][i], sides[1][i]) = (l, r);
                }
                for weights in &WEIGHTS {
                    let sample = |side: usize| clamp(weighed(&sides[side], weights) >> 15) as i16;
                    out.push([sample(0), sample(1)]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn a_sector_gives_its_length_in_samples() {
        let mut raw = [0; 2352];
        raw[19] = 1;
        for portion in raw[24..][..18 * 128].chunks_exact_mut(128) {
            // No filter and no shift: samples of $3000 at the left, 0 at the right. The filter takes a
            // tenth away.
            portion[16..].fill(0x03);
        }
        let mut out = Vec::new();
        Decoder::default().sector(&raw, &mut out);
        assert_eq!(out.len(), 18 * 4 * 28 * 7 / 6);
        assert!(out[100..].iter().all(|s| s[0].abs_diff(0x2B80) < 0x100 && s[1] == 0), "{:X?}", &out[100..110]);
    }

    #[test]
    fn samples_are_weighed_with_those_before() {
        let mut rng = Rng(1);
        let mut decoder = Decoder::default();
        let (mut came, mut out) = (vec![[0i16; 2]; 28], Vec::new());
        for n in 0..6000 {
            // The largest sums are of samples as large as they get with the signs of the weights.
            let weights = &RESAMPLE[n / 60 % 7];
            let largest = if weights[(6000 - n) % 60 % 29] < 0 { i16::MIN } else { i16::MAX };
            let v =
                if n % 120 < 60 { [largest, -largest.saturating_add(1)] } else { [rng.next(); 2].map(|v| v as i16) };
            decoder.put(v, false, &mut out);
            came.push(v);
            if n % 6 == 5 {
                let last = &came[came.len() - 29..];
                let expected: Vec<[i16; 2]> = RESAMPLE
                    .iter()
                    .map(|weights| {
                        [0, 1].map(|side| {
                            let products =
                                last.iter().rev().zip(weights).map(|(v, &w)| i64::from(v[side]) * i64::from(w));
                            (products.sum::<i64>() >> 15).clamp(-0x8000, 0x7FFF) as i16
                        })
                    })
                    .collect();
                assert_eq!(std::mem::take(&mut out), expected, "after sample {n}");
            }
        }
    }
}
