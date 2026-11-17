//! VRC7 expansion audio: six two-operator FM channels, a cut-down Yamaha YM2413 (OPLL).
//!
//! The CPU writes the chip's internal registers through two ports ([`crate::mapper::Vrc7`]
//! decodes them): $9010 selects a register, $9030 writes it. $E000 bit 6 holds the chip in
//! reset, which clears the registers and silences it; the ports ignore writes meanwhile.
//!
//! * $00-$07: the custom instrument (instrument 0). Instruments 1-15 are in ROM
//!   ([`PATCHES`]), in the same layout. Bytes 0 and 1, of the modulator and the carrier: bit 7
//!   tremolo, bit 6 vibrato, bit 5 sustained envelope, bit 4 key scale rate, bits 0-3 the
//!   frequency multiplier. Byte 2: bits 6-7 the modulator's key scale level, bits 0-5 its
//!   total level (0.75 dB steps). Byte 3: bits 6-7 the carrier's key scale level, bits 4 and 3
//!   a half-wave rectified sine for the carrier and the modulator, bits 0-2 the modulator's
//!   feedback. Bytes 4 and 5: attack and decay rates; 6 and 7: sustain level and release rate.
//! * $10-$15: bits 0-7 of each channel's 9-bit F-number.
//! * $20-$25: bit 0 F-number bit 8, bits 1-3 the block (octave), bit 4 the key, bit 5 sustain.
//! * $30-$35: bits 4-7 the instrument, bits 0-3 the volume (attenuation in 3 dB steps).
//! * $0F: test bits ([`TEST_EG_ZERO`] and the others).
//!
//! The YM2413's rhythm channels and its other three melodic channels are missing.
//!
//! # Synthesis
//!
//! The chip runs off a 3.58 MHz resonator of its own and computes a sample every 72 of its
//! clocks, 49716 Hz: every 36 CPU cycles on an NTSC console. In each sample, each channel
//! steps its two operators:
//!
//! * The phase generator adds ((2 F + PM) × 2 MULT) << block >> 2 to a 19-bit phase, a sine
//!   period: a note of F × 49716 Hz × 2^block / 2^19 at a multiplier of 1. PM is the vibrato,
//!   ±(F >> 6) at most, in eight steps over 8192 samples (6.1 Hz).
//! * The envelope generator attenuates in 0.375 dB steps, 0 to 127; above 123 the operator is
//!   silent. A key-on first damps both operators (rate 12) to that point, where each starts
//!   its attack; when the carrier does, both phases start over. The attack approaches 0
//!   exponentially, then the level decays to the sustain level, where a sustained envelope
//!   holds until key-off; otherwise it decays further at the release rate. Key-off releases
//!   the carrier: at rate 5 with the channel's sustain bit, otherwise at the release rate
//!   (sustained envelopes) or rate 7. The modulator ignores key-off. A rate R moves the level
//!   on samples picked by a sample counter, twice as often for each 4 of 4 R plus the key
//!   scale rate.
//! * The output looks up a log-sine table (a quarter wave, mirrored), adds the attenuation
//!   (envelope, total level or volume, key scale level, tremolo) and converts back through an
//!   exponent table. The modulator's output offsets the carrier's phase, and the sum of its
//!   last two outputs, scaled by the feedback, its own.
//!
//! The channels take turns on a 9-bit DAC; their sum is what the console hears. A full-volume
//! channel is about 11 dB louder than an APU pulse at volume 15 (measured on Lagrange Point
//! with a pseudo-square, see [`GAIN`]). Not emulated: the amplifier on the board, which clips
//! sums above about twice a full-volume channel.
//!
//! The envelope timing and the tables follow emu2413 (Mitsutaka Okazaki), whose later versions
//! were checked against YM2413 and VRC7 recordings; the patch ROM is the one dumped from a
//! VRC7.
//!
//! References: <https://www.nesdev.org/wiki/VRC7_audio>,
//! <https://github.com/digital-sound-antiques/emu2413>

use serde::{Deserialize, Serialize};

use super::Apu;
use crate::clock::ConsoleRegion;

/// The instrument ROM (instruments 1-15), as dumped from the chip.
pub const PATCHES: [[u8; 8]; 15] = [
    [0x03, 0x21, 0x05, 0x06, 0xE8, 0x81, 0x42, 0x27], // buzzy bell
    [0x13, 0x41, 0x14, 0x0D, 0xD8, 0xF6, 0x23, 0x12], // guitar
    [0x11, 0x11, 0x08, 0x08, 0xFA, 0xB2, 0x20, 0x12], // wurly
    [0x31, 0x61, 0x0C, 0x07, 0xA8, 0x64, 0x61, 0x27], // flute
    [0x32, 0x21, 0x1E, 0x06, 0xE1, 0x76, 0x01, 0x28], // clarinet
    [0x02, 0x01, 0x06, 0x00, 0xA3, 0xE2, 0xF4, 0xF4], // synth
    [0x21, 0x61, 0x1D, 0x07, 0x82, 0x81, 0x11, 0x07], // trumpet
    [0x23, 0x21, 0x22, 0x17, 0xA2, 0x72, 0x01, 0x17], // organ
    [0x35, 0x11, 0x25, 0x00, 0x40, 0x73, 0x72, 0x01], // bells
    [0xB5, 0x01, 0x0F, 0x0F, 0xA8, 0xA5, 0x51, 0x02], // vibes
    [0x17, 0xC1, 0x24, 0x07, 0xF8, 0xF8, 0x22, 0x12], // vibraphone
    [0x71, 0x23, 0x11, 0x06, 0x65, 0x74, 0x18, 0x16], // tutti
    [0x01, 0x02, 0xD3, 0x05, 0xC9, 0x95, 0x03, 0x02], // fretless
    [0x61, 0x63, 0x0C, 0x00, 0x94, 0xC0, 0x33, 0xF6], // synth bass
    [0x21, 0x72, 0x0D, 0x00, 0xC1, 0xD5, 0x56, 0x06], // sweep
];

/// Number of channels.
pub const CHANNELS: usize = 6;

/// $0F bit 0: the envelopes output 0 (full volume), while they keep running.
pub const TEST_EG_ZERO: u8 = 0x01;
/// $0F bit 1: both LFOs are held at the start of their period.
pub const TEST_LFO_RESET: u8 = 0x02;
/// $0F bit 2: the phases are held at 0.
pub const TEST_PHASE_RESET: u8 = 0x04;
/// $0F bit 3: the LFOs advance 64 (tremolo) and 1024 (vibrato) times as fast.
pub const TEST_LFO_FAST: u8 = 0x08;

/// Mixer units per unit of the DAC sum: a full-volume pseudo-square (the patch of
/// `db_vrc7`, from bbbradsmith's nes-audio-tests) 11.1 dB louder than an APU pulse at volume
/// 15, the average of two measurements on Lagrange Point (11.3 and 10.9 dB).
pub const GAIN: f32 = 0.001_154;

/// The chip's clock, the NTSC colour subcarrier (315/88 MHz).
const CHIP_HZ: f64 = 315e6 / 88.0;
/// Chip clocks per sample.
const CLOCKS_PER_SAMPLE: f64 = 72.0;

/// Mask of the 19-bit phase.
const PHASE_MASK: u32 = (1 << 19) - 1;
/// Envelope level of silence.
const EG_MUTE: u8 = 127;
/// Damping ends, and operators fall silent, above this level.
const EG_MAX: u8 = EG_MUTE - 4;
/// The rate of the damping before an attack.
const DAMP_RATE: u8 = 12;

/// Tremolo period in samples: 210 steps of 64 (3.7 Hz).
const AM_PERIOD: u16 = 210 * 64;
/// Vibrato period in samples: 8 steps of 1024 (6.1 Hz).
const PM_PERIOD: u16 = 8 * 1024;

/// Frequency multipliers, doubled (0 is 1/2).
const MULTIPLIERS: [u32; 16] = [1, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 20, 24, 24, 30, 30];

/// Key scale level at block 7 by the top 4 bits of the F-number, 8 more than the attenuation
/// in 0.375 dB steps at 3 dB per octave: 0, 9, 12, 13.875, ... 21 dB.
const KEY_SCALE: [u8; 16] = [0, 32, 40, 45, 48, 51, 53, 55, 56, 58, 59, 60, 61, 62, 63, 64];

/// Tremolo attenuation (0.375 dB steps, up to 4.875 dB) over its period, in steps of 64
/// samples.
const AM_TABLE: [u8; 210] = {
    let mut t = [0u8; 210];
    let mut i = 0;
    while i < 210 {
        t[i] = if i < 104 {
            (i / 8) as u8
        } else if i < 107 {
            13
        } else if i < 203 {
            12 - ((i - 107) / 8) as u8
        } else {
            0
        };
        i += 1;
    }
    t
};

/// Vibrato offsets of 2 F by the top 3 bits of the F-number, over the 8 steps of its period.
const PM_TABLE: [[i8; 8]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 1, 0, 0, 0, -1, 0],
    [0, 1, 2, 1, 0, -1, -2, -1],
    [0, 1, 3, 1, 0, -1, -3, -1],
    [0, 2, 4, 2, 0, -2, -4, -2],
    [0, 2, 5, 2, 0, -2, -5, -2],
    [0, 3, 6, 3, 0, -3, -6, -3],
    [0, 3, 7, 3, 0, -3, -7, -3],
];

/// Which samples of 8 advance an envelope, by the low 2 bits of its rate.
const EG_STEPS: [[u8; 8]; 4] =
    [[0, 1, 0, 1, 0, 1, 0, 1], [0, 1, 0, 1, 1, 1, 0, 1], [0, 1, 1, 1, 0, 1, 1, 1], [0, 1, 1, 1, 1, 1, 1, 1]];

/// -log2(sin((i + 0.5) π / 512)) × 256, rounded: the first quarter of a sine as attenuation.
#[rustfmt::skip]
const LOG_SIN: [u16; 256] = [
    2137, 1731, 1543, 1419, 1326, 1252, 1190, 1137, 1091, 1050, 1013, 979, 949, 920, 894, 869,
    846, 825, 804, 785, 767, 749, 732, 717, 701, 687, 672, 659, 646, 633, 621, 609,
    598, 587, 576, 566, 556, 546, 536, 527, 518, 509, 501, 492, 484, 476, 468, 461,
    453, 446, 439, 432, 425, 418, 411, 405, 399, 392, 386, 380, 375, 369, 363, 358,
    352, 347, 341, 336, 331, 326, 321, 316, 311, 307, 302, 297, 293, 289, 284, 280,
    276, 271, 267, 263, 259, 255, 251, 248, 244, 240, 236, 233, 229, 226, 222, 219,
    215, 212, 209, 205, 202, 199, 196, 193, 190, 187, 184, 181, 178, 175, 172, 169,
    167, 164, 161, 159, 156, 153, 151, 148, 146, 143, 141, 138, 136, 134, 131, 129,
    127, 125, 122, 120, 118, 116, 114, 112, 110, 108, 106, 104, 102, 100, 98, 96,
    94, 92, 91, 89, 87, 85, 83, 82, 80, 78, 77, 75, 74, 72, 70, 69,
    67, 66, 64, 63, 62, 60, 59, 57, 56, 55, 53, 52, 51, 49, 48, 47,
    46, 45, 43, 42, 41, 40, 39, 38, 37, 36, 35, 34, 33, 32, 31, 30,
    29, 28, 27, 26, 25, 24, 23, 23, 22, 21, 20, 20, 19, 18, 17, 17,
    16, 15, 15, 14, 13, 13, 12, 12, 11, 10, 10, 9, 9, 8, 8, 7,
    7, 7, 6, 6, 5, 5, 5, 4, 4, 4, 3, 3, 3, 2, 2, 2,
    2, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// (2^(i / 256) - 1) × 1024, rounded: the fraction of the attenuation back to a level.
#[rustfmt::skip]
const EXP: [u16; 256] = [
    0, 3, 6, 8, 11, 14, 17, 20, 22, 25, 28, 31, 34, 37, 40, 42,
    45, 48, 51, 54, 57, 60, 63, 66, 69, 72, 75, 78, 81, 84, 87, 90,
    93, 96, 99, 102, 105, 108, 111, 114, 117, 120, 123, 126, 130, 133, 136, 139,
    142, 145, 148, 152, 155, 158, 161, 164, 168, 171, 174, 177, 181, 184, 187, 190,
    194, 197, 200, 204, 207, 210, 214, 217, 220, 224, 227, 231, 234, 237, 241, 244,
    248, 251, 255, 258, 262, 265, 268, 272, 276, 279, 283, 286, 290, 293, 297, 300,
    304, 308, 311, 315, 318, 322, 326, 329, 333, 337, 340, 344, 348, 352, 355, 359,
    363, 367, 370, 374, 378, 382, 385, 389, 393, 397, 401, 405, 409, 412, 416, 420,
    424, 428, 432, 436, 440, 444, 448, 452, 456, 460, 464, 468, 472, 476, 480, 484,
    488, 492, 496, 501, 505, 509, 513, 517, 521, 526, 530, 534, 538, 542, 547, 551,
    555, 560, 564, 568, 572, 577, 581, 585, 590, 594, 599, 603, 607, 612, 616, 621,
    625, 630, 634, 639, 643, 648, 652, 657, 661, 666, 670, 675, 680, 684, 689, 693,
    698, 703, 708, 712, 717, 722, 726, 731, 736, 741, 745, 750, 755, 760, 765, 770,
    774, 779, 784, 789, 794, 799, 804, 809, 814, 819, 824, 829, 834, 839, 844, 849,
    854, 859, 864, 869, 874, 880, 885, 890, 895, 900, 906, 911, 916, 921, 927, 932,
    937, 942, 948, 953, 959, 964, 969, 975, 980, 986, 991, 996, 1002, 1007, 1013, 1018,
];

/// [`LOG_SIN`] over a whole period of 10-bit phases, for the sine and the half-wave rectified
/// sine: bit 15 marks the negative half, which the half sine replaces with an attenuation
/// that leaves nothing.
const WAVES: [[u16; 1024]; 2] = {
    let mut w = [[0u16; 1024]; 2];
    let mut phase = 0;
    while phase < 1024 {
        let index = if phase & 0x100 != 0 { !phase & 0xFF } else { phase & 0xFF };
        let negative = phase & 0x200 != 0;
        w[0][phase] = LOG_SIN[index] | if negative { 0x8000 } else { 0 };
        w[1][phase] = if negative { 0xFFF } else { LOG_SIN[index] };
        phase += 1;
    }
    w
};

/// [`EXP`] in the order that attenuations look it up, plus the implicit 1024.
const EXP_LEVELS: [u16; 256] = {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = EXP[i ^ 0xFF] + 1024;
        i += 1;
    }
    t
};

/// CPU cycles per sample in `region`, in 1/65536 cycles.
pub fn sample_period(region: ConsoleRegion) -> u64 {
    (CLOCKS_PER_SAMPLE * region.params().cpu_hz() / CHIP_HZ * 65536.0).round() as u64
}

/// One operator's settings in an instrument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperatorPatch {
    pub tremolo: bool,
    pub vibrato: bool,
    /// The envelope holds at the sustain level while the key is on.
    pub sustained: bool,
    /// The key scale rate takes the whole key code, not its top 2 bits.
    pub key_scale_rate: bool,
    /// Frequency multiplier, doubled.
    pub multiplier: u32,
    /// Key scale level (0-3: 0, 1.5, 3 and 6 dB per octave).
    pub key_scale_level: u8,
    /// Half-wave rectified sine.
    pub half_sine: bool,
    pub attack: u8,
    pub decay: u8,
    pub sustain_level: u8,
    pub release: u8,
}

impl OperatorPatch {
    /// Operator `op` (0: modulator, 1: carrier) of instrument bytes `p`.
    #[inline]
    pub fn decode(p: &[u8; 8], op: usize) -> Self {
        let flags = p[op];
        Self {
            tremolo: flags & 0x80 != 0,
            vibrato: flags & 0x40 != 0,
            sustained: flags & 0x20 != 0,
            key_scale_rate: flags & 0x10 != 0,
            multiplier: MULTIPLIERS[usize::from(flags & 0x0F)],
            key_scale_level: p[2 + op] >> 6,
            half_sine: p[3] & (0x08 << op) != 0,
            attack: p[4 + op] >> 4,
            decay: p[4 + op] & 0x0F,
            sustain_level: p[6 + op] >> 4,
            release: p[6 + op] & 0x0F,
        }
    }
}

/// Where an operator's envelope is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Envelope {
    /// Fading out quickly after a key-on, before the attack.
    Damp = 0,
    Attack = 1,
    Decay = 2,
    /// At the sustain level (or below it, for envelopes that are not sustained).
    Sustain = 3,
    Release = 4,
}

/// An operator's running state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operator {
    /// 19-bit phase: a sine period.
    pub phase: u32,
    /// Envelope attenuation in 0.375 dB steps (0-127).
    pub level: u8,
    pub envelope: Envelope,
    /// The last two outputs (the modulator feeds them back).
    pub output: [i16; 2],
}

impl Operator {
    const fn new() -> Self {
        Self { phase: 0, level: EG_MUTE, envelope: Envelope::Release, output: [0; 2] }
    }

    /// Is the operator silent, with nothing but its phase to change until a register write:
    /// fully attenuated, in an envelope that cannot lower the attenuation, and with no output
    /// to feed back?
    fn is_idle(&self, s: &OperatorSetup) -> bool {
        self.level == EG_MUTE
            && self.output == [0, 0]
            && match self.envelope {
                Envelope::Damp => false,
                Envelope::Attack => s.rates[Envelope::Attack as usize].high == 0,
                // At this level, only sustain level 15 ends the decay (in the next sample).
                Envelope::Decay => s.sustain_level != 15,
                Envelope::Sustain | Envelope::Release => true,
            }
    }

    /// Advance the phase by `inc`; returns the 10-bit phase that the sample looks up.
    #[inline]
    fn step_phase(&mut self, inc: u32, test: u8) -> u32 {
        if test & TEST_PHASE_RESET != 0 {
            self.phase = 0;
        }
        self.phase = (self.phase + inc) & PHASE_MASK;
        self.phase >> 9
    }

    /// Advance the envelope by sample `counter`. Returns whether the damping ended, which for
    /// a carrier restarts the phases.
    #[inline]
    fn step_envelope(&mut self, s: &OperatorSetup, counter: u32) -> bool {
        let r = s.rates[self.envelope as usize];
        let steps = &EG_STEPS[usize::from(r.low)];
        let due = counter & r.mask == 0;
        if self.envelope == Envelope::Attack {
            // An attack of a rate below 12 advances in 4 samples in a row each time.
            if self.level > 0 && r.high > 0 && counter & r.mask & !3 == 0 {
                let quarter = ((counter & 0x0C) >> 1) as usize;
                let s = match r.high {
                    12..=14 => 16 - r.high - steps[quarter],
                    // Only a change of the rate mid-attack gets here; it goes all the way.
                    15 => 0,
                    _ if steps[(counter >> r.shift & 7) as usize] != 0 => 4,
                    _ => 0,
                };
                if r.high == 15 {
                    self.level = 0;
                } else if s > 0 {
                    self.level -= (self.level >> s) + 1;
                }
            }
        } else if r.high > 0 && due && self.level < EG_MUTE {
            let quarter = ((counter & 0x0C) >> 1) as usize;
            let step = match r.high {
                13 => steps[quarter | (counter & 1) as usize],
                14 => steps[quarter] + 1,
                15 => 2,
                _ => steps[(counter >> r.shift & 7) as usize],
            };
            self.level = (self.level + step).min(EG_MUTE);
        }
        match self.envelope {
            Envelope::Damp if self.level >= EG_MAX && due => {
                // At once at level 0 for the fastest attack rate.
                if s.instant_attack {
                    self.envelope = Envelope::Decay;
                    self.level = 0;
                } else {
                    self.envelope = Envelope::Attack;
                }
                return true;
            }
            Envelope::Attack if self.level == 0 => self.envelope = Envelope::Decay,
            Envelope::Decay if self.level >> 3 == s.sustain_level => self.envelope = Envelope::Sustain,
            _ => {}
        }
        false
    }
}

/// An envelope rate as the generator applies it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Rate {
    /// The rate plus the top 2 bits of the key scale rate, at most 15 (0: the level holds).
    high: u8,
    /// The low 2 bits of the key scale rate: which of [`EG_STEPS`].
    low: u8,
    /// Rates below 12 (13 out of attacks) advance once in 2^shift samples...
    shift: u8,
    /// ...those whose counter has these bits clear.
    mask: u32,
}

impl Rate {
    fn new(rate: u8, rks: u8, attack: bool) -> Self {
        let (high, low) = if rate == 0 { (0, 0) } else { ((rate + (rks >> 2)).min(15), rks & 3) };
        let shift = match high {
            1..12 if attack => 13 - high,
            _ if attack => 0,
            _ => 13u8.saturating_sub(high),
        };
        Self { high, low, shift, mask: (1 << shift) - 1 }
    }
}

/// What an operator's instrument and its channel's registers make of each sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct OperatorSetup {
    /// Phase increment at each step of the vibrato.
    inc: [u32; 8],
    /// Total level (modulator) or volume (carrier), plus the key scale level, in 0.375 dB
    /// steps.
    attenuation: u32,
    tremolo: bool,
    half_sine: bool,
    sustain_level: u8,
    /// Damping goes straight to the decay.
    instant_attack: bool,
    /// The rate of each [`Envelope`].
    rates: [Rate; 5],
}

impl OperatorSetup {
    /// Operator `op` (0: modulator, 1: carrier) of channel `c` playing instrument bytes `patch`.
    fn new(c: &Channel, patch: &[u8; 8], op: usize) -> Self {
        let p = OperatorPatch::decode(patch, op);
        let key_code = c.block << 1 | (c.fnum >> 8) as u8;
        let rks = if p.key_scale_rate { key_code } else { key_code >> 2 };
        let inc = std::array::from_fn(|step| {
            let pm = if p.vibrato { PM_TABLE[usize::from(c.fnum >> 6)][step] } else { 0 };
            ((u32::from(c.fnum) * 2).wrapping_add_signed(i32::from(pm)) * p.multiplier) << c.block >> 2
        });
        let level = if op == 0 { u32::from(patch[2] & 0x3F) * 2 } else { u32::from(c.volume) * 8 };
        let release = if op == 1 && c.sustain {
            5
        } else if p.sustained {
            p.release
        } else {
            7
        };
        let rate = |rate| Rate::new(rate, rks, false);
        Self {
            inc,
            attenuation: level + key_scale_attenuation(p.key_scale_level, c.fnum, c.block),
            tremolo: p.tremolo,
            half_sine: p.half_sine,
            sustain_level: p.sustain_level,
            instant_attack: (p.attack + (rks >> 2)).min(15) == 15,
            rates: [
                rate(DAMP_RATE),
                Rate::new(p.attack, rks, true),
                rate(p.decay),
                rate(if p.sustained { 0 } else { p.release }),
                rate(release),
            ],
        }
    }
}

/// What a channel's registers make of each sample.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ChannelSetup {
    modulator: OperatorSetup,
    carrier: OperatorSetup,
    /// Right shift of the sum of the modulator's last two outputs that feeds back (0: none).
    feedback: u8,
}

/// What the registers make of each sample, which [`Vrc7Audio`] rebuilds when they change. Not
/// part of the state: not saved, and not compared.
#[derive(Clone, Default)]
struct Setup([ChannelSetup; CHANNELS]);

impl PartialEq for Setup {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Setup {}

impl std::fmt::Debug for Setup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Setup")
    }
}

/// The output of an operator at 10-bit phase `phase` and envelope level `level`, attenuated
/// by `attenuation` more (0.375 dB steps): ±2 × (0-1021), the negative half one less.
#[inline]
fn operator_output(phase: u32, level: u8, attenuation: u32, half_sine: bool) -> i16 {
    if level > EG_MAX {
        return 0;
    }
    let wave = WAVES[usize::from(half_sine)][(phase & 0x3FF) as usize];
    let att = (u32::from(level) + attenuation).min(u32::from(EG_MUTE)) << 4;
    let total = u32::from(wave & 0x7FFF) + att;
    // At most (4095 + 2032) >> 8 = 23: the shift empties the value rather than overflowing.
    let value = (u32::from(EXP_LEVELS[(total & 0xFF) as usize]) >> (total >> 8)) as i16;
    // The chip negates by inverting the bits.
    let sign = wave as i16 >> 15;
    (value ^ sign) << 1
}

/// What the DAC makes of a carrier's output: 9 bits, sign and magnitude.
#[inline]
fn dac(output: i16) -> i32 {
    if output >= 0 { i32::from(output >> 4) } else { -i32::from(!output >> 4) }
}

/// The attenuation of the key scale level `ksl` (0-3) for an F-number and block, in 0.375 dB
/// steps.
#[inline]
fn key_scale_attenuation(ksl: u8, fnum: u16, block: u8) -> u32 {
    if ksl == 0 {
        return 0;
    }
    let level = i32::from(KEY_SCALE[usize::from(fnum >> 5)]) - (i32::from(8 - block) << 3);
    if level <= 0 { 0 } else { (level as u32) << 1 >> (3 - ksl) }
}

/// A channel's registers and operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// 9-bit F-number ($1x, $2x bit 0).
    pub fnum: u16,
    /// $2x bits 1-3.
    pub block: u8,
    /// $2x bit 4.
    pub key: bool,
    /// $2x bit 5: key-off releases at rate 5.
    pub sustain: bool,
    /// $3x bits 4-7 (0: the custom instrument).
    pub instrument: u8,
    /// $3x bits 0-3 (attenuation in 3 dB steps).
    pub volume: u8,
    pub modulator: Operator,
    pub carrier: Operator,
}

impl Channel {
    const fn new() -> Self {
        Self {
            fnum: 0,
            block: 0,
            key: false,
            sustain: false,
            instrument: 0,
            volume: 0,
            modulator: Operator::new(),
            carrier: Operator::new(),
        }
    }

    /// The note's frequency in Hz at a multiplier of 1.
    pub fn frequency(&self) -> f64 {
        f64::from(self.fnum) * CHIP_HZ / CLOCKS_PER_SAMPLE * f64::from(1u32 << self.block) / f64::from(1u32 << 19)
    }
}

/// VRC7 audio state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc7Audio {
    /// $00-$07: the custom instrument.
    pub custom: [u8; 8],
    pub channels: [Channel; CHANNELS],
    /// $0F.
    pub test: u8,
    /// The register that $9030 writes ($9010).
    pub address: u8,
    /// $E000 bit 6: held in reset.
    pub reset: bool,
    /// Samples counted by the envelopes.
    counter: u32,
    /// Tremolo and vibrato positions in their periods.
    am_phase: u16,
    pm_phase: u16,
    /// CPU cycle in which the next sample is computed, and its fraction in 1/65536 cycles.
    next_sample: u64,
    next_fraction: u16,
    /// The DAC sum of the last sample.
    output: i32,
    /// Output last reported to the APU. Not saved: a restored APU starts its synthesis at the
    /// current level, so this is reset to the current output.
    #[serde(skip)]
    last: i32,
    #[serde(skip)]
    setup: Setup,
}

impl Default for Vrc7Audio {
    fn default() -> Self {
        Self::new()
    }
}

impl Vrc7Audio {
    /// Power-on state: silent, all registers 0.
    pub fn new() -> Self {
        let mut a = Self {
            custom: [0; 8],
            channels: [Channel::new(); CHANNELS],
            test: 0,
            address: 0,
            reset: false,
            counter: 0,
            am_phase: 0,
            pm_phase: 0,
            next_sample: 0,
            next_fraction: 0,
            output: 0,
            last: 0,
            setup: Setup::default(),
        };
        a.refresh_all();
        a
    }

    /// Rebuild what channel `ch`'s registers make of each sample.
    fn refresh(&mut self, ch: usize) {
        let patch = self.patch(ch);
        let c = &self.channels[ch];
        self.setup.0[ch] = ChannelSetup {
            modulator: OperatorSetup::new(c, &patch, 0),
            carrier: OperatorSetup::new(c, &patch, 1),
            feedback: match patch[3] & 7 {
                0 => 0,
                fb => 9 - fb,
            },
        };
    }

    fn refresh_all(&mut self) {
        for ch in 0..CHANNELS {
            self.refresh(ch);
        }
    }

    /// Is the state one that the chip can be in (after deserializing)?
    pub fn is_consistent(&self) -> bool {
        let operator = |o: &Operator| o.phase <= PHASE_MASK && o.level <= EG_MUTE;
        self.channels.iter().all(|c| {
            c.fnum < 0x200
                && c.block < 8
                && c.instrument < 16
                && c.volume < 16
                && operator(&c.modulator)
                && operator(&c.carrier)
        }) && self.am_phase < AM_PERIOD
            && self.pm_phase < PM_PERIOD
            && self.output.unsigned_abs() <= 255 * CHANNELS as u32
    }

    /// The instrument bytes that channel `ch` plays.
    pub fn patch(&self, ch: usize) -> [u8; 8] {
        match self.channels[ch].instrument {
            0 => self.custom,
            n => PATCHES[usize::from(n) - 1],
        }
    }

    /// The DAC sum of the last sample.
    pub fn output(&self) -> i32 {
        self.output
    }

    fn level(output: i32) -> f32 {
        output as f32 * GAIN
    }

    /// Report an output change to the APU at CPU cycle `at`.
    fn emit(&mut self, at: u64, apu: &mut Apu) {
        if self.output != self.last {
            apu.add_expansion_delta(at, Self::level(self.output) - Self::level(self.last));
            self.last = self.output;
        }
    }

    /// Forget the reported output: the APU's synthesis was restarted at the current level
    /// (save state load). Also rebuilds what the registers make of each sample, which is not
    /// saved.
    pub fn resync(&mut self) {
        self.last = self.output;
        self.refresh_all();
    }

    /// Count a sample and advance the LFOs; returns the tremolo's attenuation and the
    /// vibrato's step.
    fn tick(&mut self) -> (u32, usize) {
        let test = self.test;
        self.counter = self.counter.wrapping_add(1);
        if test & TEST_LFO_RESET != 0 {
            self.am_phase = 0;
            self.pm_phase = 0;
        } else {
            let (am, pm) = if test & TEST_LFO_FAST != 0 { (64, 1024) } else { (1, 1) };
            self.am_phase = (self.am_phase + am) % AM_PERIOD;
            self.pm_phase = (self.pm_phase + pm) % PM_PERIOD;
        }
        (u32::from(AM_TABLE[usize::from(self.am_phase >> 6)]), usize::from(self.pm_phase >> 10))
    }

    /// Compute one sample; returns the DAC sum.
    fn sample(&mut self) -> i32 {
        let (am, pm_step) = self.tick();
        let (test, counter) = (self.test, self.counter);
        let tremolo = |o: &OperatorSetup| if o.tremolo { am } else { 0 };
        let level = |o: &Operator| if test & TEST_EG_ZERO != 0 { 0 } else { o.level };
        let mut sum = 0;
        for (c, s) in self.channels.iter_mut().zip(&self.setup.0) {
            let (ms, cs) = (&s.modulator, &s.carrier);
            let m_phase = c.modulator.step_phase(ms.inc[pm_step], test);
            c.modulator.step_envelope(ms, counter);
            let c_phase = c.carrier.step_phase(cs.inc[pm_step], test);
            if c.carrier.step_envelope(cs, counter) {
                c.modulator.phase = 0;
                c.carrier.phase = 0;
            }

            let m = &mut c.modulator;
            let feedback = match s.feedback {
                0 => 0,
                shift => (i32::from(m.output[0]) + i32::from(m.output[1])) >> shift,
            };
            let phase = (m_phase as i32 + feedback) as u32 & 0x3FF;
            let modulation = operator_output(phase, level(m), ms.attenuation + tremolo(ms), ms.half_sine);
            m.output = [modulation, m.output[0]];

            let k = &mut c.carrier;
            let phase = (c_phase as i32 + i32::from(modulation)) as u32 & 0x3FF;
            let out = operator_output(phase, level(k), cs.attenuation + tremolo(cs), cs.half_sine);
            k.output = [out, k.output[0]];
            sum += dac(out);
        }
        sum
    }

    /// Is every operator idle ([`Operator::is_idle`]), with the test bits clear? Then the
    /// chip stays silent until a register write, and samples only advance the counters and the
    /// phases.
    fn is_idle(&self) -> bool {
        self.test == 0
            && self.output == 0
            && self
                .channels
                .iter()
                .zip(&self.setup.0)
                .all(|(c, s)| c.modulator.is_idle(&s.modulator) && c.carrier.is_idle(&s.carrier))
    }

    /// What `n` samples of an idle chip do.
    fn skip_idle(&mut self, n: u64) {
        // How many of the samples see each step of the vibrato, which lasts 1024 samples.
        let period = u64::from(PM_PERIOD);
        let mut at_step = [n / period * 1024; 8];
        let (mut pm, mut left) = (u64::from(self.pm_phase), n % period);
        while left > 0 {
            // The next sample advances the vibrato first.
            let next = (pm + 1) % period;
            let run = left.min(1024 - (next & 1023));
            at_step[(next >> 10) as usize] += run;
            pm = (pm + run) % period;
            left -= run;
        }
        self.pm_phase = pm as u16;
        self.am_phase = ((u64::from(self.am_phase) + n) % u64::from(AM_PERIOD)) as u16;
        // The counter and the phases wrap at powers of two that divide 2^32.
        self.counter = self.counter.wrapping_add(n as u32);
        for (c, s) in self.channels.iter_mut().zip(&self.setup.0) {
            for (o, setup) in [(&mut c.modulator, &s.modulator), (&mut c.carrier, &s.carrier)] {
                let advance = at_step
                    .iter()
                    .zip(setup.inc)
                    .fold(0u32, |sum, (&k, inc)| sum.wrapping_add((k as u32).wrapping_mul(inc)));
                o.phase = o.phase.wrapping_add(advance) & PHASE_MASK;
            }
        }
    }

    /// Process the CPU cycles before `target`.
    pub fn run_until(&mut self, target: u64, apu: &mut Apu) {
        if self.next_sample >= target {
            return;
        }
        let period = sample_period(apu.region());
        while self.next_sample < target {
            let silent = self.reset || self.output == 0 && self.is_idle();
            if !silent {
                self.output = self.sample();
            }
            // The DAC holds its value until the next sample, also when a reset silenced it.
            self.emit(self.next_sample, apu);
            let mut samples = 1;
            if silent {
                // Nothing to hear before the next register write: the samples before `target`
                // at once.
                let span = (target - self.next_sample) << 16;
                samples = (span - u64::from(self.next_fraction)).div_ceil(period);
                if !self.reset {
                    self.skip_idle(samples);
                }
            }
            let next = u64::from(self.next_fraction) + samples * period;
            self.next_sample += next >> 16;
            self.next_fraction = next as u16;
        }
    }

    /// $E000 bit 6 (the chip must be run up to the write first): while set, the chip is
    /// silent from the next sample on and its registers are cleared (the vibrato's position
    /// stays).
    pub fn set_reset(&mut self, on: bool) {
        self.reset = on;
        if on {
            *self = Self {
                pm_phase: self.pm_phase,
                counter: self.counter,
                next_sample: self.next_sample,
                next_fraction: self.next_fraction,
                reset: true,
                last: self.last,
                ..Self::new()
            };
        }
    }

    /// $9010: select a register.
    pub fn select(&mut self, value: u8) {
        if !self.reset {
            self.address = value;
        }
    }

    /// $9030: write the selected register (the chip must be run up to the write first).
    pub fn write(&mut self, value: u8) {
        if self.reset {
            return;
        }
        let reg = usize::from(self.address);
        match self.address {
            0x00..=0x07 => {
                self.custom[reg] = value;
                for ch in 0..CHANNELS {
                    if self.channels[ch].instrument == 0 {
                        self.refresh(ch);
                    }
                }
                return;
            }
            0x0F => {
                self.test = value & 0x0F;
                return;
            }
            0x10..=0x15 => {
                let c = &mut self.channels[reg - 0x10];
                c.fnum = c.fnum & 0x100 | u16::from(value);
            }
            0x20..=0x25 => {
                let c = &mut self.channels[reg - 0x20];
                c.fnum = c.fnum & 0xFF | u16::from(value & 1) << 8;
                c.block = value >> 1 & 7;
                c.sustain = value & 0x20 != 0;
                let key = value & 0x10 != 0;
                if key && !c.key {
                    c.modulator.envelope = Envelope::Damp;
                    c.carrier.envelope = Envelope::Damp;
                } else if !key && c.key {
                    c.carrier.envelope = Envelope::Release;
                }
                c.key = key;
            }
            0x30..=0x35 => {
                let c = &mut self.channels[reg - 0x30];
                c.instrument = value >> 4;
                c.volume = value & 0x0F;
            }
            // $0E (rhythm) and the registers of the YM2413's other channels.
            _ => return,
        }
        self.refresh(reg & 0x0F);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write register `reg` through the ports.
    fn poke(a: &mut Vrc7Audio, reg: u8, value: u8) {
        a.select(reg);
        a.write(value);
    }

    #[test]
    fn tables() {
        assert_eq!(AM_TABLE.iter().copied().max(), Some(13));
        assert_eq!(&AM_TABLE[100..112], &[12, 12, 12, 12, 13, 13, 13, 12, 12, 12, 12, 12]);
        assert_eq!(&AM_TABLE[200..], &[1, 1, 1, 0, 0, 0, 0, 0, 0, 0]);
        // The OPL2's log-sine ROM starts with these.
        assert_eq!(LOG_SIN[..4], [2137, 1731, 1543, 1419]);
        assert_eq!(sample_period(ConsoleRegion::Ntsc), 36 << 16);
        assert_eq!(sample_period(ConsoleRegion::Pal) >> 16, 33);
    }

    #[test]
    fn phase_steps_by_fnum_and_block() {
        // Wurly: multipliers of 1, no vibrato.
        let c = Channel { fnum: 0x123, block: 4, ..Channel::new() };
        let setup = OperatorSetup::new(&c, &PATCHES[2], 0);
        assert_eq!(setup.inc, [0x123 << 4; 8]);
        let mut o = Operator::new();
        o.step_phase(setup.inc[0], 0);
        assert_eq!(o.phase, 0x123 << 4);
        // A multiplier of 1/2, and the wrap-around of the 19 bits.
        let c = Channel { fnum: 0x1FF, block: 7, ..Channel::new() };
        let setup = OperatorSetup::new(&c, &[0x00, 0x00, 0, 0, 0, 0, 0, 0], 0);
        o.phase = PHASE_MASK;
        o.step_phase(setup.inc[0], 0);
        assert_eq!(o.phase, (PHASE_MASK + (0x1FF << 6)) & PHASE_MASK);
        // The vibrato: F-number $1FF moves by up to 7 / 1024 in eight steps.
        let setup = OperatorSetup::new(&c, &[0x41, 0x00, 0, 0, 0, 0, 0, 0], 0);
        let base = 0x1FF << 7;
        assert_eq!(setup.inc.map(|i| (i as i32 - base) >> 6), [0, 3, 7, 3, 0, -3, -7, -3]);
        // A4 at block 4, F-number 290.
        let c = Channel { fnum: 290, block: 4, ..Channel::new() };
        assert!((c.frequency() - 440.0).abs() < 1.0, "{}", c.frequency());
    }

    #[test]
    fn operator_output_follows_the_sine() {
        // Full level, no attenuation: the peak at a quarter period.
        assert_eq!(operator_output(0x100, 0, 0, false), 2 * 2042);
        assert_eq!(operator_output(0x300, 0, 0, false), !2042i16 << 1);
        assert_eq!(dac(operator_output(0x100, 0, 0, false)), 255);
        assert_eq!(dac(operator_output(0x300, 0, 0, false)), -255);
        // The rectified sine is 0 in the negative half.
        assert_eq!(operator_output(0x300, 0, 0, true), 0);
        // 6 dB (16 steps) halves it; silent beyond the last levels.
        assert_eq!(operator_output(0x100, 16, 0, false), 2 * 1021);
        assert_eq!(operator_output(0x100, 0, 16, false), 2 * 1021);
        assert_eq!(operator_output(0x100, EG_MAX + 1, 0, false), 0);
        // Key scaling: none at block 0, 3 dB per octave (8 steps) at setting 2.
        assert_eq!(key_scale_attenuation(2, 0x1FF, 0), 0);
        assert_eq!(key_scale_attenuation(2, 0x1FF, 7) - key_scale_attenuation(2, 0x1FF, 6), 8);
        assert_eq!(key_scale_attenuation(3, 0x1FF, 7), 2 * key_scale_attenuation(2, 0x1FF, 7));
    }

    /// Samples until the carrier of channel 0 is in `envelope`.
    fn samples_until(a: &mut Vrc7Audio, envelope: Envelope, limit: usize) -> Option<usize> {
        (1..=limit).find(|_| {
            a.sample();
            a.channels[0].carrier.envelope == envelope
        })
    }

    #[test]
    fn envelope_goes_through_its_phases() {
        let mut a = Vrc7Audio::new();
        // Custom: carrier sustained, attack 10, decay 12, sustain level 2, release 12.
        for (reg, v) in [(0x01u8, 0x21u8), (0x05, 0xAC), (0x07, 0x2C), (0x30, 0x00), (0x10, 0x80)] {
            poke(&mut a, reg, v);
        }
        poke(&mut a, 0x20, 0x10);
        assert_eq!(a.channels[0].carrier.envelope, Envelope::Damp);
        // From silence, damping ends at once.
        assert_eq!(samples_until(&mut a, Envelope::Attack, 4), Some(2));
        // Attack 10 takes 42 steps from silence, 4 in every 16 samples.
        let attack = samples_until(&mut a, Envelope::Decay, 2000).unwrap();
        assert!((160..=176).contains(&attack), "{attack}");
        assert_eq!(a.channels[0].carrier.level, 0);
        // Decay 12 adds a step every 4 samples: 16 steps to sustain level 2.
        let decay = samples_until(&mut a, Envelope::Sustain, 2000).unwrap();
        assert!((60..=68).contains(&decay), "{decay}");
        // Sustained: it holds.
        for _ in 0..1000 {
            a.sample();
        }
        assert_eq!(a.channels[0].carrier.level, 16);
        // Key-off: release 12, to silence.
        poke(&mut a, 0x20, 0x00);
        let release = samples_until(&mut a, Envelope::Release, 1).unwrap();
        assert_eq!(release, 1);
        for _ in 0..(127 - 16) * 4 + 8 {
            a.sample();
        }
        assert_eq!(a.channels[0].carrier.level, EG_MUTE);
        assert_eq!(a.output, 0);
        // The modulator never released.
        assert_ne!(a.channels[0].modulator.envelope, Envelope::Release);
        // The channel's sustain bit releases at rate 5 instead: far slower.
        poke(&mut a, 0x20, 0x30);
        samples_until(&mut a, Envelope::Sustain, 5000).unwrap();
        poke(&mut a, 0x20, 0x20);
        for _ in 0..1000 {
            a.sample();
        }
        assert!(a.channels[0].carrier.level < 24, "{}", a.channels[0].carrier.level);
    }

    #[test]
    fn key_on_damps_a_sounding_note_and_restarts_the_phases() {
        let mut a = Vrc7Audio::new();
        poke(&mut a, 0x30, 0x30); // wurly, loudest
        poke(&mut a, 0x10, 0xAC);
        poke(&mut a, 0x20, 0x18);
        for _ in 0..3000 {
            a.sample();
        }
        assert!(a.channels[0].carrier.level < 40);
        // Key-off and on again in the same sample: the note fades, then starts over.
        poke(&mut a, 0x20, 0x08);
        poke(&mut a, 0x20, 0x18);
        assert_eq!(a.channels[0].carrier.envelope, Envelope::Damp);
        let damping = samples_until(&mut a, Envelope::Attack, 2000).unwrap();
        assert!(damping > 100, "{damping}");
        assert_eq!(a.channels[0].carrier.phase, 0);
        assert_eq!(a.channels[0].modulator.phase, 0);
    }

    #[test]
    fn reset_clears_the_registers_and_ignores_the_ports() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Vrc7Audio::new();
        poke(&mut a, 0x30, 0x10);
        poke(&mut a, 0x10, 0xAC);
        poke(&mut a, 0x20, 0x18);
        a.run_until(36 * 2000, &mut apu);
        assert_ne!(a.output, 0);
        a.set_reset(true);
        assert_eq!((a.output, a.channels[0], a.address), (0, Channel::new(), 0));
        poke(&mut a, 0x10, 0x55);
        assert_eq!(a.channels[0].fnum, 0);
        // Time goes on without samples.
        let pm = a.pm_phase;
        a.run_until(36 * 3000, &mut apu);
        assert_eq!((a.output, a.pm_phase, a.next_sample), (0, pm, 36 * 3000));
        a.set_reset(false);
        poke(&mut a, 0x10, 0x55);
        assert_eq!(a.channels[0].fnum, 0x55);
    }

    fn rng(mut seed: u32) -> impl FnMut() -> u32 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        }
    }

    #[test]
    fn running_in_any_pieces_gives_the_same_sound() {
        let mut rand = rng(0x0F07_5EED);
        let mut heard = 0;
        for round in 0..12 {
            let region = [ConsoleRegion::Ntsc, ConsoleRegion::Pal][round % 2];
            let (mut fast, mut slow) = (Vrc7Audio::new(), Vrc7Audio::new());
            let mut apu_fast = Apu::new(region, 48_000);
            let mut apu_slow = Apu::new(region, 48_000);
            let mut t = 0u64;
            for _ in 0..200 {
                t += u64::from(rand() % 3000);
                fast.run_until(t, &mut apu_fast);
                apu_fast.run_until(t);
                while slow.next_sample < t {
                    let step = slow.next_sample + u64::from(rand() % 40) + 1;
                    slow.run_until(step.min(t), &mut apu_slow);
                }
                apu_slow.run_until(t);
                assert_eq!(fast, slow, "round {round}");
                let r = rand();
                // Mostly loud notes; now and then the test bits.
                let (ch, v) = ((r >> 8) as u8 % 6, (r >> 16) as u8);
                let (reg, v) = match r % 8 {
                    0 => (0x30 + ch, v & 0xF3),
                    1 | 2 => (0x20 + ch, v),
                    3 | 4 => (0x10 + ch, v),
                    5 => (ch, v),
                    6 => ((r >> 12) as u8 & 7, v),
                    _ if r & 0x3F000 == 0 => (0x0F, v),
                    _ => (0x0F, 0),
                };
                for a in [&mut fast, &mut slow] {
                    a.select(reg);
                    a.write(v);
                }
                if rand().is_multiple_of(64) {
                    fast.set_reset(true);
                    slow.set_reset(true);
                    t += 1000;
                    fast.run_until(t, &mut apu_fast);
                    slow.run_until(t, &mut apu_slow);
                    fast.set_reset(false);
                    slow.set_reset(false);
                }
            }
            apu_fast.end_audio_frame();
            apu_slow.end_audio_frame();
            let samples = apu_fast.take_samples();
            assert_eq!(samples, apu_slow.take_samples(), "round {round}: audio differs");
            heard += usize::from(samples.iter().any(|&s| s.abs() > 1e-3));
        }
        assert!(heard >= 10, "only {heard} of 12 rounds made a sound");
    }

    // ------------------------------------------------------------------ reference

    /// The rate where the envelope is, from the instrument and the channel's sustain bit.
    fn reference_rate(o: &Operator, p: &OperatorPatch, channel_sustain: bool) -> u8 {
        match o.envelope {
            Envelope::Damp => DAMP_RATE,
            Envelope::Attack => p.attack,
            Envelope::Decay => p.decay,
            Envelope::Sustain if p.sustained => 0,
            Envelope::Sustain => p.release,
            Envelope::Release if channel_sustain => 5,
            Envelope::Release if p.sustained => p.release,
            Envelope::Release => 7,
        }
    }

    /// [`Operator::step_envelope`] from the registers.
    fn reference_envelope(o: &mut Operator, p: &OperatorPatch, rks: u8, counter: u32, channel_sustain: bool) -> bool {
        let rate = reference_rate(o, p, channel_sustain);
        let (high, low) = if rate == 0 { (0, 0) } else { ((rate + (rks >> 2)).min(15), usize::from(rks & 3)) };
        let steps = &EG_STEPS[low];
        let attack = o.envelope == Envelope::Attack;
        let shift =
            if attack { if (1..12).contains(&high) { 13 - high } else { 0 } } else { 13u8.saturating_sub(high) };
        let mask = (1u32 << shift) - 1;
        let due = counter & mask == 0;
        let quarter = ((counter & 0x0C) >> 1) as usize;
        if attack {
            if o.level > 0 && high > 0 && counter & mask & !3 == 0 {
                if high == 15 {
                    o.level = 0;
                } else {
                    let s = match high {
                        12..=14 => 16 - high - steps[quarter],
                        _ if steps[(counter >> shift & 7) as usize] != 0 => 4,
                        _ => 0,
                    };
                    if s > 0 {
                        o.level = o.level.saturating_sub((o.level >> s) + 1);
                    }
                }
            }
        } else if high > 0 && due {
            let step = match high {
                13 => steps[quarter | (counter & 1) as usize],
                14 => steps[quarter] + 1,
                15 => 2,
                _ => steps[(counter >> shift & 7) as usize],
            };
            o.level = (o.level + step).min(EG_MUTE);
        }
        match o.envelope {
            Envelope::Damp if o.level >= EG_MAX && due => {
                if (p.attack + (rks >> 2)).min(15) == 15 {
                    o.envelope = Envelope::Decay;
                    o.level = 0;
                } else {
                    o.envelope = Envelope::Attack;
                }
                return true;
            }
            Envelope::Attack if o.level == 0 => o.envelope = Envelope::Decay,
            Envelope::Decay if o.level >> 3 == p.sustain_level => o.envelope = Envelope::Sustain,
            _ => {}
        }
        false
    }

    /// [`Vrc7Audio::sample`] from the registers, without the setup that their writes rebuild.
    fn reference_sample(a: &mut Vrc7Audio) -> i32 {
        let (am, pm_step) = a.tick();
        let (test, counter) = (a.test, a.counter);
        let mut sum = 0;
        for ch in 0..CHANNELS {
            let patch = a.patch(ch);
            let c = &mut a.channels[ch];
            let (fnum, block) = (c.fnum, c.block);
            let key_code = block << 1 | (fnum >> 8) as u8;
            let mut phases = [0; 2];
            let mut restart = false;
            for (op, o) in [&mut c.modulator, &mut c.carrier].into_iter().enumerate() {
                let p = OperatorPatch::decode(&patch, op);
                let pm = if p.vibrato { PM_TABLE[usize::from(fnum >> 6)][pm_step] } else { 0 };
                if test & TEST_PHASE_RESET != 0 {
                    o.phase = 0;
                }
                let inc = ((u32::from(fnum) * 2).wrapping_add_signed(i32::from(pm)) * p.multiplier) << block >> 2;
                o.phase = (o.phase + inc) & PHASE_MASK;
                phases[op] = o.phase >> 9;
                let rks = if p.key_scale_rate { key_code } else { key_code >> 2 };
                restart = reference_envelope(o, &p, rks, counter, op == 1 && c.sustain) && op == 1;
            }
            if restart {
                c.modulator.phase = 0;
                c.carrier.phase = 0;
            }
            let mut modulation = 0;
            for (op, o) in [&mut c.modulator, &mut c.carrier].into_iter().enumerate() {
                let p = OperatorPatch::decode(&patch, op);
                let level = if test & TEST_EG_ZERO != 0 { 0 } else { o.level };
                let total = if op == 0 { u32::from(patch[2] & 0x3F) * 2 } else { u32::from(c.volume) * 8 };
                let tremolo = if p.tremolo { am } else { 0 };
                let attenuation = total + key_scale_attenuation(p.key_scale_level, fnum, block) + tremolo;
                let offset = match (op, patch[3] & 7) {
                    (0, 0) => 0,
                    (0, fb) => (i32::from(o.output[0]) + i32::from(o.output[1])) >> (9 - fb),
                    _ => i32::from(modulation),
                };
                let out = operator_output((phases[op] as i32 + offset) as u32 & 0x3FF, level, attenuation, p.half_sine);
                o.output = [out, o.output[0]];
                modulation = out;
            }
            sum += dac(modulation);
        }
        sum
    }

    #[test]
    fn setup_matches_the_registers() {
        let mut rand = rng(0x5E70_0F07);
        let (mut fast, mut slow) = (Vrc7Audio::new(), Vrc7Audio::new());
        let mut heard = 0;
        for i in 0..200_000 {
            let (a, b) = (fast.sample(), reference_sample(&mut slow));
            assert_eq!(a, b, "sample {i}");
            heard += usize::from(a != 0);
            if rand().is_multiple_of(16) {
                let r = rand();
                let (ch, v) = ((r >> 8) as u8 % 6, (r >> 16) as u8);
                let (reg, v) = match r % 16 {
                    0..=2 => (0x30 + ch, v),
                    3..=6 => (0x20 + ch, v),
                    7..=9 => (0x10 + ch, v),
                    10..=13 => ((r >> 12) as u8 & 7, v),
                    14 if r & 0xF000 == 0 => (0x0F, v),
                    _ => (0x0F, 0),
                };
                poke(&mut fast, reg, v);
                poke(&mut slow, reg, v);
            }
            if i % 1000 == 0 {
                assert_eq!(fast, slow, "sample {i}");
            }
        }
        assert!(heard > 100_000, "{heard}");
    }

    /// [`Vrc7Audio::run_until`] without skipping the silence.
    fn run_sample_by_sample(a: &mut Vrc7Audio, target: u64, apu: &mut Apu) {
        let period = sample_period(apu.region());
        while a.next_sample < target {
            if !a.reset {
                a.output = a.sample();
            }
            a.emit(a.next_sample, apu);
            let next = u64::from(a.next_fraction) + period;
            a.next_sample += next >> 16;
            a.next_fraction = next as u16;
        }
    }

    #[test]
    fn skipping_the_silence_changes_nothing() {
        let mut rand = rng(0x51_1E_7C_E5);
        let mut idle = 0;
        for round in 0..16 {
            let region = [ConsoleRegion::Ntsc, ConsoleRegion::Pal][round % 2];
            let (mut fast, mut slow) = (Vrc7Audio::new(), Vrc7Audio::new());
            let mut apu_fast = Apu::new(region, 48_000);
            let mut apu_slow = Apu::new(region, 48_000);
            // A custom instrument with vibrato on both operators, which fall silent after
            // key-off: the modulator ignores it, so it must not be sustained and release
            // quickly. (Most ROM instruments sustain the modulator, which then never falls
            // silent.)
            let r = rand();
            let patch = [
                0x40 | r as u8 & 0x9F,
                0x40 | (r >> 8) as u8 & 0xBF,
                (r >> 16) as u8,
                (r >> 24) as u8 & 0xDF,
                0x91 | (r >> 3) as u8 & 0x6E,
                0x91 | (r >> 11) as u8 & 0x6E,
                0x0F | (r >> 19) as u8 & 0xF0,
                0x0C | (r >> 21) as u8 & 0xF3,
            ];
            for (reg, v) in patch.into_iter().enumerate() {
                poke(&mut fast, reg as u8, v);
                poke(&mut slow, reg as u8, v);
            }
            let mut t = 0u64;
            for _ in 0..60 {
                // Notes, then all keys off, then a long wait: silent after the release.
                let r = rand();
                let ch = (r % 6) as u8;
                let writes = [
                    (0x30 + ch, (r >> 8) as u8 & 3),
                    (0x10 + ch, (r >> 12) as u8),
                    (0x20 + ch, 0x10 | (r >> 20) as u8 & 0x0F),
                ];
                for (reg, v) in writes {
                    poke(&mut fast, reg, v);
                    poke(&mut slow, reg, v);
                }
                t += u64::from(rand() % 20_000);
                fast.run_until(t, &mut apu_fast);
                apu_fast.run_until(t);
                run_sample_by_sample(&mut slow, t, &mut apu_slow);
                apu_slow.run_until(t);
                if rand().is_multiple_of(3) {
                    for ch in 0..6 {
                        poke(&mut fast, 0x20 + ch, 0);
                        poke(&mut slow, 0x20 + ch, 0);
                    }
                    t += u64::from(rand() % 1_000_000);
                    fast.run_until(t, &mut apu_fast);
                    apu_fast.run_until(t);
                    run_sample_by_sample(&mut slow, t, &mut apu_slow);
                    apu_slow.run_until(t);
                    idle += usize::from(fast.is_idle());
                }
                assert_eq!(fast, slow, "round {round}");
            }
            apu_fast.end_audio_frame();
            apu_slow.end_audio_frame();
            assert_eq!(apu_fast.take_samples(), apu_slow.take_samples(), "round {round}: audio differs");
        }
        assert!(idle > 100, "only {idle} silences");
    }
}
