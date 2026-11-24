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
//! * $0F: the test register.
//!
//! The YM2413's rhythm channels and its other three melodic channels are missing.
//!
//! # Synthesis
//!
//! Sources, cited by these tags:
//! * \[AM\]: the YM2413 Application Manual, as transcribed at
//!   <https://www.smspower.org/maxim/Documents/YM2413ApplicationManual>.
//! * \[RE date\]: measurements of a YM2413's digital output, "YM2413 Reverse Engineering
//!   Notes" of that date on SMS Power, e.g.
//!   <https://www.smspower.org/Development/YM2413ReverseEngineeringNotes2015-03-16>.
//! * \[DECAP\]: "OPLx decapsulated" by M. Gambrell and O. Niemitalo, the ROMs read from a
//!   YM3812 die: <https://docs.google.com/document/d/18IGx18NQY_Q1PJVZ-bHywao9bhsDoAqoIn1rIm42nwo>.
//!   The OPLL's die shows ROMs of the same structure and bit pattern \[RE 2015-04-09\], and the
//!   OPLL's output matches them \[RE 2015-04-09, 2015-12-03\].
//! * \[WIKI\]: <https://www.nesdev.org/wiki/VRC7_audio>, with the tests on a VRC7 it cites:
//!   the reset bit (<https://forums.nesdev.org/viewtopic.php?p=224897>) and the test register
//!   (<https://forums.nesdev.org/viewtopic.php?p=236371>).
//!
//! Each sample, every operator makes one output value:
//!
//! * **Phase.** A 19-bit counter per operator, whose top 10 bits are the position in a sine of
//!   1024 steps \[RE 2015-03-11, 2015-03-16\]. Each sample it goes on by
//!   `((2 F + v) M << B) >> 2`: F the F-number, B the block, M the doubled multiplier and v
//!   the vibrato \[RE 2015-03-16, 2015-12-01\]. An operator's attack restarts it from 0
//!   \[RE 2015-12-03, 2017-01-26\].
//! * **Vibrato.** v steps through 0, +F/2, +F, +F/2, 0, -F/2, -F, -F/2 (F here the top 3 bits of
//!   the F-number, rounded down) every 1024 samples: 6.07 Hz and about 14 cents. \[AM\] says
//!   6.4 Hz; the measured period is 8192 samples, the values were measured for F = 7
//!   \[RE 2015-12-01\].
//! * **Tremolo.** An attenuation of 0-13 envelope steps (0-4.875 dB; \[AM\] gives 3.7 Hz, the
//!   manuals of the related chips 4.8 dB) moving one step every 64 samples: 15 steps at 0, 8
//!   at each of 1-12, 3 at 13, 8 at each of 12-1 again, 13440 samples (3.70 Hz) in all
//!   \[RE 2015-11-28\].
//! * **Output.** The attenuation in envelope steps (0.375 dB) is the envelope's level, plus the
//!   modulator's total level (2 steps per unit) or the carrier's volume (8 per unit), plus
//!   the key scale level and the tremolo, at most 127 \[RE 2015-04-09, 2015-11-28,
//!   2016-07-16\]. The log-sine ROM gives the sine's attenuation in 1/256 octave, 16 per
//!   envelope step is added, and the exponent ROM turns the sum into a 12-bit magnitude (at
//!   most 4084) with a sign, negative values in ones' complement \[DECAP, RE 2015-04-09\]. The
//!   half-wave rectified sine gives its negative half the largest attenuation and keeps the
//!   sign, a -0 \[RE 2016-07-16\]. From an envelope level of 124 on, the output is +0
//!   \[RE 2016-07-16\].
//! * **Modulation.** The modulator's output, halved, is doubled and added to the carrier's 10-bit
//!   phase (up to ±8π) \[RE 2015-12-03\]. The carrier takes the modulator's output of the
//!   sample before: measured, the modulator lags one sample behind \[RE 2015-12-03\]. With
//!   feedback FB, the sum of the modulator's last two outputs shifted right by 8 - FB is added
//!   to its own phase \[RE 2015-12-12\] (π/16 to 4π, \[AM\] Table III-6).
//! * **DAC.** The carrier's output shifted right by 4: ±255 in sign and magnitude, the two zeros
//!   at the same level \[RE 2015-03-05, 2015-04-09\].
//! * **Key scale level.** \[AM\] Table III-5, in envelope steps, at 1.5, 3 and 6 dB per octave
//!   for the values 1-3 as measured \[RE 2015-12-16\] (\[AM\] Table III-4 has 1 and 2 the other
//!   way round, as the other OPL chips have them).
//! * **Envelope.** A 7-bit level (0-47.625 dB) \[RE 2015-03-20\] in one of five stages: damp,
//!   attack, decay, sustain and release (\[AM\] Fig. III-1, \[RE 2015-12-31\]). A stage's rate R
//!   becomes `4 R + Rks` (at most 63, 0 for R = 0) with Rks from the block and F-number bit 8,
//!   their top 2 bits without the key scale rate bit (\[AM\] Table III-2, \[RE 2015-12-24\]). A
//!   counter shared by all operators goes on every sample; at rates 4-51 the level moves
//!   when the counter's low `13 - rate / 4` bits are 0, if the next 3 bits select a 1 from
//!   the rate's pattern of 4, 5, 6 or 7 ones in 8 \[RE 2015-03-20, 2016-02-10\]. The decay
//!   adds 1 there; faster decays add 1 or 2 every one or two samples \[RE 2015-03-20,
//!   2017-01-26\]. The attack moves at 4 consecutive samples where the decay moves at one,
//!   to `x - (x >> 4) - 1`; at rates 48-59 every sample, with shifts 1-4
//!   \[RE 2017-01-26\]. A key-on starts the damp (rate 12), which falls to level 124 and starts
//!   the attack there; an attack at rate 60-63 goes to 0 at once, and pauses an attack under
//!   way \[RE 2015-12-31, 2017-01-26\]. The decay ends when the level divided by 8 is the
//!   sustain level \[RE 2015-12-24, 2015-12-31\]. The sustain holds with a sustained envelope
//!   and falls at the release rate without one. A key-off sends the carrier to the release, at
//!   rate 5 with the channel's sustain bit, at its release rate with a sustained envelope and
//!   at 7 otherwise; the modulator ignores it \[RE 2015-12-31\], \[WIKI\].
//! * **Test register** \[WIKI\]: bit 0 sends the operators no attenuation at all (the envelopes
//!   go on); bit 1 holds tremolo and vibrato at their start; bit 2 holds the phases at 0; bit 3
//!   moves tremolo and vibrato every sample and stops the envelopes.
//!
//! The documentation leaves open, so chosen here: where the tremolo's cycle starts (at its
//! 15 steps of 0); how the envelope counter, the stage changes and the steps of one sample
//! line up (stage changes first, then the step of the new stage); the start of the 16-sample
//! patterns of the decays and attacks at rates 52-59 (measured only as the order of their
//! steps); what bit 0 of the test register does to total level, volume and key scale level
//! (all left out: "zero attenuation value is sent to operator unit"); and whether time goes on
//! for the chip in reset (not: the envelope counter and the vibrato stand still).
//!
//! The channels take turns on a 9-bit DAC; their sum is what the console hears. A full-volume
//! channel is about 11 dB louder than an APU pulse at volume 15 (measured on Lagrange Point
//! with a pseudo-square, see [`GAIN`]). Not emulated: the amplifier on the board, which clips
//! sums above about twice a full-volume channel.
//!
//! The patch ROM is the one dumped from a VRC7.
//!
//! References: <https://www.nesdev.org/wiki/VRC7_audio>

use std::fmt;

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

/// Mixer units per unit of the DAC sum: a full-volume pseudo-square (the patch of
/// `db_vrc7`, from bbbradsmith's nes-audio-tests) 11.1 dB louder than an APU pulse at volume
/// 15, the average of two measurements on Lagrange Point (11.3 and 10.9 dB).
pub const GAIN: f32 = 0.001_154;

/// The chip's clock, the NTSC colour subcarrier (315/88 MHz).
const CHIP_HZ: f64 = 315e6 / 88.0;
/// Chip clocks per sample.
const CLOCKS_PER_SAMPLE: f64 = 72.0;

/// Frequency multipliers, doubled (0 is 1/2).
const MULTIPLIERS: [u32; 16] = [1, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 20, 24, 24, 30, 30];

/// The log-sine ROM: the first quarter of a sine, `-log2(sin((i + 0.5) / 256 * π / 2))` in 1/256
/// octave, rounded \[DECAP\] (checked by a test).
#[rustfmt::skip]
const LOGSIN: [u16; 256] = [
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

/// The exponent ROM: `(2^(i / 256) - 1) * 1024`, rounded \[DECAP\] (checked by a test).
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

/// `2^(-i / 256)` as 12 bits, the exponent ROM as the operator reads it: backwards (the
/// log-sine ROM holds negated logarithms), with its implied top bit and doubled
/// \[RE 2015-04-09, 2015-12-03\]; the integer part of the attenuation shifts it right.
static POW2: [u16; 256] = {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = EXP[i ^ 0xFF] << 1 | 0x800;
        i += 1;
    }
    t
};

/// The sines as the operator reads them, by 10-bit phase: the log-sine ROM's attenuation, the
/// first quarter mirrored in the second, and bit 15 the sign of the second half. The
/// half-wave rectified sine (1) gives its second half the largest attenuation and keeps the
/// sign \[RE 2015-04-09, 2016-07-16\].
static SINES: [[u16; 1024]; 2] = {
    let mut t = [[0; 1024]; 2];
    let mut p = 0;
    while p < 1024 {
        let log = LOGSIN[if p & 0x100 != 0 { !p & 0xFF } else { p & 0xFF }];
        let sign = if p & 0x200 != 0 { 0x8000 } else { 0 };
        t[0][p] = log | sign;
        t[1][p] = if sign != 0 { 0xFFF | sign } else { log };
        p += 1;
    }
    t
};

/// Key scale level at 3 dB per octave in block 7, by the top 4 bits of the F-number, in
/// envelope steps: \[AM\] Table III-5 divided by 0.375 dB. Each block lower takes off 3 dB.
static KSL_BLOCK_7: [u8; 16] = [0, 24, 32, 37, 40, 43, 45, 47, 48, 50, 51, 52, 53, 54, 55, 56];

/// Which of 8 steps of a rate move the envelope, by the rate's low 2 bits: 4, 5, 6 or 7 ones
/// in 8, bit `i` for step `i` (measured, \[RE 2016-02-10\]).
static RATE_PATTERNS: [u8; 4] = [0b1010_1010, 0b1011_1010, 0b1110_1110, 0b1111_1110];

/// What a stage's rate does each sample ([`rate_code`]): 0-12 move the envelope when that
/// many low bits of the envelope counter are 0 (for the attack, all but the lowest 2) and the
/// rate's pattern says so; `STILL` never; `FAST` every sample, by a pattern of 16; `FASTEST` (a
/// decay) by 2 every sample.
const STILL: u8 = 13;
const FAST: u8 = 14;
const FASTEST: u8 = 15;

/// Envelope levels from which the output is +0 (the top 5 bits all ones) \[RE 2016-07-16\];
/// the damp ends there.
const SILENT: u8 = 124;
/// The largest attenuation, envelope level and total, in envelope steps.
const MAX_LEVEL: u8 = 127;

/// Samples per tremolo step and steps of its cycle \[RE 2015-11-28\].
const TREMOLO_STEP: u16 = 64;
const TREMOLO_PERIOD: u16 = 210 * TREMOLO_STEP;
/// The tremolo's attenuation in envelope steps at each step of its cycle (see the module
/// documentation).
static TREMOLO: [u8; 210] = {
    let mut t = [0; 210];
    let mut i = 0;
    while i < 210 {
        t[i] = match i {
            0..15 => 0,
            15..111 => 1 + (i as u8 - 15) / 8,
            111..114 => 13,
            _ => 12 - (i as u8 - 114) / 8,
        };
        i += 1;
    }
    t
};
/// Samples per vibrato step; the vibrato counter's top 3 bits are the step \[RE 2015-12-01\].
const VIBRATO_STEP: u16 = 1024;
const VIBRATO_PERIOD: u16 = 8 * VIBRATO_STEP;

/// Test register bits \[WIKI\].
const TEST_NO_ATTENUATION: u8 = 0x01;
const TEST_LFO_HOLD: u8 = 0x02;
const TEST_PHASE_HOLD: u8 = 0x04;
const TEST_LFO_FAST: u8 = 0x08;

/// The phase counters' width.
const PHASE_MASK: u32 = (1 << 19) - 1;
/// The range of the modulator's outputs (halved, ones' complement for negative values).
const MODULATOR_OUT: std::ops::RangeInclusive<i16> = -2043..=2042;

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

/// An envelope's stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    /// After a key-on: falls to silence before the attack.
    Damp = 0,
    Attack = 1,
    /// Falls to the sustain level.
    Decay = 2,
    /// Holds, or falls at the release rate without a sustained envelope.
    Sustain = 3,
    /// After a key-off (the carrier only).
    Release = 4,
}

/// One operator's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operator {
    /// 19 bits; the top 10 are the position in the sine.
    pub phase: u32,
    pub stage: Stage,
    /// The envelope's attenuation, 0-127 in steps of 0.375 dB.
    pub level: u8,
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
    /// $2x bit 5.
    pub sustain: bool,
    /// $3x bits 4-7 (0: the custom instrument).
    pub instrument: u8,
    /// $3x bits 0-3 (attenuation in 3 dB steps).
    pub volume: u8,
    pub modulator: Operator,
    pub carrier: Operator,
    /// The modulator's last two outputs, halved (-2043 to 2042): the carrier's modulation and
    /// the feedback.
    pub modulator_out: [i16; 2],
}

impl Channel {
    /// Power-on state: registers 0, silent.
    pub const fn new() -> Self {
        Self {
            fnum: 0,
            block: 0,
            key: false,
            sustain: false,
            instrument: 0,
            volume: 0,
            modulator: Operator::new(),
            carrier: Operator::new(),
            modulator_out: [0; 2],
        }
    }

    /// The note's frequency in Hz at a multiplier of 1.
    pub fn frequency(&self) -> f64 {
        f64::from(self.fnum) * CHIP_HZ / CLOCKS_PER_SAMPLE * f64::from(1u32 << self.block) / f64::from(1u32 << 19)
    }
}

impl Default for Channel {
    fn default() -> Self {
        Self::new()
    }
}

/// What the registers make of an operator.
#[derive(Debug, Clone, Copy, Default)]
struct OperatorSetup {
    /// Phase increments at the 8 steps of the vibrato.
    steps: [u32; 8],
    /// Attenuation by total level or volume, and key scale level, in envelope steps.
    base: u16,
    /// 0xFF with tremolo, else 0.
    tremolo: u8,
    /// Index in [`SINES`]: 1 for the half-wave rectified sine.
    wave: u8,
    /// Rates of the stages, indexed by [`Stage`], with the key scale rate (0-63).
    rates: [u8; 5],
    /// What the rates do ([`rate_code`]).
    codes: [u8; 5],
    /// The level at which the decay ends, divided by 8.
    sustain_level: u8,
}

/// What the registers make of a channel.
#[derive(Debug, Clone, Copy, Default)]
struct ChannelSetup {
    /// Modulator and carrier.
    ops: [OperatorSetup; 2],
    /// Feedback: the modulator's last two outputs are summed, shifted right by
    /// `feedback_shift` (8 - FB) and masked with `feedback_mask` (0 for FB 0).
    feedback_shift: u8,
    feedback_mask: i32,
}

/// The setups of the channels: derived from the registers, rebuilt when they change, not
/// saved. Equal whatever they hold, as the registers they come from are compared.
#[derive(Clone, Default)]
struct Setups([ChannelSetup; CHANNELS]);

impl PartialEq for Setups {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Setups {}

impl fmt::Debug for Setups {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Setups")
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
    /// The counter that times the envelopes, one step per sample.
    envelope_counter: u16,
    /// Samples into the tremolo's cycle (0 to 13439).
    tremolo: u16,
    /// Samples into the vibrato's cycle (0 to 8191).
    vibrato: u16,
    #[serde(skip)]
    setups: Setups,
    /// CPU cycle in which the next sample is computed, and its fraction in 1/65536 cycles.
    next_sample: u64,
    next_fraction: u16,
    /// The DAC sum of the last sample.
    output: i32,
    /// Output last reported to the APU. Not saved: a restored APU starts its synthesis at the
    /// current level, so this is reset to the current output.
    #[serde(skip)]
    last: i32,
}

impl Default for Vrc7Audio {
    fn default() -> Self {
        Self::new()
    }
}

/// The phase increment at vibrato step `step` \[RE 2015-03-16, 2015-12-01\].
fn phase_step(fnum: u16, block: u8, multiplier: u32, vibrato: bool, step: usize) -> u32 {
    // The top 3 bits of the F-number, and half of them.
    let (f, half) = (i32::from(fnum >> 6), i32::from(fnum >> 7));
    let v = match step & 7 {
        _ if !vibrato => 0,
        1 | 3 => half,
        2 => f,
        5 | 7 => -half,
        6 => -f,
        _ => 0,
    };
    // 2 F + v cannot be negative: |v| <= F / 64.
    (((2 * i32::from(fnum) + v) as u32 * multiplier) << block) >> 2
}

/// Key scale level in envelope steps; `ksl` 1-3 for 1.5, 3 and 6 dB per octave.
fn key_scale_level(ksl: u8, fnum: u16, block: u8) -> u16 {
    if ksl == 0 {
        return 0;
    }
    // At 6 dB per octave: twice Table III-5, 16 steps per block. Halved and quartered,
    // rounded down, as measured at 3 and 1.5 dB per octave \[RE 2015-12-16\].
    let six = 2 * i32::from(KSL_BLOCK_7[usize::from(fnum >> 5)]) - 16 * (7 - i32::from(block));
    (six.max(0) >> (3 - ksl)) as u16
}

/// Is pattern bit `i` of rate `rate` set?
#[inline(always)]
fn pattern(rate: u8, i: u16) -> bool {
    RATE_PATTERNS[usize::from(rate & 3)] >> (i & 7) & 1 != 0
}

/// What `rate` does each sample, in an attack or another stage (see [`STILL`]).
fn rate_code(rate: u8, attack: bool) -> u8 {
    match rate {
        // Rates 60-63 only act as the attack starts.
        0..=3 => STILL,
        60.. if attack => STILL,
        60.. => FASTEST,
        48.. if attack => FAST,
        52.. => FAST,
        // Every 2^(13 - rate / 4) samples, the steps of the pattern [RE 2015-03-20]. Where
        // a fall at the rate moves once, the attack moves on 4 samples in a row: the
        // counter's 2 low bits do not count [RE 2017-01-26].
        _ => 13 - rate / 4,
    }
}

impl Operator {
    /// Silent, as at power-on.
    const fn new() -> Self {
        Self { phase: 0, stage: Stage::Release, level: MAX_LEVEL }
    }

    /// The output for 10-bit phase `phase`, in ones' complement: 12-bit magnitude (0-4084) and
    /// sign.
    #[inline(always)]
    fn output(&self, s: &OperatorSetup, phase: i32, tremolo: u8, test: u8) -> i32 {
        let attenuation = if test & TEST_NO_ATTENUATION != 0 {
            0
        } else if self.level >= SILENT {
            return 0;
        } else {
            (u16::from(self.level) + s.base + u16::from(tremolo & s.tremolo)).min(u16::from(MAX_LEVEL))
        };
        let sine = SINES[usize::from(s.wave)][phase as usize & 0x3FF];
        let x = u32::from(sine & 0x7FFF) + 16 * u32::from(attenuation);
        let magnitude = (u32::from(POW2[x as usize & 0xFF]) >> (x >> 8)) as i32;
        // Ones' complement: all bits flipped for a negative sign.
        magnitude ^ -i32::from(sine >> 15)
    }

    /// One sample of the envelope: the stage changes its level calls for, then its step if
    /// the envelope runs. `zeros` are the trailing zero bits of the envelope counter, and of
    /// all but its lowest 2 bits plus 2.
    #[inline(always)]
    fn envelope(&mut self, s: &OperatorSetup, counter: u16, zeros: [u32; 2], runs: bool) {
        if self.stage == Stage::Damp && self.level >= SILENT {
            // The attack starts, and the phase with it.
            self.phase = 0;
            if s.rates[Stage::Attack as usize] >= 60 {
                self.level = 0;
                self.stage = Stage::Decay;
            } else {
                self.stage = Stage::Attack;
            }
        }
        if self.stage == Stage::Attack && self.level == 0 {
            self.stage = Stage::Decay;
        }
        // The lowest 3 bits do not count, so that a decay by 2 cannot skip the sustain level
        // [RE 2015-12-31].
        if self.stage == Stage::Decay && self.level >> 3 == s.sustain_level {
            self.stage = Stage::Sustain;
        }
        if !runs {
            return;
        }
        let attack = self.stage == Stage::Attack;
        let (rate, code) = (s.rates[self.stage as usize], s.codes[self.stage as usize]);
        if code < STILL {
            if zeros[usize::from(attack)] >= u32::from(code) && pattern(rate, counter >> code) {
                self.level = if attack {
                    self.level.saturating_sub((self.level >> 4) + 1)
                } else {
                    (self.level + 1).min(MAX_LEVEL)
                };
            }
        } else if code == FAST {
            // In 16 samples: the pattern's even bits pick quarters with a larger step
            // [RE 2015-03-20, 2017-01-26]. Where the quarters fall in the counter is not
            // measured.
            let quarter = u8::from(pattern(rate, counter >> 1 & 6));
            self.level = if attack {
                // x - (x >> n) - 1, n from 4 at rate 48 down to 1.
                let shift = 16 - rate / 4 - quarter;
                self.level.saturating_sub((self.level >> shift) + 1)
            } else {
                // Rates 52-55 move every other sample, 56-59 every sample.
                let step = if rate < 56 { quarter | (counter & 1) as u8 } else { 1 + quarter };
                (self.level + step).min(MAX_LEVEL)
            };
        } else if code == FASTEST {
            self.level = (self.level + 2).min(MAX_LEVEL);
        }
    }

    /// Silent until a register write, with every sample leaving the envelope as it is?
    fn is_frozen(&self, s: &OperatorSetup) -> bool {
        let still = |stage: Stage| self.level == MAX_LEVEL || s.rates[stage as usize] < 4;
        self.level >= SILENT
            && match self.stage {
                Stage::Damp => false,
                Stage::Attack => !(4..60).contains(&s.rates[Stage::Attack as usize]),
                Stage::Decay => self.level >> 3 != s.sustain_level && still(Stage::Decay),
                stage => still(stage),
            }
    }
}

/// The sum of the phase increments `steps` over `n` samples from vibrato counter `vibrato`,
/// which moves `speed` per sample.
fn phase_sum(steps: &[u32; 8], vibrato: u16, speed: u16, n: u64) -> u64 {
    if speed == 0 {
        return u64::from(steps[usize::from(vibrato / VIBRATO_STEP)]).wrapping_mul(n);
    }
    // Samples per vibrato step, and how many of the first one are left.
    let per = u64::from(VIBRATO_STEP / speed);
    let mut run = per - u64::from(vibrato % VIBRATO_STEP) / u64::from(speed);
    let cycle: u64 = steps.iter().map(|&s| u64::from(s) * per).sum();
    let mut step = usize::from(vibrato / VIBRATO_STEP);
    let mut left = n;
    let mut sum = 0u64;
    while left > 0 {
        let k = run.min(left);
        sum = sum.wrapping_add(u64::from(steps[step & 7]) * k);
        left -= k;
        step += 1;
        run = per;
        if step & 7 == usize::from(vibrato / VIBRATO_STEP) {
            // Whole cycles at once.
            sum = sum.wrapping_add((left / (8 * per)).wrapping_mul(cycle));
            left %= 8 * per;
        }
    }
    sum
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
            envelope_counter: 0,
            tremolo: 0,
            vibrato: 0,
            setups: Setups::default(),
            next_sample: 0,
            next_fraction: 0,
            output: 0,
            last: 0,
        };
        a.setup_all();
        a
    }

    /// Is the state one that the chip can be in (after deserializing)?
    pub fn is_consistent(&self) -> bool {
        self.channels.iter().all(|c| c.fnum < 0x200 && c.block < 8 && c.instrument < 16 && c.volume < 16)
            && self.output.unsigned_abs() <= 255 * CHANNELS as u32
            && self.channels.iter().all(|c| {
                [c.modulator, c.carrier].iter().all(|o| o.phase <= PHASE_MASK && o.level <= MAX_LEVEL)
                    && c.modulator_out.iter().all(|m| MODULATOR_OUT.contains(m))
            })
            && self.tremolo < TREMOLO_PERIOD
            && self.vibrato < VIBRATO_PERIOD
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
    /// (save state load).
    pub fn resync(&mut self) {
        self.last = self.output;
        self.setup_all();
    }

    /// Work out what the registers make of channel `ch`.
    fn setup(&mut self, ch: usize) {
        let c = &self.channels[ch];
        let p = self.patch(ch);
        let feedback = p[3] & 7;
        let mut setup = ChannelSetup {
            feedback_shift: 8 - feedback,
            feedback_mask: if feedback == 0 { 0 } else { -1 },
            ..ChannelSetup::default()
        };
        for (op, s) in setup.ops.iter_mut().enumerate() {
            let o = OperatorPatch::decode(&p, op);
            let rks = if o.key_scale_rate { c.block << 1 | (c.fnum >> 8) as u8 } else { c.block >> 1 };
            let rate = |r: u8| if r == 0 { 0 } else { (4 * r + rks).min(63) };
            let attenuation = if op == 0 { 2 * u16::from(p[2] & 0x3F) } else { 8 * u16::from(c.volume) };
            // A sustained envelope holds; the other falls at the release rate.
            let sustain = if o.sustained { 0 } else { o.release };
            // [RE 2015-12-31]; [AM] for the channel's sustain bit.
            let release = if c.sustain {
                5
            } else if o.sustained {
                o.release
            } else {
                7
            };
            let rates = [rate(12), rate(o.attack), rate(o.decay), rate(sustain), rate(release)];
            *s = OperatorSetup {
                steps: std::array::from_fn(|i| phase_step(c.fnum, c.block, o.multiplier, o.vibrato, i)),
                base: attenuation + key_scale_level(o.key_scale_level, c.fnum, c.block),
                tremolo: if o.tremolo { 0xFF } else { 0 },
                wave: u8::from(o.half_sine),
                rates,
                codes: std::array::from_fn(|i| rate_code(rates[i], i == Stage::Attack as usize)),
                sustain_level: o.sustain_level,
            };
        }
        self.setups.0[ch] = setup;
    }

    fn setup_all(&mut self) {
        for ch in 0..CHANNELS {
            self.setup(ch);
        }
    }

    /// Compute one sample; returns the DAC sum.
    fn sample(&mut self) -> i32 {
        // Without the test bits, their checks fold away.
        if self.test == 0 { self.sample_with::<false>() } else { self.sample_with::<true>() }
    }

    #[inline(always)]
    fn sample_with<const TEST: bool>(&mut self) -> i32 {
        let test = if TEST { self.test } else { 0 };
        if test & TEST_LFO_HOLD != 0 {
            self.tremolo = 0;
            self.vibrato = 0;
        }
        let tremolo = TREMOLO[usize::from(self.tremolo / TREMOLO_STEP)];
        let vibrato = usize::from(self.vibrato / VIBRATO_STEP);
        let counter = self.envelope_counter;
        let zeros = [counter.trailing_zeros(), (counter >> 2).trailing_zeros() + 2];
        let runs = test & TEST_LFO_FAST == 0;
        let mut sum = 0;
        for (c, s) in self.channels.iter_mut().zip(&self.setups.0) {
            if test & TEST_PHASE_HOLD != 0 {
                c.modulator.phase = 0;
                c.carrier.phase = 0;
            }
            let [m1, m2] = c.modulator_out.map(i32::from);
            let carrier = c.carrier.output(&s.ops[1], (c.carrier.phase >> 9) as i32 + 2 * m1, tremolo, test);
            let feedback = (m1 + m2) >> s.feedback_shift & s.feedback_mask;
            let modulator =
                c.modulator.output(&s.ops[0], (c.modulator.phase >> 9) as i32 + feedback, tremolo, test) >> 1;
            c.modulator_out = [modulator as i16, m1 as i16];
            // Sign and magnitude on the DAC: the top 8 bits of the magnitude, both zeros 0.
            let sign = carrier >> 31;
            sum += ((carrier ^ sign) >> 4 ^ sign) - sign;
            if test & TEST_PHASE_HOLD == 0 {
                c.modulator.phase = (c.modulator.phase + s.ops[0].steps[vibrato]) & PHASE_MASK;
                c.carrier.phase = (c.carrier.phase + s.ops[1].steps[vibrato]) & PHASE_MASK;
            }
            c.modulator.envelope(&s.ops[0], counter, zeros, runs);
            c.carrier.envelope(&s.ops[1], counter, zeros, runs);
        }
        if runs {
            self.envelope_counter = counter.wrapping_add(1);
        }
        if test & TEST_LFO_HOLD == 0 {
            let fast = test & TEST_LFO_FAST != 0;
            self.tremolo += if fast { TREMOLO_STEP } else { 1 };
            if self.tremolo >= TREMOLO_PERIOD {
                self.tremolo -= TREMOLO_PERIOD;
            }
            self.vibrato = (self.vibrato + if fast { VIBRATO_STEP } else { 1 }) % VIBRATO_PERIOD;
        }
        sum
    }

    /// Move the envelope counter and the LFOs on by `n` samples.
    fn advance_timers(&mut self, n: u64) {
        let test = self.test;
        if test & TEST_LFO_FAST == 0 {
            self.envelope_counter = self.envelope_counter.wrapping_add(n as u16);
        }
        if test & TEST_LFO_HOLD == 0 {
            let (t, v) = if test & TEST_LFO_FAST != 0 { (TREMOLO_STEP, VIBRATO_STEP) } else { (1, 1) };
            let advance = |at: u16, by: u16, period: u16| {
                ((u64::from(at) + u64::from(by) * (n % u64::from(period))) % u64::from(period)) as u16
            };
            self.tremolo = advance(self.tremolo, t, TREMOLO_PERIOD);
            self.vibrato = advance(self.vibrato, v, VIBRATO_PERIOD);
        }
    }

    /// Is the chip silent until a register write, with samples changing nothing that can be
    /// heard later except in ways [`Self::skip_idle`] can apply at once?
    fn is_idle(&self) -> bool {
        self.test & TEST_NO_ATTENUATION == 0
            && self
                .channels
                .iter()
                .zip(&self.setups.0)
                .all(|(c, s)| c.modulator.is_frozen(&s.ops[0]) && c.carrier.is_frozen(&s.ops[1]))
    }

    /// What `n` samples of an idle chip do.
    fn skip_idle(&mut self, n: u64) {
        let test = self.test;
        if test & TEST_LFO_HOLD != 0 {
            self.tremolo = 0;
            self.vibrato = 0;
        }
        let speed = match test & (TEST_LFO_HOLD | TEST_LFO_FAST) {
            0 => 1,
            TEST_LFO_FAST => VIBRATO_STEP,
            _ => 0,
        };
        for (c, s) in self.channels.iter_mut().zip(&self.setups.0) {
            for (o, s) in [&mut c.modulator, &mut c.carrier].into_iter().zip(&s.ops) {
                o.phase = if test & TEST_PHASE_HOLD != 0 {
                    0
                } else {
                    (u64::from(o.phase).wrapping_add(phase_sum(&s.steps, self.vibrato, speed, n))
                        & u64::from(PHASE_MASK)) as u32
                };
            }
            // A silent modulator puts out +0.
            c.modulator_out = if n >= 2 { [0, 0] } else { [0, c.modulator_out[0]] };
        }
        self.advance_timers(n);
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
    /// silent from the next sample on and its registers are cleared; the ports ignore writes.
    pub fn set_reset(&mut self, on: bool) {
        self.reset = on;
        if on {
            *self = Self {
                next_sample: self.next_sample,
                next_fraction: self.next_fraction,
                reset: true,
                last: self.last,
                // The reset restarts the tremolo but not the vibrato [WIKI]. The envelope
                // counter is taken to be kept like the vibrato's.
                vibrato: self.vibrato,
                envelope_counter: self.envelope_counter,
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
                        self.setup(ch);
                    }
                }
                return;
            }
            0x0F => {
                self.test = value;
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
                    c.modulator.stage = Stage::Damp;
                    c.carrier.stage = Stage::Damp;
                } else if !key && c.key {
                    // The modulator goes on as if the key were still down.
                    c.carrier.stage = Stage::Release;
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
        self.setup(reg & 0x0F);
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
    fn sample_period_is_36_cycles_on_ntsc() {
        assert_eq!(sample_period(ConsoleRegion::Ntsc), 36 << 16);
        assert_eq!(sample_period(ConsoleRegion::Pal) >> 16, 33);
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
        a.run_until(36 * 3000, &mut apu);
        assert_eq!((a.output, a.next_sample), (0, 36 * 3000));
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
            // A custom instrument with vibrato on both operators, neither sustained, with fast
            // attacks, decays and releases.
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

    // ------------------------------------------------------------------ documented behaviour

    /// Samples per second.
    const RATE: f64 = CHIP_HZ / CLOCKS_PER_SAMPLE;

    /// A carrier alone: the modulator never attacks (AR 0); the carrier attacks at once, holds
    /// at full level (sustained, DR 0, SL 0) and releases fast.
    const SINE: [u8; 8] = [0x20, 0x21, 0x3F, 0x00, 0x00, 0xF0, 0x00, 0x0F];

    /// \[AM\] Table III-7, decay and attack times (0-100%) in ms at rates 4 R + 0, R 1-15, as
    /// read in \[RE 2015-03-20, 2015-03-27\] (the transcription's 40.07, 865.88, 54.87 and 3.30
    /// are misreadings).
    const DECAY_MS: [f64; 15] = [
        20926.6, 10463.3, 5231.64, 2615.82, 1307.91, 653.95, 326.98, 163.49, 81.74, 40.87, 20.44, 10.22, 5.11, 2.55,
        1.27,
    ];
    const ATTACK_MS: [f64; 14] =
        [1730.15, 865.08, 432.54, 216.27, 108.13, 54.07, 27.03, 13.52, 6.76, 3.38, 1.69, 0.84, 0.50, 0.28];

    /// A chip with instrument bytes `patch` as the custom instrument, which channel 0 plays at
    /// full volume.
    fn chip(patch: [u8; 8]) -> Vrc7Audio {
        let mut a = Vrc7Audio::new();
        for (reg, v) in patch.into_iter().enumerate() {
            poke(&mut a, reg as u8, v);
        }
        a
    }

    /// Key channel 0 on.
    fn key_on(a: &mut Vrc7Audio, fnum: u16, block: u8) {
        poke(a, 0x10, fnum as u8);
        poke(a, 0x20, 0x10 | block << 1 | (fnum >> 8) as u8);
    }

    fn run(a: &mut Vrc7Audio, n: usize) -> Vec<i32> {
        (0..n).map(|_| a.sample()).collect()
    }

    /// The largest output in 2048 samples (a period at F-number 256 in block 0).
    fn peak(a: &mut Vrc7Audio) -> i32 {
        run(a, 2048).into_iter().max().unwrap()
    }

    /// Samples until channel 0's carrier satisfies `done`.
    fn samples_until(a: &mut Vrc7Audio, done: impl Fn(&Operator) -> bool) -> usize {
        let mut n = 0;
        while !done(&a.channels[0].carrier) {
            a.sample();
            n += 1;
            assert!(n < 2_000_000, "never");
        }
        n
    }

    fn ms(samples: usize) -> f64 {
        samples as f64 / RATE * 1000.0
    }

    #[test]
    fn roms_follow_the_formulas_read_off_the_die() {
        // [DECAP]: round(-log2(sin((x + 0.5) * π / 256 / 2)) * 256) and
        // round((2^(x / 256) - 1) * 1024), and the ends of its printed tables.
        for (i, (&logsin, &exp)) in LOGSIN.iter().zip(&EXP).enumerate() {
            let x = i as f64;
            let want = -((x + 0.5) * std::f64::consts::PI / 512.0).sin().log2() * 256.0;
            assert_eq!(logsin, want.round() as u16, "log-sine {i}");
            assert_eq!(exp, ((2f64.powf(x / 256.0) - 1.0) * 1024.0).round() as u16, "exponent {i}");
        }
        assert_eq!((LOGSIN[0], LOGSIN[255], EXP[0], EXP[255]), (2137, 0, 0, 1018));
    }

    /// The carrier's phase increment per sample once its attack has started.
    fn carrier_step(multiplier: u8, fnum: u16, block: u8) -> u32 {
        let mut patch = SINE;
        patch[1] = 0x20 | multiplier;
        let mut a = chip(patch);
        key_on(&mut a, fnum, block);
        run(&mut a, 4);
        let before = a.channels[0].carrier.phase;
        run(&mut a, 1);
        a.channels[0].carrier.phase.wrapping_sub(before) & PHASE_MASK
    }

    #[test]
    fn phase_steps_match_the_measured_periods() {
        // [RE 2015-03-16]: samples per entry of the sine (a 1024th of a period), and periods.
        let repeats = |ml, fnum, block| 512.0 / f64::from(carrier_step(ml, fnum, block));
        let period = |ml, fnum, block| f64::from(1 << 19) / f64::from(carrier_step(ml, fnum, block));
        assert_eq!(carrier_step(0, 0, 0), 0);
        assert_eq!(carrier_step(0, 1, 0), 0, "a bit lost");
        assert_eq!(repeats(0, 2, 0), 512.0);
        assert_eq!(repeats(0, 3, 0), 512.0, "a bit lost");
        assert!((repeats(0, 3, 1) - 170.67).abs() < 0.01);
        assert!((repeats(1, 3, 1) - 85.33).abs() < 0.01);
        assert_eq!(repeats(1, 8, 1), 32.0);
        assert_eq!(period(0, 256, 0), 4096.0);
        assert_eq!(period(1, 256, 7), 16.0);
        assert!((period(5, 256, 7) - 3.2).abs() < 1e-9);
        assert_eq!(period(8, 256, 7), 2.0);
        // 0xEF880 does not fit the counter.
        assert_eq!(carrier_step(15, 511, 7), 0x6F880);
    }

    #[test]
    fn a_440_has_the_documented_frequency() {
        // [WIKI]: 49716 Hz * F-number / 2^(19 - block).
        let mut a = chip(SINE);
        key_on(&mut a, 290, 4);
        let out = run(&mut a, RATE as usize);
        let periods = out.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
        assert!(periods.abs_diff(440) <= 1, "{periods} periods in a second");
    }

    #[test]
    fn volumes_and_envelope_levels_give_the_measured_amplitudes() {
        // [RE 2015-03-11, 2015-04-09]: the peak of a sine at volumes 0-15.
        let volumes = [255, 180, 127, 90, 63, 45, 31, 22, 15, 11, 7, 5, 3, 2, 1, 1];
        for (volume, want) in volumes.into_iter().enumerate() {
            let mut a = chip(SINE);
            poke(&mut a, 0x30, volume as u8);
            key_on(&mut a, 256, 0);
            run(&mut a, 8);
            assert_eq!(peak(&mut a), want, "volume {volume}");
        }
        // [RE 2015-03-27, 2016-07-16]: at envelope levels, silent from 124 on.
        let levels =
            [(0, 255), (1, 244), (16, 127), (32, 63), (64, 15), (111, 2), (112, 1), (123, 1), (124, 0), (127, 0)];
        for (level, want) in levels {
            let mut a = chip(SINE);
            key_on(&mut a, 256, 0);
            run(&mut a, 8);
            a.channels[0].carrier.level = level;
            assert_eq!(peak(&mut a), want, "level {level}");
        }
    }

    #[test]
    fn the_half_sine_is_silent_in_its_second_half() {
        // [AM] $03 bit 4, [RE 2015-12-16].
        let mut a = chip([0x20, 0x21, 0x3F, 0x10, 0x00, 0xF0, 0x00, 0x0F]);
        key_on(&mut a, 256, 0);
        // The attack starts and resets the phase.
        run(&mut a, 1);
        let out = run(&mut a, 2048);
        assert_eq!((out[..1024].iter().min(), out[..1024].iter().max()), (Some(&0), Some(&255)));
        assert!(out[1024..].iter().all(|&v| v == 0));
    }

    #[test]
    fn key_scale_levels_match_the_manual_and_the_measurements() {
        // [AM] Table III-5 (3 dB per octave) in block 7 in 0.375 dB steps; [RE 2015-12-16] at
        // 1.5 and 6 dB per octave.
        let block_7 = |ksl| (0..16).map(|f| key_scale_level(ksl, f << 5, 7)).collect::<Vec<_>>();
        assert_eq!(block_7(0), [0; 16]);
        assert_eq!(block_7(1), [0, 12, 16, 18, 20, 21, 22, 23, 24, 25, 25, 26, 26, 27, 27, 28]);
        assert_eq!(block_7(2), [0, 24, 32, 37, 40, 43, 45, 47, 48, 50, 51, 52, 53, 54, 55, 56]);
        assert_eq!(block_7(3), [0, 48, 64, 74, 80, 86, 90, 94, 96, 100, 102, 104, 106, 108, 110, 112]);
        // 3 dB less per block: in block 1, 0.75 dB at the top bits 9 and 3 dB at 15 [AM].
        assert_eq!([8, 9, 15].map(|f| key_scale_level(2, f << 5, 1)), [0, 2, 8]);
        // Measured at 6 dB per octave [RE 2015-12-16].
        assert_eq!([(13, 4), (1, 5), (9, 3), (2, 4)].map(|(f, b)| key_scale_level(3, f << 5, b)), [60, 16, 36, 16]);
    }

    #[test]
    fn decay_and_attack_times_match_the_datasheet() {
        for r in 1..=15u8 {
            // Release from level 0 at rate 4 R (sustained, no key scale rate in block 0).
            let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, 0xF0, 0x00, r]);
            key_on(&mut a, 256, 0);
            run(&mut a, 2);
            poke(&mut a, 0x20, 0x01);
            let t = ms(samples_until(&mut a, |c| c.level == MAX_LEVEL));
            // The first step comes up to two periods of the rate early.
            let slack = ms(1 << (14 - r.min(13))) + DECAY_MS[usize::from(r) - 1] * 0.01;
            assert!((t - DECAY_MS[usize::from(r) - 1]).abs() <= slack, "release rate {r}: {t} ms");
        }
        for r in 1..=14u8 {
            // An attack from silence.
            let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, r << 4, 0x00, 0x0F]);
            key_on(&mut a, 256, 0);
            let t = ms(samples_until(&mut a, |c| c.level == 0));
            let slack = ms(1 << (14 - r.min(12))) + ATTACK_MS[usize::from(r) - 1] * 0.02;
            assert!((t - ATTACK_MS[usize::from(r) - 1]).abs() <= slack, "attack rate {r}: {t} ms");
        }
        // Rates 60-63: at once.
        let mut a = chip(SINE);
        key_on(&mut a, 256, 0);
        assert_eq!(samples_until(&mut a, |c| c.level == 0), 1);
    }

    /// Channel 0's carrier levels, one per sample, until it reaches level 0.
    fn attack_levels(a: &mut Vrc7Audio) -> Vec<u8> {
        let mut levels = vec![a.channels[0].carrier.level];
        while levels.last() != Some(&0) {
            a.sample();
            levels.push(a.channels[0].carrier.level);
            assert!(levels.len() < 1 << 20);
        }
        levels
    }

    #[test]
    fn attacks_visit_the_measured_levels() {
        // [RE 2017-01-26]: from silence, x - (x >> 4) - 1, on 4 samples in a row where a decay
        // at the same rate would move once.
        let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, 0x70, 0x00, 0x0F]);
        key_on(&mut a, 256, 0);
        let levels = attack_levels(&mut a);
        let mut visited = levels.clone();
        visited.dedup();
        let want = [
            127, 119, 111, 104, 97, 90, 84, 78, 73, 68, 63, 59, 55, 51, 47, 44, 41, 38, 35, 32, 29, 27, 25, 23, 21, 19,
            17, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0,
        ];
        assert_eq!(visited, want);
        // Rate 28: 3 levels for a sample each, then one for 125.
        let lengths: Vec<usize> = levels.chunk_by(|a, b| a == b).map(<[u8]>::len).collect();
        let inner = &lengths[1..lengths.len() - 1];
        assert!(
            inner.chunks(4).all(|c| c[..c.len().min(3)].iter().all(|&l| l == 1) && c.get(3).is_none_or(|&l| l == 125))
        );
        // Rate 48 moves every sample, rate 59 mostly by x - (x >> 1) - 1 (the counter decides
        // where the quarter of other steps falls).
        let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, 0xC0, 0x00, 0x0F]);
        key_on(&mut a, 256, 0);
        assert_eq!(attack_levels(&mut a), want);
        let fastest = (0..16).any(|counter| {
            let mut a = chip([0x20, 0x31, 0x3F, 0x00, 0x00, 0xE0, 0x00, 0x0F]);
            a.envelope_counter = counter;
            key_on(&mut a, 0x100, 1);
            attack_levels(&mut a) == [127, 63, 31, 15, 7, 3, 1, 0]
        });
        assert!(fastest);
    }

    /// How much channel 0's carrier level moves at each sample of a release from level 0 at
    /// rate `rr` (sustained), until it is silent.
    fn release_increments(rr: u8, key_scale_rate: bool, fnum: u16, block: u8) -> Vec<u8> {
        let mut a = chip([0x20, 0x21 | u8::from(key_scale_rate) << 4, 0x3F, 0x00, 0x00, 0xF0, 0x00, rr]);
        key_on(&mut a, fnum, block);
        run(&mut a, 2);
        poke(&mut a, 0x20, block << 1 | (fnum >> 8) as u8);
        let mut steps = vec![];
        while a.channels[0].carrier.level < MAX_LEVEL {
            let before = a.channels[0].carrier.level;
            a.sample();
            steps.push(a.channels[0].carrier.level - before);
        }
        steps
    }

    /// Is `seq` `pattern` repeated, starting anywhere in it?
    fn repeats<T: PartialEq>(seq: &[T], pattern: &[T]) -> bool {
        (0..pattern.len()).any(|r| seq.iter().enumerate().all(|(i, s)| *s == pattern[(i + r) % pattern.len()]))
    }

    #[test]
    fn decays_step_as_measured() {
        // [RE 2015-03-20]: rate 14 waits 2048, 1024 and 1024 samples between steps.
        let steps = release_increments(3, false, 0, 4);
        let at: Vec<usize> = steps.iter().enumerate().filter(|&(_, &s)| s != 0).map(|(i, _)| i).collect();
        let gaps: Vec<usize> = at.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(repeats(&gaps, &[2048, 1024, 1024]), "{gaps:?}");
        // [RE 2015-03-20, 2017-01-26]: rates 53, 54 and 57 in 16 samples (1 or 2 levels at a
        // time); rate 60 by 2 every sample.
        let cut = |s: Vec<u8>| s[..s.len() - 4].to_vec();
        let rate_53 = [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 1, 1, 1, 1];
        assert!(repeats(&cut(release_increments(13, true, 0x100, 0)), &rate_53));
        let rate_54 = [0, 1, 0, 1, 1, 1, 1, 1];
        assert!(repeats(&cut(release_increments(13, true, 0, 1)), &rate_54));
        let rate_57 = [2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        assert!(repeats(&cut(release_increments(14, true, 0x100, 0)), &rate_57));
        assert!(cut(release_increments(15, false, 0, 0)).iter().all(|&s| s == 2));
    }

    #[test]
    fn a_key_on_damps_for_10_ms_then_attacks_from_level_124() {
        // [AM] (the damp takes 10 ms), [RE 2015-12-31] (at rate 12), [RE 2017-01-26] (124).
        // A note whose release does not move (RR 0).
        let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, 0x70, 0x00, 0x00]);
        key_on(&mut a, 256, 0);
        samples_until(&mut a, |c| c.level == 0);
        poke(&mut a, 0x20, 0x01);
        run(&mut a, 1000);
        assert_eq!(a.channels[0].carrier.level, 0);
        poke(&mut a, 0x20, 0x11);
        let t = ms(samples_until(&mut a, |c| c.stage == Stage::Attack));
        assert!((t - 10.0).abs() < 0.2, "{t} ms");
        let mut visited = attack_levels(&mut a);
        visited.dedup();
        assert_eq!(visited[..5], [124, 116, 108, 101, 94]);
    }

    #[test]
    fn sustain_and_release_follow_the_envelope_type_and_the_sustain_bit() {
        // [AM] Fig. III-1, [RE 2015-12-31]. Sustained: the decay holds at 8 times SL.
        let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, 0xFF, 0x00, 0x2F]);
        key_on(&mut a, 256, 0);
        run(&mut a, 5000);
        assert_eq!((a.channels[0].carrier.stage, a.channels[0].carrier.level), (Stage::Sustain, 16));
        // Not sustained: on at the release rate.
        let mut a = chip([0x20, 0x01, 0x3F, 0x00, 0x00, 0xFF, 0x00, 0x2F]);
        key_on(&mut a, 256, 0);
        run(&mut a, 5000);
        assert_eq!(a.channels[0].carrier.level, MAX_LEVEL);
        // After a key-off: rate 5 with the channel's sustain bit, RR with a sustained envelope,
        // 7 without.
        let release = |carrier: u8, rr: u8, sustain: bool| {
            let mut a = chip([0x20, carrier, 0x3F, 0x00, 0x00, 0xF0, 0x00, rr]);
            key_on(&mut a, 256, 0);
            run(&mut a, 4);
            assert_eq!(a.channels[0].carrier.level, 0);
            poke(&mut a, 0x20, if sustain { 0x21 } else { 0x01 });
            ms(samples_until(&mut a, |c| c.level == MAX_LEVEL))
        };
        let near = |t: f64, r: usize| (t - DECAY_MS[r - 1]).abs() <= ms(1 << (14 - r)) + DECAY_MS[r - 1] * 0.01;
        assert!(near(release(0x01, 0, false), 7));
        assert!(near(release(0x01, 0, true), 5));
        assert!(near(release(0x21, 9, false), 9));
        assert!(near(release(0x21, 9, true), 5));
        // The modulator goes on as if the key were down.
        let mut a = chip([0x21, 0x21, 0x00, 0x00, 0xF0, 0xF0, 0x0F, 0x0F]);
        key_on(&mut a, 256, 0);
        run(&mut a, 10);
        poke(&mut a, 0x20, 0x01);
        run(&mut a, 5000);
        let c = &a.channels[0];
        assert_eq!(
            [(c.modulator.stage, c.modulator.level), (c.carrier.stage, c.carrier.level)],
            [(Stage::Sustain, 0), (Stage::Release, MAX_LEVEL)]
        );
    }

    /// The largest output of each 64 samples, `n` times.
    fn peaks(a: &mut Vrc7Audio, n: usize) -> Vec<i32> {
        (0..n).map(|_| run(a, 64).into_iter().max().unwrap()).collect()
    }

    /// The period of `seq` in elements.
    fn period(seq: &[i32]) -> usize {
        (1..seq.len() / 2).find(|&p| seq[p..] == seq[..seq.len() - p]).unwrap()
    }

    #[test]
    fn tremolo_has_the_documented_rate_and_depth() {
        // [AM]: 3.7 Hz; 4.8 dB in the manuals of the related chips.
        let mut a = chip([0x20, 0xA1, 0x3F, 0x00, 0x00, 0xF0, 0x00, 0x0F]);
        // Periods of 16 samples.
        key_on(&mut a, 256, 7);
        run(&mut a, 8);
        let p = peaks(&mut a, 3 * 210);
        let hz = RATE / (64 * period(&p)) as f64;
        assert!((hz - 3.7).abs() < 0.01, "{hz} Hz");
        let db = 20.0 * (f64::from(*p.iter().max().unwrap()) / f64::from(*p.iter().min().unwrap())).log10();
        assert!((db - 4.8).abs() < 0.2, "{db} dB");
    }

    #[test]
    fn vibrato_has_the_measured_steps() {
        // [RE 2015-12-01]: F-number 0x1C0 in block 6 at ML 1 steps by these for 1024 samples
        // each: 8192 samples (6.07 Hz; [AM] says 6.4 Hz), about 14 cents.
        let mut a = chip([0x20, 0x61, 0x3F, 0x00, 0x00, 0xF0, 0x00, 0x0F]);
        key_on(&mut a, 0x1C0, 6);
        run(&mut a, 4);
        let steps: Vec<u32> = (0..9 * 1024)
            .map(|_| {
                let before = a.channels[0].carrier.phase;
                a.sample();
                a.channels[0].carrier.phase.wrapping_sub(before) & PHASE_MASK
            })
            .collect();
        let runs: Vec<(u32, usize)> = steps.chunk_by(|a, b| a == b).map(|r| (r[0], r.len())).collect();
        let want = [28672, 28768, 28896, 28768, 28672, 28576, 28448, 28576, 28672, 28768];
        assert_eq!(runs.iter().map(|r| r.0).collect::<Vec<_>>(), want);
        assert!(runs[1..8].iter().all(|r| r.1 == 1024));
        let cents = 1200.0 * (28896.0f64 / 28672.0).log2();
        assert!((cents - 14.0).abs() < 1.0, "{cents} cents");
    }

    #[test]
    fn test_register_bits_do_what_they_did_on_a_vrc7() {
        // [WIKI]. Bit 0: full volume, whatever the envelope and the volume say (the other
        // channels, whose phases stand still, add a constant).
        let mut a = chip(SINE);
        poke(&mut a, 0x30, 0x0F);
        key_on(&mut a, 256, 0);
        run(&mut a, 8);
        a.channels[0].carrier.level = MAX_LEVEL;
        assert_eq!(peak(&mut a), 0);
        poke(&mut a, 0x0F, TEST_NO_ATTENUATION);
        let out = run(&mut a, 2048);
        assert_eq!(out.iter().max().unwrap() - out.iter().min().unwrap(), 2 * 255);
        // Bit 2: the phases stand at 0 (a constant output), the envelope goes on.
        let mut a = chip([0x20, 0x21, 0x3F, 0x00, 0x00, 0xF8, 0x00, 0xF0]);
        key_on(&mut a, 256, 0);
        run(&mut a, 8);
        poke(&mut a, 0x0F, TEST_PHASE_HOLD);
        let out = run(&mut a, 1000);
        assert!(out.iter().all(|&v| v == out[0]) && a.channels[0].carrier.level > 0);
        // Bit 3: tremolo 64 times as fast (and vibrato 1024 times), envelopes stopped.
        let mut a = chip([0x20, 0xA1, 0x3F, 0x00, 0x00, 0xF8, 0x00, 0xF0]);
        key_on(&mut a, 256, 7);
        run(&mut a, 8);
        poke(&mut a, 0x0F, TEST_LFO_FAST);
        let level = a.channels[0].carrier.level;
        // The output repeats after 1680 samples: 16-sample periods, a 210-sample tremolo.
        let out = run(&mut a, 3 * 1680);
        assert_eq!((period(&out), a.channels[0].carrier.level), (1680, level));
        // Bit 1: tremolo and vibrato held at their start, with no attenuation.
        poke(&mut a, 0x0F, TEST_LFO_HOLD);
        a.channels[0].carrier.level = 0;
        a.channels[0].carrier.stage = Stage::Sustain;
        assert!(peaks(&mut a, 300).iter().all(|&p| p == 255));
    }

    #[test]
    fn reset_restarts_the_tremolo_but_not_the_vibrato() {
        // [WIKI].
        let mut a = chip(SINE);
        run(&mut a, 5000);
        let vibrato = a.vibrato;
        a.set_reset(true);
        assert_eq!((a.tremolo, a.vibrato), (0, vibrato));
    }
}
