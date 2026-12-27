//! A voice: samples of 4 bits, predicted from the two before, that play at any pitch.

use serde::{Deserialize, Serialize};

use super::envelope::{Level, Rate, Volume};
use super::tables::GAUSS;
use super::{Memory, RAM_SIZE, clamp, times};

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
    last: i32,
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
    let shift = if shift > 12 { 9 } else { shift };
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

    pub fn last(&self) -> i32 {
        self.last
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
        let mut before = [self.decoded[KEPT - 1], self.decoded[KEPT - 2]].map(i32::from);
        let filter = (header >> 4 & 7).min(4) as u8;
        let mut at = KEPT;
        let samples = data[1..].iter().flat_map(|&h| [h << 12, h << 8 & 0xF000, h << 4 & 0xF000, h & 0xF000]);
        let samples = samples.map(|v| i32::from(v as i16));
        decode_block((header & 0xF) as u8, filter, samples, &mut before, |v| {
            self.decoded[at] = v;
            at += 1;
        });
        self.fresh = false;
    }

    /// The next sample, with the envelope but not the volumes, and whether the sample's end was
    /// reached. `modulator` is the voice before, if it changes the pitch.
    #[inline]
    pub fn sample(
        &mut self,
        r: &mut [u16],
        memory: &mut Memory,
        modulator: Option<i32>,
        noise: Option<i32>,
    ) -> (i32, bool) {
        if self.fresh {
            self.read_block(r, memory);
        }
        // Voices that are off go on reading, which can request interrupts, but nothing is heard.
        if self.envelope.level == 0 && self.phase == Phase::Off {
            self.last = 0;
        } else {
            let v = noise.unwrap_or_else(|| {
                let (at, i) = ((self.place >> 12) as usize, (self.place >> 4 & 0xFF) as usize);
                let s = &self.decoded[at..][..4];
                let weigh = |gauss: usize, s: i16| times(i32::from(GAUSS[gauss]), i32::from(s));
                weigh(0xFF - i, s[0]) + weigh(0x1FF - i, s[1]) + weigh(0x100 + i, s[2]) + weigh(i, s[3])
            });
            self.last = times(v, self.envelope.level);
            self.step_envelope(r);
        }

        let mut step = u32::from(r[2]);
        if let Some(v) = modulator {
            step = ((i32::from(r[2] as i16) * (v + 0x8000)) >> 15) as u32 & 0xFFFF;
        }
        self.place += step.min(0x4000);
        let mut end = false;
        if self.place >= (BLOCK as u32) << 12 {
            self.place -= (BLOCK as u32) << 12;
            self.block = (self.block + 8) % RAM_SIZE;
            self.fresh = true;
            if self.flags & 1 != 0 {
                end = true;
                self.block = (usize::from(r[7]) * 4) & !7;
                if self.flags & 2 == 0 {
                    self.phase = Phase::Off;
                    self.envelope.level = 0;
                }
            }
        }
        (self.last, end)
    }

    /// The sample `v` with the voice's volumes, left and right.
    #[inline(always)]
    pub fn sides(&mut self, r: &[u16], v: i32) -> [i32; 2] {
        [times(v, self.volumes[0].step(r[0])), times(v, self.volumes[1].step(r[1]))]
    }

    #[inline(always)]
    fn step_envelope(&mut self, r: &[u16]) {
        let (attack, sustain) = (r[4], r[5]);
        let rate = match self.phase {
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
            Phase::Off => return,
        };
        self.envelope.step(rate);
        let next = match self.phase {
            Phase::Attack if self.envelope.level >= 0x7FFF => Phase::Decay,
            Phase::Decay if self.envelope.level <= (i32::from(attack & 0xF) + 1) * 0x800 => Phase::Sustain,
            Phase::Release if self.envelope.level == 0 => Phase::Off,
            _ => return,
        };
        self.phase = next;
        self.envelope.restart();
    }
}
