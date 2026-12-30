//! The YM2612: six channels of four operators each.
//!
//! The game only sees the timers, in the status. They run up to now, while each channel waits
//! until a write changes what it plays, or somebody wants the samples, and then makes all that it
//! owes. The DAC's values, which come every few samples, change no channel.
//!
//! An operator is a phase generator, which counts through a sine at a speed made of the
//! channel's frequency, its own detune and multiple and the LFO, and an envelope generator,
//! which attenuates it. A channel's algorithm says which operators modulate the phase of others
//! and which are heard. The chip works on the operators in the order 1, 3, 2, 4, so that
//! operator 3 hears what operator 2 made for the sample before.
//!
//! References:
//! - the registers: the chip's chapter of the console's technical manual
//!   (<https://www.smspower.org/maxim/Documents/YM2612>);
//! - the envelopes, the sine, the power table and the phase's bits: Nemesis' tests of the chip in
//!   the SpritesMind forum, <https://gendev.spritesmind.net/forum/viewtopic.php?t=386>, with
//!   `&start=105` for the envelopes, 150 for the operators, 165 for the phase and 405 for SSG-EG;
//! - detune and the LFO, which it gives in Hz, cents and dB for a clock of 8 MHz: the YM2608's
//!   manual (<https://csclub.uwaterloo.ca/~pbarfuss/YM2608J_Translated.PDF>). It gives how far
//!   the LFO turns the frequency at most; that the steps up to there are even is a guess;
//! - the converter's 9 bits: <https://md.railgun.works/index.php?title=YM2612>.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// Clocks of the 68000 per sample.
pub const CPU_CLOCKS: u32 = 144;
/// Samples during which the chip says that it is busy with a write, times 24: it works on one
/// operator at a time, and is busy for 32 of them.
pub const BUSY_CLOCKS: u32 = 32 * 6;

/// The attenuation at which the envelope is silent.
const SILENT: u16 = 0x3FF;

/// The attenuation of [`Held`] from which on nothing is left of an operator, whatever the sine adds: 13
/// halvings of 13 bits.
const NOTHING: u32 = 13 << 8;

/// The operators that are heard themselves, as bits, by the algorithm.
const HEARD: [u8; 8] = [0b1000, 0b1000, 0b1000, 0b1000, 0b1010, 0b1110, 0b1110, 0b1111];

/// Set in [`SINE`] for the half that is below 0, and in what [`POWER`] is then looked up with.
const BELOW: usize = 0x2000;

/// A sine as attenuation, in 1/256 of a halving, and [`BELOW`]. The chip has a quarter, and reads it
/// backwards for the second.
static SINE: LazyLock<[u16; 0x400]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let quarter = if i & 0x100 != 0 { !i & 0xFF } else { i & 0xFF };
        let angle = (2 * quarter + 1) as f64 * std::f64::consts::PI / 1024.0;
        (-angle.sin().log2() * 256.0).round() as u16 | if i & 0x200 != 0 { BELOW as u16 } else { 0 }
    })
});

/// What is left of an amplitude by its attenuation, in 1/256 of a halving, and [`BELOW`]. The chip has a
/// table of one halving, shifts by the rest, and gives it the sign.
static POWER: LazyLock<[i16; 2 * BELOW]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let part = (2048.0 * (-((i & 0xFF) as f64 + 1.0) / 256.0).exp2()).round() as u32;
        let size = (part << 2 >> ((i % BELOW) >> 8)) as i16;
        if i & BELOW != 0 { -size } else { size }
    })
});

/// The tables, for a batch of samples to look up whether they are ready only once.
#[derive(Clone, Copy)]
struct Tables {
    sine: &'static [u16; 0x400],
    power: &'static [i16; 2 * BELOW],
}

impl Tables {
    /// An operator's output, 14 bits signed, with the attenuation in 1/256 of a halving.
    #[inline(always)]
    fn wave(self, phase: u32, modulation: i32, attenuation: u32) -> i32 {
        let at = (phase >> 10).wrapping_add_signed(modulation);
        let total = u32::from(self.sine[(at & 0x3FF) as usize]) + attenuation;
        self.power[total as usize % (2 * BELOW)].into()
    }
}

/// Has the tables ready, which the first sample that is heard would otherwise wait for.
pub fn prepare() {
    LazyLock::force(&SINE);
    LazyLock::force(&POWER);
}

/// What detune adds to the phase's step, by its size and key code.
const DETUNE: [[u8; 32]; 4] = [
    [0; 32],
    [0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 8, 8, 8],
    [1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 8, 9, 10, 11, 12, 13, 14, 16, 16, 16, 16],
    [2, 2, 2, 2, 2, 3, 3, 3, 4, 4, 4, 5, 5, 6, 6, 7, 8, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 20, 22, 22, 22, 22],
];

/// Samples that one of the LFO's 128 steps lasts, by its frequency setting: 3.98, 5.56, 6.02,
/// 6.37, 6.88, 9.63, 48.1 and 72.2 Hz with a clock of 8 MHz.
const LFO_PERIOD: [u8; 8] = [109, 78, 72, 68, 63, 45, 9, 6];

/// How far the LFO turns the frequency at most, in 512ths of it, by the channel's setting:
/// 0, 3.4, 6.7, 10, 14, 20, 40 and 80 cents.
const VIBRATO: [u8; 8] = [0, 1, 2, 3, 4, 6, 12, 24];

/// How far the LFO's 0 to 126 are shifted down before they attenuate, by the channel's setting:
/// 0, 1.4, 5.9 and 11.8 dB at most.
const TREMOLO: [u32; 4] = [8, 3, 1, 0];

/// What an envelope moves by in each of 8 updates in a row, by its rate.
fn increment(rate: u32, step: u32) -> u16 {
    const SLOW: [u8; 4] = [0b1010_1010, 0b1011_1010, 0b1110_1110, 0b1111_1110];
    match rate {
        0 | 1 => 0,
        2..=5 => u16::from(SLOW[0] >> step & 1),
        6 | 7 => u16::from(SLOW[2] >> step & 1),
        8..=47 => u16::from(SLOW[(rate & 3) as usize] >> step & 1),
        48..=59 => {
            const DOUBLE: [u8; 4] = [0, 0b1000_1000, 0b1010_1010, 0b1110_1110];
            let double = DOUBLE[(rate & 3) as usize] >> step & 1;
            1 << (rate / 4 - 12 + u32::from(double))
        }
        _ => 8,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Stage {
    Attack,
    Decay,
    Sustain,
    #[default]
    Release,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Operator {
    detune: u8,
    multiple: u8,
    level: u8,
    key_scale: u8,
    attack: u8,
    tremolo: bool,
    decay: u8,
    sustain: u8,
    sustain_level: u8,
    release: u8,
    /// SSG-EG: bit 3 turns it on, 2 inverts, 1 alternates, 0 holds.
    ssg: u8,
    /// Keyed on by a write, or by timer A.
    key: bool,
    timer_key: bool,
    stage: Stage,
    /// 0 to `SILENT`, in steps of 3/32 dB.
    attenuation: u16,
    /// SSG-EG is in a round that goes the other way.
    inverted: bool,
    /// 20 bits, of which the sine sees the upper 10.
    phase: u32,
    /// What the phase moves by per sample without the LFO.
    step: u32,
    /// The key code, for the rates.
    code: u8,
    /// The last two outputs of operator 1, and the last of operator 2: no other's are heard later.
    out: [i16; 2],
}

impl Operator {
    /// Works out what follows from the frequency.
    fn tune(&mut self, frequency: u16, block: u8) {
        let (f11, f10) = (frequency >> 10 & 1, frequency >> 9 & 1);
        let (f9, f8) = (frequency >> 8 & 1, frequency >> 7 & 1);
        let note = f11 << 1 | f11 & (f10 | f9 | f8) | (f11 ^ 1) & f10 & f9 & f8;
        self.code = block << 2 | note as u8;
        self.step = self.phase_step(u32::from(frequency) << 1, block);
    }

    /// What the phase moves by per sample with a frequency in half units.
    fn phase_step(&self, frequency: u32, block: u8) -> u32 {
        let base = frequency << block >> 2;
        let detune = u32::from(DETUNE[usize::from(self.detune & 3)][usize::from(self.code)]);
        let detuned = if self.detune & 4 != 0 { base.wrapping_sub(detune) } else { base + detune } & 0x1_FFFF;
        match self.multiple {
            0 => detuned >> 1,
            n => detuned * u32::from(n),
        }
    }

    fn rate(&self, setting: u8) -> u32 {
        if setting == 0 {
            return 0;
        }
        (2 * u32::from(setting) + u32::from(self.code >> (3 - self.key_scale))).min(63)
    }

    fn set_key(&mut self, key: bool, timer_key: bool) {
        let before = self.key || self.timer_key;
        self.key = key;
        self.timer_key = timer_key;
        match (before, key || timer_key) {
            (false, true) => {
                self.phase = 0;
                self.inverted = false;
                self.start_attack();
            }
            (true, false) => {
                if self.ssg & 8 != 0 && self.shows_inverted() {
                    self.attenuation = 0x200_u16.wrapping_sub(self.attenuation) & SILENT;
                }
                self.stage = Stage::Release;
            }
            _ => {}
        }
    }

    fn start_attack(&mut self) {
        self.stage = Stage::Attack;
        if self.rate(self.attack) >= 62 {
            self.attenuation = 0;
        }
        self.leave_attack();
    }

    fn leave_attack(&mut self) {
        if self.stage == Stage::Attack && self.attenuation == 0 {
            self.stage = Stage::Decay;
        }
        if self.stage == Stage::Decay && self.attenuation >= self.sustain_at() {
            self.stage = Stage::Sustain;
        }
    }

    /// The attenuation at which decay ends: 3 dB for each step, and 93 for the last.
    fn sustain_at(&self) -> u16 {
        u16::from(if self.sustain_level == 15 { 31 } else { self.sustain_level }) << 5
    }

    fn shows_inverted(&self) -> bool {
        self.stage != Stage::Release && self.inverted != (self.ssg & 4 != 0)
    }

    /// SSG-EG: what happens at half of the range, every sample.
    fn turn(&mut self) {
        if self.ssg & 8 == 0 || self.attenuation < 0x200 {
            return;
        }
        let (alternate, hold) = (self.ssg & 2 != 0, self.ssg & 1 != 0);
        if alternate {
            self.inverted = if hold { true } else { !self.inverted };
        } else if !hold {
            self.phase = 0;
        }
        match self.stage {
            Stage::Decay | Stage::Sustain if !hold => self.start_attack(),
            Stage::Attack => {}
            _ if self.stage == Stage::Release || !self.shows_inverted() => self.attenuation = SILENT,
            _ => {}
        }
    }

    /// The rate at which the envelope moves, and how many bits of the updates' count are 0 when it
    /// does. One that has ended, as most have most of the time, does not move.
    fn pace(&self) -> (u32, u32) {
        let rate = match self.stage {
            Stage::Attack => self.rate(self.attack),
            Stage::Decay => self.rate(self.decay),
            Stage::Sustain | Stage::Release if self.attenuation == SILENT => 0,
            Stage::Sustain => self.rate(self.sustain),
            Stage::Release => self.rate(2 * self.release + 1),
        };
        (rate, 11_u32.saturating_sub(rate / 4))
    }

    /// Moves the envelope on at its `pace`, at the `count`th update.
    fn envelope(&mut self, count: u32, (rate, shift): (u32, u32)) {
        let by = increment(rate, count >> shift & 7);
        if self.stage == Stage::Attack {
            if by != 0 && rate < 62 {
                let left = i32::from(self.attenuation);
                self.attenuation = (left + ((!left * i32::from(by)) >> 4)).max(0) as u16;
            }
        } else if self.ssg & 8 == 0 {
            self.attenuation = (self.attenuation + by).min(SILENT);
        } else if self.attenuation < 0x200 {
            self.attenuation = (self.attenuation + 4 * by).min(SILENT);
        }
        self.leave_attack();
    }

    /// What attenuates the operator now, in 1/256 of a halving: [`NOTHING`] and more leave nothing.
    fn attenuates(&self, tremolo: u16) -> u32 {
        let mut attenuation = self.attenuation;
        if self.ssg & 8 != 0 && self.shows_inverted() {
            attenuation = 0x200_u16.wrapping_sub(attenuation) & SILENT;
        }
        attenuation += u16::from(self.level) << 3;
        if self.tremolo {
            attenuation += tremolo;
        }
        u32::from(attenuation.min(SILENT)) << 2
    }
}

/// What stays as it is for some samples of a channel.
struct Held {
    attenuations: [u32; 4],
    /// What the operators' phases move by.
    steps: [u32; 4],
    /// All bits set for the sides on which the channel is heard.
    sides: [i32; 2],
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Channel {
    /// In the order 1, 2, 3, 4.
    ops: [Operator; 4],
    frequency: u16,
    block: u8,
    algorithm: u8,
    feedback: u8,
    left: bool,
    right: bool,
    tremolo: u8,
    vibrato: u8,
}

impl Channel {
    /// Adds the channel's next samples to `sums`.
    fn play(&mut self, held: &Held, sums: &mut [[i32; 2]]) {
        let left = |ops: u8| (0..4).any(|op| ops >> op & 1 != 0 && held.attenuations[op] < NOTHING);
        if !left(0b1111) {
            let samples = sums.len() as u32;
            for (op, step) in self.ops.iter_mut().zip(held.steps) {
                op.phase = op.phase.wrapping_add(step.wrapping_mul(samples)) & 0xF_FFFF;
            }
            self.ops[0].out = [0, if samples == 1 { self.ops[0].out[0] } else { 0 }];
            self.ops[1].out[0] = 0;
            return;
        }
        // A note that has faded away mostly has some of the operators that it was made with go on.
        if held.sides == [0; 2] || !left(HEARD[usize::from(self.algorithm)]) {
            return self.play_unheard(held, sums.len() as u32);
        }
        match self.algorithm {
            0 => self.play_as::<0>(held, sums),
            1 => self.play_as::<1>(held, sums),
            2 => self.play_as::<2>(held, sums),
            3 => self.play_as::<3>(held, sums),
            4 => self.play_as::<4>(held, sums),
            5 => self.play_as::<5>(held, sums),
            6 => self.play_as::<6>(held, sums),
            _ => self.play_as::<7>(held, sums),
        }
    }

    /// Goes on by one sample or more of which nothing is heard, as after a note, or while the DAC takes the
    /// place of a channel that a game goes on to play: what later ones depend on are the phases, the last two
    /// outputs of operator 1 and the last of operator 2.
    fn play_unheard(&mut self, held: &Held, samples: u32) {
        let tables = Tables { sine: &SINE, power: &POWER };
        let [a1, a2, ..] = held.attenuations;
        let phase = |op: usize, sample: u32| self.ops[op].phase.wrapping_add(held.steps[op].wrapping_mul(sample));
        let [mut v1, mut older] = self.ops[0].out.map(i32::from);
        // Operator 1 hears itself with feedback, from sample to sample, if it gives anything.
        let hears_itself = self.feedback != 0 && a1 < NOTHING;
        for sample in if hears_itself { 0 } else { samples.saturating_sub(2) }..samples {
            let own = if hears_itself { (v1 + older) >> (10 - self.feedback) } else { 0 };
            (v1, older) = (tables.wave(phase(0, sample), own, a1), v1);
        }
        let mod2 = if matches!(self.algorithm, 0 | 3..=6) { v1 >> 1 } else { 0 };
        let v2 = tables.wave(phase(1, samples - 1), mod2, a2);
        let phases = [0, 1, 2, 3].map(|op| phase(op, samples) & 0xF_FFFF);
        for (op, phase) in self.ops.iter_mut().zip(phases) {
            op.phase = phase;
        }
        self.ops[0].out = [v1 as i16, older as i16];
        self.ops[1].out[0] = v2 as i16;
    }

    fn play_as<const ALGORITHM: u8>(&mut self, held: &Held, sums: &mut [[i32; 2]]) {
        let tables = Tables { sine: &SINE, power: &POWER };
        let (own, feedback) = if self.feedback == 0 { (0, 0) } else { (!0, 10 - self.feedback) };
        let [a1, a2, a3, a4] = held.attenuations;
        let [s1, s2, s3, s4] = held.steps;
        let [mut p1, mut p2, mut p3, mut p4] = self.ops.each_ref().map(|op| op.phase);
        let [mut v1, mut older] = self.ops[0].out.map(i32::from);
        let mut v2 = i32::from(self.ops[1].out[0]);
        for sum in sums {
            // Operator 2 comes after 3, which hears the last sample's, as it hears 1's with
            // algorithm 5. Modulation is half of the output, in 1024ths of a period.
            let (first_before, before) = (v1, v2);
            v1 = tables.wave(p1, ((v1 + older) & own) >> feedback, a1);
            older = first_before;
            let mod3 = match ALGORITHM {
                0 | 2 => before >> 1,
                1 => (first_before + before) >> 1,
                5 => first_before >> 1,
                _ => 0,
            };
            let v3 = tables.wave(p3, mod3, a3);
            let mod2 = if matches!(ALGORITHM, 0 | 3..=6) { v1 >> 1 } else { 0 };
            v2 = tables.wave(p2, mod2, a2);
            let mod4 = match ALGORITHM {
                0 | 1 | 4 => v3 >> 1,
                2 => (v1 + v3) >> 1,
                3 => (before + v3) >> 1,
                5 => v1 >> 1,
                _ => 0,
            };
            let v4 = tables.wave(p4, mod4, a4);
            let all = match ALGORITHM {
                0..=3 => v4,
                4 => v2 + v4,
                5 | 6 => v2 + v3 + v4,
                _ => v1 + v2 + v3 + v4,
            };
            // The converter takes the upper 9 bits.
            let heard = all.clamp(-0x2000, 0x1FFF) & !0x1F;
            sum[0] += heard & held.sides[0];
            sum[1] += heard & held.sides[1];
            p1 = p1.wrapping_add(s1);
            p2 = p2.wrapping_add(s2);
            p3 = p3.wrapping_add(s3);
            p4 = p4.wrapping_add(s4);
        }
        for (op, phase) in self.ops.iter_mut().zip([p1, p2, p3, p4]) {
            op.phase = phase & 0xF_FFFF;
        }
        self.ops[0].out = [v1 as i16, older as i16];
        self.ops[1].out[0] = v2 as i16;
    }
}

/// Where the LFO is, and the count of the envelopes' updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Clocks {
    lfo_step: u8,
    lfo_samples: u8,
    envelope_samples: u8,
    envelope_count: u32,
}

impl Clocks {
    /// Moves on by some samples, with the LFO's setting.
    fn run(&mut self, samples: u32, lfo: u8) {
        if lfo & 8 != 0 {
            let period = u32::from(LFO_PERIOD[usize::from(lfo & 7)]);
            // The setting may have made the period shorter than what has gone by of it.
            let left = period.saturating_sub(u32::from(self.lfo_samples)).max(1);
            if samples < left {
                self.lfo_samples += samples as u8;
            } else {
                let more = samples - left;
                self.lfo_step = self.lfo_step.wrapping_add((1 + more / period) as u8) & 0x7F;
                self.lfo_samples = (more % period) as u8;
            }
        }
        let samples = u32::from(self.envelope_samples) + samples;
        self.envelope_samples = (samples % 3) as u8;
        self.envelope_count = self.envelope_count.wrapping_add(samples / 3);
    }
}

/// Runs a timer for some samples, which counts from `from` up to `end`: whether it got there.
fn count(counter: &mut u16, from: u16, end: u16, samples: u32) -> bool {
    let left = u32::from(end - *counter);
    if samples < left {
        *counter += samples as u16;
        return false;
    }
    *counter = from + ((samples - left) % u32::from(end - from)) as u16;
    true
}

/// What a write changes, of what the samples are made of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Nothing,
    /// The DAC's value.
    Dac,
    /// One channel. The DAC, when it is on, takes the place of the sixth.
    Channel(usize),
    All,
}

/// The chip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fm {
    channels: [Channel; 6],
    /// What was last written to each register, for the debugger.
    #[serde(with = "crate::arrays::bytes")]
    pub registers: Box<[u8; 0x200]>,
    /// The register that data goes to, with the bank in bit 8.
    address: u16,
    /// The upper bits of a frequency wait here for the lower ones: of the channels, and of
    /// channel 3's operators.
    latch: [u8; 2],
    /// Frequency and block of channel 3's operators 1 to 3 in its special mode.
    special: [(u16, u8); 3],
    /// Register $27: the timers and channel 3's mode.
    mode: u8,
    timer_a: u16,
    timer_b: u8,
    count_a: u16,
    count_b: u16,
    /// The timers' overflow flags.
    pub status: u8,
    dac: u8,
    dac_on: bool,
    lfo: u8,
    /// Of the channels, as of the sample `clocked`.
    clocks: Clocks,
    /// Channels that are not heard, for the debugger: a bit for each, and bit 6 for the DAC.
    #[serde(skip)]
    pub muted: u8,
    /// The samples since the last [`Fm::take`], left and right: as many as the timers have run for,
    #[serde(skip)]
    due: usize,
    /// those that each channel has added its own to,
    #[serde(skip)]
    made: [usize; 6],
    /// no more of them than any has,
    #[serde(skip)]
    clocked: usize,
    /// and as far as the DAC is known, which comes first, their sums.
    #[serde(skip)]
    sums: Vec<[i32; 2]>,
}

impl Default for Fm {
    fn default() -> Self {
        let mut fm = Fm {
            channels: Default::default(),
            registers: Box::new([0; 0x200]),
            address: 0,
            latch: [0; 2],
            special: [(0, 0); 3],
            mode: 0,
            timer_a: 0,
            timer_b: 0,
            count_a: 0,
            count_b: 0,
            status: 0,
            dac: 0,
            dac_on: false,
            lfo: 0,
            clocks: Clocks::default(),
            muted: 0,
            due: 0,
            made: [0; 6],
            clocked: 0,
            sums: Vec::new(),
        };
        for channel in &mut fm.channels {
            (channel.left, channel.right) = (true, true);
            for op in &mut channel.ops {
                op.attenuation = SILENT;
            }
        }
        fm
    }
}

impl Fm {
    /// The chip's reset signal.
    pub fn reset(&mut self) {
        self.catch_up();
        let sums = std::mem::take(&mut self.sums);
        let Fm { muted, due, made, clocked, .. } = *self;
        *self = Fm { muted, due, made, clocked, sums, ..Fm::default() };
    }

    /// Writes to one of the four ports: registers' numbers to the even ones, data to the odd.
    pub fn write(&mut self, port: u8, v: u8) {
        if port & 1 == 0 {
            self.address = u16::from(port & 2) << 7 | u16::from(v);
        } else {
            self.set(self.address, v);
        }
    }

    fn set(&mut self, address: u16, v: u8) {
        match self.reach(address, v) {
            Reach::Nothing => {}
            Reach::Dac => self.hold_dac(),
            Reach::Channel(index) => self.catch_up_channel(index),
            Reach::All => self.catch_up(),
        }
        self.registers[usize::from(address)] = v;
        let register = address as u8;
        if register < 0x30 {
            if address < 0x100 {
                self.set_common(register, v);
            }
            return;
        }
        let number = register & 3;
        if number == 3 {
            return;
        }
        let index = usize::from(number) + if address & 0x100 != 0 { 3 } else { 0 };
        let channel = &mut self.channels[index];
        if register < 0xA0 {
            // The registers of operators 1, 3, 2, 4 follow each other.
            let op = &mut channel.ops[[0, 2, 1, 3][usize::from(register >> 2 & 3)]];
            match register >> 4 {
                3 => {
                    op.multiple = v & 15;
                    op.detune = v >> 4 & 7;
                }
                4 => op.level = v & 0x7F,
                5 => {
                    op.key_scale = v >> 6;
                    op.attack = v & 31;
                }
                6 => {
                    op.tremolo = v & 0x80 != 0;
                    op.decay = v & 31;
                }
                7 => op.sustain = v & 31,
                8 => {
                    op.sustain_level = v >> 4;
                    op.release = v & 15;
                }
                _ => op.ssg = v & 15,
            }
            self.tune(index);
            return;
        }
        match register & 0xFC {
            0xA0 => {
                channel.frequency = u16::from(self.latch[0] & 7) << 8 | u16::from(v);
                channel.block = self.latch[0] >> 3 & 7;
                self.tune(index);
            }
            0xA4 => self.latch[0] = v,
            0xA8 if index < 3 => {
                // $A9 is operator 1's, $AA operator 2's and $A8 operator 3's.
                let op = [2, 0, 1][usize::from(number)];
                self.special[op] = (u16::from(self.latch[1] & 7) << 8 | u16::from(v), self.latch[1] >> 3 & 7);
                self.tune(2);
            }
            0xAC => self.latch[1] = v,
            0xB0 => {
                channel.algorithm = v & 7;
                channel.feedback = v >> 3 & 7;
            }
            0xB4 => {
                channel.left = v & 0x80 != 0;
                channel.right = v & 0x40 != 0;
                channel.tremolo = v >> 4 & 3;
                channel.vibrato = v & 7;
            }
            _ => {}
        }
    }

    /// What writing `v` to a register changes. The timers have run up to now.
    fn reach(&self, address: u16, v: u8) -> Reach {
        let bank = if address & 0x100 != 0 { 3 } else { 0 };
        let number = usize::from(address & 3);
        match address & 0xFF {
            0x22 if bank == 0 => Reach::All,
            0x27 if bank == 0 && (v ^ self.mode) & 0xC0 != 0 => Reach::Channel(2),
            0x28 if bank == 0 && v & 3 != 3 => Reach::Channel(usize::from(v & 7) - usize::from(v & 7) / 4),
            0x2A if bank == 0 => Reach::Dac,
            0x2B if bank == 0 => Reach::Channel(5),
            0..0x30 => Reach::Nothing,
            _ if number == 3 => Reach::Nothing,
            // Most of what a sound driver sets operators to for a note is what they have: 109 of the 121
            // writes that cut the samples of one frame of a game.
            0x30..=0x9F if self.registers[usize::from(address)] == v => Reach::Nothing,
            0x30..=0xA3 | 0xB0..=0xB7 => Reach::Channel(bank + number),
            // The frequencies of channel 3's operators.
            0xA8..=0xAB if bank == 0 => Reach::Channel(2),
            // The latches of the frequencies.
            _ => Reach::Nothing,
        }
    }

    fn set_common(&mut self, register: u8, v: u8) {
        match register {
            0x22 => {
                self.lfo = v & 15;
                if v & 8 == 0 {
                    self.clocks.lfo_step = 0;
                    self.clocks.lfo_samples = 0;
                }
            }
            0x24 => self.timer_a = self.timer_a & 3 | u16::from(v) << 2,
            0x25 => self.timer_a = self.timer_a & 0x3FC | u16::from(v & 3),
            0x26 => self.timer_b = v,
            0x27 => {
                // A timer starts from its register when it is turned on.
                let started = v & !self.mode;
                if started & 1 != 0 {
                    self.count_a = self.timer_a;
                }
                if started & 2 != 0 {
                    self.count_b = u16::from(self.timer_b) << 4;
                }
                self.status &= !(v >> 4 & 3);
                self.mode = v;
                self.tune(2);
            }
            0x28 => {
                let number = usize::from(v & 7);
                if number & 3 != 3 {
                    let channel = &mut self.channels[number - number / 4];
                    for (i, op) in channel.ops.iter_mut().enumerate() {
                        op.set_key(v >> (4 + i) & 1 != 0, op.timer_key);
                    }
                }
            }
            0x2A => self.dac = v,
            0x2B => self.dac_on = v & 0x80 != 0,
            _ => {}
        }
    }

    /// The frequency and block of an operator: channel 3's have their own in its special mode.
    fn pitch(&self, channel: usize, op: usize) -> (u16, u8) {
        if channel == 2 && self.mode & 0xC0 != 0 && op < 3 {
            return self.special[op];
        }
        (self.channels[channel].frequency, self.channels[channel].block)
    }

    fn tune(&mut self, channel: usize) {
        for op in 0..4 {
            let (frequency, block) = self.pitch(channel, op);
            self.channels[channel].ops[op].tune(frequency, block);
        }
    }

    /// Runs for some samples, which [`Fm::take`] gives later.
    pub fn run(&mut self, samples: u32) {
        if self.mode & 0xC1 != 0x81 {
            self.run_timers(samples);
            self.due += samples as usize;
            return;
        }
        // CSM: timer A keys channel 3 on for a sample.
        self.catch_up_channel(2);
        for _ in 0..samples {
            let keyed = self.run_timers(1);
            if keyed {
                self.key_by_timer(true);
            }
            self.due += 1;
            self.catch_up_channel(2);
            if keyed {
                self.key_by_timer(false);
            }
        }
    }

    /// Whether timer A overflowed.
    fn run_timers(&mut self, samples: u32) -> bool {
        let a = self.mode & 1 != 0 && count(&mut self.count_a, self.timer_a, 0x400, samples);
        let b = self.mode & 2 != 0 && count(&mut self.count_b, u16::from(self.timer_b) << 4, 0x1000, samples);
        self.status |= self.mode >> 2 & (u8::from(a) | u8::from(b) << 1);
        a
    }

    fn key_by_timer(&mut self, on: bool) {
        for op in &mut self.channels[2].ops {
            op.set_key(op.key, on);
        }
    }

    /// Gives the samples since the last call: left and right, each the sum of six channels of 14 bits.
    pub fn take(&mut self) -> std::vec::Drain<'_, [i32; 2]> {
        self.catch_up();
        (self.due, self.made, self.clocked) = (0, [0; 6], 0);
        self.sums.drain(..)
    }

    /// How many samples [`Fm::take`] would give.
    pub fn due(&self) -> usize {
        self.due
    }

    /// Puts what the DAC has given up to now into the samples: it takes channel 6's place.
    fn hold_dac(&mut self) {
        let channel = &self.channels[5];
        let heard = self.dac_on && self.muted & 0x40 == 0;
        let out = (i32::from(self.dac) - 0x80) << 6;
        self.sums.resize(self.due, [channel.left, channel.right].map(|on| if on && heard { out } else { 0 }));
    }

    /// Has the channels make their samples up to now.
    fn catch_up(&mut self) {
        for index in 0..6 {
            self.catch_up_channel(index);
        }
        self.clocks.run((self.due - self.clocked) as u32, self.lfo);
        self.clocked = self.due;
    }

    /// Has one of them do so. The others need not for a write that reaches only this one: with all of
    /// them, a sound driver that sets a channel up for a note, register by register, cut the samples
    /// of all six into batches of three.
    fn catch_up_channel(&mut self, index: usize) {
        if self.made[index] != self.due {
            self.hold_dac();
            self.play(index);
            self.made[index] = self.due;
        }
    }

    /// Has a channel make its samples up to now: all at once from one change of its envelopes, or of
    /// what the LFO does to it, to the next.
    fn play(&mut self, index: usize) {
        let channel = &self.channels[index];
        let heard = self.muted >> index & 1 == 0 && !(index == 5 && self.dac_on);
        let sides = [channel.left, channel.right].map(|on| if on && heard { !0 } else { 0 });
        let ssg = channel.ops.iter().any(|op| op.ssg & 8 != 0);
        let hears_lfo = self.lfo & 8 != 0
            && (channel.vibrato != 0 || channel.tremolo != 0 && channel.ops.iter().any(|op| op.tremolo));
        let mut clocks = self.clocks;
        let mut from = self.made[index];
        // The next sample's.
        clocks.run((from - self.clocked) as u32 + 1, self.lfo);
        let mut paces = self.channels[index].ops.each_ref().map(Operator::pace);
        while from < self.due {
            let ops = &mut self.channels[index].ops;
            let mut samples = self.due - from;
            if ssg {
                // It acts between the envelopes' updates, too.
                ops.iter_mut().for_each(Operator::turn);
                paces = ops.each_ref().map(Operator::pace);
                samples = 1;
            }
            let count = clocks.envelope_count;
            if clocks.envelope_samples == 0 {
                for (op, pace) in ops.iter_mut().zip(&mut paces) {
                    if count & ((1 << pace.1) - 1) == 0 {
                        op.envelope(count, *pace);
                        *pace = op.pace();
                    }
                }
            }
            let shift = paces.iter().fold(11, |least, pace| least.min(pace.1));
            let updates = (1 << shift) - (count & ((1 << shift) - 1));
            samples = samples.min((3 * updates - u32::from(clocks.envelope_samples)) as usize);
            if hears_lfo {
                samples = samples.min(usize::from(LFO_PERIOD[usize::from(self.lfo & 7)] - clocks.lfo_samples));
            }
            let held = self.held(index, clocks.lfo_step, sides);
            self.channels[index].play(&held, &mut self.sums[from..from + samples]);
            clocks.run(samples as u32, self.lfo);
            from += samples;
        }
    }

    /// What a channel's samples are made of, with the LFO at `lfo_step`.
    fn held(&self, index: usize, lfo_step: u8, sides: [i32; 2]) -> Held {
        let channel = &self.channels[index];
        // An inverted triangle: 126 down to 0 and back.
        let ramp = lfo_step & 0x3F;
        let tremolo = if lfo_step & 0x40 != 0 { ramp } else { ramp ^ 0x3F } << 1;
        let tremolo = u16::from(tremolo >> TREMOLO[usize::from(channel.tremolo)].min(7));
        let attenuations = channel.ops.each_ref().map(|op| op.attenuates(tremolo));
        // A quarter of the LFO's period has 8 steps, the second half goes below.
        let step = lfo_step >> 2;
        let quarter = u32::from(if step & 8 != 0 { !step } else { step } & 7);
        let depth = (u32::from(VIBRATO[usize::from(channel.vibrato)]) * quarter * 2 + 7) / 14;
        if depth == 0 {
            return Held { attenuations, steps: channel.ops.each_ref().map(|op| op.step), sides };
        }
        let steps = std::array::from_fn(|op| {
            let (frequency, block) = self.pitch(index, op);
            let double = u32::from(frequency) << 1;
            let turn = (u32::from(frequency >> 4) * depth) >> 4;
            let turned = if step & 16 != 0 { double.wrapping_sub(turn) } else { double + turn } & 0xFFF;
            channel.ops[op].phase_step(turned, block)
        });
        Held { attenuations, steps, sides }
    }

    /// What the debugger shows of a channel: frequency, block, the operators' attenuations and
    /// whether they are keyed on.
    pub fn channel(&self, index: usize) -> (u16, u8, [u16; 4], [bool; 4]) {
        let channel = &self.channels[index];
        let ops = &channel.ops;
        let attenuations = std::array::from_fn(|i| ops[i].attenuation);
        (channel.frequency, channel.block, attenuations, std::array::from_fn(|i| ops[i].key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(fm: &mut Fm, register: u16, v: u8) {
        fm.write(if register & 0x100 != 0 { 2 } else { 0 }, register as u8);
        fm.write(if register & 0x100 != 0 { 3 } else { 1 }, v);
    }

    fn sample(fm: &mut Fm) -> [i32; 2] {
        fm.run(1);
        fm.take().next().unwrap()
    }

    /// A sine on channel 1: only operator 4 heard, at once and at full volume.
    fn sine() -> Fm {
        let mut fm = Fm::default();
        for op in 0..4 {
            let at = 4 * op;
            write(&mut fm, 0x30 + at, 1);
            write(&mut fm, 0x40 + at, if op == 3 { 0 } else { 0x7F });
            write(&mut fm, 0x50 + at, 31);
            write(&mut fm, 0x80 + at, 0x0F);
        }
        write(&mut fm, 0xB0, 7);
        write(&mut fm, 0xB4, 0xC0);
        write(&mut fm, 0xA4, 0x22);
        write(&mut fm, 0xA0, 0x69);
        write(&mut fm, 0x28, 0xF0);
        fm
    }

    #[test]
    fn a_note_has_its_pitch_and_volume() {
        let mut fm = sine();
        let samples: Vec<i32> = (0..53267).map(|_| sample(&mut fm)[0]).collect();
        let rises = samples.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        // Block 4, frequency number $269: 617 * 2^3 / 2^20 of the sample rate.
        assert!((249..=252).contains(&rises), "{rises}");
        let peak = samples.iter().copied().max().unwrap();
        assert!((8100..=8191).contains(&peak), "{peak}");
    }

    #[test]
    fn a_released_note_fades() {
        let mut fm = sine();
        for _ in 0..100 {
            sample(&mut fm);
        }
        write(&mut fm, 0x28, 0x00);
        for _ in 0..2000 {
            sample(&mut fm);
        }
        assert!((0..100).all(|_| sample(&mut fm) == [0, 0]));
    }

    #[test]
    fn ssg_eg_turns_in_the_sample_after_half_of_the_range() {
        let mut fm = sine();
        // Operator 4 falls as fast as it can, again and again.
        for (register, v) in [(0x28, 0), (0x6C, 31), (0x7C, 31), (0x8C, 0xFF), (0x9C, 8), (0x28, 0xF0)] {
            write(&mut fm, register, v);
        }
        let low: Vec<bool> = (0..3000)
            .map(|_| {
                sample(&mut fm);
                fm.channels[0].ops[3].attenuation >= 0x200
            })
            .collect();
        assert!(low.iter().filter(|&&l| l).count() > 10);
        assert!(!low.windows(2).any(|w| w[0] && w[1]), "for more than a sample");
    }

    #[test]
    fn timers_overflow_after_their_period() {
        let mut fm = Fm::default();
        write(&mut fm, 0x24, 0xFF);
        write(&mut fm, 0x25, 0x01);
        write(&mut fm, 0x26, 0xFE);
        write(&mut fm, 0x27, 0x0F);
        let mut at = [0; 2];
        for i in 1..=40 {
            sample(&mut fm);
            for (timer, at) in at.iter_mut().enumerate() {
                if *at == 0 && fm.status >> timer & 1 != 0 {
                    *at = i;
                }
            }
        }
        assert_eq!(at, [3, 32]);
        write(&mut fm, 0x27, 0x3F);
        assert_eq!(fm.status, 0);
    }

    #[test]
    fn the_dac_takes_channel_6() {
        let mut fm = Fm::default();
        write(&mut fm, 0x2B, 0x80);
        write(&mut fm, 0x2A, 0xFF);
        assert_eq!(sample(&mut fm), [127 << 6; 2]);
        write(&mut fm, 0x1B6, 0x80);
        assert_eq!(sample(&mut fm), [127 << 6, 0]);
    }

    /// The output of an operator, as the chip works it out.
    fn output(op: &Operator, modulation: i32, tremolo: u16) -> i32 {
        let shown = if op.ssg & 8 != 0 && op.shows_inverted() {
            0x200_u16.wrapping_sub(op.attenuation) & SILENT
        } else {
            op.attenuation
        };
        let attenuation = shown + (u16::from(op.level) << 3) + if op.tremolo { tremolo } else { 0 };
        if attenuation >= SILENT {
            return 0;
        }
        let phase = (op.phase >> 10).wrapping_add_signed(modulation);
        let quarter = if phase & 0x100 != 0 { !phase } else { phase } & 0xFF;
        let total = u32::from(SINE[quarter as usize]) + (u32::from(attenuation) << 2);
        let size = i32::from(POWER[(total & 0xFF) as usize]) >> (total >> 8);
        if phase & 0x200 != 0 { -size } else { size }
    }

    /// Makes a sample as the chip does, all channels and what they depend on together.
    fn sample_together(fm: &mut Fm) -> [i32; 2] {
        fm.count_a += u16::from(fm.mode & 1 != 0);
        fm.count_b += u16::from(fm.mode & 2 != 0);
        let mut keyed = false;
        if fm.count_a == 0x400 {
            fm.count_a = fm.timer_a;
            fm.status |= fm.mode >> 2 & 1;
            keyed = fm.mode & 0xC0 == 0x80;
        }
        if fm.count_b == 0x1000 {
            fm.count_b = u16::from(fm.timer_b) << 4;
            fm.status |= fm.mode >> 2 & 2;
        }
        if keyed {
            fm.channels[2].ops.iter_mut().for_each(|op| op.set_key(op.key, true));
        }
        if fm.lfo & 8 != 0 {
            fm.clocks.lfo_samples += 1;
            if fm.clocks.lfo_samples >= LFO_PERIOD[usize::from(fm.lfo & 7)] {
                fm.clocks.lfo_samples = 0;
                fm.clocks.lfo_step = (fm.clocks.lfo_step + 1) & 0x7F;
            }
        }
        fm.clocks.envelope_samples += 1;
        let update = fm.clocks.envelope_samples == 3;
        if update {
            fm.clocks.envelope_samples = 0;
            fm.clocks.envelope_count = fm.clocks.envelope_count.wrapping_add(1);
        }
        let mut sum = [0; 2];
        for index in 0..6 {
            for op in &mut fm.channels[index].ops {
                op.turn();
                let rate = match op.stage {
                    Stage::Attack => op.rate(op.attack),
                    Stage::Decay => op.rate(op.decay),
                    Stage::Sustain => op.rate(op.sustain),
                    Stage::Release => op.rate(2 * op.release + 1),
                };
                let shift = 11_u32.saturating_sub(rate / 4);
                if update && fm.clocks.envelope_count.is_multiple_of(1 << shift) {
                    op.envelope(fm.clocks.envelope_count, (rate, shift));
                }
            }
            let steps = fm.held(index, fm.clocks.lfo_step, [0; 2]).steps;
            let channel = &mut fm.channels[index];
            let ramp = i32::from(fm.clocks.lfo_step) - 0x40;
            let ramp = if ramp < 0 { -1 - ramp } else { ramp } << 1;
            let am = (ramp >> [8, 3, 1, 0][usize::from(channel.tremolo)]) as u16;
            let ops = &mut channel.ops;
            let [last, before_last] = ops[0].out.map(i32::from);
            let v2_last = i32::from(ops[1].out[0]);
            let own = if channel.feedback == 0 { 0 } else { (last + before_last) >> (10 - channel.feedback) };
            let v1 = output(&ops[0], own, am);
            // Which operators modulate each, by the algorithm.
            let v3 = output(
                &ops[2],
                [v2_last, last + v2_last, v2_last, 0, 0, last, 0, 0][usize::from(channel.algorithm)] >> 1,
                am,
            );
            let v2 = output(&ops[1], [v1, 0, 0, v1, v1, v1, v1, 0][usize::from(channel.algorithm)] >> 1, am);
            let v4 =
                output(&ops[3], [v3, v3, v1 + v3, v2_last + v3, v3, v1, 0, 0][usize::from(channel.algorithm)] >> 1, am);
            ops[0].out = [v1 as i16, last as i16];
            ops[1].out[0] = v2 as i16;
            for (op, step) in ops.iter_mut().zip(steps) {
                op.phase = op.phase.wrapping_add(step) & 0xF_FFFF;
            }
            let heard = [v4, v4, v4, v4, v2 + v4, v2 + v3 + v4, v2 + v3 + v4, v1 + v2 + v3 + v4];
            let mut out = heard[usize::from(channel.algorithm)].clamp(-0x2000, 0x1FFF) & !0x1F;
            let mut muted = fm.muted >> index & 1 != 0;
            if index == 5 && fm.dac_on {
                out = (i32::from(fm.dac) - 0x80) << 6;
                muted = fm.muted & 0x40 != 0;
            }
            for (sum, on) in sum.iter_mut().zip([channel.left, channel.right]) {
                *sum += if on && !muted { out } else { 0 };
            }
        }
        if keyed {
            fm.channels[2].ops.iter_mut().for_each(|op| op.set_key(op.key, false));
        }
        sum
    }

    #[test]
    fn timer_a_keys_nothing_that_came_before_it() {
        let mut fm = sine();
        // Channel 3 as channel 1, not keyed on but by the timer in every sample.
        for register in [0x30, 0x40, 0x50, 0x80, 0xA0, 0xB0] {
            for op in 0..if register < 0xA0 { 4 } else { 1 } {
                let register = register + 4 * op;
                let v = fm.registers[usize::from(register)];
                write(&mut fm, register + 2, v);
            }
        }
        write(&mut fm, 0x28, 0);
        write(&mut fm, 0x24, 0xFF);
        write(&mut fm, 0x25, 3);
        write(&mut fm, 0x27, 0x80);
        let mut by_samples = fm.clone();
        fm.run(10);
        write(&mut fm, 0x27, 0x81);
        fm.run(10);
        let mut sums: Vec<_> = (0..10).map(|_| sample_together(&mut by_samples)).collect();
        write(&mut by_samples, 0x27, 0x81);
        sums.extend((0..10).map(|_| sample_together(&mut by_samples)));
        assert!(fm.take().eq(sums));
        assert_eq!(fm, by_samples);
    }

    #[test]
    fn batches_are_the_samples_one_by_one() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut heard = 0;
        for round in 0..150 {
            let mut fm = Fm::default();
            let mut by_samples = fm.clone();
            // Some rounds have neither SSG-EG nor the LFO, which cut the batches short.
            let (ssg, lfo) = (random(2) == 0, random(2) == 0);
            let mut sums = Vec::new();
            for step in 0..600 {
                let bank = random(2) << 8;
                let operator = 0x30 + random(0x70);
                let (register, v) = match random(16) {
                    // Short envelopes at a high volume, so that something is heard.
                    0..=4 => match operator >> 4 {
                        4 => (operator, random(0x20)),
                        5 => (operator, random(4) << 6 | 0x10 | random(0x10)),
                        9 if !ssg => (operator, 0),
                        _ => (operator, random(0x100)),
                    },
                    5 | 6 => (0xA0 + random(0x10), random(0x100)),
                    7 => (0xB0 + random(8), random(0x100) | if random(2) == 0 { 0xC0 } else { 0 }),
                    8..=10 => (0x28, random(0x100)),
                    11 => (0x22, if lfo { random(0x10) } else { 0 }),
                    12 => (0x24 + random(4), random(0x100)),
                    // A period of timer A that is short enough to end.
                    13 => (0x24, 0xF0 | random(0x10)),
                    14 => (0x2A, random(0x100)),
                    _ => (0x2B, random(0x100)),
                };
                let muted = if random(16) == 0 { random(0x80) as u8 } else { 0 };
                let samples = [0, 1, random(4), random(40), random(1200)][random(5) as usize];
                if muted != fm.muted {
                    assert!(fm.take().eq(sums.drain(..)), "round {round}, step {step}");
                }
                // Often what the register has, which the other chip is not to know.
                let register = (bank | register) as u16;
                let has = fm.registers[usize::from(register)];
                let v = if random(4) == 0 { has } else { v as u8 };
                by_samples.registers[usize::from(register)] = !v;
                for fm in [&mut fm, &mut by_samples] {
                    fm.muted = muted;
                    write(fm, register, v);
                }
                if random(200) == 0 {
                    fm.reset();
                    by_samples.reset();
                }
                fm.run(samples);
                sums.extend((0..samples).map(|_| sample_together(&mut by_samples)));
                assert_eq!(fm.status, by_samples.status, "round {round}, step {step}");
                if random(4) == 0 {
                    heard += sums.iter().filter(|&&s| s != [0; 2]).count();
                    assert!(fm.take().eq(sums.drain(..)), "round {round}, step {step}");
                    assert_eq!(fm, by_samples, "round {round}, step {step}");
                }
            }
        }
        assert!(heard > 1_000_000, "{heard}");
    }
}
