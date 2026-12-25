//! The YM2612: six channels of four operators each, made a sample at a time.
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

/// A quarter of a sine as attenuation, in 1/256 of a halving.
static SINE: LazyLock<[u16; 256]> = LazyLock::new(|| {
    std::array::from_fn(|i| {
        let angle = (2 * i + 1) as f64 * std::f64::consts::PI / 1024.0;
        (-angle.sin().log2() * 256.0).round() as u16
    })
});

/// What is left of an amplitude after 1 to 256 256ths of a halving.
static POWER: LazyLock<[u16; 256]> =
    LazyLock::new(|| std::array::from_fn(|i| (2048.0 * (-(i as f64 + 1.0) / 256.0).exp2()).round() as u16));

/// The tables, for a sample to look up whether they are ready only once.
#[derive(Clone, Copy)]
struct Tables {
    sine: &'static [u16; 256],
    power: &'static [u16; 256],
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
    /// The last two outputs.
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

    /// Moves the envelope on, at its `count`th update.
    fn envelope(&mut self, count: u32) {
        // Most operators are silent most of the time.
        if self.stage == Stage::Release && self.attenuation == SILENT {
            return;
        }
        let rate = match self.stage {
            Stage::Attack => self.rate(self.attack),
            Stage::Decay => self.rate(self.decay),
            Stage::Sustain => self.rate(self.sustain),
            Stage::Release => self.rate(2 * self.release + 1),
        };
        let shift = 11_u32.saturating_sub(rate / 4);
        if count & ((1 << shift) - 1) != 0 {
            return;
        }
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

    /// The output with `modulation` added to the phase, 14 bits signed.
    #[inline(always)]
    fn output(&mut self, tables: Tables, modulation: i32, tremolo: u16) -> i16 {
        let mut attenuation = self.attenuation;
        if self.ssg & 8 != 0 && self.shows_inverted() {
            attenuation = 0x200_u16.wrapping_sub(attenuation) & SILENT;
        }
        attenuation += u16::from(self.level) << 3;
        if self.tremolo {
            attenuation += tremolo;
        }
        let mut out = 0;
        if attenuation < SILENT {
            let phase = (self.phase >> 10).wrapping_add_signed(modulation);
            let quarter = if phase & 0x100 != 0 { !phase } else { phase } & 0xFF;
            let total = u32::from(tables.sine[quarter as usize]) + (u32::from(attenuation) << 2);
            let size = u32::from(tables.power[(total & 0xFF) as usize]) << 2 >> (total >> 8);
            out = if phase & 0x200 != 0 { -(size as i16) } else { size as i16 };
        }
        self.out = [out, self.out[0]];
        out
    }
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
    /// The channel's sample, 14 bits signed.
    fn output(&mut self, tables: Tables, tremolo: u8) -> i32 {
        let am = u16::from(tremolo >> TREMOLO[usize::from(self.tremolo)].min(7));
        let [o1, o2, o3, o4] = &mut self.ops;
        // Modulation is half of the output, in 1024ths of a period.
        let half = |v: i16| i32::from(v) >> 1;
        let own = i32::from(o1.out[0]) + i32::from(o1.out[1]);
        let own = if self.feedback == 0 { 0 } else { own >> (10 - self.feedback) };
        // Operator 2 comes after 3, which hears the last sample's.
        let before = o2.out[0];
        // As does operator 3 with algorithm 5, where it hears 1.
        let first_before = o1.out[0];
        let v1 = o1.output(tables, own, am);
        let sum = |a: i16, b: i16| (i32::from(a) + i32::from(b)) >> 1;
        let (mod3, mod2) = match self.algorithm {
            0 => (half(before), half(v1)),
            1 => (sum(first_before, before), 0),
            2 => (half(before), 0),
            3 => (0, half(v1)),
            4 => (0, half(v1)),
            5 => (half(first_before), half(v1)),
            6 => (0, half(v1)),
            _ => (0, 0),
        };
        let v3 = o3.output(tables, mod3, am);
        let v2 = o2.output(tables, mod2, am);
        let mod4 = match self.algorithm {
            0 | 1 | 4 => half(v3),
            2 => sum(v1, v3),
            3 => sum(before, v3),
            5 => half(v1),
            _ => 0,
        };
        let v4 = o4.output(tables, mod4, am);
        let [v1, v2, v3, v4] = [v1, v2, v3, v4].map(i32::from);
        let all = match self.algorithm {
            0..=3 => v4,
            4 => v2 + v4,
            5 | 6 => v2 + v3 + v4,
            _ => v1 + v2 + v3 + v4,
        };
        all.clamp(-0x2000, 0x1FFF)
    }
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
    lfo_step: u8,
    lfo_samples: u8,
    envelope_samples: u8,
    envelope_count: u32,
    /// Channels that are not heard, for the debugger: a bit for each, and bit 6 for the DAC.
    #[serde(skip)]
    pub muted: u8,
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
            lfo_step: 0,
            lfo_samples: 0,
            envelope_samples: 0,
            envelope_count: 0,
            muted: 0,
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
        *self = Fm { muted: self.muted, ..Fm::default() };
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

    fn set_common(&mut self, register: u8, v: u8) {
        match register {
            0x22 => {
                self.lfo = v & 15;
                if v & 8 == 0 {
                    self.lfo_step = 0;
                    self.lfo_samples = 0;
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

    /// Makes the next sample: left and right, each the sum of six channels of 14 bits.
    pub fn sample(&mut self) -> [i32; 2] {
        self.run_timers();
        if self.lfo & 8 != 0 {
            self.lfo_samples += 1;
            if self.lfo_samples >= LFO_PERIOD[usize::from(self.lfo & 7)] {
                self.lfo_samples = 0;
                self.lfo_step = (self.lfo_step + 1) & 0x7F;
            }
        }
        self.envelope_samples += 1;
        let envelopes = self.envelope_samples == 3;
        if envelopes {
            self.envelope_samples = 0;
            self.envelope_count = self.envelope_count.wrapping_add(1);
        }
        // An inverted triangle: 126 down to 0 and back.
        let ramp = self.lfo_step & 0x3F;
        let tremolo = if self.lfo_step & 0x40 != 0 { ramp } else { ramp ^ 0x3F } << 1;
        let tables = Tables { sine: &SINE, power: &POWER };
        let mut sum = [0; 2];
        for index in 0..6 {
            let channel = &mut self.channels[index];
            // SSG-EG acts between the envelopes' updates, too.
            if envelopes || channel.ops.iter().any(|op| op.ssg & 8 != 0) {
                for op in &mut channel.ops {
                    op.turn();
                    if envelopes {
                        op.envelope(self.envelope_count);
                    }
                }
            }
            let mut out = channel.output(tables, tremolo);
            let mut muted = self.muted >> index & 1 != 0;
            if index == 5 && self.dac_on {
                out = (i32::from(self.dac) - 0x80) << 6;
                muted = self.muted & 0x40 != 0;
            }
            if !muted {
                // The converter takes the upper 9 bits.
                let heard = out & !0x1F;
                sum[0] += if channel.left { heard } else { 0 };
                sum[1] += if channel.right { heard } else { 0 };
            }
            self.advance(index);
        }
        for op in &mut self.channels[2].ops {
            if op.timer_key {
                op.set_key(op.key, false);
            }
        }
        sum
    }

    /// Moves the phases of a channel's operators on.
    fn advance(&mut self, index: usize) {
        let vibrato = usize::from(self.channels[index].vibrato);
        // A quarter of the LFO's period has 8 steps, the second half goes below.
        let step = self.lfo_step >> 2;
        let quarter = u32::from(if step & 8 != 0 { !step } else { step } & 7);
        let depth = (u32::from(VIBRATO[vibrato]) * quarter * 2 + 7) / 14;
        if depth == 0 {
            for op in &mut self.channels[index].ops {
                op.phase = op.phase.wrapping_add(op.step) & 0xF_FFFF;
            }
            return;
        }
        for op in 0..4 {
            let (frequency, block) = self.pitch(index, op);
            let double = u32::from(frequency) << 1;
            let turn = (u32::from(frequency >> 4) * depth) >> 4;
            let turned = if step & 16 != 0 { double.wrapping_sub(turn) } else { double + turn } & 0xFFF;
            let op = &mut self.channels[index].ops[op];
            let by = op.phase_step(turned, block);
            op.phase = op.phase.wrapping_add(by) & 0xF_FFFF;
        }
    }

    fn run_timers(&mut self) {
        if self.mode & 1 != 0 {
            self.count_a += 1;
            if self.count_a >= 0x400 {
                self.count_a = self.timer_a;
                self.status |= self.mode >> 2 & 1;
                if self.mode & 0xC0 == 0x80 {
                    // CSM: the timer keys channel 3 on for a sample.
                    for op in &mut self.channels[2].ops {
                        op.set_key(op.key, true);
                    }
                }
            }
        }
        if self.mode & 2 != 0 {
            self.count_b += 1;
            if self.count_b >= 0x1000 {
                self.count_b = u16::from(self.timer_b) << 4;
                self.status |= self.mode >> 2 & 2;
            }
        }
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
        let samples: Vec<i32> = (0..53267).map(|_| fm.sample()[0]).collect();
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
            fm.sample();
        }
        write(&mut fm, 0x28, 0x00);
        for _ in 0..2000 {
            fm.sample();
        }
        assert!((0..100).all(|_| fm.sample() == [0, 0]));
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
                fm.sample();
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
            fm.sample();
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
        assert_eq!(fm.sample(), [127 << 6; 2]);
        write(&mut fm, 0x1B6, 0x80);
        assert_eq!(fm.sample(), [127 << 6, 0]);
    }
}
