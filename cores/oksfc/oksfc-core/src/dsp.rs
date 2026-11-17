//! The S-DSP: eight voices that play BRR-compressed samples from the S-SMP's RAM at their
//! pitch, through Gaussian interpolation and an envelope, mixed with an echo of their own
//! read back from RAM through an 8-tap FIR filter, 32040 stereo samples a second.
//!
//! It makes a sample at a time, every 32 S-SMP cycles, doing in order what the chip spreads
//! over those cycles. References: fullsnes ("SNES APU DSP BRR Samples", "... BRR Pitch",
//! "... ADSR/Gain Envelope", "... Echo Mixing", "... Volume Registers", "... Control
//! Registers"), the SNESdev wiki ("S-DSP registers", "BRR samples", "DSP envelopes").

use serde::{Deserialize, Serialize};

use crate::savestate::bytes;

/// Registers of each voice (at $x0-$x9) and the others.
const VOLL: usize = 0x0;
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

/// The envelope's and the noise's rates: samples between steps (rate 0: never), and where
/// in the count of [`COUNTER_RANGE`] the steps fall.
const RATES: [u32; 32] = [
    COUNTER_RANGE + 1,
    2048,
    1536,
    1280,
    1024,
    768,
    640,
    512,
    384,
    320,
    256,
    192,
    160,
    128,
    96,
    80,
    64,
    48,
    40,
    32,
    24,
    20,
    16,
    12,
    10,
    8,
    6,
    5,
    4,
    3,
    2,
    1,
];
const OFFSETS: [u32; 32] = [
    1, 0, 1040, 536, 0, 1040, 536, 0, 1040, 536, 0, 1040, 536, 0, 1040, 536, 0, 1040, 536, 0, 1040, 536, 0, 1040, 536,
    0, 1040, 536, 0, 1040, 536, 0,
];
/// The counter that the rates divide counts down from this, once a sample.
const COUNTER_RANGE: u32 = 2048 * 5 * 3;

/// The Gaussian interpolation's weights, by the position between samples.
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

/// A voice's state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Voice {
    /// The last 12 samples decoded (twice their 15-bit value), twice over so that four in a
    /// row never wrap; the next four are decoded at `buf_pos`.
    pub buf: [i16; 24],
    pub buf_pos: usize,
    /// Where between the samples it is: 12 bits of fraction.
    pub interp_pos: u32,
    /// The BRR block being decoded and the byte in it.
    pub brr_addr: u16,
    pub brr_offset: u16,
    /// Samples until a key-on is done.
    pub kon_delay: u8,
    pub env_mode: EnvMode,
    /// The envelope, 11 bits, and its value before the clamp.
    pub env: i32,
    pub hidden_env: i32,
}

/// The S-DSP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dsp {
    /// The registers as written, with ENVX, OUTX and ENDX as the voices leave them.
    #[serde(with = "bytes")]
    pub regs: [u8; 128],
    pub voices: [Voice; 8],
    /// The rates' counter, the noise generator's 15 bits.
    pub counter: u32,
    pub noise: i32,
    /// Key-on and key-off are taken every other sample: this is one.
    pub every_other: bool,
    /// KON as written, and the keys it turns on and KOFF as taken.
    pub new_kon: u8,
    pub kon: u8,
    pub koff: u8,
    /// The echo buffer's next entry and its length in bytes.
    pub echo_offset: u16,
    pub echo_length: u16,
    /// The last 8 samples of the echo buffer read, and the newest's place.
    pub echo_hist: [[i16; 2]; 8],
    pub echo_hist_pos: usize,
}

impl Default for Dsp {
    fn default() -> Self {
        Self::new()
    }
}

fn clamp16(v: i32) -> i32 {
    v.clamp(-0x8000, 0x7FFF)
}

/// A 16-bit word of RAM.
fn word(ram: &[u8; 0x1_0000], addr: u16) -> u16 {
    u16::from_le_bytes([ram[usize::from(addr)], ram[usize::from(addr.wrapping_add(1))]])
}

impl Dsp {
    pub fn new() -> Self {
        let mut regs = [0; 128];
        regs[FLG] = 0xE0;
        Self {
            regs,
            voices: Default::default(),
            counter: 0,
            noise: 0x4000,
            every_other: false,
            new_kon: 0,
            kon: 0,
            koff: 0,
            echo_offset: 0,
            echo_length: 0,
            echo_hist: [[0; 2]; 8],
            echo_hist_pos: 0,
        }
    }

    /// The register at `addr` ($00-$7F, repeated at $80-$FF).
    pub fn read(&self, addr: u8) -> u8 {
        self.regs[usize::from(addr & 0x7F)]
    }

    /// Write the register at `addr`; $80-$FF cannot be written.
    pub fn write(&mut self, addr: u8, value: u8) {
        let a = usize::from(addr);
        if a >= 0x80 {
            return;
        }
        match a {
            KON => self.new_kon = value,
            // Any write clears every voice's end flag.
            ENDX => {
                self.regs[ENDX] = 0;
                return;
            }
            _ => {}
        }
        self.regs[a] = value;
    }

    /// Whether the counter makes a step of `rate` in this sample.
    fn step(&self, rate: u8) -> bool {
        let r = usize::from(rate & 0x1F);
        (self.counter + OFFSETS[r]).is_multiple_of(RATES[r])
    }

    /// Make a stereo sample, with the S-SMP's RAM as it is.
    pub fn sample(&mut self, ram: &mut [u8; 0x1_0000]) -> [i16; 2] {
        self.every_other = !self.every_other;
        if self.every_other {
            self.new_kon &= !self.kon;
            self.kon = self.new_kon;
            self.koff = self.regs[KOFF];
        }
        self.counter = if self.counter == 0 { COUNTER_RANGE - 1 } else { self.counter - 1 };
        if self.step(self.regs[FLG] & 0x1F) {
            let feedback = (self.noise << 13) ^ (self.noise << 14);
            self.noise = (feedback & 0x4000) ^ (self.noise >> 1);
        }
        let mut main = [0i32; 2];
        let mut echo = [0i32; 2];
        let mut previous = 0;
        for x in 0..8 {
            let output = self.voice(x, ram, previous);
            previous = output;
            let base = x * 0x10;
            for ch in 0..2 {
                let amp = (output * i32::from(self.regs[base + VOLL + ch] as i8)) >> 7;
                main[ch] = clamp16(main[ch] + amp);
                if self.regs[EON] & 1 << x != 0 {
                    echo[ch] = clamp16(echo[ch] + amp);
                }
            }
        }
        let fir = self.echo_fir(ram);
        let mut out = [0i16; 2];
        for ch in 0..2 {
            let m = i32::from(((main[ch] * i32::from(self.regs[MVOLL + 0x10 * ch] as i8)) >> 7) as i16);
            let e = i32::from(((fir[ch] * i32::from(self.regs[EVOLL + 0x10 * ch] as i8)) >> 7) as i16);
            out[ch] = if self.regs[FLG] & 0x40 != 0 { 0 } else { clamp16(m + e) as i16 };
        }
        self.echo_write(ram, echo, fir);
        out
    }

    /// Voice `x`'s sample, `previous` the one before's (which pitch modulation takes).
    fn voice(&mut self, x: usize, ram: &mut [u8; 0x1_0000], previous: i32) -> i32 {
        let bit = 1u8 << x;
        let base = x * 0x10;
        let entry = (u16::from(self.regs[DIR]) << 8).wrapping_add(u16::from(self.regs[base + SRCN]) * 4);
        let (start, loop_addr) = (word(ram, entry), word(ram, entry.wrapping_add(2)));
        let mut pitch = i32::from(u16::from_le_bytes([self.regs[base + PITCHL], self.regs[base + PITCHH] & 0x3F]));
        if x > 0 && self.regs[PMON] & bit != 0 {
            pitch += ((previous >> 5) * pitch) >> 10;
        }
        let v = &mut self.voices[x];
        let mut header = ram[usize::from(v.brr_addr)];
        if v.kon_delay > 0 {
            if v.kon_delay == 5 {
                v.brr_addr = start;
                v.brr_offset = 1;
                v.buf_pos = 0;
                // The block's header is not read in this sample.
                header = 0;
            }
            v.env = 0;
            v.hidden_env = 0;
            v.interp_pos = 0;
            v.kon_delay -= 1;
            if v.kon_delay & 3 != 0 {
                v.interp_pos = 0x4000;
            }
            pitch = 0;
        }
        let sample = if self.regs[NON] & bit != 0 { i32::from((self.noise * 2) as i16) } else { interpolate(v) };
        let output = ((sample * v.env) >> 11) & !1;
        self.regs[base + ENVX] = (v.env >> 4) as u8;
        // A block that ends without looping, and a soft reset, silence the voice.
        if self.regs[FLG] & 0x80 != 0 || header & 3 == 1 {
            v.env_mode = EnvMode::Release;
            v.env = 0;
        }
        if self.every_other {
            if self.koff & bit != 0 {
                v.env_mode = EnvMode::Release;
            }
            if self.kon & bit != 0 {
                v.kon_delay = 5;
                v.env_mode = EnvMode::Attack;
            }
        }
        if v.kon_delay == 0 {
            let regs = [self.regs[base + ADSR1], self.regs[base + ADSR2], self.regs[base + GAIN]];
            let step = |rate: u8| {
                let r = usize::from(rate & 0x1F);
                (self.counter + OFFSETS[r]).is_multiple_of(RATES[r])
            };
            envelope(&mut self.voices[x], regs, step);
        }
        let v = &mut self.voices[x];
        let mut looped = false;
        if v.interp_pos >= 0x4000 {
            decode(v, ram, header);
            v.brr_offset += 2;
            if v.brr_offset >= 9 {
                v.brr_addr = v.brr_addr.wrapping_add(9);
                if header & 1 != 0 {
                    v.brr_addr = loop_addr;
                    looped = true;
                }
                v.brr_offset = 1;
            }
        }
        v.interp_pos = ((v.interp_pos & 0x3FFF) + pitch as u32).min(0x7FFF);
        self.regs[base + OUTX] = (output >> 8) as u8;
        let mut endx = self.regs[ENDX] | if looped { bit } else { 0 };
        if v.kon_delay == 5 {
            endx &= !bit;
        }
        self.regs[ENDX] = endx;
        output
    }

    /// The echo buffer's entry of this sample through the FIR filter: tap 0 on the oldest of
    /// the last 8 entries, tap 7 on this one.
    fn echo_fir(&mut self, ram: &[u8; 0x1_0000]) -> [i32; 2] {
        let addr = (u16::from(self.regs[ESA]) << 8).wrapping_add(self.echo_offset);
        self.echo_hist_pos = (self.echo_hist_pos + 1) & 7;
        self.echo_hist[self.echo_hist_pos] =
            [(word(ram, addr) as i16) >> 1, (word(ram, addr.wrapping_add(2)) as i16) >> 1];
        let mut out = [0; 2];
        for (ch, o) in out.iter_mut().enumerate() {
            let tap = |i: usize| {
                let s = i32::from(self.echo_hist[(self.echo_hist_pos + 1 + i) & 7][ch]);
                (s * i32::from(self.regs[FIR + 0x10 * i] as i8)) >> 6
            };
            let mut sum = (0..7).map(tap).sum::<i32>();
            sum = i32::from(sum as i16) + i32::from(tap(7) as i16);
            *o = clamp16(sum) & !1;
        }
        out
    }

    /// Write the echo voices and the filtered echo's feedback to the buffer (unless FLG bit
    /// 5 forbids it), and move to the next entry.
    fn echo_write(&mut self, ram: &mut [u8; 0x1_0000], echo: [i32; 2], fir: [i32; 2]) {
        let addr = (u16::from(self.regs[ESA]) << 8).wrapping_add(self.echo_offset);
        if self.regs[FLG] & 0x20 == 0 {
            for ch in 0..2 {
                let feedback = i32::from(((fir[ch] * i32::from(self.regs[EFB] as i8)) >> 7) as i16);
                let e = (clamp16(echo[ch] + feedback) & !1) as u16;
                let a = addr.wrapping_add(2 * ch as u16);
                ram[usize::from(a)] = e as u8;
                ram[usize::from(a.wrapping_add(1))] = (e >> 8) as u8;
            }
        }
        if self.echo_offset == 0 {
            self.echo_length = u16::from(self.regs[EDL] & 0x0F) * 0x800;
        }
        self.echo_offset = self.echo_offset.wrapping_add(4);
        if self.echo_offset >= self.echo_length {
            self.echo_offset = 0;
        }
    }
}

/// The voice's sample where it is between the four samples from there on: their sum weighted
/// by the Gaussian table.
fn interpolate(v: &Voice) -> i32 {
    let i = (v.interp_pos >> 4 & 0xFF) as usize;
    let at = (v.interp_pos >> 12) as usize + v.buf_pos;
    let s = |k: usize| i32::from(v.buf[at + k]);
    let g = |k: usize| i32::from(GAUSS[k]);
    let mut out = (g(255 - i) * s(0)) >> 11;
    out += (g(511 - i) * s(1)) >> 11;
    out += (g(256 + i) * s(2)) >> 11;
    out = i32::from(out as i16);
    out += (g(i) * s(3)) >> 11;
    clamp16(out) & !1
}

/// Decode the next four samples of the voice's BRR block, whose header is `header`.
fn decode(v: &mut Voice, ram: &[u8; 0x1_0000], header: u8) {
    let at = v.brr_addr.wrapping_add(v.brr_offset);
    let mut nibbles = u16::from_be_bytes([ram[usize::from(at)], ram[usize::from(at.wrapping_add(1))]]);
    let (shift, filter) = (header >> 4, header >> 2 & 3);
    let pos = v.buf_pos;
    v.buf_pos = if pos + 4 >= 12 { 0 } else { pos + 4 };
    for p in pos..pos + 4 {
        let mut s = i32::from(nibbles as i16 >> 12);
        nibbles <<= 4;
        s = (s << shift) >> 1;
        if shift >= 0xD {
            // Shifts past 12 give the nibble's sign alone.
            s = if s < 0 { -0x800 } else { 0 };
        }
        // The two before, from the copy that follows the buffer.
        let p1 = i32::from(v.buf[p + 12 - 1]);
        let p2 = i32::from(v.buf[p + 12 - 2]) >> 1;
        match filter {
            1 => {
                s += p1 >> 1;
                s += (-p1) >> 5;
            }
            2 => {
                s += p1;
                s -= p2;
                s += p2 >> 4;
                s += (p1 * -3) >> 6;
            }
            3 => {
                s += p1;
                s -= p2;
                s += (p1 * -13) >> 7;
                s += (p2 * 3) >> 4;
            }
            _ => {}
        }
        let s = (clamp16(s) * 2) as i16;
        v.buf[p] = s;
        v.buf[p + 12] = s;
    }
}

/// Run the voice's envelope a sample, by ADSR1, ADSR2 and GAIN; `step(rate)` tells whether
/// a rate makes its step in this sample.
fn envelope(v: &mut Voice, [adsr1, adsr2, gain]: [u8; 3], step: impl Fn(u8) -> bool) {
    let mut env = v.env;
    if v.env_mode == EnvMode::Release {
        v.env = (env - 8).max(0);
        return;
    }
    let rate;
    // The register whose bits 5-7 are the sustain level.
    let mut level_reg = adsr2;
    if adsr1 & 0x80 != 0 {
        if v.env_mode == EnvMode::Attack {
            rate = (adsr1 & 0x0F) * 2 + 1;
            env += if rate < 31 { 0x20 } else { 0x400 };
        } else {
            env -= 1;
            env -= env >> 8;
            rate = if v.env_mode == EnvMode::Decay { (adsr1 >> 3 & 0x0E) + 0x10 } else { adsr2 & 0x1F };
        }
    } else {
        level_reg = gain;
        if gain & 0x80 == 0 {
            // Direct: the level itself.
            env = i32::from(gain & 0x7F) * 0x10;
            rate = 31;
        } else {
            rate = gain & 0x1F;
            match gain >> 5 & 3 {
                0 => env -= 0x20,
                1 => {
                    env -= 1;
                    env -= env >> 8;
                }
                2 => env += 0x20,
                // Bent: slower from 0x600 up.
                _ => env += if (v.hidden_env as u32) < 0x600 { 0x20 } else { 0x08 },
            }
        }
    }
    if env >> 8 == i32::from(level_reg >> 5) && v.env_mode == EnvMode::Decay {
        v.env_mode = EnvMode::Sustain;
    }
    v.hidden_env = env;
    if !(0..=0x7FF).contains(&env) {
        env = if env < 0 { 0 } else { 0x7FF };
        if v.env_mode == EnvMode::Attack {
            v.env_mode = EnvMode::Decay;
        }
    }
    if step(rate) {
        v.env = env;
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
        assert_eq!(d.read(ENDX as u8), 0, "a write clears it");
        // Key off: down by 8 a sample.
        d.write(KOFF as u8, 0x01);
        let before = d.voices[0].env;
        d.sample(&mut ram);
        d.sample(&mut ram);
        assert!(d.voices[0].env < before && d.voices[0].env >= before - 16);
    }

    #[test]
    fn an_end_without_loop_silences_the_voice() {
        let mut ram = ram();
        ram[0x1000] = 0xC1;
        ram[0x1001..0x1009].fill(0x11);
        let mut d = dsp(0x8F, 0xE0);
        d.write(KON as u8, 0x01);
        for _ in 0..40 {
            d.sample(&mut ram);
        }
        assert_eq!((d.voices[0].env, d.voices[0].env_mode), (0, EnvMode::Release));
    }

    #[test]
    fn echo_writes_the_voices_into_its_buffer() {
        let mut ram = ram();
        for block in [0x1000, 0x1009] {
            ram[block] = 0xC3;
            ram[block + 1..block + 9].fill(0x11);
        }
        let mut d = dsp(0x8F, 0xE0);
        // Voice 0 to the echo at $8000, one entry of 4 bytes, echo writes on.
        for (reg, v) in [(EON, 0x01), (ESA, 0x80), (EDL, 0x00), (FLG, 0x00)] {
            d.write(reg as u8, v);
        }
        d.write(KON as u8, 0x01);
        for _ in 0..40 {
            d.sample(&mut ram);
        }
        let left = i16::from_le_bytes([ram[0x8000], ram[0x8001]]);
        assert!((0x0F00..0x1000).contains(&left), "{left:#X}");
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
