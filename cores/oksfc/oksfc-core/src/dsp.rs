//! The S-DSP: eight voices of BRR samples, noise, echo, and the stereo mix.

use serde::{Deserialize, Serialize};

use crate::savestate::bytes;

mod batch;

pub use batch::Reach;

// Register addresses: per voice in the low nibble, the voice in the high one, or global.
const VOLL: usize = 0x0;
const VOLR: usize = 0x1;
const PITCHL: usize = 0x2;
const PITCHH: usize = 0x3;
const SRCN: usize = 0x4;
const ADSR1: usize = 0x5;
const ADSR2: usize = 0x6;
const GAIN: usize = 0x7;
const ENVX: usize = 0x8;
const OUTX: usize = 0x9;
const MVOLL: usize = 0x0C;
const EVOLL: usize = 0x2C;
const KON: usize = 0x4C;
const KOFF: usize = 0x5C;
const FLG: usize = 0x6C;
const ENDX: usize = 0x7C;
const EFB: usize = 0x0D;
const PMON: usize = 0x2D;
const NON: usize = 0x3D;
const EON: usize = 0x4D;
const DIR: usize = 0x5D;
const ESA: usize = 0x6D;
const EDL: usize = 0x7D;
const FIR: usize = 0x0F;

/// The hardware's Gaussian interpolation table.
#[rustfmt::skip]
const GAUSS: [i16; 512] = [
    0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000, 0x000,
    0x001, 0x001, 0x001, 0x001, 0x001, 0x001, 0x001, 0x001, 0x001, 0x001, 0x001, 0x002, 0x002, 0x002, 0x002, 0x002,
    0x002, 0x002, 0x003, 0x003, 0x003, 0x003, 0x003, 0x004, 0x004, 0x004, 0x004, 0x004, 0x005, 0x005, 0x005, 0x005,
    0x006, 0x006, 0x006, 0x006, 0x007, 0x007, 0x007, 0x008, 0x008, 0x008, 0x009, 0x009, 0x009, 0x00A, 0x00A, 0x00A,
    0x00B, 0x00B, 0x00B, 0x00C, 0x00C, 0x00D, 0x00D, 0x00E, 0x00E, 0x00F, 0x00F, 0x00F, 0x010, 0x010, 0x011, 0x011,
    0x012, 0x013, 0x013, 0x014, 0x014, 0x015, 0x015, 0x016, 0x017, 0x017, 0x018, 0x018, 0x019, 0x01A, 0x01B, 0x01B,
    0x01C, 0x01D, 0x01D, 0x01E, 0x01F, 0x020, 0x020, 0x021, 0x022, 0x023, 0x024, 0x024, 0x025, 0x026, 0x027, 0x028,
    0x029, 0x02A, 0x02B, 0x02C, 0x02D, 0x02E, 0x02F, 0x030, 0x031, 0x032, 0x033, 0x034, 0x035, 0x036, 0x037, 0x038,
    0x03A, 0x03B, 0x03C, 0x03D, 0x03E, 0x040, 0x041, 0x042, 0x043, 0x045, 0x046, 0x047, 0x049, 0x04A, 0x04C, 0x04D,
    0x04E, 0x050, 0x051, 0x053, 0x054, 0x056, 0x057, 0x059, 0x05A, 0x05C, 0x05E, 0x05F, 0x061, 0x063, 0x064, 0x066,
    0x068, 0x06A, 0x06B, 0x06D, 0x06F, 0x071, 0x073, 0x075, 0x076, 0x078, 0x07A, 0x07C, 0x07E, 0x080, 0x082, 0x084,
    0x086, 0x089, 0x08B, 0x08D, 0x08F, 0x091, 0x093, 0x096, 0x098, 0x09A, 0x09C, 0x09F, 0x0A1, 0x0A3, 0x0A6, 0x0A8,
    0x0AB, 0x0AD, 0x0AF, 0x0B2, 0x0B4, 0x0B7, 0x0BA, 0x0BC, 0x0BF, 0x0C1, 0x0C4, 0x0C7, 0x0C9, 0x0CC, 0x0CF, 0x0D2,
    0x0D4, 0x0D7, 0x0DA, 0x0DD, 0x0E0, 0x0E3, 0x0E6, 0x0E9, 0x0EC, 0x0EF, 0x0F2, 0x0F5, 0x0F8, 0x0FB, 0x0FE, 0x101,
    0x104, 0x107, 0x10B, 0x10E, 0x111, 0x114, 0x118, 0x11B, 0x11E, 0x122, 0x125, 0x129, 0x12C, 0x130, 0x133, 0x137,
    0x13A, 0x13E, 0x141, 0x145, 0x148, 0x14C, 0x150, 0x153, 0x157, 0x15B, 0x15F, 0x162, 0x166, 0x16A, 0x16E, 0x172,
    0x176, 0x17A, 0x17D, 0x181, 0x185, 0x189, 0x18D, 0x191, 0x195, 0x19A, 0x19E, 0x1A2, 0x1A6, 0x1AA, 0x1AE, 0x1B2,
    0x1B7, 0x1BB, 0x1BF, 0x1C3, 0x1C8, 0x1CC, 0x1D0, 0x1D5, 0x1D9, 0x1DD, 0x1E2, 0x1E6, 0x1EB, 0x1EF, 0x1F3, 0x1F8,
    0x1FC, 0x201, 0x205, 0x20A, 0x20F, 0x213, 0x218, 0x21C, 0x221, 0x226, 0x22A, 0x22F, 0x233, 0x238, 0x23D, 0x241,
    0x246, 0x24B, 0x250, 0x254, 0x259, 0x25E, 0x263, 0x267, 0x26C, 0x271, 0x276, 0x27B, 0x280, 0x284, 0x289, 0x28E,
    0x293, 0x298, 0x29D, 0x2A2, 0x2A6, 0x2AB, 0x2B0, 0x2B5, 0x2BA, 0x2BF, 0x2C4, 0x2C9, 0x2CE, 0x2D3, 0x2D8, 0x2DC,
    0x2E1, 0x2E6, 0x2EB, 0x2F0, 0x2F5, 0x2FA, 0x2FF, 0x304, 0x309, 0x30E, 0x313, 0x318, 0x31D, 0x322, 0x326, 0x32B,
    0x330, 0x335, 0x33A, 0x33F, 0x344, 0x349, 0x34E, 0x353, 0x357, 0x35C, 0x361, 0x366, 0x36B, 0x370, 0x374, 0x379,
    0x37E, 0x383, 0x388, 0x38C, 0x391, 0x396, 0x39B, 0x39F, 0x3A4, 0x3A9, 0x3AD, 0x3B2, 0x3B7, 0x3BB, 0x3C0, 0x3C5,
    0x3C9, 0x3CE, 0x3D2, 0x3D7, 0x3DC, 0x3E0, 0x3E5, 0x3E9, 0x3ED, 0x3F2, 0x3F6, 0x3FB, 0x3FF, 0x403, 0x408, 0x40C,
    0x410, 0x415, 0x419, 0x41D, 0x421, 0x425, 0x42A, 0x42E, 0x432, 0x436, 0x43A, 0x43E, 0x442, 0x446, 0x44A, 0x44E,
    0x452, 0x455, 0x459, 0x45D, 0x461, 0x465, 0x468, 0x46C, 0x470, 0x473, 0x477, 0x47A, 0x47E, 0x481, 0x485, 0x488,
    0x48C, 0x48F, 0x492, 0x496, 0x499, 0x49C, 0x49F, 0x4A2, 0x4A6, 0x4A9, 0x4AC, 0x4AF, 0x4B2, 0x4B5, 0x4B7, 0x4BA,
    0x4BD, 0x4C0, 0x4C3, 0x4C5, 0x4C8, 0x4CB, 0x4CD, 0x4D0, 0x4D2, 0x4D5, 0x4D7, 0x4D9, 0x4DC, 0x4DE, 0x4E0, 0x4E3,
    0x4E5, 0x4E7, 0x4E9, 0x4EB, 0x4ED, 0x4EF, 0x4F1, 0x4F3, 0x4F5, 0x4F6, 0x4F8, 0x4FA, 0x4FB, 0x4FD, 0x4FF, 0x500,
    0x502, 0x503, 0x504, 0x506, 0x507, 0x508, 0x50A, 0x50B, 0x50C, 0x50D, 0x50E, 0x50F, 0x510, 0x511, 0x511, 0x512,
    0x513, 0x514, 0x514, 0x515, 0x516, 0x516, 0x517, 0x517, 0x517, 0x518, 0x518, 0x518, 0x518, 0x518, 0x519, 0x519,
];

/// What a voice's envelope does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EnvMode {
    #[default]
    Release,
    Attack,
    Decay,
    Sustain,
}

/// One voice's state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Voice {
    pub env_mode: EnvMode,
    /// The envelope, 11 bits.
    pub env: i32,
    /// The value the envelope's last step computed, in every sample whether or not its rate let
    /// it through, and not clamped to 11 bits. Bent Increase picks its step from this: +32 below
    /// $600, and +8 otherwise, which includes a value that went below 0 or above $7FF.
    env_computed: i32,
    /// Silent samples left after a key-on ([`KEY_ON_DELAY`]).
    key_on_delay: u8,
    /// The address of the BRR block being fetched.
    brr_addr: u16,
    /// The block's next group of four samples (two data bytes) to fetch, 0 to 3.
    brr_group: u8,
    /// The low 12 bits of the pitch counter: the position between two samples.
    fraction: u16,
    /// A ring of decoded samples, in the first [`RING`]: the interpolator's four and those
    /// fetched ahead of them. Past its end the ring's first group stands again, so that any four
    /// samples of the ring in turn lie one after the other ([`Self::window`]). The states of
    /// earlier builds hold other values there ([`Dsp::loaded`]).
    decoded: [i16; RING + GROUP],
    /// Where the next group of decoded samples goes in the ring: its start after a key-on.
    decoded_end: u8,
    /// How many decoded samples lie past the newest one the interpolator uses: 8 at a key-on's
    /// first sample of data, and 1 to 8 after each sample from then on. A key-on's empty samples
    /// do not use it.
    spare: u8,
    /// Unused. Save states hold their fields in order without names, and this keeps the place
    /// of one that the states of earlier builds have, so that they still load: the samples left
    /// until the end of a block without loop silenced the voice, which [`Dsp::run_voice`] now
    /// does as soon as the decoder is on the block.
    _unused: u8,
}

impl Voice {
    /// Stores an envelope result: clamped for the volume, as it is for Bent Increase.
    fn set_env(&mut self, value: i32) {
        self.env_computed = value;
        self.env = value.clamp(0, 0x7FF);
    }

    /// Enters Release with the envelope at 0, as a soft reset or a BRR end without loop does.
    fn silence(&mut self) {
        self.env_mode = EnvMode::Release;
        self.set_env(0);
    }

    /// The voice is released to 0, where it stays whatever it reads until it is keyed on.
    #[inline(always)]
    fn silent(&self) -> bool {
        self.env == 0 && self.env_mode == EnvMode::Release
    }

    /// The step that a sample computes for the envelope, by the voice's registers $x0 to $x7 in
    /// `regs`: its rate and its value. Every sample computes the step that the mode gives, and
    /// the rate decides only whether the envelope takes it ([`Self::step_envelope`]).
    #[inline(always)]
    fn next_envelope(&self, regs: &[u8; 8]) -> (u8, i32) {
        let (adsr1, adsr2, gain) = (regs[ADSR1], regs[ADSR2], regs[GAIN]);
        let env = self.env;
        let exponential = env - (((env - 1) >> 8) + 1);
        let use_adsr = adsr1 & 0x80 != 0;
        match self.env_mode {
            EnvMode::Release => (31, env - 8),
            EnvMode::Attack if use_adsr => match adsr1 & 0x0F {
                0x0F => (31, env + 0x400),
                attack => (attack * 2 + 1, env + 32),
            },
            EnvMode::Decay if use_adsr => ((adsr1 >> 4 & 7) * 2 + 16, exponential),
            EnvMode::Sustain if use_adsr => (adsr2 & 0x1F, exponential),
            // Direct gain holds the level it sets, every sample.
            _ if gain & 0x80 == 0 => (31, i32::from(gain & 0x7F) * 16),
            _ => (
                gain & 0x1F,
                match gain >> 5 & 3 {
                    0 => env - 32,
                    1 => exponential,
                    2 => env + 32,
                    _ => env + if (0..0x600).contains(&self.env_computed) { 32 } else { 8 },
                },
            ),
        }
    }

    /// Whether [`Self::next_envelope`] looks at the value that the sample before computed, not
    /// at the envelope and its mode alone: under Bent Increase.
    #[inline(always)]
    fn bent(&self, regs: &[u8; 8]) -> bool {
        regs[ADSR1] & 0x80 == 0 && regs[GAIN] >= 0xE0 && self.env_mode != EnvMode::Release
    }

    /// Makes the step that computed `next` ([`Self::next_envelope`]), which the envelope takes if
    /// its rate `fires`. The moves between phases, which go on under GAIN as well as under ADSR,
    /// and Bent Increase's next step look at the value computed.
    #[inline(always)]
    fn step_envelope(&mut self, regs: &[u8; 8], next: i32, fires: bool) {
        if fires {
            self.set_env(next);
        } else {
            self.env_computed = next;
        }
        // Under GAIN the hardware reads the sustain level from the GAIN register by accident.
        let level = i32::from((if regs[ADSR1] & 0x80 != 0 { regs[ADSR2] } else { regs[GAIN] }) >> 5);
        match self.env_mode {
            // Attack ends with a value out of the 11 bits, which under GAIN a decrease below 0
            // makes as well as an increase past $7FF.
            EnvMode::Attack if !(0..=0x7FF).contains(&next) => self.env_mode = EnvMode::Decay,
            EnvMode::Decay if next >> 8 == level => self.env_mode = EnvMode::Sustain,
            _ => {}
        }
    }

    /// The four samples the interpolator is on, oldest first.
    fn window(&self) -> [i16; 4] {
        let oldest = usize::from(self.decoded_end) + RING - usize::from(self.spare) - 4;
        let oldest = if oldest >= RING { oldest - RING } else { oldest };
        let window = &self.decoded[oldest..oldest + 4];
        std::array::from_fn(|i| window[i])
    }

    /// Decodes the four nibbles of `data`, the high one first, with `header`'s shift and
    /// filter, and appends the samples to the ring. The filter's previous samples are the two
    /// before them in the ring, which a key-on leaves in place: its first group, at the ring's
    /// start, takes the last two of the ring, whichever group put them there.
    fn decode_group(&mut self, header: u8, data: u16) {
        // Shifts 13 to 15 work as 12 with the nibble reduced to its sign.
        let (shift, sign_only) = match header >> 4 {
            shift @ 0..=12 => (shift, 0),
            _ => (12, 3),
        };
        let Filter { old_by, old_shift, older_by } = FILTERS[usize::from(header >> 2 & 3)];
        let start = usize::from(self.decoded_end);
        // For the ring's first group, the place after the ring's end: the samples before it are
        // the ring's last, and it goes there as well.
        let after = if start == 0 { RING } else { start };
        let mut old = i32::from(self.decoded[after - 1]);
        let mut older = i32::from(self.decoded[after - 2]);
        let mut group = [0; GROUP];
        for (i, decoded) in group.iter_mut().enumerate() {
            let nibble = i32::from((data << (4 * i)) as i16 >> 12) >> sign_only;
            let scaled = (nibble << shift) >> 1;
            let filtered = scaled + ((old * old_by) >> old_shift) + ((older * older_by) >> 4);
            // Saturated to 16 bits, then kept in 15, where a value out of range changes sign.
            let sample = sign15(clamp16(filtered));
            *decoded = sample as i16;
            (older, old) = (old, sample);
        }
        self.decoded[start..][..GROUP].copy_from_slice(&group);
        self.decoded[after..][..GROUP].copy_from_slice(&group);
        let end = start + GROUP;
        self.decoded_end = if end == RING { 0 } else { end as u8 };
    }
}

/// A BRR filter: the sample it adds to a nibble is the last sample decoded times `old_by`,
/// shifted right by `old_shift`, plus the one before it times `older_by`, shifted right by 4.
#[derive(Debug, Clone, Copy)]
struct Filter {
    old_by: i32,
    old_shift: i32,
    older_by: i32,
}

/// The four filters, which a header's bits 2-3 pick, each with what the hardware adds: whole
/// multiples of the two samples, and products of them that it shifts right. The shift would drop
/// no bit of the multiples, so a multiple and a product come out the same as one product.
///
/// Taken from this table rather than by a branch on the filter for each nibble, and with ENDX
/// set without a branch, a fetch mispredicts about one branch less, as the voices' blocks change
/// filters: games that fetched 480-870 groups a frame took 0.4-1.2% fewer cycles.
const FILTERS: [Filter; 4] = [
    // The nibble alone.
    Filter { old_by: 0, old_shift: 0, older_by: 0 },
    // old + (-old >> 4)
    Filter { old_by: 16 - 1, old_shift: 4, older_by: 0 },
    // old * 2 + ((-old * 3) >> 5) - older + (older >> 4)
    Filter { old_by: 2 * 32 - 3, old_shift: 5, older_by: 1 - 16 },
    // old * 2 + ((-old * 13) >> 6) - older + ((older * 3) >> 4)
    Filter { old_by: 2 * 64 - 13, old_shift: 6, older_by: 3 - 16 },
];

/// Samples between two steps of each 5-bit envelope or noise rate. Rate 0 never steps.
const RATE_PERIODS: [u16; 32] = [
    0, 2048, 1536, 1280, 1024, 768, 640, 512, 384, 320, 256, 192, 160, 128, 96, 80, 64, 48, 40, 32, 24, 20, 16, 12, 10,
    8, 6, 5, 4, 3, 2, 1,
];

/// The phase of a rate's steps against the shared counter, by the rate modulo 3.
const RATE_OFFSETS: [u16; 3] = [536, 0, 1040];

/// The shared rate counter counts down from this and wraps: 30720 is a multiple of all periods.
const RATE_COUNTER_TOP: u16 = 0x77FF;

/// The samples of silence between a key-on and the first sample of its data. The second to the
/// fourth fetch the block's first three BRR groups, whatever the pitch, and the envelope starts
/// in the last of them, after that sample's output, so its first step is heard with the first
/// sample of data.
const KEY_ON_DELAY: u8 = 5;

/// The S-SMP cycles before a sample that polls them in which the chip reads KON and KOFF. It
/// works through the voices in a pipeline over its 32 cycles, which [`Dsp::sample`] makes at
/// once where a read sees voice 0's ENVX change ([`readout_cycle`]), and the poll comes 26
/// cycles after that: a write in the 6 cycles left, or in the cycle of the poll, misses it and
/// waits 64 cycles for the next. In the cycle before, the chip clears from KON the voices that the
/// poll before keyed on ([`Dsp::clear_keyed`]): a write to KON in that cycle comes after it.
const KEY_POLL_LEAD: u64 = 6;

/// The S-SMP cycles before a sample in which the chip writes the left channel's half of the
/// echo entry that the sample before made, and the right channel's a cycle later: 25 cycles
/// after the voices, which [`Dsp::sample`] makes at once. An access of the S-SMP to the entry
/// from then on comes after them, which it makes first ([`Dsp::write_echo_due`]), and the next
/// sample makes them if none did. The chip reads ESA, EDL and FLG's bit 5 for the right channel
/// in the first of these cycles, a cycle before the key poll ([`KEY_POLL_LEAD`]), and that bit
/// for the left channel in the cycle before: a write to one of them from then on comes after the
/// chip's read, so the echo write is made before it.
pub(crate) const ECHO_LEAD: u64 = KEY_POLL_LEAD + 1;

/// The key poll of the next sample. `Skip` and `Due` are stored as `false` and `true` were by
/// the field that this replaced, whether the next sample polls, so that states saved before it
/// still load, and `Cleared`, added since, comes last for the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum KeyPoll {
    /// The next sample does not poll: the poll comes every other sample.
    Skip,
    /// The next sample polls KON and KOFF.
    Due,
    /// The next sample's poll is made: a write to KON or KOFF came after the chip's poll
    /// ([`KEY_POLL_LEAD`]), which was made before it, and found these voices to key on.
    Made(u8),
    /// The next sample polls, without the clear of the voices that the poll before keyed on: a
    /// write to KON came in the cycle after the chip's clear ([`KEY_POLL_LEAD`]), and replaced
    /// what the clear left.
    Cleared,
}

/// How many decoded samples a voice needs past the newest one the interpolator uses: a period
/// that starts with fewer fetches the next group, before the interpolator takes its step. The
/// chip decodes into a ring of three groups, two that the interpolator reads from and one in
/// reserve, and decodes a group in place of the first once the position has reached the
/// second: with fewer than 5 samples past the four it uses. The step can then use up to seven of
/// the 5 to 8 samples ahead, as the position stops at $7FFF, so at least one stays.
const BRR_LEAD: u8 = 5;

/// The size of the ring of decoded samples: the chip's three groups. A fetch happens only with
/// fewer than `BRR_LEAD` samples past the interpolator's four, and adds four to them, which the
/// assertion below checks that it holds.
const RING: usize = 12;
const _: () = assert!(RING >= 4 + (BRR_LEAD as usize - 1) + GROUP && RING.is_multiple_of(GROUP));

/// The samples of a group, which are decoded together: those of two bytes of BRR data.
const GROUP: usize = 4;

/// The cycles before the next sample, 32 to 1, in which each voice reads RAM for its BRR in its
/// steps of the chip's pipeline ([`KEY_POLL_LEAD`]): the header of its block with the first of
/// a group's two data bytes, then the second. It reads them in every sample period, whether or
/// not a group is due; a write of the S-SMP in the same cycle comes after the read, and the
/// chip's echo write ([`ECHO_LEAD`]) after the reads before it. Voices 0 and 1 read for the next
/// sample, voices 2 to 7 for the one made at the start of the period ([`BrrReads`]).
///
/// The reads are made when a write to a BRR block that they read comes after them
/// ([`Dsp::read_brr_due`]): until then RAM holds what they would read, and the sample that uses
/// one not made reads RAM then.
const BRR_READ_CYCLES: [[u64; 2]; 8] = [[11, 5], [3, 2], [32, 31], [29, 28], [26, 25], [23, 22], [20, 19], [17, 16]];

/// The voices in the order of their reads in a sample period.
const BRR_ORDER: [usize; 8] = [2, 3, 4, 5, 6, 7, 0, 1];

/// Each voice's place in [`BRR_ORDER`].
const BRR_PLACE: [usize; 8] = {
    let mut place = [0; 8];
    let mut i = 0;
    while i < 8 {
        place[BRR_ORDER[i]] = i;
        i += 1;
    }
    place
};

/// The cycles before the next sample of each read of a sample period in their order, then 0:
/// [`Dsp::brr_due`] after the last.
const BRR_DUE: [u64; 17] = {
    let mut due = [0; 17];
    let mut i = 0;
    while i < 16 {
        due[i] = BRR_READ_CYCLES[BRR_ORDER[i / 2]][i % 2];
        // In order, and none in the cycles of the echo write.
        assert!((i == 0 || due[i] < due[i - 1]) && due[i] != ECHO_LEAD && due[i] != ECHO_LEAD - 1);
        i += 1;
    }
    due
};

/// A voice's reads for its BRR in a sample period ([`BRR_READ_CYCLES`]): the header of the
/// block at `addr` and the data bytes of its group `group`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrrReads {
    addr: u16,
    group: u8,
}

impl BrrReads {
    /// The address of the group's first data byte.
    fn data_addr(&self) -> u16 {
        self.addr.wrapping_add(1 + u16::from(self.group) * 2)
    }
}

/// The voices' reads for their BRR in the sample period under way ([`BrrReads`]), and how many
/// of them have been made, in their order ([`BRR_ORDER`]). Those not made are as RAM is.
///
/// Voices 2 to 7 read after the sample that uses their reads, which [`Dsp::sample`] makes at
/// once, and leave what it does with them to [`Dsp::finish_brr`], as the next sample starts or
/// as the S-SMP accesses ENDX before it: the end check of all but a key-on's first empty
/// sample, and what the masks of voices say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrrPeriod {
    voices: [BrrReads; 8],
    /// Each voice's header and data bytes as read, those not made 0: the period starts with
    /// none made, and two S-DSPs that make its reads at different times are alike.
    read: [[u8; 3]; 8],
    made: u8,
    /// The group is to be decoded, and the decoder to move on from a block's last
    /// ([`Dsp::fetch_brr`]).
    fetches: u8,
    /// Of `fetches`, those decoded already ([`Dsp::endx_access`]).
    decoded: u8,
    /// The poll of the sample has keyed the voice on, which the silence, the move and the raise of
    /// ENDX give way to, whose clear of ENDX waits for the voice's cycle ([`Dsp::endx_access`]),
    /// and whose ring starts once the group is decoded.
    keyed: u8,
}

impl BrrPeriod {
    /// The header that voice `n` reads in the period, from RAM if not made.
    #[inline(always)]
    fn header(&self, n: usize, ram: &[u8; 0x1_0000]) -> u8 {
        if 2 * BRR_PLACE[n] < usize::from(self.made) { self.read[n][0] } else { ram[usize::from(self.voices[n].addr)] }
    }

    /// The header and data bytes that voice `n` reads in the period, from RAM if not made.
    #[inline(always)]
    fn bytes(&self, n: usize, ram: &[u8; 0x1_0000]) -> (u8, [u8; 2]) {
        let r = &self.voices[n];
        let data = usize::from(r.data_addr());
        let mut bytes = [ram[usize::from(r.addr)], ram[data], ram[(data + 1) & 0xFFFF]];
        let first = 2 * BRR_PLACE[n];
        if first < usize::from(self.made) {
            let read = self.read[n];
            bytes = [read[0], read[1], if first + 1 < usize::from(self.made) { read[2] } else { bytes[2] }];
        }
        (bytes[0], [bytes[1], bytes[2]])
    }
}

/// The writes of ENDX of voices 0 and 1, which come before the sample that makes them, as the
/// S-SMP accesses ENDX around them ([`Dsp::endx_access`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndxWrites {
    /// Those of the voices whose write for the next sample an access of the S-SMP after it has
    /// made ahead of the sample.
    ahead: u8,
    /// The bits of ENDX that voice 1's write for the last sample has changed, which a read in the
    /// cycle of the sample does not see yet.
    unseen: u8,
}

/// How many of the BRR blocks that the voices read in the sample period ([`BrrReads`]), and of
/// the entries of the sample directory that they may read ([`Dsp::watch_directory`]), hold each
/// byte of RAM, which a write looks up ([`Dsp::brr_watched`]): it follows from the reads, and two
/// S-DSPs with the same reads are alike whatever it holds. A voice that is not keyed on reads
/// where it was left, which is often the S-SMP's first bytes at power-on, and a coarser map had
/// the writes of variables there make reads.
#[derive(Clone)]
pub struct BrrWatch(Box<[u8; 0x1_0000]>);

impl BrrWatch {
    /// That of `brr` and of the entries at `entries`.
    fn of(brr: &BrrPeriod, entries: &[[u16; 6]; 8]) -> Self {
        let mut watch = Self(Box::new([0; 0x1_0000]));
        for r in &brr.voices {
            watch.count(r.addr, 9, 1);
        }
        for &entry in entries.as_flattened() {
            watch.count(entry, 4, 1);
        }
        watch
    }

    /// Counts by `by` the `len` bytes at `addr`: 9 of a BRR block, 4 of an entry.
    fn count(&mut self, addr: u16, len: u16, by: u8) {
        for i in 0..len {
            let n = &mut self.0[usize::from(addr.wrapping_add(i))];
            *n = n.wrapping_add(by);
        }
    }
}

/// That of a chip at power-on, whose voices all read entry 0 of a directory at $0000.
impl Default for BrrWatch {
    fn default() -> Self {
        Self::of(&BrrPeriod::default(), &[[0; 6]; 8])
    }
}

impl PartialEq for BrrWatch {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for BrrWatch {}

impl std::fmt::Debug for BrrWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrrWatch")
    }
}

/// The cycle in which the chip writes voice `n`'s ENVX, or its OUTX if `outx`, with the values
/// that the last sample made, counted before the next sample as [`BRR_READ_CYCLES`] are, and
/// past 32 for those before the last sample: it writes voice n's OUTX 3n - 4 cycles after the
/// sample, and its ENVX a cycle later. A read of the S-SMP sees a write of the chip from the
/// third cycle after it, as with ENDX ([`Dsp::endx_access`]), and a write of the S-SMP comes
/// after it from the cycle after: [`Dsp::sample`] is made where a read sees voice 0's ENVX
/// change ([`KEY_POLL_LEAD`]).
#[inline(always)]
const fn readout_cycle(n: usize, outx: bool) -> u64 {
    35 + outx as u64 - 3 * n as u64
}

/// The voices' ENVX and OUTX as the S-SMP accesses them around the chip's writes of them
/// ([`readout_cycle`]), which [`Dsp::sample`] makes at once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readouts {
    /// Each voice's ENVX and OUTX before the last sample's values, then as the S-SMP has written
    /// them since: what it reads until the chip's writes, which come after the sample but for
    /// voice 0's.
    before: [[u8; 2]; 8],
    /// What the S-SMP has written to voice 0's ENVX and OUTX after the chip's writes of the
    /// next sample's values, which come before it: the registers keep it.
    kept: [Option<u8>; 2],
}

/// The cycles before the next sample in which each voice reads SRCN, counted as
/// [`BRR_READ_CYCLES`] are, for the address of its entry in the sample directory, which its
/// sample takes the start address from in the first sample after a key-on and the loop address
/// from as its decoder leaves a block with the end flag. Voices 0 to 3 read it for the next
/// sample, voices 4 to 7 for the one made at the start of the period, and a write of the S-SMP
/// in the cycle of a read or after comes after it.
const SRCN_READ_CYCLES: [u64; 8] = [19, 16, 5, 2, 31, 28, 25, 22];

/// The cycles before the next sample in which each voice reads its entry of the sample
/// directory, ADSR1 and PITCHL, counted as [`BRR_READ_CYCLES`] are: 4 cycles after its read of
/// SRCN ([`SRCN_READ_CYCLES`]), voice 1 12. It reads the start address for the first sample after
/// a key-on, and the loop address for the others, which its decoder takes as it leaves a block
/// with the end flag. Voices 0 to 2 read them for the next sample, voices 3 to 7 for the one made
/// at the start of the period ([`Steps`]), and a write to RAM or to the registers in the cycle of
/// a read or after comes after it.
const DIR_READ_CYCLES: [u64; 8] = [15, 4, 1, 30, 27, 24, 21, 18];

/// The cycle before the next sample, counted as [`BRR_READ_CYCLES`] are, in which the chip reads
/// DIR for the voices' reads of the sample directory ([`DIR_READ_CYCLES`]) from then until the
/// same cycle before the sample after: voices 1 and 2 make theirs after it, for the next sample,
/// and voices 0 and 3 to 7 before it, by what it read before the last sample ([`DirLatch`]). A
/// write of the S-SMP in its cycle or after comes after it.
const DIR_LATCH_CYCLE: u64 = 8;

/// DIR as the chip has read it for the voices' reads of the sample directory
/// ([`DIR_LATCH_CYCLE`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirLatch {
    /// What it read before the last sample: voices 0 and 3 to 7 read by it in the sample
    /// period under way, and voice 2 read by it in the one before.
    last: u8,
    /// What it has read before the next sample, where the S-SMP has written DIR since: DIR is
    /// as it read it otherwise.
    held: Option<u8>,
}

impl DirLatch {
    /// Whether the voices read by `dir`, DIR as it stands, in this sample period and the next.
    #[inline(always)]
    fn settled(self, dir: u8) -> bool {
        self.held.is_none() && self.last == dir
    }
}

/// The cycles before the next sample in which each voice reads PITCHH, counted as
/// [`BRR_READ_CYCLES`] are: the cycle after its read of PITCHL ([`DIR_READ_CYCLES`]). Voices 0
/// and 1 read it for the next sample, voices 2 to 7 for the one made at the start of the period
/// ([`Steps`]), and a write in the cycle of a read or after comes after it: voice 2 reads it in
/// the first cycle after the sample, before any write, as it is at the sample.
const PITCHH_READ_CYCLES: [u64; 8] = [14, 3, 32, 29, 26, 23, 20, 17];

/// The cycles before the next sample in which each voice reads ADSR2, GAIN and FLG's soft reset
/// for its envelope, counted as [`BRR_READ_CYCLES`] are: those of its read of PITCHH
/// ([`PITCHH_READ_CYCLES`]) but voice 0's, 8 cycles later. Voices 0 and 1 read them for the next
/// sample, voices 2 to 7 for the one made at the start of the period ([`Steps`]), voice 2 as they
/// are at the sample, and a write in the cycle of a read or after comes after it.
const ENV_READ_CYCLES: [u64; 8] = [6, 3, 32, 29, 26, 23, 20, 17];

/// The cycles before the next sample in which each voice reads VOLL, then VOLR, for its share of
/// the mix and of the echo in the left channel, then the right, counted as [`BRR_READ_CYCLES`]
/// are: VOLL in those of its second read for its BRR, VOLR a cycle later. Voices 0 and 1 read
/// them for the next sample, voices 2 to 7 for the one made at the start of the period
/// ([`Mix`]), and a write in the cycle of a read or after comes after it.
const VOLUME_READ_CYCLES: [[u64; 8]; 2] = [[5, 2, 31, 28, 25, 22, 19, 16], [4, 1, 30, 27, 24, 21, 18, 15]];

/// The cycles before the next sample in which each voice reads its register `reg`, $x2 to $x7,
/// counted as [`BRR_READ_CYCLES`] are.
const fn read_cycles(reg: usize) -> [u64; 8] {
    match reg {
        SRCN => SRCN_READ_CYCLES,
        PITCHL | ADSR1 => DIR_READ_CYCLES,
        PITCHH => PITCHH_READ_CYCLES,
        _ => ENV_READ_CYCLES,
    }
}

/// The voices that read their register `reg`, $x2 to $x7, for the sample made at the start of
/// the period in which they read it ([`read_cycles`]): the others read it for the next sample.
const fn reads_after(reg: usize) -> u8 {
    match reg {
        SRCN => 0xF0,
        PITCHL | ADSR1 => 0xF8,
        _ => 0xFC,
    }
}

/// Each voice's registers $x0 to $x7 as it reads them for a sample ([`read_cycles`]) around the
/// S-SMP's writes of $x2 to $x7, which [`Dsp::sample`], the decodes after it and the steps that
/// voices 3 to 7 make again ([`Steps`]) use. Only the voices whose registers the S-SMP has
/// written in the sample period under way or the one before have their reads here: those of the
/// others are their registers as they are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceReads {
    /// What each voice reads in the period under way, once it has: until then its registers as
    /// they are.
    now: [[u8; 8]; 8],
    /// What each voice read in the period before.
    before: [[u8; 8]; 8],
    /// The voices whose registers the S-SMP has written in the period under way, then in the
    /// one before.
    written: [u8; 2],
    /// FLG as voices 0 and 1 read it for the next sample ([`ENV_READ_CYCLES`]), once the S-SMP
    /// has written it in the period under way: until then it is as it is.
    flg: Option<[u8; 2]>,
}

impl VoiceReads {
    /// Those of a state that kept no FLG as the voices read it, with in `voices` what each voice
    /// read in the sample period under way and in the one before, then the voices whose
    /// registers the S-SMP wrote in each: FLG as it is.
    pub fn of_voices(voices: ([[u8; 8]; 8], [[u8; 8]; 8], [u8; 2])) -> Self {
        let (now, before, written) = voices;
        Self { now, before, written, flg: None }
    }

    /// Those of a state that kept SRCN alone as the voices read it, with registers `regs`: in
    /// `srcn`, what each voice read in the period under way and in the one before, then the
    /// voices whose SRCN the S-SMP wrote in each.
    pub fn of_srcn(regs: &[u8; 128], srcn: ([u8; 8], [u8; 8], [u8; 2])) -> Self {
        let (now, before, written) = srcn;
        let read = |n: usize, value: u8| {
            let mut read: [u8; 8] = std::array::from_fn(|reg| regs[n << 4 | reg]);
            read[SRCN] = value;
            read
        };
        let reads = |srcn: [u8; 8]| std::array::from_fn(|n| read(n, srcn[n]));
        Self::of_voices((reads(now), reads(before), written))
    }
}

/// The steps of the envelope and the position that voices 3 to 7 have made with the last
/// sample, and the soft reset before them. They read ADSR1 and PITCHL for it in the period after
/// it ([`DIR_READ_CYCLES`]), then PITCHH ([`PITCHH_READ_CYCLES`]), ADSR2, GAIN and FLG
/// ([`ENV_READ_CYCLES`]); the steps take them as they were at the sample, and a write of the
/// S-SMP that comes before a voice's read has it make them again from where they started
/// ([`Dsp::step_again`]). Nothing that the steps leave changes in between but what a key-on
/// starts afresh: the reads come before the key poll that a write to KON or KOFF makes early
/// ([`KEY_POLL_LEAD`]), and before the ends of blocks that the S-SMP's access to ENDX brings
/// ([`BRR_READ_CYCLES`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Steps {
    /// The voices whose envelope has started the last sample where `start` has it, before the
    /// soft reset: all but those released to 0, which stay there whatever they read. Those in
    /// their key-on's empty samples ([`KEY_ON_DELAY`]) have made no step.
    envelope: u8,
    /// The voices whose position has stepped with it.
    position: u8,
    /// Where each voice's steps started.
    start: [StepStart; 8],
}

/// A voice's envelope and position ([`Dsp::position`]) before its steps of a sample
/// ([`Steps`]), and the factor of its pitch in the step of the position, in 1024ths: that of
/// pitch modulation, from the output of the voice before, or 1.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StepStart {
    env_mode: EnvMode,
    env: i32,
    env_computed: i32,
    position: u16,
    factor: i32,
}

/// What the last sample mixed, and what else its entry for the echo buffer took. Voices 0 and 1
/// have read VOLL and VOLR for it before it ([`VOLUME_READ_CYCLES`]), and voices 2 to 7 read them
/// in the period after it: the mix takes theirs as they are at the sample, and a write of the
/// S-SMP that comes before a voice's read has the entry and the main output made again
/// ([`Dsp::mix_again`]), which the echo write and the output take after all the reads
/// ([`ECHO_LEAD`], [`MainOut`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mix {
    /// Each voice's output after the envelope, 15 bits.
    outs: [i16; 8],
    /// VOLL and VOLR as each voice has read them for the sample, from the S-SMP's first write
    /// of either after it on: until then they are as they are.
    volumes: Option<[[u8; 2]; 8]>,
    /// The voices whose outputs went to the echo: EON.
    eon: u8,
    /// Each channel's output of the FIR filter, scaled by EFB.
    feedback: [i32; 2],
}

/// The voices' reads of VOLL and VOLR around the S-SMP's writes ([`VOLUME_READ_CYCLES`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeReads {
    /// What the last sample mixed, which a write may have voices 2 to 7 mix again for the echo,
    /// or nothing before the first sample.
    mix: Option<Mix>,
    /// VOLL and VOLR as voices 0 and 1 have read them for the next sample, where the S-SMP has
    /// written them since, as `held` has it: the others are as they are.
    next: [[u8; 2]; 2],
    /// Those of `next` that hold a read, bit 2n + c for voice n's VOLL (c 0) or VOLR (c 1).
    held: u8,
}

/// The main output of the last sample, which the chip sends out in the period after it, once
/// voices 2 to 7 have read VOLL and VOLR for it ([`Mix`]), and what else it took besides the
/// voices' mix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MainOut {
    /// The output, [left, right].
    output: [i16; 2],
    /// MVOLL and MVOLR, or 0 if FLG muted the output.
    master: [u8; 2],
    /// Each channel's output of the FIR filter, scaled by EVOLL or EVOLR, or 0 if FLG muted the
    /// output.
    echo: [i16; 2],
}

impl MainOut {
    /// Channel `c`'s output with `dry` the voices' mix.
    fn of(&self, c: usize, dry: i32) -> i16 {
        clamp16(scale(dry, self.master[c]) + i32::from(self.echo[c])) as i16
    }
}

/// The loop addresses that the voices have read ([`DIR_READ_CYCLES`]) from entries of the sample
/// directory that RAM has had written since, which their decodes take: the others are in RAM
/// as the voices read them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirReads {
    /// The loop address that each voice has read in the sample period under way.
    now: [u16; 8],
    /// The loop address that each voice read in the period before.
    before: [u16; 8],
    /// The voices whose loop address is in `now`, then those whose loop address is in `before`.
    kept: [u8; 2],
}

/// The registers that the chip reads once a sample period for all the voices, and the cycle
/// before the next sample in which it reads each for it, counted as [`BRR_READ_CYCLES`] are: PMON,
/// then NON and EON a cycle later, and FLG for the noise's rate. A write of the S-SMP in the
/// cycle of a read or after comes after it ([`PeriodReads`]).
const PERIOD_READS: [(usize, u64); 4] = [(PMON, 9), (NON, 8), (EON, 8), (FLG, 6)];

/// The registers of [`PERIOD_READS`] as the chip has read them for the next sample, where the
/// S-SMP has written them since: the others are as they are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeriodReads {
    /// What the chip has read of each, in the order of [`PERIOD_READS`].
    values: [u8; 4],
    /// Those of `values` that hold a read.
    held: u8,
}

/// The cycles before the next sample in which the chip reads the left channel's half of the
/// echo entry that the next echo write writes ([`Dsp::echo_entry`]) into the FIR filter, then
/// the right channel's, counted as [`BRR_READ_CYCLES`] are: in the period after the sample that
/// made the entry for that write ([`ECHO_LEAD`]), which [`Dsp::sample`] makes the filter and the
/// feedback of at once. It reads the filter's taps and EFB in the cycles that follow
/// ([`ECHO_REG_READ_CYCLES`]). A write of the S-SMP to one of them before the chip's read has the
/// filter made again ([`Dsp::filter_again`]), and one in the cycle of the read or after comes
/// after it ([`EchoReads`]).
const ECHO_READ_CYCLES: [u64; 2] = [14, 13];

/// The registers that the chip reads for the FIR filter and the feedback of the echo, FIR0 to
/// FIR7 then EFB, and the cycles before the next sample in which it reads each
/// ([`ECHO_READ_CYCLES`]).
const ECHO_REG_READ_CYCLES: [(usize, u64); 9] = {
    let mut reads = [(EFB, 10); 9];
    let cycles = [14, 13, 13, 12, 12, 12, 11, 11];
    let mut t = 0;
    while t < 8 {
        reads[t] = (t << 4 | FIR, cycles[t]);
        t += 1;
    }
    reads
};

/// What the FIR filter and the feedback of the echo that the last sample made take besides the
/// echo entry ([`ECHO_READ_CYCLES`]), which a filter made again takes ([`Dsp::filter_again`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EchoReads {
    /// FIR0 to FIR7 and EFB as the chip has read them, in the order of [`ECHO_REG_READ_CYCLES`],
    /// where the S-SMP has written them since: the others are as they are.
    values: [u8; 9],
    /// Those of `values` that hold a read.
    held: u16,
    /// EVOLL and EVOLR as the main output took them, or 0 if FLG muted it.
    evol: [u8; 2],
}

/// Whether a step of `rate` falls on this value of the shared counter: whether the rate's
/// period divides the counter plus the rate's offset, found without a division ([`RateTest`]).
fn rate_fires(counter: u16, rate: u8) -> bool {
    let t = RATE_TESTS[usize::from(rate) & 31];
    rate != 0 && u32::from(counter + t.offset).wrapping_mul(t.inverse).rotate_right(t.shift) <= t.max
}

/// A rate's offset ([`RATE_OFFSETS`]) and a test of whether its period divides a number. The
/// division of a remainder, made for each voice in each sample, took a sixth of the time of the
/// samples in Star Fox, and 1.5% of the game's cycles. A period is 2^`shift` times an odd
/// factor (1, 3 or 5), and a 32-bit number is a multiple of it if and only if its product with
/// the factor's `inverse` modulo 2^32, rotated right by `shift` bits, is at most `max`, which
/// is 2^32 - 1 over the period (Hacker's Delight, section 10-17).
#[derive(Debug, Clone, Copy)]
struct RateTest {
    offset: u16,
    inverse: u32,
    shift: u32,
    max: u32,
}

/// Each rate's test; rate 0, which never steps, has none.
const RATE_TESTS: [RateTest; 32] = {
    let mut tests = [RateTest { offset: 0, inverse: 0, shift: 0, max: 0 }; 32];
    let mut rate = 1;
    while rate < 32 {
        let period = RATE_PERIODS[rate] as u32;
        let shift = period.trailing_zeros();
        let odd = period >> shift;
        // An odd number is its own inverse modulo 8, and each step of Newton's method doubles
        // the bits that are right: 48 after four.
        let mut inverse = odd;
        let mut step = 0;
        while step < 4 {
            inverse = inverse.wrapping_mul(2u32.wrapping_sub(odd.wrapping_mul(inverse)));
            step += 1;
        }
        tests[rate] = RateTest { offset: RATE_OFFSETS[rate % 3], inverse, shift, max: u32::MAX / period };
        rate += 1;
    }
    tests
};

/// Saturates to the 16 bits of the mixer's additions.
fn clamp16(value: i32) -> i32 {
    value.clamp(-0x8000, 0x7FFF)
}

/// The signed value of the low 15 bits.
fn sign15(value: i32) -> i32 {
    (value << 17) >> 17
}

/// `value` times a signed volume register, over 128. The product of -$8000 and -$80 overflows
/// the multiplier and comes out negative, which the wrap to 16 bits gives.
fn scale(value: i32, volume: u8) -> i32 {
    i32::from(((value * i32::from(volume as i8)) >> 7) as i16)
}

/// The Gaussian interpolation of the four samples at a position between them, 15 bits. The
/// table's weights can sum to $801: the third term wraps at 16 bits, which turns three samples
/// of -$4000 into +$3FF8, and only the last one saturates.
fn interpolate(history: &[i16; 4], fraction: u16) -> i32 {
    let weights = &WEIGHTS[usize::from(fraction >> 4) & 0xFF];
    let term = |i: usize| (i32::from(weights[i]) * i32::from(history[i])) >> 10;
    let sum = i32::from((term(0) + term(1) + term(2)) as i16);
    clamp16(sum + term(3)) >> 1
}

/// The weights in [`GAUSS`] of the four samples, oldest first, at each 256th between two of them.
static WEIGHTS: [[i16; 4]; 256] = {
    let mut weights = [[0; 4]; 256];
    let mut i = 0;
    while i < 256 {
        weights[i] = [GAUSS[0xFF - i], GAUSS[0x1FF - i], GAUSS[0x100 + i], GAUSS[i]];
        i += 1;
    }
    weights
};

/// The S-DSP's state, saved in save states.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dsp {
    #[serde(with = "bytes")]
    pub regs: [u8; 128],
    pub voices: [Voice; 8],
    /// The noise generator's shift register, as the last sample took it.
    pub noise: i32,
    /// The value last written to KON, less the voices that the polls have cleared from it. KON
    /// reads back as written, but a poll clears here the voices that the poll before keyed on
    /// before it keys on what is left: a write keys a voice on once, and a write between two
    /// polls keys on at the second only the voices that the first did not. A state saved when
    /// the polls emptied it loads the same: the next poll would clear those keys from it.
    kon_latch: u8,
    /// The next sample's poll of KON and KOFF.
    key_poll: KeyPoll,
    /// The counter shared by all envelope and noise rates. The key poll comes in the samples
    /// that take it to an even value, so that the rates' steps meet a key-on in the same phase
    /// whenever the S-SMP writes KON. At power-on it is 1, which the first sample, which polls,
    /// takes to 0.
    rate_counter: u16,
    /// The entry of the echo buffer that the last sample has read, and that its echo write
    /// overwrites ([`Self::echo_out`]).
    echo_index: u16,
    /// The length of the echo buffer in entries, taken from EDL each time the index is 0.
    echo_entries: u16,
    /// The page of that entry: ESA as the chip read it at the echo write before.
    echo_page: u8,
    /// The FIR filter's last eight inputs of each channel.
    fir: [[i16; 8]; 2],
    /// Where the FIR filter's newest input is.
    fir_pos: u8,
    /// The entry for the echo buffer that the last sample has made, each channel's half until
    /// the chip writes it in the cycles before the next sample ([`ECHO_LEAD`]). The save states
    /// keep it in a record of what their version 9 added ([`crate::savestate`]).
    #[serde(skip)]
    pub echo_out: [Option<i16>; 2],
    /// The first of the 16 bytes of RAM that hold [`Self::echo_entry`], kept as the entry moves:
    /// the S-SMP's bus compares the block of each of its accesses with it, as an access to the
    /// entry in the cycles of its echo write comes after the write ([`Self::write_echo_due`]).
    /// The save states do not keep it, but what it follows from ([`Self::loaded`]).
    #[serde(skip)]
    pub echo_block: u16,
    /// The voices' reads for their BRR in the sample period under way. The save states keep
    /// them in a record of what their version 11 added ([`crate::savestate`]).
    #[serde(skip)]
    pub brr: BrrPeriod,
    /// The map of the bytes of RAM that they and the reads of the sample directory read. The save
    /// states do not keep it, but what it follows from ([`Self::loaded`]).
    #[serde(skip)]
    brr_watch: BrrWatch,
    /// The entries of the sample directory that the map holds for each voice
    /// ([`Self::watch_directory`]), which follow from the registers, [`Self::reads`] and
    /// [`Self::dir_latch`].
    #[serde(skip)]
    dir_watch: [[u16; 6]; 8],
    /// The voices' ENVX and OUTX as the S-SMP accesses them around the chip's writes. The save
    /// states keep them in a record of what their version 12 added ([`crate::savestate`]).
    #[serde(skip)]
    pub readouts: Readouts,
    /// The voices' registers as they read them around the S-SMP's writes. The save states keep
    /// them in a record of what their version 16 added, in place of the one of their registers
    /// but FLG of version 15 and the one of SRCN of version 13 ([`crate::savestate`]).
    #[serde(skip)]
    pub reads: VoiceReads,
    /// The steps that voices 3 to 7 have made with the last sample, which a write may have them
    /// make again. The save states keep them in a record of what their version 15 added
    /// ([`crate::savestate`]).
    #[serde(skip)]
    pub steps: Steps,
    /// The voices' reads of VOLL and VOLR around the S-SMP's writes. The save states keep them in
    /// a record of what their version 17 added ([`crate::savestate`]).
    #[serde(skip)]
    pub volumes: VolumeReads,
    /// The main output of the last sample, until the next sends it out. The save states keep it
    /// in a record of what their version 18 added ([`crate::savestate`]).
    #[serde(skip)]
    pub main: MainOut,
    /// The writes of ENDX of voices 0 and 1 around the S-SMP's accesses. The save states keep them
    /// in a record of what their version 19 added ([`crate::savestate`]).
    #[serde(skip)]
    pub endx: EndxWrites,
    /// PMON, NON, EON and FLG as the chip has read them for the next sample. The save states keep
    /// them in a record of what their version 20 added ([`crate::savestate`]).
    #[serde(skip)]
    pub period: PeriodReads,
    /// What the FIR filter and the feedback of the echo take besides the echo entry. The save
    /// states keep it in a record of what their version 21 added ([`crate::savestate`]).
    #[serde(skip)]
    pub echo_reads: EchoReads,
    /// The loop addresses that the voices have read from entries written since. The save states
    /// keep them in a record of what their version 14 added ([`crate::savestate`]).
    #[serde(skip)]
    pub dir: DirReads,
    /// DIR as the chip has read it for the voices. The save states keep it in a record of what
    /// their version 22 added ([`crate::savestate`]).
    #[serde(skip)]
    pub dir_latch: DirLatch,
}

impl Default for Dsp {
    fn default() -> Self {
        Self::new()
    }
}

impl Dsp {
    /// The chip at power-on: voices keyed off, muted, echo writes off, noise stopped.
    pub fn new() -> Self {
        let mut regs = [0; 128];
        regs[FLG] = 0xE0;
        Self {
            regs,
            voices: Default::default(),
            noise: 0x4000,
            kon_latch: 0,
            key_poll: KeyPoll::Due,
            rate_counter: 1,
            echo_index: 0,
            echo_entries: 0,
            echo_page: 0,
            echo_block: 0,
            fir: [[0; 8]; 2],
            fir_pos: 0,
            echo_out: [None; 2],
            brr: BrrPeriod::default(),
            brr_watch: BrrWatch::default(),
            dir_watch: [[0; 6]; 8],
            readouts: Readouts::default(),
            reads: VoiceReads::default(),
            steps: Steps::default(),
            volumes: VolumeReads::default(),
            main: MainOut::default(),
            endx: EndxWrites::default(),
            period: PeriodReads::default(),
            echo_reads: EchoReads::default(),
            dir: DirReads::default(),
            dir_latch: DirLatch::default(),
        }
    }

    /// What the S-SMP reads from register `addr` through $F3 `cycles` cycles before the next
    /// sample, 1 to 32. Addresses from $80 up read the registers 128 below them.
    pub fn read(&self, addr: u8, cycles: u64) -> u8 {
        let reg = usize::from(addr & 0x7F);
        if reg & 0x0E == ENVX {
            return self.read_readout(reg, cycles);
        }
        // Voice 1 writes ENDX for a sample in the cycle before it, which a read sees from the
        // third cycle after its second read for its BRR ([`Self::endx_access`]): not in the cycle
        // of the sample.
        if reg == ENDX && cycles + 3 > 32 + BRR_READ_CYCLES[1][1] {
            return self.regs[ENDX] ^ self.endx.unseen;
        }
        self.regs[reg]
    }

    /// A read of voice n's ENVX or OUTX, `reg`, `cycles` cycles before the next sample: before
    /// the chip's write of the last sample's value it sees the one before, and from that of the
    /// next sample's, which comes before it, that value ([`readout_cycle`]).
    fn read_readout(&self, reg: usize, cycles: u64) -> u8 {
        let (n, k) = (reg >> 4, reg & 1);
        let at = readout_cycle(n, k == 1);
        if cycles + 3 > at {
            return self.readouts.before[n][k];
        }
        if cycles + 3 + 32 <= at && self.readouts.kept[k].is_none() {
            // As the next sample will make it, from what voice n has now.
            let out = || self.output_by(n, self.period_read(NON), self.noise_for_sample());
            return if k == 0 { (self.voices[n].env >> 4) as u8 } else { (out() >> 7) as u8 };
        }
        self.regs[reg]
    }

    /// The S-SMP writes `value` to voice n's ENVX or OUTX, `reg`, `cycles` cycles before the
    /// next sample: the chip's write of the last sample's value overwrites it if it comes after,
    /// and the one of the next sample's, which comes before it, does not ([`readout_cycle`]).
    fn write_readout(&mut self, reg: usize, value: u8, cycles: u64) {
        let (n, k) = (reg >> 4, reg & 1);
        let at = readout_cycle(n, k == 1);
        self.readouts.before[n][k] = value;
        if cycles < at {
            self.regs[reg] = value;
        }
        if cycles + 32 < at {
            self.readouts.kept[k] = Some(value);
        }
    }

    /// The S-SMP writes `value` to voice `n`'s register `reg`, $x2 to $x7, `cycles` cycles before
    /// the next sample: the voice's read of it in the period comes after unless the voice has
    /// made it ([`read_cycles`]), which may have it make its steps of the last sample again
    /// ([`Steps`]), and a voice that the key poll has keyed on takes the start address of entry
    /// `value` of SRCN if that read is the one of its first sample.
    #[cold]
    #[inline(never)]
    fn write_voice(&mut self, n: usize, reg: usize, value: u8, cycles: u64, ram: &[u8; 0x1_0000]) {
        let bit = 1u8 << n;
        let r = &mut self.reads;
        if (r.written[0] | r.written[1]) & bit == 0 {
            let regs: [u8; 8] = std::array::from_fn(|reg| self.regs[n << 4 | reg]);
            (r.now[n], r.before[n]) = (regs, regs);
        }
        r.written[0] |= bit;
        let unread = cycles > read_cycles(reg)[n];
        if unread {
            r.now[n][reg] = value;
        }
        if unread && reg != SRCN && reads_after(reg) & (self.steps.envelope | self.steps.position) & bit != 0 {
            self.step_again(n);
        }
        if reg != SRCN {
            return;
        }
        // The read for the first sample after a key-on: voices 0 to 3 make it in the period
        // after the poll, voices 4 to 7 in the one after that.
        let delay = self.voices[n].key_on_delay;
        let first = KEY_ON_DELAY - u8::from(n >= 4);
        if delay == first && unread || delay == first + 1 {
            let (_, dir) = self.start_entry(n, delay);
            self.voices[n].brr_addr = self.directory_entry(dir, value, 0, ram);
            // Voices 2 to 7 move their reads to the start as the period after the poll starts
            // ([`BrrPeriod::keyed`]), and voices 0 and 1 have with the key-on: those that have
            // move them again, before they make them.
            if n < 2 || delay < KEY_ON_DELAY {
                self.set_brr_reads(n);
            }
        }
    }

    /// The S-SMP has written FLG, which was `old`, `cycles` cycles before the next sample: the
    /// voices' reads of it in the period come after unless they have made them
    /// ([`ENV_READ_CYCLES`]), which may have voices 3 to 7 make their steps of the last sample
    /// again ([`Steps`]).
    #[cold]
    #[inline(never)]
    fn write_soft_reset(&mut self, old: u8, cycles: u64) {
        let flg = self.regs[FLG];
        let mut reads = self.reads.flg.unwrap_or([old; 2]);
        for (n, &read) in ENV_READ_CYCLES.iter().enumerate() {
            if cycles <= read {
                continue;
            }
            if n < 2 {
                reads[n] = flg;
            } else if (flg ^ old) & 0x80 != 0 && self.steps.envelope >> n & 1 != 0 {
                self.step_again(n);
            }
        }
        self.reads.flg = Some(reads);
    }

    /// The S-SMP writes `value` to voice `n`'s VOLL, or VOLR if `c` is 1, `cycles` cycles before
    /// the next sample, before its write of the register: the voice's read of it in the period
    /// comes after unless the voice has made it ([`VOLUME_READ_CYCLES`]). Voices 0 and 1 keep
    /// what they have read for the next sample, and voices 2 to 7 that read it after have the
    /// last sample's entry for the echo buffer and main output made again ([`Mix`]).
    #[inline(always)]
    fn write_volume(&mut self, n: usize, c: usize, value: u8, cycles: u64) {
        if self.volumes.mix.is_some_and(|mix| mix.volumes.is_none()) {
            self.keep_mix_volumes();
        }
        let unread = cycles > VOLUME_READ_CYCLES[c][n];
        if n >= 2 {
            if unread {
                self.mix_again(n, c, value);
            }
        } else if !unread && self.volumes.held >> (2 * n + c) & 1 == 0 {
            self.volumes.next[n][c] = self.regs[n << 4 | (VOLL + c)];
            self.volumes.held |= 1 << (2 * n + c);
        }
    }

    /// The last sample's mix keeps VOLL and VOLR as the voices have read them for it, which are
    /// as they are until the S-SMP writes one ([`Mix::volumes`]).
    #[cold]
    #[inline(never)]
    fn keep_mix_volumes(&mut self) {
        let regs = &self.regs;
        if let Some(mix) = &mut self.volumes.mix {
            mix.volumes = Some(std::array::from_fn(|n| [regs[n << 4 | VOLL], regs[n << 4 | VOLR]]));
        }
    }

    /// Swaps VOLL and VOLR in the registers with what voices 0 and 1 have read for the next
    /// sample where the S-SMP has written them since ([`VolumeReads::next`]): the sample's mix
    /// takes them from the registers.
    #[cold]
    #[inline(never)]
    fn swap_volumes_read(&mut self) {
        let v = &mut self.volumes;
        for (n, next) in v.next.iter_mut().enumerate() {
            for (c, value) in next.iter_mut().enumerate() {
                if v.held >> (2 * n + c) & 1 != 0 {
                    std::mem::swap(value, &mut self.regs[n << 4 | (VOLL + c)]);
                }
            }
        }
    }

    /// The S-SMP writes register `i` of [`PERIOD_READS`] after the chip has read it for the next
    /// sample: the read keeps what it read, which is the register as it is unless an earlier
    /// write in the period has had it kept.
    #[cold]
    #[inline(never)]
    fn hold_period_read(&mut self, i: usize) {
        let p = &mut self.period;
        if p.held >> i & 1 == 0 {
            p.values[i] = self.regs[PERIOD_READS[i].0];
            p.held |= 1 << i;
        }
    }

    /// Swaps PMON, NON and EON in the registers with what the chip has read of them for the
    /// next sample where the S-SMP has written them since ([`PeriodReads`]): the sample takes
    /// them from the registers. FLG's noise rate it takes from the read itself
    /// ([`Self::noise_for_sample`]).
    #[cold]
    #[inline(never)]
    fn swap_period_reads(&mut self) {
        let p = &mut self.period;
        for (i, &(reg, _)) in PERIOD_READS.iter().enumerate() {
            if reg != FLG && p.held >> i & 1 != 0 {
                std::mem::swap(&mut p.values[i], &mut self.regs[reg]);
            }
        }
    }

    /// Register `reg` of [`PERIOD_READS`] as the chip has read it for the next sample, or will.
    #[inline(always)]
    fn period_read(&self, reg: usize) -> u8 {
        let p = &self.period;
        match PERIOD_READS.iter().position(|&(r, _)| r == reg) {
            Some(i) if p.held >> i & 1 != 0 => p.values[i],
            _ => self.regs[reg],
        }
    }

    /// Voice `n` has read `value` for VOLL, or VOLR if `c` is 1, for the last sample: its
    /// channel's half of the entry for the echo buffer and its main output are made again, which
    /// the echo write and the output take after the voices' reads ([`Mix`]).
    #[cold]
    #[inline(never)]
    fn mix_again(&mut self, n: usize, c: usize, value: u8) {
        let Some(Mix { volumes: Some(volumes), .. }) = &mut self.volumes.mix else {
            return;
        };
        volumes[n][c] = value;
        self.remix(c);
    }

    /// Makes channel `c`'s half of the last sample's entry for the echo buffer and its main
    /// output again from the mix as it now is ([`Mix`]).
    fn remix(&mut self, c: usize) {
        let Some(Mix { outs, volumes: Some(volumes), eon, feedback }) = &self.volumes.mix else {
            return;
        };
        let (mut dry, mut wet) = (0, 0);
        for n in 0..8 {
            let level = (i32::from(outs[n]) * i32::from(volumes[n][c] as i8)) >> 6;
            dry = clamp16(dry + level);
            if *eon >> n & 1 != 0 {
                wet = clamp16(wet + level);
            }
        }
        self.echo_out[c] = Some((clamp16(wet + feedback[c]) & !1) as i16);
        self.main.output[c] = self.main.of(c, dry);
    }

    /// The S-SMP writes register `i` of [`ECHO_REG_READ_CYCLES`] after the chip has read it for
    /// the echo of the last sample: the read keeps what it read, which is the register as it is
    /// unless an earlier write in the period has had it kept.
    #[cold]
    #[inline(never)]
    fn hold_echo_read(&mut self, i: usize) {
        let e = &mut self.echo_reads;
        if e.held >> i & 1 == 0 {
            e.values[i] = self.regs[ECHO_REG_READ_CYCLES[i].0];
            e.held |= 1 << i;
        }
    }

    /// Register `i` of [`ECHO_REG_READ_CYCLES`] as the chip reads it for the echo of the last
    /// sample ([`EchoReads`]).
    #[inline(always)]
    fn echo_reg(&self, i: usize) -> u8 {
        let e = &self.echo_reads;
        if e.held >> i & 1 != 0 { e.values[i] } else { self.regs[ECHO_REG_READ_CYCLES[i].0] }
    }

    /// The S-SMP has written `addr` of RAM `cycles` cycles before the next sample, 1 to 32, as it
    /// accessed the block of 16 bytes that holds the echo entry that the next echo write writes
    /// ([`Self::echo_block`]): a write to the entry's half of a channel before the chip's read
    /// of it has the last sample's filter of that channel made again with what it wrote
    /// ([`ECHO_READ_CYCLES`]).
    pub fn wrote_echo_entry(&mut self, addr: u16, cycles: u64, ram: &[u8; 0x1_0000]) {
        let at = addr.wrapping_sub(self.echo_entry());
        if at < 4 && cycles > ECHO_READ_CYCLES[usize::from(at / 2)] {
            self.filter_again(usize::from(at / 2), true, ram);
        }
    }

    /// Makes channel `c`'s FIR filter of the last sample again, and its feedback into the entry
    /// for the echo buffer and its main output, which the echo write and the output take after
    /// the chip's reads ([`ECHO_READ_CYCLES`]): with the taps and EFB as the chip reads them, and
    /// with the channel's half of the echo entry read again from `ram` if `reread`.
    #[cold]
    #[inline(never)]
    fn filter_again(&mut self, c: usize, reread: bool, ram: &[u8; 0x1_0000]) {
        // Before the first sample there is no filter to make again.
        let Some(mix) = self.volumes.mix else {
            return;
        };
        let newest = self.fir_pos.wrapping_sub(1) & 7;
        if reread {
            self.read_echo(c, newest, self.echo_entry(), ram);
        }
        let filtered = self.filter(c, newest);
        self.main.echo[c] = scale(filtered, self.echo_reads.evol[c]) as i16;
        if mix.volumes.is_none() {
            self.keep_mix_volumes();
        }
        let feedback = scale(filtered, self.echo_reg(8));
        if let Some(mix) = &mut self.volumes.mix {
            mix.feedback[c] = feedback;
        }
        self.remix(c);
    }

    /// Voice `n`'s register `reg` as the voice has read it in the sample period under way, or in
    /// the one before if `before` ([`VoiceReads`]).
    #[inline(always)]
    fn voice_reg(&self, n: usize, reg: usize, before: bool) -> u8 {
        let r = &self.reads;
        if (r.written[0] | r.written[1]) >> n & 1 == 0 {
            self.regs[n << 4 | reg]
        } else if before {
            r.before[n][reg]
        } else {
            r.now[n][reg]
        }
    }

    /// A sample period starts for the voices' reads of the registers that the S-SMP has written
    /// since the one before last ([`VoiceReads`]).
    #[cold]
    #[inline(never)]
    fn next_reads_period(&mut self) {
        let regs = &self.regs;
        let r = &mut self.reads;
        let written = r.written[0] | r.written[1];
        r.before = r.now;
        r.now = std::array::from_fn(|n| std::array::from_fn(|reg| regs[n << 4 | reg]));
        r.written = [0, r.written[0]];
        self.watch_directory(written);
    }

    /// The S-SMP writes DIR `cycles` cycles before the next sample, 1 to 32: after the chip's read
    /// of it for the next sample ([`DIR_LATCH_CYCLE`]), which keeps what it read, or before it,
    /// which takes again the start addresses of voices 1 to 7 if the last sample's poll keyed them
    /// on ([`Self::start_entry`]).
    #[cold]
    #[inline(never)]
    fn write_dir(&mut self, value: u8, cycles: u64, ram: &[u8; 0x1_0000]) {
        if cycles <= DIR_LATCH_CYCLE {
            self.dir_latch.held.get_or_insert(self.regs[DIR]);
        }
        self.write(DIR as u8, value);
        if cycles <= DIR_LATCH_CYCLE {
            return;
        }
        for n in 1..8 {
            let delay = self.voices[n].key_on_delay;
            if delay == KEY_ON_DELAY {
                let (srcn, dir) = self.start_entry(n, delay);
                self.voices[n].brr_addr = self.directory_entry(dir, srcn, 0, ram);
                // As with a write to SRCN ([`Self::write_voice`]).
                if n < 2 {
                    self.set_brr_reads(n);
                }
            }
        }
    }

    /// A sample has been made for the chip's read of DIR before it ([`DirLatch`]).
    #[cold]
    #[inline(never)]
    fn next_dir_latch(&mut self) {
        self.dir_latch = DirLatch { last: self.next_dir(), held: None };
        self.watch_directory(0xFF);
    }

    /// The address of entry `srcn` of the sample directory at page `dir`.
    #[inline(always)]
    fn directory_addr(dir: u8, srcn: u8) -> u16 {
        (u16::from(dir) << 8).wrapping_add(u16::from(srcn) * 4)
    }

    /// DIR as the chip reads it for the next sample ([`DIR_LATCH_CYCLE`]).
    #[inline(always)]
    fn next_dir(&self) -> u8 {
        self.dir_latch.held.unwrap_or(self.regs[DIR])
    }

    /// DIR as voice `n` reads the sample directory by it in the sample period under way
    /// ([`DIR_LATCH_CYCLE`]).
    #[inline(always)]
    fn voice_dir(&self, n: usize) -> u8 {
        if matches!(n, 1 | 2) { self.next_dir() } else { self.dir_latch.last }
    }

    /// SRCN and DIR as voice `n`, with its key-on delay at `delay`, reads them for the start
    /// address of its first sample after a key-on: voices 0 to 2 read the entry in the period
    /// after the poll (`delay` [`KEY_ON_DELAY`]), voices 3 to 7 in the one after that, by DIR as
    /// the chip reads it for the sample between, and voice 3 SRCN in the period before, voices 4
    /// to 7 in their own, as it is until then.
    fn start_entry(&self, n: usize, delay: u8) -> (u8, u8) {
        match n {
            3.. if delay == KEY_ON_DELAY => {
                let srcn = if n == 3 { self.voice_reg(n, SRCN, false) } else { self.regs[n << 4 | SRCN] };
                (srcn, self.next_dir())
            }
            _ => (self.voice_reg(n, SRCN, n == 3), self.voice_dir(n)),
        }
    }

    /// Has the map of the bytes that the voices read ([`BrrWatch`]) hold, for the voices in
    /// `voices`, the entries of the sample directory of SRCN as it is, and as they read it in the
    /// sample period under way and in the one before ([`VoiceReads`]): those that they read from
    /// in the period under way, the one that voice 2 read from in the one before, whose decode
    /// is to come ([`DirReads`]), and those that a key-on's first sample will read from.
    #[cold]
    #[inline(never)]
    fn watch_directory(&mut self, voices: u8) {
        for n in 0..8 {
            if voices >> n & 1 == 0 {
                continue;
            }
            let entries = self.watched_entries(n);
            if entries != self.dir_watch[n] {
                for entry in self.dir_watch[n] {
                    self.brr_watch.count(entry, 4, u8::MAX);
                }
                for entry in entries {
                    self.brr_watch.count(entry, 4, 1);
                }
                self.dir_watch[n] = entries;
            }
        }
    }

    /// The entries of the sample directory that the map holds for voice `n`
    /// ([`Self::watch_directory`]).
    fn watched_entries(&self, n: usize) -> [u16; 6] {
        let srcn = [self.regs[n << 4 | SRCN], self.voice_reg(n, SRCN, false), self.voice_reg(n, SRCN, true)];
        let dir = [self.dir_latch.last, self.next_dir()];
        std::array::from_fn(|i| Self::directory_addr(dir[i / 3], srcn[i % 3]))
    }

    /// Whether `addr` is in an entry of the sample directory that the voices may read
    /// ([`Self::watch_directory`]).
    pub fn directory_watched(&self, addr: u16) -> bool {
        self.dir_watch.as_flattened().iter().any(|&entry| addr.wrapping_sub(entry) < 4)
    }

    /// RAM is to have `value` written at `addr` `cycles` cycles before the next sample, 1 to 32,
    /// by the S-SMP or the echo write: a voice that has read its entry of the sample directory
    /// in the period keeps the loop address that it read, as voice 2 does with the one it read
    /// in the period before, and a voice that the key poll has keyed on takes the start address
    /// as written if its read for the first sample after the key-on is still to come
    /// ([`DIR_READ_CYCLES`]).
    #[cold]
    #[inline(never)]
    pub fn write_directory(&mut self, addr: u16, value: u8, cycles: u64, ram: &[u8; 0x1_0000]) {
        let outside = |dir: u8| addr.wrapping_sub(u16::from(dir) << 8) >= 0x400;
        if outside(self.dir_latch.last) && outside(self.next_dir()) {
            return;
        }
        let read16 = |at: u16| u16::from_le_bytes([ram[usize::from(at)], ram[usize::from(at.wrapping_add(1))]]);
        for (n, &read) in DIR_READ_CYCLES.iter().enumerate() {
            let bit = 1u8 << n;
            let unread = cycles > read;
            // Voice 3 reads SRCN for its entry in the period before.
            let entry = Self::directory_addr(self.voice_dir(n), self.voice_reg(n, SRCN, n == 3)).wrapping_add(2);
            if !unread && self.dir.kept[0] & bit == 0 && addr.wrapping_sub(entry) < 2 {
                self.dir.now[n] = read16(entry);
                self.dir.kept[0] |= bit;
            }
            if n == 2 && self.dir.kept[1] & bit == 0 {
                let entry = Self::directory_addr(self.dir_latch.last, self.voice_reg(n, SRCN, true)).wrapping_add(2);
                if addr.wrapping_sub(entry) < 2 {
                    self.dir.before[n] = read16(entry);
                    self.dir.kept[1] |= bit;
                }
            }
            // The read for the first sample after a key-on ([`Self::start_entry`]).
            let delay = self.voices[n].key_on_delay;
            let first = KEY_ON_DELAY - u8::from(n >= 3);
            if delay == first && unread || delay == first + 1 {
                let (srcn, dir) = self.start_entry(n, delay);
                let entry = Self::directory_addr(dir, srcn);
                if addr.wrapping_sub(entry) < 2 {
                    let mut start = read16(entry).to_le_bytes();
                    start[usize::from(addr.wrapping_sub(entry))] = value;
                    self.voices[n].brr_addr = u16::from_le_bytes(start);
                    // As with a write to SRCN ([`Self::write_voice`]).
                    if n < 2 || delay < KEY_ON_DELAY {
                        self.set_brr_reads(n);
                    }
                }
            }
        }
    }

    /// The loop address that voice `n` has read for the decode under way ([`DirReads`]): voice
    /// 2 reads it in the period before the sample, and decodes in the one after it.
    #[inline(always)]
    fn loop_address(&self, n: usize, ram: &[u8; 0x1_0000]) -> u16 {
        let d = &self.dir;
        if n == 2 && d.kept[1] & 4 != 0 {
            d.before[2]
        } else if n != 2 && d.kept[0] >> n & 1 != 0 {
            d.now[n]
        } else {
            // Voices 2 and 3 read SRCN for the sample in the period before it, and decode in the
            // one after it, voice 2 by DIR as the chip read it before the last sample: this is
            // the period after the sample that voices 0 and 1 decode for.
            let dir = if n == 1 { self.next_dir() } else { self.dir_latch.last };
            self.directory_entry(dir, self.voice_reg(n, SRCN, matches!(n, 2 | 3)), 2, ram)
        }
    }

    /// A sample period starts for the voices' reads of the sample directory ([`DirReads`]). What
    /// is not kept is 0, so that two S-DSPs that do the same are alike.
    #[cold]
    #[inline(never)]
    fn next_dir_period(&mut self) {
        let d = &mut self.dir;
        let now = std::mem::take(&mut d.now);
        d.before = std::array::from_fn(|n| if d.kept[0] >> n & 1 != 0 { now[n] } else { 0 });
        d.kept = [0, d.kept[0]];
    }

    /// Voice 0's ENVX and OUTX keep what the S-SMP wrote after the chip's writes of the sample's
    /// values ([`Readouts::kept`]).
    #[cold]
    #[inline(never)]
    fn keep_readouts(&mut self) {
        for k in 0..2 {
            if let Some(value) = self.readouts.kept[k].take() {
                self.regs[ENVX + k] = value;
            }
        }
    }

    /// The S-SMP is to read register `addr` through $F3 `cycles` cycles before the next sample, 1
    /// to 32 ([`Self::read`]): ENDX has the chip's writes of it made by then
    /// ([`Self::endx_access`]).
    pub fn read_before_sample(&mut self, addr: u8, cycles: u64, ram: &mut [u8; 0x1_0000]) {
        if usize::from(addr & 0x7F) == ENDX {
            self.endx_access(cycles, false, ram);
        }
    }

    /// The S-SMP writes register `addr` through $F3 `cycles` cycles before the next sample, 1 to
    /// 32. A write to KON or KOFF in the [`KEY_POLL_LEAD`] cycles before a sample that polls them
    /// comes after the chip's poll, which is made first, and one to KON in the cycle before them
    /// after the chip's clear of the voices that the poll before keyed on; one to a register that the echo write
    /// reads, in the [`ECHO_LEAD`] cycles, after the echo write, which is made first in `ram`; one
    /// to ENDX after the chip's writes of it made by then ([`Self::endx_access`]); one to ENVX or
    /// OUTX before or after the chip's write of it ([`readout_cycle`]); one to a voice's $x0 to $x7
    /// before or after the voice's read of it ([`VOLUME_READ_CYCLES`], [`read_cycles`]); one to FLG
    /// before or after the voices' reads of the soft reset ([`ENV_READ_CYCLES`]); one to PMON, NON,
    /// EON or FLG before or after the chip's read of it for the next sample ([`PERIOD_READS`]);
    /// and one to FIR0 to FIR7 or EFB before or after the chip's read of it for the echo of the
    /// last sample ([`ECHO_READ_CYCLES`]).
    pub fn write_before_sample(&mut self, addr: u8, value: u8, cycles: u64, ram: &mut [u8; 0x1_0000]) {
        let reg = usize::from(addr);
        if reg == ENDX {
            self.endx_access(cycles, true, ram);
        }
        if reg & 0x8E == ENVX {
            self.write_readout(reg, value, cycles);
            return;
        }
        if reg < 0x80 && reg & 0x0F < PITCHL {
            self.write_volume(reg >> 4, reg & 1, value, cycles);
        }
        if reg < 0x80 && (PITCHL..=GAIN).contains(&(reg & 0x0F)) {
            self.write_voice(reg >> 4, reg & 0x0F, value, cycles, ram);
        }
        // The clear before the write leaves nothing to it, which replaces the pending KON.
        if cycles == KEY_POLL_LEAD + 1 && self.key_poll == KeyPoll::Due && reg == KON {
            self.key_poll = KeyPoll::Cleared;
        }
        if cycles <= KEY_POLL_LEAD && matches!(reg, KON | KOFF) {
            self.poll_keys_ahead();
        }
        let channels = match reg {
            FLG if cycles <= ECHO_LEAD + 1 => 1 + usize::from(cycles <= ECHO_LEAD),
            ESA | EDL if cycles <= ECHO_LEAD => 2,
            _ => 0,
        };
        self.write_echo(channels, ram);
        if let Some(i) = PERIOD_READS.iter().position(|&(r, at)| r == reg && cycles <= at) {
            self.hold_period_read(i);
        }
        if reg == DIR {
            self.write_dir(value, cycles, ram);
            return;
        }
        let echo_read = ECHO_REG_READ_CYCLES.iter().position(|&(r, _)| r == reg);
        if let Some(i) = echo_read.filter(|&i| cycles <= ECHO_REG_READ_CYCLES[i].1) {
            self.hold_echo_read(i);
        }
        let flg = self.regs[FLG];
        self.write(addr, value);
        if reg == FLG {
            self.write_soft_reset(flg, cycles);
        }
        if echo_read.is_some_and(|i| cycles > ECHO_REG_READ_CYCLES[i].1) {
            self.filter_again(0, false, ram);
            self.filter_again(1, false, ram);
        }
    }

    /// The S-SMP writes register `addr` through $F3, before the poll of the next sample if
    /// that polls ([`Self::write_before_sample`]). An address with bit 7 set writes nothing.
    pub fn write(&mut self, addr: u8, value: u8) {
        if addr >= 0x80 {
            return;
        }
        match usize::from(addr) {
            // A second write before the poll replaces the first, whose key-on is then lost.
            KON => {
                self.kon_latch = value;
                self.regs[KON] = value;
            }
            // Any write clears all the end flags.
            ENDX => self.regs[ENDX] = 0,
            DIR => {
                self.regs[DIR] = value;
                self.watch_directory(0xFF);
            }
            reg => {
                self.regs[reg] = value;
                if reg & 0x0F == SRCN {
                    self.watch_directory(1 << (reg >> 4));
                }
            }
        }
    }

    /// Completes the chip of a save state: the echo write in progress, which the states keep in a
    /// record of what their version 9 added, the BRR reads of the sample period, in one of what
    /// their version 11 added, ENVX and OUTX as the S-SMP accesses them, in one of what their
    /// version 12 added, the loop addresses that the voices have read, in one of what their version
    /// 14 added, their registers as they read them, in what their version 16 added, the steps that
    /// a write may have them make again, in what their version 15 added, their reads of VOLL and
    /// VOLR, in what their version 17 added, the main output of the last sample, in what their
    /// version 18 added, the writes of ENDX of voices 0 and 1, in what their version 19 added,
    /// PMON, NON, EON and FLG as the chip has read them for the next sample, in what their version
    /// 20 added, what the echo's FIR filter and feedback take besides the echo entry, in what their
    /// version 21 added, DIR as the chip has read it for the voices, in what their version 22
    /// added, and what follows from the rest. A state from before version 11 made the reads with
    /// the samples, which have done what they needed: the voices read from where their decoders
    /// are. One from before version 12 wrote ENVX and OUTX with the samples, which the S-SMP then
    /// saw, one from before version 13 read SRCN as it was when it needed it, one from before
    /// version 14 the sample directory, one from before version 15 the other registers, and made
    /// the steps with them as they were at the sample, one from before version 16 FLG, and kept the
    /// steps of voices 3 to 7 alone, from after the soft reset, one from before version 17 VOLL and
    /// VOLR, and kept nothing of the mix, whose entry for the echo buffer stays as it is, one from
    /// before version 18 sent out each sample's main output with it, and sends silence for the last
    /// sample, one from before version 19 wrote ENDX with the samples, which have made their
    /// writes, one from before version 20 read PMON, NON, EON and FLG for a sample with it, one
    /// from before version 21 the echo entry, the taps and EFB, and takes EVOLL and EVOLR as they
    /// are, and one from before version 22 the sample directory by DIR as it is: one of version 13
    /// or 14 keeps SRCN alone as the voices read it ([`VoiceReads::of_srcn`]), and one of version
    /// 15 the registers but FLG ([`VoiceReads::of_voices`]).
    /// The rings of decoded samples of a state from before version 10 have 16 (`rings_of_16`):
    /// their last [`RING`] go to the ring, which then starts after them. The first group of any
    /// goes after its end again, where the states of earlier builds hold other values.
    #[allow(clippy::too_many_arguments)]
    pub fn loaded(
        &mut self,
        echo_out: [Option<i16>; 2],
        brr: Option<BrrPeriod>,
        readouts: Option<Readouts>,
        dir: Option<DirReads>,
        reads: Option<VoiceReads>,
        steps: Option<Steps>,
        volumes: Option<VolumeReads>,
        main: Option<MainOut>,
        endx: Option<EndxWrites>,
        period: Option<PeriodReads>,
        echo_reads: Option<EchoReads>,
        dir_latch: Option<DirLatch>,
        rings_of_16: bool,
    ) {
        self.echo_out = echo_out;
        self.volumes = volumes.unwrap_or_default();
        self.main = main.unwrap_or_default();
        self.endx = endx.unwrap_or_default();
        self.period = period.unwrap_or_default();
        self.echo_reads = echo_reads.unwrap_or_else(|| {
            let muted = self.regs[FLG] & 0x40 != 0;
            let evol = if muted { [0; 2] } else { [self.regs[EVOLL], self.regs[EVOLL | 0x10]] };
            EchoReads { evol, ..EchoReads::default() }
        });
        self.dir = dir.unwrap_or_default();
        self.dir_latch = dir_latch.unwrap_or(DirLatch { last: self.regs[DIR], held: None });
        self.reads = reads.unwrap_or_default();
        self.steps = steps.unwrap_or_default();
        self.readouts = readouts.unwrap_or_else(|| Readouts {
            before: std::array::from_fn(|n| [self.regs[n << 4 | ENVX], self.regs[n << 4 | OUTX]]),
            kept: [None; 2],
        });
        self.echo_block = self.echo_entry() & 0xFFF0;
        self.brr = brr.unwrap_or_else(|| {
            let mut brr = BrrPeriod::default();
            for n in 0..8 {
                let v = &self.voices[n];
                brr.voices[n] = BrrReads { addr: v.brr_addr, group: v.brr_group };
            }
            brr
        });
        self.dir_watch = std::array::from_fn(|n| self.watched_entries(n));
        self.brr_watch = BrrWatch::of(&self.brr, &self.dir_watch);
        if rings_of_16 {
            for v in &mut self.voices {
                let first = usize::from(v.decoded_end) + 16 - RING;
                v.decoded = std::array::from_fn(|i| if i < RING { v.decoded[(first + i) % 16] } else { 0 });
                v.decoded_end = 0;
            }
        }
        for v in &mut self.voices {
            v.decoded.copy_within(..GROUP, RING);
        }
    }

    /// The address of the echo entry that the next echo write writes: that of the entry that
    /// the last sample made until its right channel's half is written.
    #[inline(always)]
    pub fn echo_entry(&self) -> u16 {
        (u16::from(self.echo_page) << 8).wrapping_add(self.echo_index.wrapping_mul(4))
    }

    /// Makes the halves of the echo write of the last sample's entry that the chip has made
    /// `cycles` cycles before the next sample, 1 to 32: the left channel's from [`ECHO_LEAD`]
    /// on, and the right channel's from a cycle later. The S-SMP accesses the entry then.
    pub fn write_echo_due(&mut self, cycles: u64, ram: &mut [u8; 0x1_0000]) {
        let channels = match cycles {
            ..ECHO_LEAD => 2,
            ECHO_LEAD => 1,
            _ => 0,
        };
        self.write_echo(channels, ram);
    }

    /// How many cycles before the next sample the chip makes its next BRR read of RAM, 32 to 1,
    /// or 0 once it has made those of the sample period ([`BRR_READ_CYCLES`]).
    #[inline(always)]
    pub fn brr_due(&self) -> u64 {
        BRR_DUE[usize::from(self.brr.made)]
    }

    /// Whether the voices read, in the sample period under way, bytes of RAM from `lo` to `hi`:
    /// each reads its BRR from the 9 bytes of a block.
    pub fn brr_reads_within(&self, lo: u16, hi: u16) -> bool {
        self.brr.voices.iter().any(|r| lo.wrapping_sub(r.addr) <= 8 || r.addr.wrapping_sub(lo) <= hi.wrapping_sub(lo))
    }

    /// Whether the voices read, in the sample period under way, the BRR block of a byte of
    /// `addr`: a write to it comes after those of the reads due by then ([`Self::read_brr_due`]);
    /// or whether they may read an entry of the sample directory that holds it
    /// ([`Self::write_directory`]).
    #[inline(always)]
    pub fn brr_watched(&self, addr: u16) -> bool {
        self.brr_watch.0[usize::from(addr)] != 0
    }

    /// Makes the BRR reads that the chip has made `cycles` cycles before the next sample, 1 to
    /// 32, as [`Self::brr_due`] or fewer, and before those after it, its echo write: RAM is
    /// written then where they read ([`Self::brr_watched`]), or the state is saved.
    pub fn read_brr_due(&mut self, cycles: u64, ram: &mut [u8; 0x1_0000]) {
        self.make_brr_reads(cycles.max(ECHO_LEAD + 1), ram);
        if cycles <= self.brr_due() {
            self.write_echo_due(cycles, ram);
            self.make_brr_reads(cycles, ram);
        }
    }

    /// Makes the BRR reads before the echo write's ([`Self::write_echo`]), which writes where
    /// they read.
    #[cold]
    #[inline(never)]
    fn make_brr_reads_before_echo(&mut self, ram: &[u8; 0x1_0000]) {
        self.make_brr_reads(ECHO_LEAD + 1, ram);
    }

    /// Makes the BRR reads of the sample period that the chip makes `cycles` or more cycles
    /// before the next sample.
    fn make_brr_reads(&mut self, cycles: u64, ram: &[u8; 0x1_0000]) {
        while self.brr_due() >= cycles.max(1) {
            let made = usize::from(self.brr.made);
            let n = BRR_ORDER[made / 2];
            let r = self.brr.voices[n];
            let data = usize::from(r.data_addr());
            let read = &mut self.brr.read[n];
            if made % 2 == 0 {
                read[0] = ram[usize::from(r.addr)];
                read[1] = ram[data];
            } else {
                read[2] = ram[(data + 1) & 0xFFFF];
            }
            self.brr.made += 1;
        }
    }

    /// Does what the last sample of voices 2 to 7 left to do with the reads that came after it
    /// ([`BrrPeriod`]), as the next sample starts: nothing looks at what it does before then
    /// but the S-SMP's accesses to ENDX ([`Self::endx_access`]). Their reads of the next period
    /// are those of the group that each decoder is on then.
    #[inline(always)]
    fn finish_brr(&mut self, ends: u8, ram: &[u8; 0x1_0000]) {
        let (keyed, decoded) = (self.brr.keyed, self.brr.decoded);
        let ends = ends & 0xFC & !(keyed | decoded);
        if ends != 0 {
            self.end_brr(ends);
        }
        let fetched = self.brr.fetches & !decoded;
        (self.brr.fetches, self.brr.decoded, self.brr.keyed) = (0, 0, 0);
        if fetched | keyed != 0 {
            self.move_brr(fetched, keyed, ram);
        }
    }

    /// The voices in `ends` whose sample checked the end: all but those in the first empty
    /// sample after a key-on, which has left the delay one short of its start.
    #[inline(never)]
    fn end_brr(&mut self, mut ends: u8) {
        while ends != 0 {
            let n = ends.trailing_zeros() as usize;
            ends &= ends - 1;
            if self.voices[n].key_on_delay != KEY_ON_DELAY - 1 {
                self.voices[n].silence();
            }
        }
    }

    /// The decoders of the voices in `fetched` and `keyed`, which fetched or which the poll keyed
    /// on, move on, and those keyed on have cleared ENDX ([`Self::endx_access`]).
    #[inline(never)]
    fn move_brr(&mut self, fetched: u8, keyed: u8, ram: &[u8; 0x1_0000]) {
        self.regs[ENDX] &= !keyed;
        let mut moved = fetched | keyed;
        while moved != 0 {
            let n = moved.trailing_zeros() as usize;
            let bit = 1u8 << n;
            moved &= moved - 1;
            if fetched & bit != 0 {
                self.decode_brr(n, keyed & bit != 0, ram);
            } else {
                self.set_brr_reads(n);
            }
            if keyed & bit != 0 {
                self.voices[n].decoded_end = 0;
            }
        }
    }

    /// The voices whose headers read in the sample period, as [`BrrPeriod::header`] has them,
    /// end without loop.
    #[inline(always)]
    fn brr_ends(&self, ram: &[u8; 0x1_0000]) -> u8 {
        let mut ends = 0;
        for n in 0..8 {
            ends |= u8::from(self.brr.header(n, ram) & 3 == 1) << n;
        }
        ends
    }

    /// Sets voice `n`'s reads of the sample period to the group that its decoder is on, and
    /// the map of the bytes they read ([`BrrWatch`]).
    #[inline(always)]
    fn set_brr_reads(&mut self, n: usize) {
        let addr = self.voices[n].brr_addr;
        if self.brr.voices[n].addr != addr {
            self.move_brr_watch(n, addr);
        }
        self.brr.voices[n].group = self.voices[n].brr_group;
    }

    /// Moves voice `n`'s reads to the block at `addr` ([`Self::set_brr_reads`]).
    #[cold]
    #[inline(never)]
    fn move_brr_watch(&mut self, n: usize, addr: u16) {
        let r = &mut self.brr.voices[n];
        self.brr_watch.count(r.addr, 9, u8::MAX);
        self.brr_watch.count(addr, 9, 1);
        r.addr = addr;
    }

    /// The S-SMP accesses ENDX `cycles` cycles before the next sample, 1 to 32, writing it if
    /// `write`. Each voice writes its end flag to ENDX in the cycle after its second read for its
    /// BRR ([`BRR_READ_CYCLES`]): it raises it with the decode of a block's last group, and clears
    /// it in the sample whose key poll keys it on. A read of the S-SMP sees the chip's write from
    /// the third cycle after that read, and a write of the S-SMP in the cycle of the chip's or
    /// later comes after it. Voices 2 to 7 write after the sample that makes their writes
    /// ([`BrrReads`]), voices 0 and 1 before it ([`EndxWrites`]): the access makes those that come
    /// before it.
    fn endx_access(&mut self, cycles: u64, write: bool, ram: &mut [u8; 0x1_0000]) {
        let after = if write { 1 } else { 3 };
        for (n, &[_, second]) in BRR_READ_CYCLES.iter().enumerate().skip(2) {
            let b = &self.brr;
            let bit = 1u8 << n;
            if cycles + after > second {
                continue;
            }
            if b.keyed & bit != 0 {
                self.regs[ENDX] &= !bit;
            } else if b.fetches & !b.decoded & bit != 0 && b.voices[n].group == 3 {
                self.read_brr_due(cycles, ram);
                // The end check comes first, with the header of the block it leaves.
                if self.voices[n].key_on_delay != KEY_ON_DELAY - 1 && self.brr.header(n, ram) & 3 == 1 {
                    self.voices[n].silence();
                }
                self.brr.decoded |= bit;
                self.decode_brr(n, false, ram);
            }
        }
        for (n, &[_, second]) in BRR_READ_CYCLES.iter().enumerate().take(2) {
            let bit = 1u8 << n;
            if cycles + after > second || self.endx.ahead & bit != 0 {
                continue;
            }
            // The sample leaves ENDX to the write made here, which comes after the key poll.
            const _: () = assert!(BRR_READ_CYCLES[0][1] - 1 <= KEY_POLL_LEAD);
            self.endx.ahead |= bit;
            self.poll_keys_ahead();
            if matches!(self.key_poll, KeyPoll::Made(keys) if keys & bit != 0) {
                self.regs[ENDX] &= !bit;
            } else if self.raises_next(n, ram) {
                self.regs[ENDX] |= bit;
            }
        }
    }

    /// Whether voice `n`, 0 or 1, raises its end flag in the next sample: it fetches the last
    /// group of a block with the end flag, as [`Self::run_voice`] and [`Self::decode_brr`] have
    /// it. A key-on's empty samples fetch the first three.
    fn raises_next(&self, n: usize, ram: &[u8; 0x1_0000]) -> bool {
        let v = &self.voices[n];
        v.key_on_delay == 0 && v.spare < BRR_LEAD && self.brr.voices[n].group == 3 && self.brr.header(n, ram) & 1 != 0
    }

    /// Whether the samples to come may write byte `addr` of RAM with their echo, as long as
    /// the S-SMP writes no register: the next sample writes the entry the buffer is at, in the
    /// page it has taken from ESA; the ones after it those of ESA's buffer, which is as long as
    /// the longer of the one now and the one of EDL.
    pub fn echo_may_write(&self, addr: u16) -> bool {
        self.regs[FLG] & 0x20 == 0 && self.echo_may_read(addr)
    }

    /// Whether the samples to come may read byte `addr` of RAM for their echo: as
    /// [`Self::echo_may_write`], but whether FLG has them write or not.
    pub fn echo_may_read(&self, addr: u16) -> bool {
        let within = |page: u8, from: u16, len: u32| {
            let start = (u16::from(page) << 8).wrapping_add(from);
            u32::from(addr.wrapping_sub(start)) < len
        };
        let entries = self.echo_entries.max(u16::from(self.regs[EDL] & 0x0F) * 512).max(1);
        within(self.echo_page, self.echo_index * 4, 4) || within(self.regs[ESA], 0, u32::from(entries) * 4)
    }

    /// Where the echo may write RAM, unless FLG disables it, as long as the S-SMP writes no
    /// register: this many entries from the start of each of two pages, that of the entry the
    /// buffer is at and ESA's. More than [`Self::echo_may_write`] has, which is less later: the
    /// buffer moves on through its entries, and to ESA's page with the next one.
    #[inline]
    pub fn echo_area(&self) -> Option<([u8; 2], u16)> {
        let entries = self.echo_entries.max(u16::from(self.regs[EDL] & 0x0F) * 512).max(1);
        (self.regs[FLG] & 0x20 == 0).then_some(([self.echo_page, self.regs[ESA]], entries))
    }

    /// Makes a sample, called every 32 S-SMP cycles, and returns the main output of the one
    /// before, [left, right], at 32 kHz: the chip sends it out once voices 2 to 7 have read VOLL
    /// and VOLR for it ([`MainOut`]). The work follows the chip's order: first what it does in the
    /// cycles before the sample that those cycles have not made, the BRR reads
    /// ([`BRR_READ_CYCLES`]) and the echo write of the entry that the last sample made
    /// ([`ECHO_LEAD`]), what voices 2 to 7 do with their reads, the noise's step and the key poll;
    /// then the voices, the echo read and FIR filter, the mix, the main output and the entry for
    /// the echo buffer. A voice makes its output for the sample before it acts on the keys, so the
    /// key-ons that the poll finds start their voices last.
    pub fn sample(&mut self, ram: &mut [u8; 0x1_0000]) -> [i16; 2] {
        // What the S-SMP reads of ENVX and OUTX until the chip writes the sample's values.
        let regs = &self.regs;
        self.readouts.before = std::array::from_fn(|n| [regs[n << 4 | ENVX], regs[n << 4 | OUTX]]);
        // Voices 0 and 1 have read VOLL and VOLR for the sample, voices 2 to 7 read them after it
        // ([`Mix`]): what voices 0 and 1 have read stands in the registers for the mix where the
        // S-SMP has written them since.
        if self.volumes.held != 0 {
            self.swap_volumes_read();
        }
        // So do what the chip has read of PMON, NON and EON for it.
        let period_held = self.period.held;
        if period_held != 0 {
            self.swap_period_reads();
        }
        self.write_echo(2, ram);
        let ends = self.brr_ends(ram);
        self.finish_brr(ends, ram);
        self.noise = self.noise_for_sample();
        self.rate_counter = self.rate_counter.checked_sub(1).unwrap_or(RATE_COUNTER_TOP);
        let key_on = self.poll_keys();
        let soft_reset = self.soft_reset();

        let mut dry = [0; 2];
        let mut wet = [0; 2];
        let mut out = 0;
        let mut outs = [0; 8];
        self.steps = Steps::default();
        self.endx.unseen = 0;
        // An access that makes the writes of ENDX of voices 0 and 1 ahead foresees their raises.
        #[cfg(debug_assertions)]
        let (endx, raises) = (self.regs[ENDX], [0, 1].map(|n| self.raises_next(n, ram)));
        for (n, voice_out) in outs.iter_mut().enumerate() {
            // Each voice's pitch modulation takes the output of the voice before it.
            out = self.run_voice(n, out, ends, soft_reset, ram);
            *voice_out = out as i16;
            // An output of 0 leaves the sums, which are within 16 bits, as they are.
            if out == 0 {
                continue;
            }
            for c in 0..2 {
                let level = (out * i32::from(self.regs[n << 4 | (VOLL + c)] as i8)) >> 6;
                dry[c] = clamp16(dry[c] + level);
                if self.regs[EON] >> n & 1 != 0 {
                    wet[c] = clamp16(wet[c] + level);
                }
            }
        }
        #[cfg(debug_assertions)]
        for (n, raises) in raises.into_iter().enumerate() {
            let bit = 1u8 << n;
            if self.endx.ahead & bit == 0 {
                debug_assert_eq!(self.regs[ENDX] & bit, endx & bit | u8::from(raises) << n, "voice {n}'s end");
            }
        }
        if self.readouts.kept != [None; 2] {
            self.keep_readouts();
        }
        self.reads.flg = None;
        if self.reads.written != [0; 2] {
            self.next_reads_period();
        }
        if self.dir.kept != [0; 2] {
            self.next_dir_period();
        }
        // The period of the reads starts.
        self.brr.made = 0;
        self.brr.read = [[0; 3]; 8];

        // The echo of the period that follows, with the taps and EFB as they are: the S-SMP's
        // writes before the chip's reads have it made again ([`ECHO_READ_CYCLES`]).
        let muted = self.regs[FLG] & 0x40 != 0;
        let evol = if muted { [0; 2] } else { [self.regs[EVOLL], self.regs[EVOLL | 0x10]] };
        self.echo_reads = EchoReads { evol, ..EchoReads::default() };
        let (entry, pos) = (self.echo_entry(), self.fir_pos);
        let filtered = [0, 1].map(|c| {
            self.read_echo(c, pos, entry, ram);
            self.filter(c, pos)
        });

        // The last sample's main output goes out, and this one's waits for voices 2 to 7 to read
        // VOLL and VOLR ([`MainOut`]).
        let output = self.main.output;
        if !muted {
            for c in 0..2 {
                self.main.master[c] = self.regs[MVOLL + (c << 4)];
                self.main.echo[c] = scale(filtered[c], evol[c]) as i16;
                self.main.output[c] = self.main.of(c, dry[c]);
            }
        } else {
            self.main = MainOut::default();
        }

        let feedback = filtered.map(|filtered| scale(filtered, self.regs[EFB]));
        self.echo_out = [0, 1].map(|c| Some((clamp16(wet[c] + feedback[c]) & !1) as i16));
        self.volumes.mix = Some(Mix { outs, volumes: None, eon: self.regs[EON], feedback });
        if self.volumes.held != 0 {
            self.keep_mix_volumes();
            self.swap_volumes_read();
            self.volumes.held = 0;
        }
        self.fir_pos = (self.fir_pos + 1) & 7;
        if period_held != 0 {
            self.swap_period_reads();
            self.period = PeriodReads::default();
        }
        if !self.dir_latch.settled(self.regs[DIR]) {
            self.next_dir_latch();
        }
        self.key_on(key_on, ram);
        self.endx.ahead = 0;
        output
    }

    /// Runs voice `n` for one sample and returns its output after the envelope, 15 bits. As the
    /// chip does, it makes the output, ENVX and OUTX from the envelope that the last sample left,
    /// which the S-SMP sees from the chip's writes of them ([`readout_cycle`]), then applies the
    /// soft reset if the voice is in `soft_reset` ([`Self::soft_reset`]) and the end of a block
    /// without loop and steps the envelope, in the mode that a key-off polled at the sample's start
    /// has set, and the position, by the registers as the voice reads them for the sample
    /// ([`Self::step_regs`]). Voices 0 and 1 are in `ends` if the header they have read ends
    /// without loop ([`Self::brr_ends`]).
    fn run_voice(&mut self, n: usize, previous_out: i32, ends: u8, soft_reset: u8, ram: &[u8; 0x1_0000]) -> i32 {
        let base = n << 4;
        let bit = 1u8 << n;
        let out = self.output(n);
        self.regs[base | ENVX] = (self.voices[n].env >> 4) as u8;
        self.regs[base | OUTX] = (out >> 7) as u8;

        // Unlike KOFF, the soft reset is looked at for each voice in every sample.
        if soft_reset & bit != 0 {
            self.keep_envelope(n);
            self.voices[n].silence();
        }
        // So is the header of the block that the decoder is on, in all but the first empty
        // sample after a key-on, and an end without loop silences the voice: at once with the
        // header that voices 0 and 1 have read, and by the next sample with the one that voices 2
        // to 7 read after this one. The decoder runs ahead of what is heard: that block is never
        // heard, nor the samples of the block before it that are still ahead of the interpolator.
        if n < 2 && ends & bit != 0 && self.voices[n].key_on_delay != KEY_ON_DELAY {
            self.voices[n].silence();
        }
        if self.voices[n].key_on_delay > 0 {
            self.keep_envelope(n);
            self.voices[n].key_on_delay -= 1;
            match self.voices[n].key_on_delay {
                // A key-on in one of these samples comes after its fetch: the new key-on's first
                // group filters from the last two samples of the ring, which the third fetches.
                1..=3 => self.fetch_brr(n, ram),
                0 => {
                    // Playback starts with the interpolator on the block's first four samples,
                    // and the samples fetched past them, eight, are the lead. The groups fetched
                    // since the key-on are the block's first, so `brr_group` counts them: a state
                    // saved by an earlier build, which fetched only here, may hold fewer, and the
                    // fetches of the periods that follow build the lead up.
                    if self.voices[n].brr_group == 0 {
                        self.fetch_brr(n, ram);
                    }
                    let v = &mut self.voices[n];
                    v.spare = v.brr_group * 4 - 4;
                    self.step_envelope(n, self.step_regs(n));
                }
                _ => {}
            }
            return out;
        }

        // The decoder keeps running under noise and in Release. It decodes before the steps, by
        // the lead that the step before left.
        if self.voices[n].spare < BRR_LEAD {
            self.fetch_brr(n, ram);
        }
        let regs = self.step_regs(n);
        let v = &mut self.voices[n];
        // A voice released to 0 stays there: Release steps every sample, to -8, which clamps to
        // 0.
        if v.silent() {
            v.set_env(-8);
        } else {
            if n >= 3 {
                self.save_envelope(n);
            }
            self.step_envelope(n, regs);
        }
        let factor = if n > 0 && self.regs[PMON] & bit != 0 { (previous_out >> 4) + 0x400 } else { 0x400 };
        let position = self.position(n);
        if n >= 3 {
            let start = &mut self.steps.start[n];
            (start.position, start.factor) = (position as u16, factor);
            self.steps.position |= bit;
        }
        self.step_position(n, position, regs, factor);
        out
    }

    /// Keeps where voice `n`, 3 to 7 and not released to 0, has its envelope before the first
    /// change that the sample makes to it ([`Steps`]): the soft reset, or the step.
    #[inline(always)]
    fn save_envelope(&mut self, n: usize) {
        let v = &self.voices[n];
        let start = &mut self.steps.start[n];
        (start.env_mode, start.env, start.env_computed) = (v.env_mode, v.env, v.env_computed);
        self.steps.envelope |= 1 << n;
    }

    /// Keeps where voice `n` has its envelope ([`Self::save_envelope`]) if it is one of voices 3
    /// to 7 and not released to 0, which stays there whatever the voice reads: before the soft
    /// reset, and in a key-on's empty samples, which a soft reset that the voice reads after the
    /// sample may change.
    #[inline(always)]
    fn keep_envelope(&mut self, n: usize) {
        if n >= 3 && !self.voices[n].silent() {
            self.save_envelope(n);
        }
    }

    /// The voices that the soft reset silences in the sample that [`Self::sample`] makes: FLG's
    /// bit 7 as each reads it for the sample ([`ENV_READ_CYCLES`]).
    #[inline(always)]
    fn soft_reset(&self) -> u8 {
        let all = 0u8.wrapping_sub(self.regs[FLG] >> 7);
        match self.reads.flg {
            None => all,
            Some([flg0, flg1]) => all & 0xFC | flg0 >> 7 | (flg1 >> 7) << 1,
        }
    }

    /// Voice `n`'s position: the chip's counts from the first sample of the three groups in its
    /// ring, and its whole part is the samples before the interpolator's four, 8 less those past
    /// them, below 4 after the fetch.
    #[inline(always)]
    fn position(&self, n: usize) -> i32 {
        let v = &self.voices[n];
        i32::from(8 - v.spare) << 12 | i32::from(v.fraction)
    }

    /// Moves voice `n` from `position` ([`Self::position`]) by its pitch in `regs`
    /// ([`Self::step_regs`]) times `factor` in 1024ths.
    #[inline(always)]
    fn step_position(&mut self, n: usize, position: i32, regs: [u8; 8], factor: i32) {
        let pitch = u16::from_le_bytes([regs[PITCHL], regs[PITCHH]]) & 0x3FFF;
        let step = (i32::from(pitch) * factor) >> 10;
        // A step that pitch modulation takes past $3FFF can carry the window into the reserve
        // group, and the position stops at $7FFF, with the window on its first three samples and
        // the last still ahead: the one fetch of a sample period always keeps up.
        let position = (position + step).min(0x7FFF);
        let v = &mut self.voices[n];
        v.fraction = (position & 0xFFF) as u16;
        v.spare = 8 - (position >> 12) as u8;
    }

    /// Voice `n`, 3 to 7, makes its soft reset and steps of the last sample again ([`Steps`])
    /// from where they started, by the registers as it has read them for it since, or as they
    /// are until it has: it reads all that they take after the sample ([`reads_after`]).
    #[cold]
    #[inline(never)]
    fn step_again(&mut self, n: usize) {
        let bit = 1u8 << n;
        let r = &self.reads;
        let base = n << 4;
        let regs = if (r.written[0] | r.written[1]) & bit == 0 {
            std::array::from_fn(|reg| self.regs[base | reg])
        } else {
            r.now[n]
        };
        let (start, soft_reset) = (self.steps.start[n], self.regs[FLG] & 0x80 != 0);
        let v = &mut self.voices[n];
        if self.steps.envelope & bit != 0 {
            (v.env_mode, v.env, v.env_computed) = (start.env_mode, start.env, start.env_computed);
            if soft_reset {
                v.silence();
            }
            // Its key-on's empty samples make no step.
            if v.key_on_delay == 0 {
                self.step_envelope(n, regs);
            }
        }
        if self.steps.position & bit != 0 {
            self.step_position(n, i32::from(start.position), regs, start.factor);
        }
    }

    /// Voice `n`'s registers $x0 to $x7 for its steps of the sample that [`Self::sample`] makes: as
    /// it has read them in the period before it ([`VoiceReads`]), and those that it reads after
    /// it ([`reads_after`]), all that voices 3 to 7 step by, as they are ([`Steps`]).
    #[inline(always)]
    fn step_regs(&self, n: usize) -> [u8; 8] {
        let r = &self.reads;
        let base = n << 4;
        if n >= 3 || (r.written[0] | r.written[1]) >> n & 1 == 0 {
            std::array::from_fn(|reg| self.regs[base | reg])
        } else {
            std::array::from_fn(
                |reg| if reads_after(reg) >> n & 1 != 0 { self.regs[base | reg] } else { r.now[n][reg] },
            )
        }
    }

    /// Voice `n`'s output after the envelope, 15 bits, as the next sample makes it: from the
    /// sample, which has NON in the registers as the chip read it for the sample.
    #[inline(always)]
    fn output(&self, n: usize) -> i32 {
        self.output_by(n, self.regs[NON], self.noise)
    }

    /// Voice `n`'s output after the envelope, 15 bits, with `noise` in place of the
    /// interpolation if it is in `non`.
    #[inline(always)]
    fn output_by(&self, n: usize, non: u8, noise: i32) -> i32 {
        let v = &self.voices[n];
        // An envelope of 0 makes an output of 0 whatever the input, which is then not worked
        // out. Games leave half or more of the voices released to 0 at any time, and this with
        // the step left out in `run_voice` took a third of the time of the samples away:
        // games ran 1.2-2.9% faster in play, and up to 10% from power-on.
        if v.env == 0 {
            return 0;
        }
        let input = if non >> n & 1 != 0 { sign15(noise) } else { interpolate(&v.window(), v.fraction) };
        (input * v.env) >> 11
    }

    /// Applies one sample of voice `n`'s envelope, by its registers in `regs`
    /// ([`Self::step_regs`]).
    fn step_envelope(&mut self, n: usize, regs: [u8; 8]) {
        let v = &mut self.voices[n];
        let (rate, next) = v.next_envelope(&regs);
        v.step_envelope(&regs, next, rate_fires(self.rate_counter, rate));
    }

    /// Reads field `offset` (0 start, 2 loop) of entry `srcn` of the sample directory at page
    /// `dir`.
    fn directory_entry(&self, dir: u8, srcn: u8, offset: u16, ram: &[u8; 0x1_0000]) -> u16 {
        let entry = Self::directory_addr(dir, srcn).wrapping_add(offset);
        u16::from_le_bytes([ram[usize::from(entry)], ram[usize::from(entry.wrapping_add(1))]])
    }

    /// Voice `n`'s BRR fetch of a group of four samples, from the header and the two data bytes
    /// that it reads in every sample period ([`BRR_READ_CYCLES`]): only the periods whose lead
    /// has run short use them, and three of a key-on's empty samples ([`KEY_ON_DELAY`]). Voices 0
    /// and 1 have read them for this sample, and decode them at once; voices 2 to 7 read them
    /// after it, and the decode waits for them ([`Self::finish_brr`]). Either way the samples
    /// are heard from the next period on at the earliest.
    #[inline(always)]
    fn fetch_brr(&mut self, n: usize, ram: &[u8; 0x1_0000]) {
        let v = &mut self.voices[n];
        v.spare += 4;
        v.brr_group = (v.brr_group + 1) & 3;
        if n >= 2 {
            self.brr.fetches |= 1 << n;
        } else {
            let r = self.brr.voices[n];
            debug_assert_eq!((r.addr, (r.group + 1) & 3), (self.voices[n].brr_addr, self.voices[n].brr_group));
            self.decode_brr(n, false, ram);
        }
    }

    /// Decodes the group of voice `n`'s reads ([`BrrPeriod`]), as it has been keyed on since
    /// if `keyed`. The header is the one read with the group's data, so a rewrite takes effect
    /// at the next group. A block's end flag acts at the decode of its last group, with that
    /// group's header, as the decoder leaves the block:
    /// - The jump to the loop address is the decoder's own step, taken with the address as the
    ///   voice read it for the sample ([`DIR_READ_CYCLES`]), since the chart has one header read
    ///   a period and the next fetch needs the address. It is taken at an end without loop too.
    /// - ENDX goes up in the voice's cycle ([`Self::endx_access`]), as the decoder starts on the
    ///   block it jumps to, and not at the fetch of the flagged block's first group: a key-on's
    ///   empty samples fetch three groups of such a block and leave ENDX down. A key-on in the same
    ///   sample still clears it, as the chip's does: [`Self::key_on`] comes after the voices, and a
    ///   voice that it keys on before its reads leaves ENDX and its address to it
    ///   ([`BrrPeriod::keyed`]).
    ///
    /// The silence of an end without loop is not the decoder's: [`Self::run_voice`] looks at
    /// the header in every sample.
    #[inline(never)]
    fn decode_brr(&mut self, n: usize, keyed: bool, ram: &[u8; 0x1_0000]) {
        let r = self.brr.voices[n];
        let (header, data) = self.brr.bytes(n, ram);
        self.voices[n].decode_group(header, u16::from_be_bytes(data));
        if r.group == 3 && !keyed {
            // Unless an access has made the write ahead; a read in the cycle of the sample does not
            // see voice 1's ([`EndxWrites`]).
            let end = (header & 1) << n & !self.endx.ahead;
            if n == 1 {
                self.endx.unseen ^= end & !self.regs[ENDX];
            }
            self.regs[ENDX] |= end;
            let next = if header & 1 != 0 { self.loop_address(n, ram) } else { r.addr.wrapping_add(9) };
            self.voices[n].brr_addr = next;
        }
        // The voice reads from where its decoder is now from the next period on: voices 0 and 1
        // for the next sample.
        self.set_brr_reads(n);
    }

    /// Reads channel `c`'s half of the echo entry at `entry` into the FIR filter's input `pos`.
    fn read_echo(&mut self, c: usize, pos: u8, entry: u16, ram: &[u8; 0x1_0000]) {
        let addr = entry.wrapping_add(c as u16 * 2);
        let raw = i16::from_le_bytes([ram[usize::from(addr)], ram[usize::from(addr.wrapping_add(1))]]);
        self.fir[c][usize::from(pos)] = raw >> 1;
    }

    /// Channel `c`'s output of the FIR filter, with its newest input at `newest`, by the taps as
    /// the chip reads them ([`EchoReads`]). FIR0 weighs the oldest input and FIR7 the newest. The
    /// sum of the first seven terms wraps at 16 bits, and so does the last term, which only an
    /// input of -16384 at FIR7 = -128 takes past them, to 32768; only their addition saturates.
    /// The output loses its low bit, before the echo volume and the feedback take it.
    fn filter(&self, c: usize, newest: u8) -> i32 {
        // Most often the taps are as they are, which the loop then takes alone.
        if self.echo_reads.held & 0xFF == 0 {
            self.filter_by(c, newest, |t| self.regs[t << 4 | FIR])
        } else {
            self.filter_by(c, newest, |t| self.echo_reg(t))
        }
    }

    /// [`Self::filter`] with the taps that `taps` gives.
    #[inline(always)]
    fn filter_by(&self, c: usize, newest: u8, taps: impl Fn(usize) -> u8) -> i32 {
        let pos = usize::from(newest);
        let tap = |t: usize| {
            let input = i32::from(self.fir[c][(pos + 1 + t) & 7]);
            (input * i32::from(taps(t) as i8)) >> 6
        };
        let sum = i32::from((0..7).map(tap).sum::<i32>() as i16);
        clamp16(sum + i32::from(tap(7) as i16)) & !1
    }

    /// Makes what is left of the echo write of the first `channels` channels, left then right
    /// ([`Self::echo_out`]): each writes its half of the entry unless FLG's bit 5 disables it,
    /// and the right channel's moves the buffer on. The BRR reads before it come first
    /// ([`Self::brr_watched`]), and the reads of the sample directory before and after it are as
    /// with the S-SMP's writes ([`Self::write_directory`]).
    #[inline(always)]
    fn write_echo(&mut self, channels: usize, ram: &mut [u8; 0x1_0000]) {
        for c in 0..channels {
            let Some(value) = self.echo_out[c].take() else {
                continue;
            };
            if self.regs[FLG] & 0x20 == 0 {
                let at = self.echo_entry().wrapping_add(c as u16 * 2);
                let watched = self.brr_watched(at) || self.brr_watched(at.wrapping_add(1));
                if watched {
                    self.make_brr_reads_before_echo(ram);
                }
                for (i, byte) in value.to_le_bytes().into_iter().enumerate() {
                    let addr = at.wrapping_add(i as u16);
                    if watched {
                        self.write_directory(addr, byte, ECHO_LEAD - c as u64, ram);
                    }
                    ram[usize::from(addr)] = byte;
                }
            }
            if c == 1 {
                self.next_echo_entry();
            }
        }
    }

    /// The echo buffer moves on to its next entry.
    #[inline(always)]
    fn next_echo_entry(&mut self) {
        // A new EDL counts only when the index passes through 0.
        if self.echo_index == 0 {
            self.echo_entries = u16::from(self.regs[EDL] & 0x0F) * 512;
        }
        self.echo_index += 1;
        if self.echo_index >= self.echo_entries {
            self.echo_index = 0;
        }
        // The next entry's accesses use ESA as it is now.
        self.echo_page = self.regs[ESA];
        self.echo_block = self.echo_entry() & 0xFFF0;
    }

    /// The noise generator's shift register as the next sample takes it: the chip shifts it in
    /// the cycle in which it reads FLG for the sample ([`PERIOD_READS`]) if the rate in FLG's low
    /// 5 bits falls on the counter as the sample before left it.
    fn noise_for_sample(&self) -> i32 {
        if !rate_fires(self.rate_counter, self.period_read(FLG) & 0x1F) {
            return self.noise;
        }
        let feedback = (self.noise ^ (self.noise >> 1)) & 1;
        ((self.noise >> 1) & 0x3FFF) | (feedback << 14)
    }

    /// Every other sample: puts the voices in KOFF in Release, and returns those that a pending
    /// KON keys on, which [`Self::key_on`] starts once they have made the sample. A voice with
    /// both set starts and is released again at the next poll. Other samples return none.
    fn poll_keys(&mut self) -> u8 {
        let (next, keys) = match self.key_poll {
            KeyPoll::Skip => (KeyPoll::Due, 0),
            KeyPoll::Due => {
                self.clear_keyed();
                (KeyPoll::Skip, self.read_keys())
            }
            KeyPoll::Cleared => (KeyPoll::Skip, self.read_keys()),
            KeyPoll::Made(keys) => (KeyPoll::Skip, keys),
        };
        self.key_poll = next;
        keys
    }

    /// Makes the next sample's poll now if it polls and has not made it ([`KeyPoll::Made`]).
    /// Made before the sample, the poll is the same, as nothing looks at the envelope's mode in
    /// between nor moves the delay.
    fn poll_keys_ahead(&mut self) {
        match self.key_poll {
            KeyPoll::Due => self.clear_keyed(),
            KeyPoll::Cleared => {}
            KeyPoll::Skip | KeyPoll::Made(_) => return,
        }
        self.key_poll = KeyPoll::Made(self.read_keys());
    }

    /// Clears from the pending KON the voices that the poll before keyed on, which are a sample
    /// into their key-on delay, as the chip does in the cycle before the poll ([`KEY_POLL_LEAD`]).
    fn clear_keyed(&mut self) {
        for n in 0..8 {
            if self.voices[n].key_on_delay == KEY_ON_DELAY - 1 {
                self.kon_latch &= !(1 << n);
            }
        }
    }

    /// The poll's reads, after [`Self::clear_keyed`]: puts the voices in KOFF in Release, and
    /// returns the pending KON.
    fn read_keys(&mut self) -> u8 {
        for n in 0..8 {
            if self.regs[KOFF] >> n & 1 != 0 {
                self.voices[n].env_mode = EnvMode::Release;
            }
        }
        self.kon_latch
    }

    /// Starts the voices in `keys` from the start of their samples, in Attack from 0, and their
    /// rings of decoded samples from their start ([`Voice::decode_group`]).
    fn key_on(&mut self, keys: u8, ram: &[u8; 0x1_0000]) {
        if keys == 0 {
            return;
        }
        for n in 0..8 {
            let bit = 1u8 << n;
            if keys & bit != 0 {
                // The voice reads SRCN and the entry for its next sample after this one, and a
                // write to either or to DIR before then takes the start address again
                // ([`Self::write_voice`], [`Self::write_directory`], [`Self::write_dir`]).
                let (_, dir) = self.start_entry(n, KEY_ON_DELAY);
                let start = self.directory_entry(dir, self.regs[n << 4 | SRCN], 0, ram);
                let v = &mut self.voices[n];
                v.env_mode = EnvMode::Attack;
                v.set_env(0);
                v.key_on_delay = KEY_ON_DELAY;
                v.brr_addr = start;
                v.brr_group = 0;
                v.fraction = 0;
                // A voice that reads after the sample decodes its group into the ring first, and
                // reads from the start from the next period on, and clears ENDX in its cycle
                // ([`Self::endx_access`]); voices 0 and 1 have cleared it before the sample
                // ([`EndxWrites`]), and read for the empty sample that follows, which uses no reads.
                if n >= 2 {
                    self.brr.keyed |= bit;
                    // It starts afresh, whatever a write may have its last steps take.
                    self.steps.envelope &= !bit;
                    self.steps.position &= !bit;
                } else {
                    if n == 1 {
                        self.endx.unseen ^= self.regs[ENDX] & bit;
                    }
                    self.regs[ENDX] &= !bit;
                    self.voices[n].decoded_end = 0;
                    self.set_brr_reads(n);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RAM with the sample directory at $0200: sample 0 at $1000, looping to $1009.
    fn ram() -> Box<[u8; 0x1_0000]> {
        let mut ram = Box::new([0u8; 0x1_0000]);
        ram[0x200..0x204].copy_from_slice(&[0x00, 0x10, 0x09, 0x10]);
        ram
    }

    /// Voice 0 at full volume, pitch $1000 (a sample a sample), sample 0, envelope `adsr`.
    fn dsp(adsr1: u8, adsr2: u8) -> Dsp {
        let mut d = Dsp::new();
        for (reg, v) in [
            (0x00, 0x7F),
            (0x01, 0x7F),
            (0x03, 0x10),
            (0x05, adsr1),
            (0x06, adsr2),
            (0x0C, 0x7F),
            (0x1C, 0x7F),
            (0x5D, 0x02),
            (0x6C, 0x20),
        ] {
            d.write(reg, v);
        }
        d
    }

    #[test]
    fn a_looping_sample_plays_at_its_envelope_and_sets_endx() {
        let mut ram = ram();
        // One block of shift 12, filter 0, end and loop: every nibble 1 (+$800, doubled $1000).
        ram[0x1000] = 0xC3;
        ram[0x1001..0x1009].fill(0x11);
        ram[0x1009] = 0xC3;
        ram[0x100A..0x1012].fill(0x11);
        // Attack at once (rate 31: +$400 a sample), sustain at the top.
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0x01);
        let samples: Vec<[i16; 2]> = (0..40).map(|_| d.sample(&mut ram)).collect();
        assert_eq!(d.regs[ENVX], 0x7F, "full");
        let last = samples[39][0];
        assert!((0x0F00..0x1000).contains(&last), "{last:#X}: the sample's $1000 at full volume, mixed");
        assert_eq!(d.regs[ENDX] & 1, 1, "the end of the block");
        d.write(ENDX as u8, 0xFF);
        assert_eq!(d.read(ENDX as u8, 32), 0, "a write clears it");
        // Key off: down by 8 a sample.
        d.write(KOFF as u8, 0x01);
        let before = d.voices[0].env;
        d.sample(&mut ram);
        d.sample(&mut ram);
        assert!(d.voices[0].env < before && d.voices[0].env >= before - 16);
    }

    #[test]
    fn endx_goes_up_as_the_decoder_leaves_a_block_with_the_end_flag() {
        let mut ram = ram();
        ram[0x1000] = 0xC3;
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0x01);
        while d.voices[0].key_on_delay != KEY_ON_DELAY {
            d.sample(&mut ram);
        }
        while d.voices[0].key_on_delay > 0 {
            d.sample(&mut ram);
        }
        // The key-on's empty samples have fetched three of the block's groups...
        assert_eq!((d.voices[0].brr_group, d.regs[ENDX] & 1), (3, 0));
        while d.voices[0].brr_group == 3 {
            assert_eq!(d.regs[ENDX] & 1, 0);
            d.sample(&mut ram);
        }
        // ... and ENDX goes up at the fetch of the last, which takes the decoder to the loop
        // address.
        assert_eq!((d.voices[0].brr_addr, d.regs[ENDX] & 1), (0x1009, 1));
    }

    #[test]
    fn a_period_fetches_by_the_lead_that_the_step_before_left() {
        let mut ram = ram();
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0x01);
        while d.voices[0].key_on_delay != KEY_ON_DELAY {
            d.sample(&mut ram);
        }
        while d.voices[0].key_on_delay > 0 {
            d.sample(&mut ram);
        }
        // At a sample a sample, three periods take the lead from 8 to 5.
        for _ in 0..3 {
            d.sample(&mut ram);
        }
        assert_eq!((d.voices[0].spare, d.voices[0].brr_group), (5, 3));
        // A step of three samples then leaves 2, and only the next period fetches.
        d.write(0x03, 0x30);
        d.sample(&mut ram);
        assert_eq!((d.voices[0].spare, d.voices[0].brr_group), (2, 3));
        d.sample(&mut ram);
        assert_eq!((d.voices[0].spare, d.voices[0].brr_group), (3, 0));
    }

    #[test]
    fn a_modulated_step_past_3fff_stops_the_position_at_7fff() {
        let mut ram = ram();
        // Voice 0 plays $3800 (shift 12, every nibble 7), which takes voice 1's pitch of $3FFF
        // to some $7800.
        for block in [0x1000, 0x1009] {
            ram[block] = 0xC3;
            ram[block + 1..block + 9].fill(0x77);
        }
        let mut d = dsp(0x8F, 0xE0);
        for (reg, v) in [(0x12, 0xFF), (0x13, 0x3F), (PMON as u8, 0x02), (KON as u8, 0x03)] {
            d.write(reg, v);
        }
        for _ in 0..20 {
            d.sample(&mut ram);
        }
        // The position is at $7FFF after every sample: one sample of the reserve group ahead,
        // and a group fetched each sample.
        for _ in 0..4 {
            let group = d.voices[1].brr_group;
            d.sample(&mut ram);
            let v = &d.voices[1];
            assert_eq!((v.spare, v.fraction, v.brr_group), (1, 0xFFF, (group + 1) % 4));
        }
    }

    #[test]
    fn an_end_without_loop_silences_the_voice_once_its_decoder_is_on_the_block() {
        let mut ram = ram();
        // A block without end flags, then one that ends without loop.
        ram[0x1000] = 0xC0;
        ram[0x1001..0x1009].fill(0x11);
        ram[0x1009] = 0xC1;
        ram[0x100A..0x1012].fill(0x11);
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0x01);
        // The fetch of the first block's last group moves the decoder on...
        while d.voices[0].brr_addr != 0x1009 {
            d.sample(&mut ram);
        }
        let v = &d.voices[0];
        assert!(v.env > 0 && v.spare > 0, "{v:?}: playing, with samples of the first block ahead");
        // ... and the next sample reads the second block's header.
        d.sample(&mut ram);
        assert_eq!((d.voices[0].env, d.voices[0].env_mode), (0, EnvMode::Release));
    }

    #[test]
    fn the_first_empty_sample_after_a_key_on_reads_no_header() {
        let mut ram = ram();
        ram[0x1000] = 0xC1;
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0x01);
        // Keyed on as the first sample ends, then one sample without the end, then the end.
        let modes: Vec<EnvMode> = (0..3)
            .map(|_| {
                d.sample(&mut ram);
                d.voices[0].env_mode
            })
            .collect();
        assert_eq!(modes, [EnvMode::Attack, EnvMode::Attack, EnvMode::Release]);
    }

    #[test]
    fn a_key_on_in_the_empty_samples_of_another_filters_from_the_groups_they_fetched() {
        let mut ram = ram();
        // Filter 2 from silence: samples 10 and 11 are the first that are not 0, and the last
        // four, of nibbles 0, are the filter's from those two.
        ram[0x1000] = 0xC8;
        ram[0x1006] = 0x44;
        ram[0x1009] = 0xC3;
        let mut block = Voice::default();
        for group in 0..4 {
            block.decode_group(0xC8, u16::from_be_bytes([ram[0x1001 + group * 2], ram[0x1002 + group * 2]]));
        }
        // The ring holds three groups: the fourth is at its start again.
        let last_four = &block.decoded[..4];
        assert_ne!(last_four, [0; 4]);

        // Voice 7 decodes the group of the fifth sample after it, and the key-on's ring starts
        // after that.
        for n in [0, 7] {
            let mut d = dsp(0x8F, 0xE0);
            d.write((n << 4 | PITCHH) as u8, 0x10);
            d.write(KON as u8, 1 << n);
            // The poll of the first sample keys on, and that of the fifth, the fourth empty one,
            // keys on again after its fetch of the third group.
            for _ in 0..4 {
                d.sample(&mut ram);
            }
            d.write(KON as u8, 1 << n);
            for _ in 0..6 {
                d.sample(&mut ram);
            }
            assert_eq!(d.voices[n].window(), last_four, "voice {n}: the first group filtered from samples 10 and 11");
        }
    }

    #[test]
    fn the_s_smp_sees_envx_and_outx_from_the_third_cycle_after_the_chip_writes_them() {
        let mut ram = ram();
        // Every voice on the noise, $4000 (-$4000 in 15 bits), at a full envelope: ENVX $7F and
        // OUTX $80, written over $55.
        let mut d = Dsp::new();
        d.write(FLG as u8, 0x20);
        d.write(NON as u8, 0xFF);
        for n in 0..8 {
            d.voices[n].env = 0x7FF;
            d.write((n << 4 | ENVX) as u8, 0x55);
            d.write((n << 4 | OUTX) as u8, 0x55);
        }
        // Voice 0's come before the sample: a read sees OUTX's from the cycle before it.
        assert_eq!([d.read(OUTX as u8, 2), d.read(OUTX as u8, 1), d.read(ENVX as u8, 1)], [0x55, 0x80, 0x55]);
        // A write comes after OUTX's from the third cycle before, and after ENVX's from the second.
        for (reg, cycles, value) in [(OUTX, 4, 0x80), (OUTX, 3, 0xAA), (ENVX, 3, 0x7F), (ENVX, 2, 0xAA)] {
            let (mut d, mut ram) = (d.clone(), ram.clone());
            d.write_before_sample(reg as u8, 0xAA, cycles, &mut ram);
            d.sample(&mut ram);
            assert_eq!(d.read(reg as u8, 32), value, "{reg:#X} written {cycles} cycles before");
        }
        d.sample(&mut ram);
        for n in 0..8 {
            for k in 0..2 {
                let reg = ((n << 4) | (ENVX + k)) as u8;
                // Voice n's OUTX 3n - 1 cycles after the sample, its ENVX a cycle later.
                let seen = 32 + k as u64 - 3 * n as u64;
                let made = [0x7F, 0x80][k];
                for cycles in 1..=32 {
                    let value = if cycles <= seen { made } else { 0x55 };
                    assert_eq!(d.read(reg, cycles), value, "{reg:#X} read {cycles} cycles before the next sample");
                }
                // A write from 2 cycles before comes after the chip's write; one before it is
                // read until the chip's write.
                for (cycles, read) in [(seen + 3, [0xAA, made]), (seen + 2, [0xAA, 0xAA])] {
                    if cycles <= 32 {
                        let (mut d, mut ram) = (d.clone(), ram.clone());
                        d.write_before_sample(reg, 0xAA, cycles, &mut ram);
                        assert_eq!([d.read(reg, seen + 1), d.read(reg, seen)], read, "{reg:#X} written at {cycles}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_voice_reads_its_brr_in_its_cycles_before_the_sample() {
        let mut ram = ram();
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0xFF);
        for _ in 0..8 {
            d.sample(&mut ram);
        }
        for (n, reads) in BRR_READ_CYCLES.iter().enumerate() {
            for (part, &read) in reads.iter().enumerate() {
                // A write of the S-SMP in the cycle before the read reaches it, one in its cycle
                // does not. Voice 2's first read is in the cycle of the sample, which comes first.
                for (cycles, seen) in [(read + 1, true), (read, false)] {
                    if cycles > 32 {
                        continue;
                    }
                    let (mut d, mut ram) = (d.clone(), ram.clone());
                    let r = d.brr.voices[n];
                    let addr = usize::from(if part == 0 { r.addr } else { r.data_addr() + 1 });
                    d.read_brr_due(cycles, &mut ram);
                    ram[addr] = 0x5A;
                    d.read_brr_due(1, &mut ram);
                    let byte = d.brr.read[n][if part == 0 { 0 } else { 2 }];
                    assert_eq!(byte == 0x5A, seen, "voice {n}, read {part}, a write {cycles} cycles before the sample");
                }
            }
        }
    }

    #[test]
    fn a_voice_takes_its_start_and_loop_addresses_from_srcn_as_it_reads_it_in_its_cycles() {
        let mut ram = ram();
        // Sample 0 at $1000 loops to $1009, sample 1 at $2000 to $2009, and only sample 1's
        // nibbles are 1: $800.
        ram[0x204..0x208].copy_from_slice(&[0x00, 0x20, 0x09, 0x20]);
        ram[0x1000] = 0xC3;
        ram[0x2000] = 0xC3;
        ram[0x2001..0x2009].fill(0x11);
        for (n, &read) in SRCN_READ_CYCLES.iter().enumerate() {
            let reg = (n << 4 | SRCN) as u8;
            let mut keyed = dsp(0x8F, 0xE0);
            keyed.write((n << 4 | PITCHH) as u8, 0x10);
            keyed.write(KON as u8, 1 << n);
            // Voices 4 to 7 read SRCN for a sample in the period after it. A write in the cycle
            // before the read reaches it, one in its cycle does not.
            let after = usize::from(n >= 4);
            let mut writes = vec![(after, read + 1, true), (after, read, false)];
            if n >= 4 {
                writes.push((0, 1, true));
            }
            for (periods, cycles, seen) in writes {
                // The first sample after the key poll's takes the start address.
                let (mut d, mut ram) = (keyed.clone(), ram.clone());
                while d.voices[n].key_on_delay != KEY_ON_DELAY {
                    d.sample(&mut ram);
                }
                for _ in 0..periods {
                    d.sample(&mut ram);
                }
                d.write_before_sample(reg, 1, cycles, &mut ram);
                while d.voices[n].key_on_delay != 0 {
                    d.sample(&mut ram);
                }
                let (start, first) = if seen { (0x2000, 0x800) } else { (0x1000, 0) };
                let when = format!("a write {cycles} cycles before the end of period {periods}");
                assert_eq!(d.brr.voices[n].addr, start, "voice {n}, {when} after the key poll");
                assert_eq!(d.voices[n].decoded[0], first, "voice {n}, {when} after the key poll: the first sample");
                if periods != after {
                    continue;
                }

                // The sample that fetches the block's last group takes the loop address.
                let (mut d, mut ram) = (keyed.clone(), ram.clone());
                loop {
                    let mut next = d.clone();
                    next.sample(&mut ram.clone());
                    if d.voices[n].key_on_delay == 0 && d.voices[n].brr_group == 3 && next.voices[n].brr_group == 0 {
                        break;
                    }
                    d.sample(&mut ram);
                }
                for _ in 0..after {
                    d.sample(&mut ram);
                }
                d.write_before_sample(reg, 1, cycles, &mut ram);
                // Voices 2 to 7 decode the group after the sample.
                for _ in after..2 {
                    d.sample(&mut ram);
                }
                let loop_addr = if seen { 0x2009 } else { 0x1009 };
                assert_eq!(d.voices[n].brr_addr, loop_addr, "voice {n}, {when} before the fetch");
            }
        }
    }

    #[test]
    fn a_voice_takes_its_start_and_loop_addresses_from_its_entry_as_it_reads_it_in_its_cycles() {
        let mut ram = ram();
        // Sample 0 at $1000 loops to $1009, and the nibbles of the blocks at $2000 are 1: $800.
        ram[0x1000] = 0xC3;
        ram[0x2000] = 0xC3;
        ram[0x2001..0x2009].fill(0x11);
        // As the S-SMP's bus writes RAM.
        let write = |d: &mut Dsp, ram: &mut [u8; 0x1_0000], addr: u16, cycles: u64| {
            if d.brr_watched(addr) {
                d.read_brr_due(cycles, ram);
                d.write_directory(addr, 0x20, cycles, ram);
            }
            ram[usize::from(addr)] = 0x20;
        };
        for (n, &read) in DIR_READ_CYCLES.iter().enumerate() {
            let mut keyed = dsp(0x8F, 0xE0);
            keyed.write((n << 4 | PITCHH) as u8, 0x10);
            keyed.write(KON as u8, 1 << n);
            // Voices 3 to 7 read the entry for a sample in the period after it. A write in the
            // cycle before the read reaches it, one in its cycle does not.
            let after = usize::from(n >= 3);
            let mut writes = vec![(after, read + 1, true), (after, read, false)];
            if n >= 3 {
                writes.push((0, 1, true));
            }
            for (periods, cycles, seen) in writes {
                // The first sample after the key poll's takes the start address: to $2000.
                let (mut d, mut ram) = (keyed.clone(), ram.clone());
                while d.voices[n].key_on_delay != KEY_ON_DELAY {
                    d.sample(&mut ram);
                }
                for _ in 0..periods {
                    d.sample(&mut ram);
                }
                write(&mut d, &mut ram, 0x201, cycles);
                while d.voices[n].key_on_delay != 0 {
                    d.sample(&mut ram);
                }
                let (start, first) = if seen { (0x2000, 0x800) } else { (0x1000, 0) };
                let when = format!("a write {cycles} cycles before the end of period {periods}");
                assert_eq!(d.brr.voices[n].addr, start, "voice {n}, {when} after the key poll");
                assert_eq!(d.voices[n].decoded[0], first, "voice {n}, {when} after the key poll: the first sample");
            }

            // The sample that fetches the block's last group takes the loop address: to $2009.
            // Voice 2 decodes after the sample, and a write in the period after it is too late.
            let mut writes = vec![(after, read + 1, true), (after, read, false)];
            if n == 2 {
                writes.push((1, 32, false));
            }
            for (periods, cycles, seen) in writes {
                let (mut d, mut ram) = (keyed.clone(), ram.clone());
                loop {
                    let mut next = d.clone();
                    next.sample(&mut ram.clone());
                    if d.voices[n].key_on_delay == 0 && d.voices[n].brr_group == 3 && next.voices[n].brr_group == 0 {
                        break;
                    }
                    d.sample(&mut ram);
                }
                for _ in 0..periods {
                    d.sample(&mut ram);
                }
                write(&mut d, &mut ram, 0x203, cycles);
                for _ in periods..2 {
                    d.sample(&mut ram);
                }
                let loop_addr = if seen { 0x2009 } else { 0x1009 };
                let when = format!("a write {cycles} cycles before the end of period {periods}");
                assert_eq!(d.voices[n].brr_addr, loop_addr, "voice {n}, {when} before the fetch");
            }
        }
    }

    #[test]
    fn a_key_on_s_start_address_takes_a_write_of_the_entry_of_srcn_as_the_voice_reads_it_for_it() {
        let mut ram = ram();
        // Entry 1 as entry 0, sample 0 at $1000.
        ram[0x204..0x208].copy_from_slice(&[0x00, 0x10, 0x09, 0x10]);
        ram[0x2000] = 0xC3;
        ram[0x2001..0x2009].fill(0x11);
        for (n, &read) in SRCN_READ_CYCLES.iter().enumerate().skip(4) {
            let mut d = dsp(0x8F, 0xE0);
            d.write((n << 4 | PITCHH) as u8, 0x10);
            d.write(KON as u8, 1 << n);
            let mut ram = ram.clone();
            while d.voices[n].key_on_delay != KEY_ON_DELAY {
                d.sample(&mut ram);
            }
            // In the period after the key poll, SRCN 1 after the voice's read of SRCN for the
            // sample before, which leaves the one for the key-on to come, then the start address
            // of entry 1: to $2000.
            d.write_before_sample((n << 4 | SRCN) as u8, 1, read, &mut ram);
            assert!(d.brr_watched(0x205));
            d.read_brr_due(1, &mut ram);
            d.write_directory(0x205, 0x20, 1, &ram);
            ram[0x205] = 0x20;
            while d.voices[n].key_on_delay != 0 {
                d.sample(&mut ram);
            }
            assert_eq!(d.brr.voices[n].addr, 0x2000, "voice {n}");
            assert_eq!(d.voices[n].decoded[0], 0x800, "voice {n}: the first sample");
        }
    }

    /// RAM of [`ram`] with sample 0 at $1000 ending with a loop, and a sample directory at $0300
    /// whose sample 0 is at $2000, with nibbles of 1 that decode to $800, and loops to $2009.
    fn two_directories() -> Box<[u8; 0x1_0000]> {
        let mut ram = ram();
        ram[0x1000] = 0xC3;
        ram[0x300..0x304].copy_from_slice(&[0x00, 0x20, 0x09, 0x20]);
        ram[0x2000] = 0xC3;
        ram[0x2001..0x2009].fill(0x11);
        ram
    }

    #[test]
    fn a_key_on_s_start_address_takes_dir_as_the_chip_read_it_before_the_voice_read_the_entry() {
        let ram = two_directories();
        // DIR at $03 from a cycle before a sample to another, in the period before the poll's
        // sample (0) or one of the two after it: voice 0 reads the start address by what the chip
        // read before the poll's sample, voices 1 to 7 by what it read before the next. SRCN,
        // written as it is in the period after the poll, has the start address taken again, by
        // the same, after the change of DIR in that period, and else before the voices' reads of
        // SRCN but those of voices 4 to 7, which read it for the key-on in the period after.
        let cases = [(0, 9, 8, [true, false]), (1, 9, 8, [false, true]), (0, 10, 9, [false; 2]), (1, 8, 7, [false; 2])];
        for n in 0..8 {
            for (period, from, to, seen) in cases.into_iter().chain([(2, 9, 8, [false; 2])]) {
                let mut d = dsp(0x8F, 0xE0);
                d.write((n << 4 | PITCHH) as u8, 0x10);
                // The first sample polls.
                d.write(KON as u8, 1 << n);
                let mut ram = ram.clone();
                for p in 0..3 {
                    if p == period {
                        d.write_before_sample(DIR as u8, 0x03, from, &mut ram);
                        d.write_before_sample(DIR as u8, 0x02, to, &mut ram);
                    }
                    if p == 1 {
                        let cycles = if period == 1 { 1 } else { 20 };
                        d.write_before_sample((n << 4 | SRCN) as u8, 0, cycles, &mut ram);
                    }
                    d.sample(&mut ram);
                }
                while d.voices[n].key_on_delay != 0 {
                    d.sample(&mut ram);
                }
                let (start, first) = if seen[usize::from(n > 0)] { (0x2000, 0x800) } else { (0x1000, 0) };
                let when = format!("DIR $03 from {from} to {to} cycles before the end of period {period}");
                assert_eq!(d.brr.voices[n].addr, start, "voice {n}, {when}");
                assert_eq!(d.voices[n].decoded[0], first, "voice {n}, {when}: the first sample");
            }
        }
    }

    #[test]
    fn a_voice_takes_its_loop_address_by_dir_as_the_chip_read_it_before_the_voice_read_the_entry() {
        let mut ram = two_directories();
        ram[0x302..0x304].copy_from_slice(&[0x09, 0x10]);
        ram[0x200..0x204].copy_from_slice(&[0x00, 0x10, 0x09, 0x20]);
        // Sample 0 at $2000 by $0300, looping to $1009 by $0300 and to $2009 by $0200. DIR at $02
        // from a cycle before a sample to another, in the period before the sample that fetches
        // the last group of the block (0) or the one before it (1): voice 0 reads the loop address
        // by what the chip read before the sample before, voices 1 to 7 by what it read before the
        // sample.
        let cases = [(1, 9, 8, [true, false]), (0, 9, 8, [false, true]), (0, 8, 7, [false; 2]), (1, 10, 9, [false; 2])];
        for n in 0..8 {
            let mut keyed = dsp(0x8F, 0xE0);
            keyed.write(DIR as u8, 0x03);
            keyed.write((n << 4 | PITCHH) as u8, 0x10);
            keyed.write(KON as u8, 1 << n);
            let mut before = keyed.clone();
            loop {
                let mut next = keyed.clone();
                next.sample(&mut ram.clone());
                if keyed.voices[n].key_on_delay == 0 && keyed.voices[n].brr_group == 3 && next.voices[n].brr_group == 0
                {
                    break;
                }
                before = keyed.clone();
                keyed.sample(&mut ram);
            }
            for (periods, from, to, seen) in cases {
                let (mut d, mut ram) = (if periods == 1 { before.clone() } else { keyed.clone() }, ram.clone());
                for p in (0..=periods).rev() {
                    if p == periods {
                        d.write_before_sample(DIR as u8, 0x02, from, &mut ram);
                        d.write_before_sample(DIR as u8, 0x03, to, &mut ram);
                    }
                    if p > 0 {
                        d.sample(&mut ram);
                    }
                }
                d.sample(&mut ram);
                d.sample(&mut ram);
                let loop_addr = if seen[usize::from(n > 0)] { 0x2009 } else { 0x1009 };
                let when = format!("DIR $02 from {from} to {to} cycles before the end of period {periods}");
                assert_eq!(d.voices[n].brr_addr, loop_addr, "voice {n}, {when} before the fetch");
            }
        }
    }

    #[test]
    fn a_voice_keeps_the_loop_address_it_read_by_dir_as_the_chip_read_it_from_writes_of_its_entry() {
        let mut ram = two_directories();
        ram[0x302..0x304].copy_from_slice(&[0x09, 0x10]);
        ram[0x200..0x204].copy_from_slice(&[0x00, 0x10, 0x09, 0x20]);
        // As the S-SMP's bus writes RAM.
        let write = |d: &mut Dsp, ram: &mut [u8; 0x1_0000], addr: u16, cycles: u64| {
            if d.brr_watched(addr) {
                d.read_brr_due(cycles, ram);
                d.write_directory(addr, 0x55, cycles, ram);
            }
            ram[usize::from(addr)] = 0x55;
        };
        // Sample 0 at $2000 by $0300, looping to $1009 by $0300 and to $2009 by $0200, with DIR
        // at $02 from the start of the period in which the voice reads the loop address for the
        // sample that fetches the last group of the block: voices 0 and 3 to 7 read by $0300, as
        // the chip read DIR before the sample before, voices 1 and 2 by $0200. Then the S-SMP
        // writes the entry they read, after their reads in the period, and for voice 2, which
        // decodes in the period after, also in that period, after a write of DIR at $03.
        for (n, &read) in DIR_READ_CYCLES.iter().enumerate() {
            let mut d = dsp(0x8F, 0xE0);
            d.write(DIR as u8, 0x03);
            d.write((n << 4 | PITCHH) as u8, 0x10);
            d.write(KON as u8, 1 << n);
            loop {
                let mut next = d.clone();
                next.sample(&mut ram.clone());
                if d.voices[n].key_on_delay == 0 && d.voices[n].brr_group == 3 && next.voices[n].brr_group == 0 {
                    break;
                }
                d.sample(&mut ram);
            }
            let (dir, loop_addr) = if matches!(n, 1 | 2) { (0x0200, 0x2009) } else { (0x0300, 0x1009) };
            let after = usize::from(n >= 3);
            for in_period_after in [false, true].into_iter().take(1 + usize::from(n == 2)) {
                let (mut d, mut ram) = (d.clone(), ram.clone());
                for _ in 0..after {
                    d.sample(&mut ram);
                }
                d.write_before_sample(DIR as u8, 0x02, 32, &mut ram);
                if in_period_after {
                    d.sample(&mut ram);
                    d.write_before_sample(DIR as u8, 0x03, 32, &mut ram);
                    write(&mut d, &mut ram, dir + 2, 20);
                } else {
                    write(&mut d, &mut ram, dir + 2, read);
                }
                for _ in after + usize::from(in_period_after)..2 {
                    d.sample(&mut ram);
                }
                let when = if in_period_after { "in the period after" } else { "after the voice's read" };
                assert_eq!(d.voices[n].brr_addr, loop_addr, "voice {n}, its entry written {when}");
            }
        }
    }

    #[test]
    fn a_voice_steps_its_envelope_and_position_by_adsr1_and_pitchl_as_it_reads_them_in_its_cycles() {
        let mut ram = ram();
        ram[0x1000] = 0xC3;
        for (n, &read) in DIR_READ_CYCLES.iter().enumerate() {
            // Attack at rate 0 and no pitch: the envelope and the position stay where they are
            // but for a step that reads ADSR1 at $8F, which takes the envelope to $400, and one
            // that reads PITCHL at $18, which moves the position by $18.
            let mut d = dsp(0x80, 0xE0);
            d.write((n << 4 | PITCHH) as u8, 0);
            d.write(KON as u8, 1 << n);
            for _ in 0..8 {
                d.sample(&mut ram);
            }
            // Voices 3 to 7 read them for a sample in the period after it. A write in the
            // cycle before the read reaches it, one in its cycle does not; voice 2's read comes
            // in the period before, which a write in the period after does not reach.
            let after = usize::from(n >= 3);
            let mut writes = vec![(after, read + 1, true), (after, read, false)];
            if n == 2 {
                writes.push((1, 32, false));
            }
            for (periods, cycles, seen) in writes {
                for (reg, temporary, restored) in [(ADSR1, 0x8F, 0x80), (PITCHL, 0x18, 0)] {
                    let (mut d, mut ram) = (d.clone(), ram.clone());
                    // ENVX and the position after each sample.
                    let mut after_each = Vec::new();
                    let sample = |d: &mut Dsp, ram: &mut [u8; 0x1_0000], after_each: &mut Vec<(u8, u16)>| {
                        d.sample(ram);
                        after_each.push((d.regs[n << 4 | ENVX], d.voices[n].fraction));
                    };
                    for _ in 0..periods {
                        sample(&mut d, &mut ram, &mut after_each);
                    }
                    // The register holds the value for a cycle.
                    let reg = (n << 4 | reg) as u8;
                    d.write_before_sample(reg, temporary, cycles, &mut ram);
                    if cycles == 1 {
                        sample(&mut d, &mut ram, &mut after_each);
                        d.write_before_sample(reg, restored, 32, &mut ram);
                    } else {
                        d.write_before_sample(reg, restored, cycles - 1, &mut ram);
                    }
                    while after_each.len() < 2 {
                        sample(&mut d, &mut ram, &mut after_each);
                    }
                    // The first sample's steps show in the second's ENVX. Those of voices 3 to 7
                    // take the value again as the write comes, after the first sample.
                    let (adsr1, pitchl) = (seen && reg & 0x0F == ADSR1 as u8, seen && reg & 0x0F == PITCHL as u8);
                    let when = format!("a write of {reg:#04x} {cycles} cycles before the end of period {periods}");
                    let fraction = if pitchl { 0x18 } else { 0 };
                    let first = (0, if n < 3 { fraction } else { 0 });
                    assert_eq!(after_each[0], first, "voice {n}, {when}: after the first sample");
                    let second = (if adsr1 { 0x40 } else { 0 }, fraction);
                    assert_eq!(after_each[1], second, "voice {n}, {when}: after the second sample");
                    // The steps after them read the value no more.
                    for _ in 0..3 {
                        d.sample(&mut ram);
                    }
                    assert_eq!(d.voices[n].env >= 0x400, adsr1, "voice {n} at {when}");
                    assert_eq!(d.voices[n].fraction, fraction, "voice {n} at {when}");
                }
            }
        }
    }

    #[test]
    fn a_key_on_starts_its_voice_afresh_whatever_its_steps_before_take_again() {
        let mut ram = ram();
        ram[0x1000] = 0xC3;
        for (n, &read) in DIR_READ_CYCLES.iter().enumerate().skip(3) {
            // Attack at rate 15 and a pitch of $1000: each step moves both.
            let mut d = dsp(0x8F, 0xE0);
            d.write((n << 4 | PITCHH) as u8, 0x10);
            d.write(KON as u8, 1 << n);
            for _ in 0..10 {
                d.sample(&mut ram);
            }
            d.write(KON as u8, 1 << n);
            while d.voices[n].key_on_delay != KEY_ON_DELAY {
                d.sample(&mut ram);
            }
            // A write that the voice reads for the sample whose key poll keyed it on.
            d.write_before_sample((n << 4 | PITCHL) as u8, 0x18, read + 1, &mut ram);
            let v = &d.voices[n];
            assert_eq!((v.env, v.fraction), (0, 0), "voice {n} after the key-on");
        }
    }

    #[test]
    fn a_voice_steps_by_its_registers_and_the_soft_reset_as_it_reads_them_in_their_cycles() {
        let mut ram = ram();
        ram[0x1000] = 0xC3;
        // Each register with the cycles before the next sample in which each voice reads it, the
        // voices that read it for the sample made at the start of the period, the value it holds,
        // one it holds for a cycle, and the voice's other registers that it sets before the
        // key-on: Attack at rate 0 and no pitch, Sustain at rate 0 under ADSR, direct GAIN at $100
        // under GAIN.
        type Case = (usize, [u64; 8], u8, u8, u8, &'static [(usize, u8)]);
        let dir = [15, 4, 1, 30, 27, 24, 21, 18];
        let env = [6, 3, 32, 29, 26, 23, 20, 17];
        let cases: [Case; 6] = [
            (PITCHL, dir, 0xF8, 0x00, 0x18, &[(ADSR1, 0x80), (PITCHH, 0)]),
            (PITCHH, [14, 3, 32, 29, 26, 23, 20, 17], 0xFC, 0x00, 0x01, &[(ADSR1, 0x80)]),
            (ADSR1, dir, 0xF8, 0x80, 0x8F, &[(PITCHH, 0)]),
            (ADSR2, env, 0xFC, 0x00, 0x1F, &[(ADSR1, 0x80)]),
            (GAIN, env, 0xFC, 0x10, 0x7F, &[]),
            (FLG, env, 0xFC, 0x20, 0xA0, &[(GAIN, 0x10)]),
        ];
        for n in 0..8 {
            for &(reg, reads, voices_after, value, temporary, others) in &cases {
                let addr = if reg == FLG { FLG as u8 } else { (n << 4 | reg) as u8 };
                let (read, after) = (reads[n], u64::from(voices_after >> n & 1));
                // A voice playing, and one in its key-on's empty samples.
                for settle in [8, 2] {
                    let mut d = dsp(0x00, 0x00);
                    for &(r, v) in others {
                        d.write((n << 4 | r) as u8, v);
                    }
                    d.write(addr, value);
                    d.write(KON as u8, 1 << n);
                    for _ in 0..settle {
                        d.sample(&mut ram);
                    }
                    if reg == ADSR2 && settle == 8 {
                        let v = &mut d.voices[n];
                        (v.env_mode, v.env, v.env_computed) = (EnvMode::Sustain, 0x700, 0x700);
                    }
                    // The envelope and where the position is at the end of the period after
                    // each of 4 samples, which may have it step again: with the temporary value
                    // written `cycles` cycles before the end of period 1, then the value again a
                    // cycle later, or with sample `step` alone stepping by it, written with no
                    // cycles before it and the value again after it.
                    let run = |cycles: Option<u64>, step: Option<usize>| {
                        let (mut d, mut ram) = (d.clone(), ram.clone());
                        let mut after_each = Vec::new();
                        for s in 0..5 {
                            if let (1, Some(cycles)) = (s, cycles) {
                                d.write_before_sample(addr, temporary, cycles, &mut ram);
                                if cycles > 1 {
                                    d.write_before_sample(addr, value, cycles - 1, &mut ram);
                                }
                            }
                            if s == 2 && cycles == Some(1) {
                                d.write_before_sample(addr, value, 32, &mut ram);
                            }
                            if s > 0 {
                                let v = &d.voices[n];
                                after_each.push((v.env_mode, v.env, v.spare, v.fraction));
                            }
                            if step == Some(s) {
                                d.write(addr, temporary);
                            }
                            d.sample(&mut ram);
                            if step == Some(s) {
                                d.write(addr, value);
                            }
                        }
                        after_each
                    };
                    let mut seen_by_any = false;
                    for cycles in 1..=32 {
                        // Times counted from the start of period 0: the write, the value again,
                        // and the voice's read for each sample. A write in the cycle of the read
                        // comes after it.
                        let time = |period: u64, cycles: u64| 32 * period + 32 - cycles;
                        let (write, again) =
                            (time(1, cycles), if cycles > 1 { time(1, cycles - 1) } else { time(2, 32) });
                        let step = (0..4).find(|&s| {
                            (write..=again).contains(&time(s as u64 + after, read))
                                && time(s as u64 + after, read) != write
                        });
                        seen_by_any |= step.is_some();
                        let when = format!(
                            "voice {n}, {reg:#x} at {temporary:#04x} {cycles} cycles before sample 1, {settle} in"
                        );
                        assert_eq!(run(Some(cycles), None), run(None, step), "{when}: step {step:?}");
                    }
                    assert!(seen_by_any, "voice {n}, {reg:#x}: some write is seen");
                    if settle == 8 {
                        assert_ne!(run(None, Some(1)), run(None, None), "voice {n}, {reg:#x} changes the steps");
                    }
                }
            }
        }
    }

    #[test]
    fn a_soft_reset_written_after_a_voice_reads_it_waits_for_its_next_read() {
        let mut ram = ram();
        ram[0x1000] = 0xC3;
        for (n, &read) in ENV_READ_CYCLES.iter().enumerate() {
            // Direct GAIN at $100.
            let mut d = dsp(0x00, 0x00);
            d.write((n << 4 | GAIN) as u8, 0x10);
            d.write(KON as u8, 1 << n);
            for _ in 0..8 {
                d.sample(&mut ram);
            }
            // Voices 0 and 1 read it for the next sample, the others for the one before.
            d.write_before_sample(FLG as u8, 0xA0, read.min(31), &mut ram);
            if n < 2 {
                d.sample(&mut ram);
            }
            assert_eq!(d.voices[n].env, 0x100, "voice {n} after the sample of the read");
            d.sample(&mut ram);
            assert_eq!(d.voices[n].env, 0, "voice {n} after the next");
        }
    }

    #[test]
    fn a_voice_makes_its_steps_again_from_where_they_started_by_the_rest_as_it_read_them() {
        for n in 3..8 {
            let reg = |r: usize| (n << 4 | r) as u8;
            let (dir, pitchh, env) = (DIR_READ_CYCLES[n], PITCHH_READ_CYCLES[n], ENV_READ_CYCLES[n]);
            // Direct GAIN at $200 and a pitch of $400, then GAIN at $400 for the sample made, and
            // `header` on the block that the sample loops to.
            let keyed = |header: u8, flg: u8| {
                let mut ram = ram();
                (ram[0x1000], ram[0x1009]) = (0xC3, header);
                let mut d = dsp(0x80, 0xE0);
                d.write(reg(GAIN), 0x20);
                d.write(reg(PITCHH), 0x04);
                d.write(KON as u8, 1 << n);
                for _ in 0..12 {
                    d.sample(&mut ram);
                }
                // After the voice's reads for the sample before.
                d.write_before_sample(reg(GAIN), 0x40, 1, &mut ram);
                d.write_before_sample(FLG as u8, flg, 1, &mut ram);
                let position = d.position(n);
                d.sample(&mut ram);
                (d, ram, position)
            };
            let (d, _, position) = keyed(0, 0x20);
            assert_eq!((d.voices[n].env, d.position(n) - position), (0x400, 0x400), "voice {n}");
            // Attack at rate 1, which holds the envelope where it was.
            let (mut d, mut ram, _) = keyed(0, 0x20);
            d.write_before_sample(reg(ADSR1), 0x80, dir + 1, &mut ram);
            assert_eq!(d.voices[n].env, 0x200, "voice {n} in Attack");
            // A register written after the voice has read it stays as it read it.
            let (mut d, mut ram, _) = keyed(0, 0x20);
            d.write_before_sample(reg(ADSR1), 0x00, dir + 1, &mut ram);
            d.write_before_sample(reg(GAIN), 0x60, env, &mut ram);
            assert_eq!(d.voices[n].env, 0x400, "voice {n} by GAIN");
            let (mut d, mut ram, position) = keyed(0, 0x20);
            d.write_before_sample(reg(PITCHL), 0x18, dir + 1, &mut ram);
            d.write_before_sample(reg(PITCHH), 0x08, pitchh, &mut ram);
            assert_eq!(d.position(n) - position, 0x418, "voice {n} by PITCHL");
            // The soft reset that it reads silences it, and one that it does not leaves it as
            // the steps take it.
            let (mut d, mut ram, _) = keyed(0, 0x20);
            d.write_before_sample(FLG as u8, 0xA0, env + 1, &mut ram);
            assert_eq!((d.voices[n].env_mode, d.voices[n].env), (EnvMode::Release, 0), "voice {n} reset");
            let (mut d, mut ram, _) = keyed(0, 0xA0);
            assert_eq!(d.voices[n].env, 0, "voice {n} reset at the sample");
            d.write_before_sample(FLG as u8, 0x20, env + 1, &mut ram);
            assert_eq!((d.voices[n].env_mode, d.voices[n].env), (EnvMode::Attack, 0x400), "voice {n} not reset");
            // A voice that the end of its sample silences steps no more from where it was.
            let (mut d, mut ram, _) = keyed(0x01, 0x20);
            let mut samples = 0;
            while d.voices[n].env != 0 {
                d.sample(&mut ram);
                samples += 1;
                assert!(samples < 200, "voice {n} plays on");
            }
            d.write_before_sample(reg(ADSR1), 0x8F, dir + 1, &mut ram);
            assert_eq!(d.voices[n].env, 0, "voice {n} silenced");
        }
    }

    /// Whether a read of ENDX `cycles` cycles before the next sample sees voice `n`'s flag, or one
    /// `cycles + 32` cycles before the sample after it if `cycles` is 0 or less.
    fn endx_seen(d: &Dsp, ram: &[u8; 0x1_0000], n: usize, cycles: i64) -> bool {
        let (mut d, mut ram) = (d.clone(), Box::new(*ram));
        let cycles = if cycles < 1 {
            d.sample(&mut ram);
            cycles + 32
        } else {
            cycles
        } as u64;
        d.read_before_sample(ENDX as u8, cycles, &mut ram);
        d.read(ENDX as u8, cycles) >> n & 1 != 0
    }

    #[test]
    fn a_voice_writes_endx_in_the_cycle_after_its_second_read_for_its_brr() {
        let mut ram = ram();
        // A block without flags, then one with the end and loop flags, which loops to itself.
        ram[0x1000] = 0xC0;
        ram[0x1009] = 0xC3;
        for (n, &[_, second]) in BRR_READ_CYCLES.iter().enumerate() {
            let (bit, second) = (1u8 << n, second as i64);
            let mut d = dsp(0x8F, 0xE0);
            d.write((n << 4 | PITCHH) as u8, 0x10);
            d.regs[ENDX] = 0xFF;
            d.write(KON as u8, bit);
            // Voices 0 and 1 write before the sample that makes their writes, voices 2 to 7 after
            // it. The sample that polls the key-on clears the flag...
            while d.key_poll != KeyPoll::Due {
                d.sample(&mut ram);
            }
            if n >= 2 {
                d.sample(&mut ram);
            }
            // ... which a read sees from the third cycle after the voice's second read...
            let seen = [second - 2, second - 3].map(|cycles| endx_seen(&d, &ram, n, cycles));
            assert_eq!(seen, [true, false], "voice {n}'s key-on");
            if n == 0 {
                // ... and a read that comes after the poll makes it first.
                let (mut d, mut ram) = (d.clone(), ram.clone());
                d.read_before_sample(ENDX as u8, 2, &mut ram);
                d.sample(&mut ram);
                assert_eq!(d.voices[0].key_on_delay, KEY_ON_DELAY);
            }
            // The decode of the last group of the block with the end flag raises it, and no other.
            for samples in 0.. {
                let due = if n < 2 {
                    let mut next = d.clone();
                    next.sample(&mut ram);
                    next.regs[ENDX] & bit != 0
                } else {
                    let r = d.brr.voices[n];
                    d.brr.fetches & bit != 0 && (r.addr, r.group) == (0x1009, 3)
                };
                if due {
                    break;
                }
                assert!(samples < 40 && !endx_seen(&d, &ram, n, second - 3), "voice {n}, {samples} samples");
                d.sample(&mut ram);
            }
            let seen = [second - 2, second - 3].map(|cycles| endx_seen(&d, &ram, n, cycles));
            assert_eq!(seen, [false, true], "voice {n}'s end");
            // A write clears it from the cycle after; the sample raises it otherwise. The voice's
            // next end raises it again.
            for (cycles, raised) in [(second, true), (second - 1, false)] {
                let (mut d, mut ram) = (d.clone(), ram.clone());
                d.write_before_sample(ENDX as u8, 0, cycles as u64, &mut ram);
                let message = format!("voice {n}, a write {cycles} cycles before the sample");
                assert_eq!(endx_seen(&d, &ram, n, cycles - 3), raised, "{message}");
                d.sample(&mut ram);
                assert_eq!(endx_seen(&d, &ram, n, 16), raised, "{message}");
                d.write(ENDX as u8, 0);
                for _ in 0..20 {
                    d.sample(&mut ram);
                }
                assert!(endx_seen(&d, &ram, n, 16), "{message}, the next end");
            }
        }
    }

    #[test]
    fn a_key_on_s_first_group_filters_from_the_end_of_the_ring() {
        let mut ram = ram();
        // Filter 1, which carries the samples before a group on into its nibbles of 0.
        ram[0x1000] = 0xC4;
        let mut from_the_end = Voice::default();
        from_the_end.decoded[RING - 2..RING].copy_from_slice(&[0x100, 0x200]);
        from_the_end.decode_group(0xC4, 0);
        // Voice 7 decodes the group of the key-on's sample after it, then starts its ring over.
        for n in [0, 7] {
            let mut d = dsp(0x8F, 0xE0);
            let v = &mut d.voices[n];
            v.decoded[..RING].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0x100, 0x200]);
            v.decoded_end = 4;
            d.write(KON as u8, 1 << n);
            // The first sample fetches a group after the four, and keys the voice on.
            d.sample(&mut ram);
            while d.voices[n].key_on_delay > 0 {
                d.sample(&mut ram);
            }
            assert_eq!(d.voices[n].window(), from_the_end.decoded[..4], "voice {n}: filtered from $100 and $200");
        }
    }

    #[test]
    fn the_interpolator_s_samples_are_those_of_the_ring_in_turn() {
        // Decoded as their groups' nibbles (shift 1, filter 0): 1 to 7 and 0, over and over.
        let mut v = Voice::default();
        for group in 1..=12 {
            v.decode_group(0x10, if group % 2 == 1 { 0x1234 } else { 0x5670 });
            let last = group * GROUP as u8;
            // From the third group on the ring is full, and may lead by up to 8 samples.
            for spare in 0..=8.min(last - 4) {
                v.spare = spare;
                let first = last - spare - 4;
                let expected = std::array::from_fn(|i| i16::from((first + i as u8 + 1) % 8));
                assert_eq!(v.window(), expected, "{spare} ahead after group {group}");
            }
        }
    }

    #[test]
    fn the_interpolation_weighs_each_sample_by_its_distance_in_the_table() {
        for fraction in 0..0x1000 {
            let i = usize::from(fraction >> 4);
            for (n, weight) in [0xFF - i, 0x1FF - i, 0x100 + i, i].into_iter().enumerate() {
                for sample in [-0x4000, -0x123, 1, 0x3FFF] {
                    let mut history = [0; 4];
                    history[n] = sample;
                    let expected = (i32::from(GAUSS[weight]) * i32::from(sample)) >> 10 >> 1;
                    assert_eq!(interpolate(&history, fraction), expected, "sample {n} at {fraction:03X}");
                }
            }
        }
    }

    #[test]
    fn a_state_s_ring_goes_on_whatever_stands_after_its_end() {
        let mut d = Dsp::new();
        let v = &mut d.voices[0];
        v.decoded = std::array::from_fn(|i| if i < RING { i as i16 * 10 } else { 0 });
        (v.decoded_end, v.spare) = (4, 2);
        d.loaded([None; 2], None, None, None, None, None, None, None, None, None, None, None, false);
        assert_eq!(d.voices[0].window(), [100, 110, 0, 10]);
    }

    #[test]
    fn a_state_s_ring_of_16_samples_goes_on_from_its_last_12() {
        let mut d = Dsp::new();
        let v = &mut d.voices[0];
        v.decoded = std::array::from_fn(|i| i as i16 * 10);
        // The interpolator on the samples 7 to 4 before the end, at 5 in a ring of 16.
        (v.decoded_end, v.spare) = (5, 3);
        d.loaded([None; 2], None, None, None, None, None, None, None, None, None, None, None, true);
        let v = &d.voices[0];
        assert_eq!(v.window(), [140, 150, 0, 10]);
        assert_eq!((v.decoded_end, v.decoded[RING - 2], v.decoded[RING - 1]), (0, 30, 40), "the last two decoded");
    }

    #[test]
    fn a_state_without_dir_as_the_chip_read_it_takes_it_as_it_is() {
        let mut d = Dsp::new();
        d.regs[DIR] = 0x12;
        d.loaded([None; 2], None, None, None, None, None, None, None, None, None, None, None, false);
        assert_eq!(d.dir_latch, DirLatch { last: 0x12, held: None });
    }

    #[test]
    fn a_state_without_the_echo_s_reads_takes_evoll_and_evolr_as_they_are() {
        for (flg, evol) in [(0x20, [0x12, 0x34]), (0x60, [0, 0])] {
            let mut d = Dsp::new();
            (d.regs[FLG], d.regs[EVOLL], d.regs[EVOLL | 0x10]) = (flg, 0x12, 0x34);
            d.loaded([None; 2], None, None, None, None, None, None, None, None, None, None, None, false);
            assert_eq!(d.echo_reads.evol, evol, "FLG {flg:02X}");
        }
    }

    /// Voice 0 playing to the echo at $8000, one entry of 4 bytes, with echo writes on, and RAM,
    /// once its output has settled.
    fn echoing() -> (Dsp, Box<[u8; 0x1_0000]>) {
        let mut ram = ram();
        for block in [0x1000, 0x1009] {
            ram[block] = 0xC3;
            ram[block + 1..block + 9].fill(0x11);
        }
        let mut d = dsp(0x8F, 0xE0);
        for (reg, v) in [(EON, 0x01), (ESA, 0x80), (EDL, 0x00), (FLG, 0x00)] {
            d.write(reg as u8, v);
        }
        d.write(KON as u8, 0x01);
        for _ in 0..40 {
            d.sample(&mut ram);
        }
        (d, ram)
    }

    #[test]
    fn echo_writes_the_voices_into_its_buffer() {
        let (_, ram) = echoing();
        let left = i16::from_le_bytes([ram[0x8000], ram[0x8001]]);
        assert!((0x0F00..0x1000).contains(&left), "{left:#X}");
    }

    #[test]
    fn the_echo_write_takes_the_registers_written_until_the_chip_reads_them() {
        // Whether each channel's half of the entry at `at` was written.
        let written = |ram: &[u8; 0x1_0000], at: usize| [0, 2].map(|c| ram[at + c..at + c + 2] != [0, 0]);
        // FLG's bit 5, read for the left channel a cycle before the right.
        for (cycles, halves) in [(ECHO_LEAD + 2, [false; 2]), (ECHO_LEAD + 1, [true, false]), (ECHO_LEAD, [true; 2])] {
            let (mut d, mut ram) = echoing();
            ram[0x8000..0x8004].fill(0);
            d.write_before_sample(FLG as u8, 0x20, cycles, &mut ram);
            d.sample(&mut ram);
            assert_eq!(written(&ram, 0x8000), halves, "FLG {cycles} cycles before the sample");
        }
        // EDL, which counts at a write of the first entry: at 1 the buffer moves to the second.
        for (cycles, moved) in [(ECHO_LEAD + 1, true), (ECHO_LEAD, false)] {
            let (mut d, mut ram) = echoing();
            d.write_before_sample(EDL as u8, 0x01, cycles, &mut ram);
            d.sample(&mut ram);
            d.sample(&mut ram);
            assert_eq!(written(&ram, 0x8004) == [true; 2], moved, "EDL {cycles} cycles before the sample");
        }
        // ESA, which gives the page of the next entry.
        for (cycles, moved) in [(ECHO_LEAD + 1, true), (ECHO_LEAD, false)] {
            let (mut d, mut ram) = echoing();
            d.write_before_sample(ESA as u8, 0x90, cycles, &mut ram);
            d.sample(&mut ram);
            d.sample(&mut ram);
            assert_eq!(written(&ram, 0x9000) == [true; 2], moved, "ESA {cycles} cycles before the sample");
        }
    }

    /// All voices playing at direct GAIN $7F0, pitch $1000, VOLL and VOLR `volume`, those in
    /// `eon` to the echo at $8000, one entry of 4 bytes fed back through FIR7 at 0.5 and EFB at
    /// 0.5, with echo writes on, to the main output at MVOL $7F and $60 and EVOL $30 and $50, and
    /// RAM, once their outputs have settled.
    fn all_echoing(volume: u8, eon: u8) -> (Dsp, Box<[u8; 0x1_0000]>) {
        let mut ram = ram();
        for block in [0x1000, 0x1009] {
            ram[block] = 0xC3;
            ram[block + 1..block + 9].fill(0x11);
        }
        let mut d = dsp(0x00, 0x00);
        for n in 0..8 {
            for (reg, v) in [(VOLL, volume), (VOLR, volume), (PITCHH, 0x10), (ADSR1, 0x00), (GAIN, 0x7F)] {
                d.write((n << 4 | reg) as u8, v);
            }
        }
        for (reg, v) in [(EON, eon), (ESA, 0x80), (EDL, 0x00), (FIR | 0x70, 0x40), (EFB, 0x40), (FLG, 0x00)] {
            d.write(reg as u8, v);
        }
        for (reg, v) in [(MVOLL, 0x7F), (MVOLL | 0x10, 0x60), (EVOLL, 0x30), (EVOLL | 0x10, 0x50)] {
            d.write(reg as u8, v);
        }
        d.write(KON as u8, 0xFF);
        for _ in 0..12 {
            d.sample(&mut ram);
        }
        (d, ram)
    }

    #[test]
    fn the_chip_reads_pmon_non_eon_and_the_noise_rate_for_a_sample_in_their_cycles_before_it() {
        for (reg, at) in [(PMON, 9), (NON, 8), (EON, 8), (FLG, 6)] {
            let (d, ram) = all_echoing(0x40, 0x00);
            // Bits of FLG but the noise's rate as they are.
            let value = if reg == FLG { 0x1F } else { 0xFE };
            let made = |mut d: Dsp, mut ram: Box<[u8; 0x1_0000]>, before: bool| {
                if before {
                    d.write(reg as u8, value);
                }
                d.sample(&mut ram);
                if !before {
                    d.write(reg as u8, value);
                }
                (d, ram)
            };
            let (before, after) = (made(d.clone(), ram.clone(), true), made(d.clone(), ram.clone(), false));
            assert!(before != after, "{reg:02X}: the sample takes it");
            for (cycles, expected) in [(at + 1, &before), (at, &after)] {
                let (mut d, mut ram) = (d.clone(), ram.clone());
                d.write_before_sample(reg as u8, value, cycles, &mut ram);
                // A write after the read leaves what it read as it was.
                d.write_before_sample(reg as u8, !value & 0x1F, cycles.min(at) - 1, &mut ram);
                d.write_before_sample(reg as u8, value, cycles.min(at) - 2, &mut ram);
                d.sample(&mut ram);
                assert!((d, ram) == *expected, "{reg:02X} written {cycles} cycles before the sample");
            }
        }
    }

    #[test]
    fn voice_0_s_outx_read_before_its_write_is_the_next_sample_s_by_non_and_the_noise_as_read() {
        let (mut d, ram) = all_echoing(0x40, 0x00);
        // Voice 0 on noise, which steps every sample.
        d.write(NON as u8, 0x01);
        d.write(FLG as u8, 0x1F);
        for (non, cycles) in [(0x00, 9), (0x00, 8), (0x01, 1)] {
            let (mut d, mut ram) = (d.clone(), ram.clone());
            d.write_before_sample(NON as u8, non, cycles, &mut ram);
            let read = d.read(OUTX as u8, 1);
            d.sample(&mut ram);
            assert_eq!(read, d.regs[OUTX], "NON written {cycles} cycles before the sample");
        }
    }

    #[test]
    fn the_noise_steps_for_a_sample_by_the_counter_as_the_sample_before_left_it() {
        let mut d = Dsp::new();
        let mut ram = ram();
        // A rate of period 2, which falls on the even values of the counter: the first sample
        // takes it from 1 to 0.
        d.write(FLG as u8, 0x1E);
        let noise: Vec<i32> = (0..4)
            .map(|_| {
                d.sample(&mut ram);
                d.noise
            })
            .collect();
        assert_eq!(noise, [0x4000, 0x2000, 0x2000, 0x1000]);
    }

    #[test]
    fn the_chip_reads_the_echo_entry_the_taps_and_efb_for_a_sample_s_echo_in_their_cycles_after_it() {
        // Quiet enough that the filter's output does not saturate.
        let (mut d, mut ram) = all_echoing(0x08, 0xFF);
        for t in 0..7 {
            d.write((t << 4 | FIR) as u8, 0x08 + t as u8);
        }
        // The filter's inputs, all eight from the echo of the voices.
        for _ in 0..8 {
            d.sample(&mut ram);
        }
        let entry = d.echo_entry();
        // Registers, and bytes of the echo entry (`None`), with the cycle of the chip's read.
        let mut writes: Vec<(Option<usize>, u16, u64)> = [14, 13, 13, 12, 12, 12, 11, 11]
            .into_iter()
            .enumerate()
            .map(|(t, at)| (Some(t << 4 | FIR), 0, at))
            .collect();
        writes.extend([(Some(EFB), 0, 10), (None, entry + 1, 14), (None, entry + 3, 13)]);
        for (reg, addr, at) in writes {
            let write = |d: &mut Dsp, ram: &mut [u8; 0x1_0000], value: u8, cycles: Option<u64>| match (reg, cycles) {
                (Some(reg), Some(cycles)) => d.write_before_sample(reg as u8, value, cycles, ram),
                (Some(reg), None) => d.write(reg as u8, value),
                (None, cycles) => {
                    ram[usize::from(addr)] = value;
                    if let Some(cycles) = cycles {
                        d.wrote_echo_entry(addr, cycles, ram);
                    }
                }
            };
            let made = |mut d: Dsp, mut ram: Box<[u8; 0x1_0000]>, before: bool| {
                if before {
                    // After the echo write of the entry that the last sample made.
                    d.write_echo_due(1, &mut ram);
                    write(&mut d, &mut ram, 0x55, None);
                }
                d.sample(&mut ram);
                if !before {
                    write(&mut d, &mut ram, 0x55, None);
                }
                let output = d.sample(&mut ram);
                (d, ram, output)
            };
            let (before, after) = (made(d.clone(), ram.clone(), true), made(d.clone(), ram.clone(), false));
            assert!(before != after, "{reg:?} {addr:04X}: the echo takes it");
            for (cycles, expected) in [(at + 1, &before), (at, &after)] {
                let (mut d, mut ram) = (d.clone(), ram.clone());
                d.sample(&mut ram);
                write(&mut d, &mut ram, 0x55, Some(cycles));
                // A write after the read leaves what it read as it was.
                write(&mut d, &mut ram, 0x2A, Some(cycles.min(at) - 1));
                write(&mut d, &mut ram, 0x55, Some(cycles.min(at) - 2));
                let output = d.sample(&mut ram);
                assert!((d, ram, output) == *expected, "{reg:?} {addr:04X} written {cycles} cycles before the sample");
            }
        }
    }

    #[test]
    fn a_filter_made_again_takes_the_taps_as_the_chip_read_them() {
        let (mut d, mut ram) = all_echoing(0x08, 0xFF);
        for _ in 0..8 {
            d.sample(&mut ram);
        }
        // FIR0 to FIR5, written in the 12th cycle before the sample, after the chip's read, and
        // FIR0 to FIR2 in the 13th too, then EFB in the 11th, before its read, which has the
        // filter made again.
        for (t, at) in [14, 13, 13, 12, 12, 12].into_iter().enumerate() {
            let fir = (t << 4 | FIR) as u8;
            let mut expected = d.clone();
            let mut expected_ram = ram.clone();
            expected.write(EFB as u8, 0x20);
            expected.sample(&mut expected_ram);
            expected.write(fir, 0x7F);
            let output = expected.sample(&mut expected_ram);
            let (mut d, mut ram) = (d.clone(), ram.clone());
            d.sample(&mut ram);
            if at > 12 {
                d.write_before_sample(fir, 0x40, 13, &mut ram);
            }
            d.write_before_sample(fir, 0x7F, 12, &mut ram);
            d.write_before_sample(EFB as u8, 0x20, 11, &mut ram);
            assert!((d.sample(&mut ram), d, ram) == (output, expected, expected_ram), "FIR{t}");
        }
    }

    #[test]
    fn a_voice_mixes_its_output_by_voll_and_volr_as_it_reads_them_in_their_cycles() {
        // Each register with the cycles before the next sample in which each voice reads it:
        // voices 0 and 1 for the next sample, the others for the one made at the start of the
        // period.
        let cases = [(VOLL, [5, 2, 31, 28, 25, 22, 19, 16]), (VOLR, [4, 1, 30, 27, 24, 21, 18, 15])];
        let (value, temporary) = (0x10, 0xC0);
        let (d, ram) = all_echoing(value, 0xFF);
        for n in 0..8 {
            for (reg, reads) in cases {
                let addr = (n << 4 | reg) as u8;
                let (read, after) = (reads[n], u64::from(n >= 2));
                // The entry for the echo buffer and the main output of each of 5 samples at the
                // end of the period after it, which may have made them again, the output as the
                // next sample sends it out: with the temporary value written `cycles` cycles
                // before the end of period 1, then the value again a cycle later, or with sample
                // `step` alone mixed by it, written with no cycles before it and the value again
                // after it.
                let run = |cycles: Option<u64>, step: Option<usize>| {
                    let (mut d, mut ram) = (d.clone(), ram.clone());
                    let mut entries = Vec::new();
                    for s in 0..6 {
                        if let (1, Some(cycles)) = (s, cycles) {
                            d.write_before_sample(addr, temporary, cycles, &mut ram);
                            if cycles > 1 {
                                d.write_before_sample(addr, value, cycles - 1, &mut ram);
                            }
                        }
                        if s == 2 && cycles == Some(1) {
                            d.write_before_sample(addr, value, 32, &mut ram);
                        }
                        let echo_out = d.echo_out;
                        if step == Some(s) {
                            d.write(addr, temporary);
                        }
                        let output = d.sample(&mut ram);
                        if s > 0 {
                            entries.push((echo_out, output));
                        }
                        if step == Some(s) {
                            d.write(addr, value);
                        }
                    }
                    entries
                };
                let mut seen_by_any = false;
                for cycles in 1..=32 {
                    // Times counted from the start of period 0: the write, the value again, and
                    // the voice's read for each sample. A write in the cycle of the read comes
                    // after it.
                    let time = |period: u64, cycles: u64| 32 * period + 32 - cycles;
                    let (write, again) = (time(1, cycles), if cycles > 1 { time(1, cycles - 1) } else { time(2, 32) });
                    let step = (0..5).find(|&s| {
                        (write..=again).contains(&time(s as u64 + after, read)) && time(s as u64 + after, read) != write
                    });
                    seen_by_any |= step.is_some();
                    let when = format!("voice {n}, {reg:#x} at {temporary:#04x} {cycles} cycles before sample 1");
                    assert_eq!(run(Some(cycles), None), run(None, step), "{when}: step {step:?}");
                }
                assert!(seen_by_any, "voice {n}, {reg:#x}: some write is seen");
                let (changed, unchanged) = (run(None, Some(1)), run(None, None));
                assert_ne!(changed[1].0, unchanged[1].0, "voice {n}, {reg:#x} changes the entry");
                assert_ne!(changed[1].1, unchanged[1].1, "voice {n}, {reg:#x} changes the main output");
            }
        }
    }

    #[test]
    fn the_main_output_takes_the_voices_by_mvol_and_the_echo_by_evol_saturated_unless_flg_mutes_it() {
        // Loud voices, which fill the echo buffer.
        let (d, ram) = all_echoing(0x7F, 0xFF);
        // The main output of the sample made after the registers are written.
        let output = |writes: &[(usize, u8)]| {
            let (mut d, mut ram) = (d.clone(), ram.clone());
            for &(reg, v) in writes {
                d.write(reg as u8, v);
            }
            d.sample(&mut ram);
            d.main.output
        };
        let (mvolr, evolr) = (MVOLL | 0x10, EVOLL | 0x10);
        // Each register makes its own channel's output.
        let silent = [(MVOLL, 0), (mvolr, 0), (EVOLL, 0), (evolr, 0)];
        assert_eq!(output(&silent), [0, 0]);
        for (reg, c) in [(MVOLL, 0), (mvolr, 1), (EVOLL, 0), (evolr, 1)] {
            let out = output(&[&silent[..], &[(reg, 0x20)]].concat());
            assert!(out[c] > 0 && out[1 - c] == 0, "{reg:#x}: {out:?}");
        }
        // The voices and the echo add up to more than 16 bits.
        assert_eq!(output(&[(MVOLL, 0x7F), (mvolr, 0x7F), (EVOLL, 0x7F), (evolr, 0x7F)]), [0x7FFF; 2]);
        // FLG's bit 6 mutes it.
        assert_eq!(output(&[(FLG, 0x40)]), [0, 0]);
    }

    #[test]
    fn the_mix_made_again_takes_the_volumes_that_voices_0_and_1_read_for_its_sample() {
        let (value, temporary) = (0x10, 0xC0);
        // Voice 7 out of the echo, in the main output alone.
        let (d, ram) = all_echoing(value, 0x7F);
        for (n, read) in [(0, VOLUME_READ_CYCLES[0][0]), (1, VOLUME_READ_CYCLES[1][1])] {
            let reg = if n == 0 { VOLL } else { VOLR };
            let first = (n << 4 | reg) as u8;
            // Voice 4's, which it reads after the sample.
            let other = (4 << 4 | reg) as u8;
            // Voice n reads its register for sample 1 before the write, for sample 2 after it, and
            // voice 4 for sample 1 after the write of its own.
            let (mut timed, mut ram_timed) = (d.clone(), ram.clone());
            timed.sample(&mut ram_timed);
            timed.write_before_sample(first, temporary, read, &mut ram_timed);
            timed.sample(&mut ram_timed);
            timed.write_before_sample(other, temporary, 32, &mut ram_timed);
            let mut entries = vec![(timed.echo_out, timed.main.output)];
            timed.sample(&mut ram_timed);
            entries.push((timed.echo_out, timed.main.output));
            // As sample 1 made with voice 4's alone, then sample 2 with both.
            let (mut d, mut ram) = (d.clone(), ram.clone());
            d.sample(&mut ram);
            d.write(other, temporary);
            d.sample(&mut ram);
            d.write(first, temporary);
            let mut expected = vec![(d.echo_out, d.main.output)];
            d.sample(&mut ram);
            expected.push((d.echo_out, d.main.output));
            assert_eq!(entries, expected, "voice {n}");
        }
    }

    #[test]
    fn the_fir_filter_s_last_term_wraps_at_16_bits_before_the_addition_that_saturates() {
        let mut d = Dsp::new();
        d.write((FIR | 0x70) as u8, 0x80);
        d.write(FIR as u8, 0x7F);
        // The newest input, at 0, times -1.0 makes 32768, which wraps to -32768, and the oldest,
        // at 1, times 127/64 makes -6 or 5, which the addition takes on either side.
        d.fir[0][0] = -16384;
        for (oldest, filtered) in [(-3, -0x8000), (3, -0x7FFC)] {
            d.fir[0][1] = oldest;
            assert_eq!(d.filter(0, 0), filtered, "oldest input {oldest}");
        }
    }

    #[test]
    fn the_fir_filter_s_output_loses_its_low_bit() {
        // An echo entry of 2 at $0000, through FIR7 = 1.0, fed back at -1.0: the filter makes 1
        // of it, which loses its low bit, so 0 is written back and not -2.
        let mut ram = ram();
        ram[0] = 2;
        let mut d = Dsp::new();
        for (reg, v) in [(FIR | 0x70, 0x40), (EFB, 0x80), (EVOLL, 0x7F), (FLG, 0x00)] {
            d.write(reg as u8, v);
        }
        d.sample(&mut ram);
        assert_eq!(d.main.output, [0, 0]);
        // The write comes with the next sample.
        d.sample(&mut ram);
        assert_eq!(ram[..4], [0; 4]);
    }

    #[test]
    fn a_voice_makes_its_output_before_the_keys_and_its_envelope_step_act() {
        let mut ram = ram();
        for block in [0x1000, 0x1009] {
            ram[block] = 0xC3;
            ram[block + 1..block + 9].fill(0x11);
        }
        // Direct GAIN, which sets the envelope at each step.
        let mut d = dsp(0x00, 0x00);
        // The registers written before each sample, and ENVX after it.
        let steps: [(&[(usize, u8)], u8); 12] = [
            // The poll keys the voice on once it has made this sample.
            (&[(GAIN, 0x40), (KON, 0x01)], 0x00),
            (&[], 0x00),
            (&[], 0x00),
            (&[], 0x00),
            (&[], 0x00),
            // The last empty sample steps the envelope after its output...
            (&[(GAIN, 0x7F)], 0x00),
            // ... which the first sample of data has, while it steps to the next GAIN.
            (&[(GAIN, 0x20)], 0x7F),
            (&[], 0x20),
            // A key-off polled before the voice acts on its step...
            (&[(KOFF, 0x01)], 0x20),
            (&[], 0x1F),
            // ... as the soft reset does.
            (&[(FLG, 0xA0)], 0x1F),
            (&[], 0x00),
        ];
        for (i, (writes, envx)) in steps.into_iter().enumerate() {
            for &(reg, value) in writes {
                d.write(reg as u8, value);
            }
            d.sample(&mut ram);
            let out = d.main.output;
            assert_eq!(d.regs[ENVX], envx, "sample {i}");
            assert_eq!(out[0] != 0, envx != 0, "sample {i}: {out:?}");
        }
    }

    #[test]
    fn a_key_written_in_the_cycles_before_its_poll_waits_for_the_next() {
        let mut ram = ram();
        for block in [0x1000, 0x1009] {
            ram[block] = 0xC3;
            ram[block + 1..block + 9].fill(0x11);
        }
        // The first sample and every other one after it poll.
        for (cycles, polled) in [(KEY_POLL_LEAD + 1, 0), (KEY_POLL_LEAD, 2)] {
            let mut d = dsp(0x8F, 0xE0);
            d.write_before_sample(KON as u8, 0x01, cycles, &mut ram);
            let keyed = (0..4).find(|_| {
                d.sample(&mut ram);
                d.voices[0].key_on_delay == KEY_ON_DELAY
            });
            assert_eq!(keyed, Some(polled), "KON {cycles} cycles before the poll");

            // Then a key-off before the poll after next.
            for _ in 0..9 {
                d.sample(&mut ram);
            }
            assert_eq!(d.key_poll, KeyPoll::Due);
            d.write_before_sample(KOFF as u8, 0x01, cycles, &mut ram);
            let released = (0..4).find(|_| {
                d.sample(&mut ram);
                d.voices[0].env_mode == EnvMode::Release
            });
            assert_eq!(released, Some(polled), "KOFF {cycles} cycles before the poll");
        }
    }

    #[test]
    fn a_poll_keys_on_again_only_the_voices_that_the_poll_before_did_not() {
        let mut ram = ram();
        let mut d = dsp(0x8F, 0xE0);
        // The voices that the next sample keys on.
        let mut keyed = |d: &mut Dsp| {
            d.sample(&mut ram);
            (0..8).filter(|&n| d.voices[n].key_on_delay == KEY_ON_DELAY).fold(0u8, |keys, n| keys | 1 << n)
        };
        // The first sample and every other one after it poll.
        d.write(KON as u8, 0x01);
        assert_eq!(keyed(&mut d), 0x01);
        d.write(KON as u8, 0x03);
        assert_eq!([keyed(&mut d), keyed(&mut d)], [0, 0x02], "voice 0, which the poll before keyed on, left out");
        d.write(KON as u8, 0x03);
        assert_eq!([keyed(&mut d), keyed(&mut d)], [0, 0x01], "voice 1 left out, voice 0 keyed on again");
        assert_eq!([keyed(&mut d), keyed(&mut d)], [0, 0], "a write keys a voice on once");
        assert_eq!(d.read(KON as u8, 32), 0x03, "KON reads back as written");
    }

    #[test]
    fn a_kon_written_in_the_cycle_before_the_poll_comes_after_the_clear_of_the_voices_keyed_on() {
        let mut ram = ram();
        // KON written before the poll after the one that keys voice 0 on: before the clear, voice
        // 0 is left out, after it, keyed on again, also with the poll made ahead by a write of
        // KOFF, and after the poll, the write waits.
        let cases =
            [(KEY_POLL_LEAD + 2, false, 0x02), (KEY_POLL_LEAD + 1, false, 0x03), (KEY_POLL_LEAD + 1, true, 0x03)];
        for (cycles, koff, keyed) in cases.into_iter().chain([(KEY_POLL_LEAD, false, 0x00)]) {
            let mut d = dsp(0x8F, 0xE0);
            d.write(KON as u8, 0x01);
            d.sample(&mut ram);
            d.sample(&mut ram);
            d.write_before_sample(KON as u8, 0x03, cycles, &mut ram);
            if koff {
                d.write_before_sample(KOFF as u8, 0x00, KEY_POLL_LEAD, &mut ram);
                assert!(matches!(d.key_poll, KeyPoll::Made(_)));
            }
            d.sample(&mut ram);
            let keys = (0..8).filter(|&n| d.voices[n].key_on_delay == KEY_ON_DELAY).fold(0u8, |keys, n| keys | 1 << n);
            assert_eq!(keys, keyed, "KON {cycles} cycles before the poll, KOFF after it: {koff}");
        }
    }

    #[test]
    fn the_key_poll_comes_in_the_samples_that_take_the_counter_to_an_even_value() {
        let mut ram = ram();
        let mut d = Dsp::new();
        // Past the counter's wrap from 0 to $77FF.
        for _ in 0..=u32::from(RATE_COUNTER_TOP) + 2 {
            let polls = d.key_poll == KeyPoll::Due;
            d.sample(&mut ram);
            assert_eq!(polls, d.rate_counter.is_multiple_of(2), "counter {:#X}", d.rate_counter);
        }
    }

    #[test]
    fn the_key_poll_loads_from_states_that_kept_whether_it_was_due() {
        for (due, poll) in [(false, KeyPoll::Skip), (true, KeyPoll::Due)] {
            let mut buf = [0; 4];
            let bytes = postcard::to_slice(&due, &mut buf).unwrap();
            assert_eq!(postcard::from_bytes::<KeyPoll>(bytes).unwrap(), poll);
        }
    }

    #[test]
    fn a_voice_released_to_0_steps_as_run_voice_takes_it_to() {
        // `run_voice` leaves out the step of a voice released to 0 for `set_env(-8)`.
        let mut shortcut = Voice::default();
        shortcut.set_env(-8);
        for (adsr1, adsr2, gain) in [(0x00, 0x00, 0x00), (0x8F, 0xE0, 0x00), (0x00, 0x00, 0xFF), (0xFF, 0xFF, 0x7F)] {
            let mut d = dsp(adsr1, adsr2);
            d.write(GAIN as u8, gain);
            for counter in 0..=RATE_COUNTER_TOP {
                d.rate_counter = counter;
                d.voices[0] = Voice { env_computed: 0x123, ..Voice::default() };
                d.step_envelope(0, d.step_regs(0));
                assert_eq!(d.voices[0], shortcut, "counter {counter}, ADSR {adsr1:02X} {adsr2:02X}, GAIN {gain:02X}");
            }
        }
    }

    #[test]
    fn the_phases_and_bent_increase_go_by_the_value_computed_each_sample() {
        use EnvMode::{Attack, Decay, Sustain};
        // ADSR1 $80 attacks at rate 1, which steps at counter 0 and not at 1; $F0 decays at rate
        // 30, which steps at even counters. GAIN $9F decreases and $FF bends at rate 31, which
        // steps at every counter, and $E0 bends at rate 0, which never steps.
        #[rustfmt::skip]
        let cases = [
            // (mode, ADSR1, ADSR2, GAIN, counter, envelope, value computed last)
            //     -> (mode, envelope, value computed)
            // Under GAIN, a decrease below 0 ends Attack.
            ((Attack, 0x00, 0x00, 0x9F, 0, 0x010, 0x010), (Decay, 0x000, -0x010)),
            // Attack ends past $7FF, not before...
            ((Attack, 0x80, 0x00, 0x00, 0, 0x7D0, 0x7D0), (Attack, 0x7F0, 0x7F0)),
            // ... and does so with a step its rate does not let through.
            ((Attack, 0x80, 0x00, 0x00, 1, 0x7F0, 0x7F0), (Decay, 0x7F0, 0x810)),
            // Decay becomes Sustain when the top 3 bits of the value computed are the level (4,
            // in ADSR2 $80), whether or not the rate lets it through...
            ((Decay, 0xF0, 0x80, 0x00, 1, 0x500, 0x500), (Sustain, 0x500, 0x4FB)),
            // ... and not at a level above (6, in $C0) that the decay has gone past.
            ((Decay, 0xF0, 0xC0, 0x00, 0, 0x500, 0x500), (Decay, 0x4FB, 0x4FB)),
            // Bent Increase steps 8 after a value of $600 or more that the rate held back...
            ((Sustain, 0x00, 0x00, 0xE0, 0, 0x5F0, 0x610), (Sustain, 0x5F0, 0x5F8)),
            // ... and after one past $7FF or below 0, which no wrap brings low.
            ((Sustain, 0x00, 0x00, 0xFF, 0, 0x7FF, 0x81F), (Sustain, 0x7FF, 0x807)),
            ((Sustain, 0x00, 0x00, 0xFF, 0, 0x000, -0x008), (Sustain, 0x008, 0x008)),
        ];
        for ((mode, adsr1, adsr2, gain, counter, env, computed), expected) in cases {
            let mut d = dsp(adsr1, adsr2);
            d.write(GAIN as u8, gain);
            d.rate_counter = counter;
            d.voices[0] = Voice { env_mode: mode, env, env_computed: computed, ..Voice::default() };
            d.step_envelope(0, d.step_regs(0));
            let v = &d.voices[0];
            assert_eq!(
                (v.env_mode, v.env, v.env_computed),
                expected,
                "{mode:?}, ADSR {adsr1:02X} {adsr2:02X}, GAIN {gain:02X}, counter {counter}, envelope {env:#X}, \
                 computed {computed}"
            );
        }
    }

    #[test]
    fn a_group_decodes_as_each_of_its_nibbles_would_by_its_filter_s_formula() {
        fn nibble(header: u8, nibble: i32, old: i32, older: i32) -> i32 {
            let shift = header >> 4;
            let scaled = if shift <= 12 { (nibble << shift) >> 1 } else { ((nibble >> 3) << 12) >> 1 };
            let filtered = match header >> 2 & 3 {
                0 => scaled,
                1 => scaled + old + (-old >> 4),
                2 => scaled + old * 2 + ((-old * 3) >> 5) - older + (older >> 4),
                _ => scaled + old * 2 + ((-old * 13) >> 6) - older + ((older * 3) >> 4),
            };
            sign15(clamp16(filtered))
        }
        // The ends of the 15-bit range and values between.
        let previous = [-0x4000, -0x3FFF, -0x2468, -0x100, -1, 0, 1, 0x7F, 0x1357, 0x3FFE, 0x3FFF];
        let mut seed = 1u32;
        for header in 0..=255u8 {
            for _ in 0..16 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                let data = (seed >> 8) as u16;
                for (n, &old) in previous.iter().enumerate() {
                    let older = previous[(n + usize::from(header)) % previous.len()];
                    let start = n % 3 * GROUP;
                    let mut v = Voice { decoded_end: start as u8, ..Voice::default() };
                    v.decoded[(start + RING - 1) % RING] = old as i16;
                    v.decoded[(start + RING - 2) % RING] = older as i16;
                    v.decode_group(header, data);
                    let (mut old, mut older) = (old, older);
                    for i in 0..4 {
                        let sample = nibble(header, i32::from((data << (4 * i)) as i16 >> 12), old, older);
                        assert_eq!(
                            i32::from(v.decoded[start + i]),
                            sample,
                            "header {header:02X}, data {data:04X}, nibble {i}"
                        );
                        (older, old) = (old, sample);
                    }
                    assert_eq!(usize::from(v.decoded_end), (start + GROUP) % RING);
                }
            }
        }
    }

    #[test]
    fn rates_step_where_their_periods_divide_the_counter() {
        for rate in 0..32u8 {
            for counter in 0..=RATE_COUNTER_TOP {
                let r = usize::from(rate);
                let divides = rate != 0 && (counter + RATE_OFFSETS[r % 3]).is_multiple_of(RATE_PERIODS[r]);
                assert_eq!(rate_fires(counter, rate), divides, "rate {rate}, counter {counter}");
            }
        }
    }

    #[test]
    fn noise_steps_its_shift_register() {
        let mut d = Dsp::new();
        d.write(FLG as u8, 0x1F);
        let mut ram = ram();
        d.sample(&mut ram);
        // From $4000: bits 0 and 1 are 0, so 0 comes in at bit 14.
        assert_eq!(d.noise, 0x2000);
    }
}
