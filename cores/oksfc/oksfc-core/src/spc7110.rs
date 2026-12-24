//! The SPC7110 and the RTC-4513 of its board.
//!
//! The SPC7110 sits between the S-CPU and the data ROM: it unpacks data from it through a port
//! ([`Decompressor`]), reads it through another with a pointer that steps by itself
//! ([`DataPort`]), multiplies and divides ([`MulDiv`]), and maps 1 MiB windows of the data ROM
//! at banks $D0-$FF (see [`crate::cart::spc7110_rom_offset`]). The board of one game adds a
//! real-time clock ([`Rtc4513`]).
//!
//! Reference: fullsnes, "SNES Cart SPC7110" and the chapters after it. Much of it is reported
//! rather than known. Where it is silent or wrong, the comment at the code says what decided:
//! mostly the check program that all three games carry ("SPC7110 CHECK PROGRAM", run on first
//! power-up), whose addresses below are those of Far East of Eden Zero.

use std::hint::select_unpredictable;

use serde::{Deserialize, Serialize};

/// The program ROM before the data ROM in the image ("ROM-Image Format").
pub const PROGRAM_ROM: usize = 0x10_0000;

/// "EvolutionProb": how likely each state of a context takes its less probable symbol.
const EVOLUTION_PROB: [u8; 53] = [
    90, 37, 17, 8, 3, 1, 90, 63, 44, 32, 23, 17, 12, 9, 7, 5, 4, 3, 2, 90, 72, 58, 46, 38, 31, 25, 21, 17, 14, 11, 9,
    8, 7, 5, 4, 4, 3, 2, 2, 88, 77, 67, 59, 52, 46, 41, 37, 86, 79, 71, 65, 60, 55,
];
/// "EvolutionNextLps": the state after the less probable symbol.
const EVOLUTION_NEXT_LPS: [u8; 53] = [
    1, 6, 8, 10, 12, 15, 7, 19, 21, 22, 23, 25, 26, 28, 29, 31, 32, 34, 35, 20, 39, 40, 42, 44, 45, 46, 25, 26, 26, 27,
    28, 29, 30, 31, 33, 33, 34, 35, 36, 39, 47, 48, 49, 50, 51, 44, 45, 47, 47, 48, 49, 50, 51,
];
/// "EvolutionNextMps": the state after the more probable symbol.
const EVOLUTION_NEXT_MPS: [u8; 53] = [
    1, 2, 3, 4, 5, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 5, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
    32, 33, 34, 35, 36, 37, 38, 5, 40, 41, 42, 43, 44, 45, 46, 24, 48, 49, 50, 51, 52, 43,
];
/// "Mode2ContextTable"; entries 0-2 are not used.
const MODE2_CONTEXT: [u8; 15] = [0, 0, 0, 15, 17, 19, 21, 23, 25, 25, 25, 25, 25, 27, 29];

/// The byte at `offset` of the data ROM, which repeats over the 24-bit space of its pointers.
fn data_byte(data: &[u8], offset: u32) -> u8 {
    if data.is_empty() { 0 } else { data[offset as usize % data.len()] }
}

/// How likely a context takes its less probable symbol, in the highest byte, and its state: the
/// index in the tables above, times 2, plus whether its symbols are inverted.
const fn context(index: u8, invert: u8) -> u64 {
    (EVOLUTION_PROB[index as usize] as u64) << 56 | (index << 1 | invert) as u64
}

/// A context after a bit, by its state times 4, plus 2 for the more probable symbol, plus 1 when
/// the interval stays wide enough for the context to stay as it is.
static NEXT_CONTEXT: [u64; 512] = {
    let mut next = [0; 512];
    let mut state = 0;
    while state < 2 * EVOLUTION_PROB.len() {
        let (i, invert) = (state / 2, (state % 2) as u8);
        next[state * 4] = context(EVOLUTION_NEXT_LPS[i], invert ^ (EVOLUTION_PROB[i] > 80) as u8);
        next[state * 4 + 2] = context(EVOLUTION_NEXT_MPS[i], invert);
        next[state * 4 + 3] = context(i as u8, invert);
        state += 1;
    }
    next
};

/// Which of a pixel's neighbours are alike: a == b, b == c and a == c, in bits 0 to 2.
#[inline(always)]
fn alike(a: u32, b: u32, c: u32) -> usize {
    usize::from(a == b) | usize::from(b == c) << 1 | usize::from(a == c) << 2
}

/// The context of a pixel from its neighbours ("get_con"), by [`alike`]: 0 when all are alike,
/// 4 when none are.
const CON: [u8; 8] = [4, 1, 2, 0, 3, 0, 0, 0];

/// Mode 2: the context of a pixel's third bit, and that of its fourth when the third is 0 (the
/// next one when it is 1), by [`alike`] plus the two bits before them times 8.
static MODE2_CONTEXTS: [[u8; 2]; 32] = {
    let mut contexts = [[0; 2]; 32];
    let mut i = 0;
    while i < 32 {
        let decoded = i as u8 >> 3;
        let con = if decoded >= 2 { decoded + 11 } else { CON[i & 7] + 3 + decoded * 5 };
        contexts[i] = [con, MODE2_CONTEXT[con as usize]];
        i += 1;
    }
    contexts
};

/// Swap the bits of `v` that `low` names with those `by` higher.
#[inline(always)]
fn swap_bits(v: u32, by: u32, low: u32) -> u32 {
    let differ = (v ^ v >> by) & low;
    v ^ differ ^ differ << by
}

/// Bits 0 and 1 of each of the 8 pixels of 2 bits in the low half of `out`, in a byte each,
/// the first pixel in the highest bits.
#[inline(always)]
fn planes2(out: u32) -> [u8; 2] {
    // A bit's number goes from 2 * pixel + plane to 8 * plane + pixel: each line swaps two of
    // its 4 bits.
    let v = swap_bits(out & 0xFFFF, 1, 0x2222);
    let v = swap_bits(v, 2, 0x0C0C);
    let v = swap_bits(v, 4, 0x00F0);
    [v as u8, (v >> 8) as u8]
}

/// Bits 0 to 3 of each of the 8 pixels of 4 bits in `out`, in a byte each, the first pixel in
/// the highest bits.
#[inline(always)]
fn planes4(out: u32) -> [u8; 4] {
    // As in `planes2`, with 5 bits: from 4 * pixel + plane.
    let v = swap_bits(out, 3, 0x0A0A_0A0A);
    let v = swap_bits(v, 6, 0x00CC_00CC);
    let v = swap_bits(v, 12, 0x0000_F0F0);
    let v = swap_bits(v, 8, 0x0000_FF00);
    v.to_le_bytes()
}

/// The nibbles of a number, each 1.
const NIBBLES: u64 = 0x1111_1111_1111_1111;

/// The nibbles of `order`, a list of nibbles from the lowest, up to the one that is `value`.
#[inline(always)]
fn through(order: u64, value: u32) -> u64 {
    let x = order ^ (u64::from(value) * NIBBLES);
    // The highest bit of the nibble that is `value`: the lowest set, as no nibble below it is
    // 0 and borrows.
    let found = x.wrapping_sub(NIBBLES) & !x & NIBBLES << 3;
    found ^ found.wrapping_sub(1)
}

/// Bring `value` to the front of `order`, a list of nibbles from the lowest, the others keeping
/// their order ("do_pixel_order": `m=0, x=value, repeat, exchange(x, order[m]), m=m+1, until
/// x=value`).
#[inline(always)]
fn to_front(order: u64, value: u32) -> u64 {
    let through = through(order, value);
    order & !through | (order << 4 | u64::from(value)) & through
}

/// Bring `value` in `order` right behind `first`, the one in front, unless it is that.
#[inline(always)]
fn to_second(order: u64, value: u32, first: u32) -> u64 {
    let through = through(order, value) & !0xF;
    order & !through | ((order ^ u64::from(first ^ value)) << 4) & through
}

/// "do_pixel_order": the pixel that `decoded` stands for, given its neighbours: `a` to the left,
/// `b` above and `c` left of that, which becomes `b` for the next pixel. In mode 1 the values
/// above 3 stay behind the others in `order`.
#[inline(always)]
fn pixel(order: &mut u64, a: u32, b: u32, c: &mut u32, decoded: usize) -> u32 {
    *order = to_front(*order, a);
    let real = to_second(to_second(*order, *c, a), b, a);
    *c = b;
    (real >> (4 * decoded)) as u32 & 0xF
}

/// The arithmetic decoder while it decodes a group of pixels. Compressed data is close to
/// random, and so is any branch on a decoded bit: there is none.
struct Bits<'a> {
    /// The value compared with the interval in the highest byte, and the data after it.
    val: u64,
    /// The bits of `val` after its highest byte that hold data.
    ahead: u32,
    /// The width of the interval, in the highest byte: 128 to 255 between bits, and 0 for the
    /// 256 that a stream starts with.
    range: u64,
    src: u32,
    data: &'a [u8],
    contexts: &'a mut [u64; 32],
}

impl Bits<'_> {
    /// Have 28 bits ahead, all that four bits of output can take at 7 each.
    #[inline(always)]
    fn refill(&mut self) {
        if self.ahead < 28 {
            let at = self.src as usize;
            let next = match self.data.get(at..at + 8) {
                Some(bytes) => u64::from_be_bytes(bytes.try_into().expect("8 bytes")),
                None => self.next_wrapping(),
            };
            // The bits beyond the whole bytes counted here come again next time, alike.
            self.val |= next >> (8 + self.ahead);
            let bytes = (56 - self.ahead) / 8;
            self.ahead += bytes * 8;
            self.src = self.src.wrapping_add(bytes);
        }
    }

    #[cold]
    fn next_wrapping(&self) -> u64 {
        (0..8).fold(0, |v, i| v << 8 | u64::from(data_byte(self.data, self.src.wrapping_add(i))))
    }

    /// "decompression_core": one more bit after those of `decoded`, in context `con`.
    #[inline(always)]
    fn bit(&mut self, con: usize, decoded: usize) -> usize {
        let context = &mut self.contexts[con & 31];
        let (prob, state) = (*context >> 56 << 56, (*context & 0x7F) as usize);
        // The chapter's pseudocode subtracts top-1 for the less probable symbol; its own worked
        // examples ("SNES Cart SPC7110 Notes") only decompress with top+1, which is `rest`, the
        // start of the upper interval.
        let rest = self.range.wrapping_sub(prob);
        let (upper, mps) = self.val.overflowing_sub(rest);
        let range = select_unpredictable(mps, rest, prob);
        self.val = select_unpredictable(mps, self.val, upper);
        let shift = range.leading_zeros();
        *context = NEXT_CONTEXT[(state << 1 | usize::from(mps)) << 1 | (range >> 63) as usize];
        self.range = range.wrapping_shl(shift);
        self.val = self.val.wrapping_shl(shift);
        self.ahead -= shift;
        decoded << 1 | (state & 1 ^ usize::from(!mps))
    }
}

/// The decompression unit ("SNES Cart SPC7110 Decompression Algorithm"): an endless stream of
/// bytes from compressed data in the data ROM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "DecompressorState", into = "DecompressorState")]
pub struct Decompressor {
    mode: u8,
    /// The next byte of compressed data, in the data ROM.
    src: u32,
    buf_index: u32,
    out: u32,
    c: u8,
    top: u8,
    val: u16,
    in_count: u8,
    /// The 16 pixel values, the first in the lowest nibble.
    order: u64,
    /// See [`context`].
    contexts: [u64; 32],
    /// Modes 1 and 2: the second plane of the last group of pixels.
    plane1: u8,
    /// Mode 2: planes 2 and 3 of the tile's 8 rows, which come after its planes 0 and 1.
    buffer: [u8; 16],
}

/// A [`Decompressor`] as save states keep it.
#[derive(Clone, Serialize, Deserialize)]
struct DecompressorState {
    mode: u8,
    src: u32,
    buf_index: u32,
    out: u32,
    c: u8,
    top: u8,
    val: u16,
    in_count: u8,
    order: [u8; 16],
    context_index: [u8; 32],
    context_invert: [u8; 32],
    plane1: u8,
    buffer: [u8; 16],
}

impl From<Decompressor> for DecompressorState {
    fn from(d: Decompressor) -> Self {
        let Decompressor { mode, src, buf_index, out, c, top, val, in_count, order, contexts, plane1, buffer } = d;
        Self {
            mode,
            src,
            buf_index,
            out,
            c,
            top,
            val,
            in_count,
            order: std::array::from_fn(|i| (order >> (4 * i)) as u8 & 0xF),
            context_index: contexts.map(|context| context as u8 >> 1),
            context_invert: contexts.map(|context| context as u8 & 1),
            plane1,
            buffer,
        }
    }
}

impl TryFrom<DecompressorState> for Decompressor {
    type Error = &'static str;

    fn try_from(s: DecompressorState) -> Result<Self, Self::Error> {
        let DecompressorState { mode, src, buf_index, out, c, top, val, in_count, plane1, buffer, .. } = s;
        let contexts = s.context_index.iter().all(|&i| usize::from(i) < EVOLUTION_PROB.len())
            && s.context_invert.iter().all(|&invert| invert < 2);
        if top < 127 || in_count > 7 || !contexts || s.order.iter().any(|&value| value > 0xF) {
            return Err("no state of the SPC7110's decompressor");
        }
        Ok(Self {
            mode,
            src,
            buf_index,
            out,
            c,
            top,
            val,
            in_count,
            order: s.order.iter().rev().fold(0, |order, &value| order << 4 | u64::from(value)),
            contexts: std::array::from_fn(|i| context(s.context_index[i], s.context_invert[i])),
            plane1,
            buffer,
        })
    }
}

impl Default for Decompressor {
    fn default() -> Self {
        Self {
            mode: 0,
            src: 0,
            buf_index: 0,
            out: 0,
            c: 0,
            top: 255,
            val: 0,
            in_count: 0,
            order: 0xFEDC_BA98_7654_3210,
            contexts: [context(0, 0); 32],
            plane1: 0,
            buffer: [0; 16],
        }
    }
}

impl Decompressor {
    /// "initialize": start on the compressed data at `src` of the data ROM. The directory's
    /// modes are 0 to 2; no game has another, which is taken as 2.
    pub fn start(&mut self, mode: u8, src: u32, data: &[u8]) {
        *self = Self { mode: mode.min(2), src: src.wrapping_add(1), ..Self::default() };
        self.val = u16::from(data_byte(data, src)) << 8;
    }

    /// Have `decode` decode a group of pixels, given `out`, `c` and `order` as well.
    #[inline(always)]
    fn group(&mut self, data: &[u8], decode: impl FnOnce(&mut Bits, &mut u32, &mut u32, &mut u64)) {
        let mut bits = Bits {
            val: u64::from(self.val) << 48,
            ahead: u32::from(self.in_count),
            range: (u64::from(self.top) + 1) << 56,
            src: self.src,
            data,
            contexts: &mut self.contexts,
        };
        // In variables of their own, which the compiler keeps in registers.
        let (mut out, mut c, mut order) = (self.out, u32::from(self.c), self.order);
        decode(&mut bits, &mut out, &mut c, &mut order);
        let Bits { val, ahead, range, src, .. } = bits;
        // The whole bytes ahead have not been fetched yet, as the chip's registers count it.
        self.in_count = (ahead % 8) as u8;
        self.src = src.wrapping_sub(ahead / 8);
        self.val = (val >> 48) as u16 & !(0xFF >> self.in_count);
        self.top = ((range >> 56) as u8).wrapping_sub(1);
        (self.out, self.c, self.order) = (out, c as u8, order);
    }

    fn mode0(&mut self, data: &[u8]) -> u8 {
        self.group(data, |bits, out, _, _| {
            for base in [0, 15] {
                bits.refill();
                let mut decoded = bits.bit(base, 0);
                for add in [1, 3, 7] {
                    decoded = bits.bit(base + add + decoded, decoded);
                }
                *out = (*out << 4) ^ ((*out >> 12 ^ decoded as u32) & 0xF);
            }
        });
        self.out as u8
    }

    fn mode1(&mut self, data: &[u8]) -> u8 {
        if self.buf_index & 1 != 0 {
            return self.plane1;
        }
        self.group(data, |bits, out, c, order| {
            for _ in 0..8 {
                bits.refill();
                let (a, b) = (*out >> 2 & 3, *out >> 14 & 3);
                let con = usize::from(CON[alike(a, b, *c)]);
                let decoded = bits.bit(con, 0);
                let decoded = bits.bit(con * 2 + 5 + decoded, decoded);
                *out = *out << 2 | pixel(order, a, b, c, decoded);
            }
        });
        let planes = planes2(self.out);
        self.plane1 = planes[0];
        planes[1]
    }

    fn mode2(&mut self, data: &[u8]) -> u8 {
        let i = self.buf_index;
        if i & 0x10 != 0 {
            return self.buffer[i as usize & 0x0F];
        }
        if i & 1 != 0 {
            return self.plane1;
        }
        self.group(data, |bits, out, c, order| {
            for _ in 0..8 {
                bits.refill();
                let (a, b) = (*out & 0xF, *out >> 28);
                let first = bits.bit(0, 0);
                let decoded = bits.bit(first + 1, first);
                let [third, fourth] = MODE2_CONTEXTS[alike(a, b, *c) | decoded << 3];
                let decoded = bits.bit(third.into(), decoded);
                let decoded = bits.bit(usize::from(fourth) + (decoded & 1), decoded);
                *out = *out << 4 | pixel(order, a, b, c, decoded);
            }
        });
        let planes = planes4(self.out);
        self.buffer[i as usize & 0x0F] = planes[1];
        self.buffer[(i as usize + 1) & 0x0F] = planes[0];
        self.plane1 = planes[2];
        planes[3]
    }

    /// The next byte of the stream.
    pub fn next_byte(&mut self, data: &[u8]) -> u8 {
        let v = match self.mode {
            0 => self.mode0(data),
            1 => self.mode1(data),
            _ => self.mode2(data),
        };
        self.buf_index = self.buf_index.wrapping_add(1);
        v
    }
}

/// The data port ("SNES Cart SPC7110 Direct Data ROM Access"): a 24-bit pointer into the data
/// ROM with a 16-bit offset and step, read through $4810 and $481A.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataPort {
    pub base: u32,
    pub offset: u16,
    pub step: u16,
    /// $4818. It takes effect as it is written. fullsnes reports that it does only after
    /// $4814 and $4815 have been written, but Super Power League 4 clears it and reads $4810
    /// without writing them (C0:E3BF), and its picture comes out right only this way.
    pub mode: u8,
    /// Which of $4814 (bit 0) and $4815 (bit 1) have been written since the last pair.
    offset_writes: u8,
    /// Reads return data. The port starts out inactive: the check program wants $4810 and
    /// $481A to read 0 at power-on ("REG INIT", CF:E5C1-E5D1, list at CF:F1B9). fullsnes reports
    /// that a non-zero write to $4813 activates it, and "another way"; "D-PORT ACC"
    /// (CF:E9F2-EA10) reads data after writing $4813 only with 0, then $4814 and $4815, so
    /// writing that pair is the other way.
    active: bool,
}

impl DataPort {
    /// The offset as $4818 bit 3 extends it to 24 bits.
    fn offset24(&self) -> u32 {
        if self.mode & 8 != 0 { i32::from(self.offset as i16) as u32 } else { u32::from(self.offset) }
    }

    /// The step of a read of $4810: 1, or with $4818 bit 0 the step register, as bit 2
    /// extends it.
    fn step24(&self) -> u32 {
        match (self.mode & 1 != 0, self.mode & 4 != 0) {
            (false, _) => 1,
            (true, false) => u32::from(self.step),
            (true, true) => i32::from(self.step as i16) as u32,
        }
    }

    /// $4810: the byte at the pointer, or with $4818 bit 1 at the pointer plus the offset; then
    /// the step goes to the pointer, or with bit 4 to the offset.
    fn read(&mut self, data: &[u8]) -> u8 {
        if !self.active {
            return 0;
        }
        let at = if self.mode & 2 != 0 { self.base.wrapping_add(self.offset24()) } else { self.base };
        let v = data_byte(data, at & 0xFF_FFFF);
        let step = self.step24();
        if self.mode & 0x10 != 0 {
            self.offset = self.offset.wrapping_add(step as u16);
        } else {
            self.base = self.base.wrapping_add(step) & 0xFF_FFFF;
        }
        v
    }

    /// $481A: the byte at the pointer plus the offset; special action 3 then adds the offset
    /// to the pointer.
    fn read_offset(&mut self, data: &[u8]) -> u8 {
        if !self.active {
            return 0;
        }
        let v = data_byte(data, self.base.wrapping_add(self.offset24()) & 0xFF_FFFF);
        if self.mode >> 5 & 3 == 3 {
            self.base = self.base.wrapping_add(self.offset24()) & 0xFF_FFFF;
        }
        v
    }

    /// A write to $4814 (`which` 1) or $4815 (2). Once both have been written, in either
    /// order, the port is active and special actions 1 and 2 add the offset to the pointer, 8
    /// bits of it or 16, once: "D-PORT B+O+S" expects a single addition of the whole offset
    /// with its bytes written in either order (CF:EB5F-EB72, CF:EC1B-EC34).
    fn offset_written(&mut self, which: u8) {
        self.offset_writes |= which;
        if self.offset_writes != 3 {
            return;
        }
        self.offset_writes = 0;
        self.active = true;
        match self.mode >> 5 & 3 {
            1 => {
                let low = self.offset as u8;
                let add = if self.mode & 8 != 0 { i32::from(low as i8) as u32 } else { u32::from(low) };
                self.base = self.base.wrapping_add(add) & 0xFF_FFFF;
            }
            2 => self.base = self.base.wrapping_add(self.offset24()) & 0xFF_FFFF,
            _ => {}
        }
    }
}

/// The multiply/divide unit ("SNES Cart SPC7110 Multiply/Divide Unit"). Its time is unknown;
/// it answers at once, as Far East of Eden Zero reads a product one NOP after starting it
/// (C0:29EA-29EE) and only the check program polls $482F.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MulDiv {
    /// $4820-$4823.
    pub dividend: u32,
    /// $4824-$4825.
    pub multiplier: u16,
    /// $4826-$4827.
    pub divisor: u16,
    /// $4828-$482B.
    pub result: u32,
    /// $482C-$482D.
    pub remainder: u16,
    /// $482E: bit 0 chooses signed operands, as reported; Far East of Eden Zero sets it for
    /// operands that it has sign-extended (C0:2A1A-2A2C). fullsnes wonders whether a write also
    /// clears the other registers; no recorded play depends on it, and it is taken not to.
    pub control: u8,
}

impl MulDiv {
    fn multiply(&mut self) {
        let a = self.dividend as u16;
        self.result = if self.control & 1 != 0 {
            (i32::from(a as i16) * i32::from(self.multiplier as i16)) as u32
        } else {
            u32::from(a) * u32::from(self.multiplier)
        };
    }

    fn divide(&mut self) {
        if self.divisor == 0 {
            // "(un)signed div0 returns --> result=00000000h, remainder=dividend AND FFFFh".
            self.result = 0;
            self.remainder = self.dividend as u16;
        } else if self.control & 1 != 0 {
            let (n, d) = (i64::from(self.dividend as i32), i64::from(self.divisor as i16));
            self.result = (n / d) as u32;
            self.remainder = (n % d) as u16;
        } else {
            self.result = self.dividend / u32::from(self.divisor);
            self.remainder = (self.dividend % u32::from(self.divisor)) as u16;
        }
    }
}

/// Ticks of the RTC-4513's 32.768 kHz crystal in a second.
pub const RTC_HZ: u64 = 32_768;
/// Ticks in half of the 1/64 s of its fastest interrupt: the 7.8 ms that a pulse lasts.
const RTC_HALF_PERIOD: u32 = 256;
/// Seconds in a day.
const DAY_SECONDS: u64 = 86_400;

/// Registers whose bit 3 is the WRAP flag ("Epson RTC-4513 Register Table").
const WRAP_REGS: [usize; 5] = [3, 5, 7, 9, 0xC];
/// The bits that a register stores: all four but WRAP.
const REG_MASKS: [u8; 16] = [15, 15, 15, 7, 15, 7, 15, 7, 15, 7, 15, 15, 7, 15, 15, 15];

/// How far a serial access has got since CE went high.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum RtcStep {
    #[default]
    Command,
    /// The index comes next, for the write command or else the read command.
    Index {
        write: bool,
    },
    Read,
    Write,
    /// A command that the chip does not know: it waits for CE to go low.
    Ignore,
}

/// The Epson RTC-4513 ("SNES Cart SPC7110 with RTC-4513 Real Time Clock"). It counts on its own
/// crystal, which here is a count of ticks that the emulated master clock gives
/// ([`crate::clock::Timing::rtc_ticks`]), and catches up when it is accessed. The cartridge's
/// battery keeps it counting with the console off: a battery file brings the time since it was
/// written ([`Rtc4513::elapse`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rtc4513 {
    /// The 16 registers, without the WRAP flag, which `wrap` holds.
    regs: [u8; 16],
    /// CE ($4840 bit 0).
    selected: bool,
    step: RtcStep,
    index: u8,
    /// Time changed during this access.
    wrap: bool,
    /// The tick of the crystal that it has counted up to.
    seen: u64,
    /// Ticks into the current second.
    fraction: u32,
    /// A second went by while HOLD was set, to be counted as HOLD clears.
    held: bool,
}

impl Default for Rtc4513 {
    /// With no battery file: the LOST flag set and all else 0.
    fn default() -> Self {
        let mut regs = [0; 16];
        regs[1] = 8;
        Self { regs, selected: false, step: RtcStep::Command, index: 0, wrap: false, seen: 0, fraction: 0, held: false }
    }
}

/// A BCD number plus one, going to `first` after `last`; whether it did.
pub(crate) fn bcd_step(value: u8, first: u8, last: u8) -> (u8, bool) {
    if value >= last {
        return (first, true);
    }
    let next = if value & 0xF >= 9 { (value & 0xF0) + 0x10 } else { value + 1 };
    (next, false)
}

impl Rtc4513 {
    /// The BCD number in registers `low` and `low + 1`, of the latter's bits `mask`.
    fn pair(&self, low: usize, mask: u8) -> u8 {
        self.regs[low] & 0xF | (self.regs[low + 1] & mask) << 4
    }

    fn set_pair(&mut self, low: usize, mask: u8, value: u8) {
        self.regs[low] = value & 0xF;
        self.regs[low + 1] = self.regs[low + 1] & !mask | value >> 4 & mask;
    }

    /// The clock counts: neither STOP nor RESET (register F, bits 1 and 0) is set. The
    /// documentation's table says of STOP both "Stop clock while set" and "0=Stop, 1=Normal";
    /// Far East of Eden Zero starts the clock by writing F=4 after setting the time under F=7
    /// (C0:2E76-2E93), and its check program sees it count after that (CF:E526-E52A, CF:E534),
    /// so set means stopped.
    fn running(&self) -> bool {
        self.regs[0xF] & 3 == 0
    }

    /// CAL/HW: the day, month and year count.
    fn calendar(&self) -> bool {
        self.regs[0xD] & 2 != 0
    }

    /// Days of BCD `month` in BCD `year`, as a BCD number. The documentation does not give the
    /// chip's leap years; with two digits of the year they are taken to be every fourth.
    fn month_days(month: u8, year: u8) -> u8 {
        match month {
            0x02 => {
                let y = (year >> 4) * 10 + (year & 0xF);
                if y.is_multiple_of(4) { 0x29 } else { 0x28 }
            }
            0x04 | 0x06 | 0x09 | 0x11 => 0x30,
            _ => 0x31,
        }
    }

    /// An interrupt of rate `rate` (register E, bits 3-2) comes due, unless MASK is set.
    fn interrupt(&mut self, rate: u8) {
        let e = self.regs[0xE];
        if e >> 2 == rate && e & 1 == 0 {
            self.regs[0xD] |= 4;
        }
    }

    /// One second more.
    fn second(&mut self) {
        if self.selected {
            self.wrap = true;
        }
        self.interrupt(1);
        let (sec, carry) = bcd_step(self.pair(0, 7), 0, 0x59);
        self.set_pair(0, 7, sec);
        if carry {
            self.minute();
        }
    }

    fn minute(&mut self) {
        self.interrupt(2);
        let (min, carry) = bcd_step(self.pair(2, 7), 0, 0x59);
        self.set_pair(2, 7, min);
        if carry {
            self.hour();
        }
    }

    fn hour(&mut self) {
        self.interrupt(3);
        let hour = self.pair(4, 3);
        let next_day = if self.regs[0xF] & 4 != 0 {
            let (h, carry) = bcd_step(hour, 0, 0x23);
            self.set_pair(4, 3, h);
            carry
        } else {
            // 12-hour mode: 12, 1, ... 11, with PM (register 5, bit 2) changing as 11 goes to
            // 12, and the day after 11 PM.
            let (h, _) = bcd_step(hour, 1, 0x12);
            self.set_pair(4, 3, h);
            let turned = h == 0x12;
            let was_pm = self.regs[5] & 4 != 0;
            if turned {
                self.regs[5] ^= 4;
            }
            turned && was_pm
        };
        if next_day && self.calendar() {
            self.day();
        }
    }

    fn day(&mut self) {
        let (weekday, _) = bcd_step(self.regs[0xC] & 7, 0, 6);
        self.regs[0xC] = weekday;
        let (month, year) = (self.pair(8, 1), self.pair(0xA, 0xF));
        let (day, carry) = bcd_step(self.pair(6, 3), 1, Self::month_days(month, year));
        self.set_pair(6, 3, day);
        if carry {
            let (month, carry) = bcd_step(month, 1, 0x12);
            self.set_pair(8, 1, month);
            if carry {
                let (year, _) = bcd_step(year, 0, 0x99);
                self.set_pair(0xA, 0xF, year);
            }
        }
    }

    /// Count the crystal's ticks up to tick `now`.
    pub fn catch_up(&mut self, now: u64) {
        let mut left = now.saturating_sub(self.seen);
        self.seen = now;
        if !self.running() {
            return;
        }
        while left > 0 {
            let step = u64::from(RTC_HALF_PERIOD - self.fraction % RTC_HALF_PERIOD).min(left);
            left -= step;
            self.fraction += step as u32;
            if !self.fraction.is_multiple_of(RTC_HALF_PERIOD) {
                continue;
            }
            if !self.fraction.is_multiple_of(2 * RTC_HALF_PERIOD) {
                // A pulse of the interrupt (DUTY 0) ends after 7.8 ms.
                if self.regs[0xE] & 2 == 0 {
                    self.regs[0xD] &= !4;
                }
                continue;
            }
            self.interrupt(0);
            if u64::from(self.fraction) == RTC_HZ {
                self.fraction = 0;
                if self.regs[0xD] & 1 != 0 {
                    self.held = true;
                } else {
                    self.second();
                }
            }
        }
    }

    /// The 16 registers as a battery file keeps them, the time counted up to tick `now`.
    pub fn battery(&self, now: u64) -> [u8; 16] {
        let mut clock = self.clone();
        clock.catch_up(now);
        clock.regs
    }

    /// Take the registers from a battery file, the crystal being at tick `now`.
    pub fn load_battery(&mut self, regs: &[u8; 16], now: u64) {
        for ((r, v), mask) in self.regs.iter_mut().zip(regs).zip(REG_MASKS) {
            *r = v & mask;
        }
        if self.regs[0xE] & 1 != 0 {
            self.regs[0xD] &= !4;
        }
        // CE is low: TEST and RESET, "auto-cleared when CE=LOW", cannot be set.
        self.regs[0xF] &= !9;
        self.seen = now;
    }

    /// Count `seconds` that went by with the console off, the crystal running on the battery
    /// (a battery file written that long ago). Nobody reads the chip meanwhile: a periodic
    /// interrupt that came due leaves its flag set under DUTY 1, and under DUTY 0 the pulse is
    /// over. Whole days go by a day at a time.
    pub fn elapse(&mut self, seconds: u64) {
        if seconds == 0 || !self.running() {
            return;
        }
        if self.regs[0xD] & 1 != 0 {
            // HOLD: the second waits for it to clear.
            self.held = true;
            return;
        }
        let (days, rest) = (seconds / DAY_SECONDS, seconds % DAY_SECONDS);
        for _ in 0..rest {
            self.second();
        }
        if days > 0 {
            // A day brings every rate's interrupt.
            for rate in 1..=3 {
                self.interrupt(rate);
            }
            if self.calendar() {
                for _ in 0..days {
                    self.day();
                }
            }
        }
        self.interrupt(0);
        if self.regs[0xE] & 2 == 0 {
            self.regs[0xD] &= !4;
        }
    }

    /// The same clock in a console that has just been switched on again, whose master clock
    /// starts over: it has counted up to tick `now` of the old one.
    pub fn after_power_cycle(&self, now: u64) -> Self {
        let mut clock = self.clone();
        clock.catch_up(now);
        clock.deselect();
        clock.seen = 0;
        clock
    }

    fn deselect(&mut self) {
        self.selected = false;
        self.step = RtcStep::Command;
        self.wrap = false;
        // TEST and RESET are "auto-cleared when CE=LOW".
        self.regs[0xF] &= !9;
    }

    /// $4840 bit 0: CE.
    pub fn select(&mut self, on: bool, now: u64) {
        self.catch_up(now);
        if on && !self.selected {
            self.selected = true;
            self.step = RtcStep::Command;
        } else if !on && self.selected {
            self.deselect();
        }
    }

    /// $4841 read: the register at the index, which then goes up, wrapping from $F to 0.
    pub fn read(&mut self, now: u64) -> u8 {
        self.catch_up(now);
        if self.step != RtcStep::Read {
            return 0;
        }
        let i = usize::from(self.index);
        self.index = (self.index + 1) & 0xF;
        let wrap = if WRAP_REGS.contains(&i) && self.wrap { 8 } else { 0 };
        let v = self.regs[i] | wrap;
        // DUTY 1: the flag stays until it is read.
        if i == 0xD && self.regs[0xE] & 2 != 0 {
            self.regs[0xD] &= !4;
        }
        v
    }

    /// $4841 write: the command, then the index, then data.
    pub fn write(&mut self, v: u8, now: u64) {
        self.catch_up(now);
        let v = v & 0xF;
        match self.step {
            RtcStep::Command => {
                self.step = match v {
                    0x3 => RtcStep::Index { write: true },
                    0xC => RtcStep::Index { write: false },
                    _ => RtcStep::Ignore,
                };
            }
            RtcStep::Index { write } => {
                self.index = v;
                self.step = if write { RtcStep::Write } else { RtcStep::Read };
            }
            RtcStep::Write => {
                let i = usize::from(self.index);
                self.index = (self.index + 1) & 0xF;
                self.store(i, v);
            }
            RtcStep::Read | RtcStep::Ignore => {}
        }
    }

    /// A register written.
    fn store(&mut self, i: usize, v: u8) {
        match i {
            0xD => {
                let hold_cleared = self.regs[0xD] & 1 != 0 && v & 1 == 0;
                // IRQ-F is read-only, and 30ADJ acts rather than being kept.
                self.regs[0xD] = self.regs[0xD] & 4 | v & 3;
                if v & 8 != 0 {
                    // "Set seconds to zero, and, if seconds was>=30, increase minutes".
                    let sec = self.pair(0, 7);
                    self.set_pair(0, 7, 0);
                    self.fraction = 0;
                    if sec >= 0x30 {
                        self.minute();
                    }
                }
                if hold_cleared && std::mem::take(&mut self.held) {
                    self.second();
                }
            }
            0xE => {
                self.regs[0xE] = v;
                // MASK: "IRQ-F always 0". The check program reads D as $01 with E at $0F after
                // the flag had come up at the rate of E=0 (CF:E4A8-E4AF).
                if v & 1 != 0 {
                    self.regs[0xD] &= !4;
                }
            }
            0xF => {
                self.regs[0xF] = v;
                if v & 1 != 0 {
                    // RESET: "Stop clock and reset seconds to 00h".
                    self.set_pair(0, 7, 0);
                    self.fraction = 0;
                }
            }
            _ => self.regs[i] = self.regs[i] & !REG_MASKS[i] | v & REG_MASKS[i],
        }
    }
}

/// The chip's registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spc7110 {
    /// $4801-$4803: the directory of compressed data.
    pub directory: u32,
    /// $4804.
    pub index: u8,
    /// $4805-$4806.
    pub target: u16,
    pub r4807: u8,
    pub r4808: u8,
    /// $4809-$480A.
    pub length: u16,
    /// $480B.
    pub control: u8,
    /// $480C bit 7.
    pub ready: bool,
    /// A decompression has been started since power-on or reset: $4800 reads 0 before ("REG
    /// INIT", list at CF:F1B9).
    pub started: bool,
    pub decompressor: Decompressor,
    pub port: DataPort,
    pub muldiv: MulDiv,
    /// $4830: bit 7 enables the SRAM.
    pub sram_enable: u8,
    /// $4831-$4833.
    pub banks: [u8; 3],
    /// $4834: "workings unknown". The games write 1 or 2 and their 8 KiB of SRAM answer
    /// alike; it is kept and changes nothing.
    pub sram_bank: u8,
    /// $4840.
    pub rtc_select: u8,
    /// The RTC-4513, on the board that has one.
    pub rtc: Option<Rtc4513>,
}

impl Spc7110 {
    /// The chip at power-on, with the clock if the board has one.
    pub fn new(has_rtc: bool) -> Self {
        Self {
            directory: 0,
            index: 0,
            target: 0,
            r4807: 0,
            r4808: 0,
            length: 0,
            control: 0,
            ready: false,
            started: false,
            decompressor: Decompressor::default(),
            port: DataPort::default(),
            muldiv: MulDiv::default(),
            sram_enable: 0,
            banks: [0, 1, 2],
            sram_bank: 0,
            rtc_select: 0,
            rtc: has_rtc.then(Rtc4513::default),
        }
    }

    /// The reset button: the registers go back to their values at power-on. The clock, on the
    /// battery, runs on, only seeing CE go low.
    pub fn reset(&mut self, rtc_now: u64) {
        let mut rtc = self.rtc.take();
        if let Some(clock) = &mut rtc {
            clock.select(false, rtc_now);
        }
        *self = Self { rtc, ..Self::new(false) };
    }

    /// The SRAM answers ($4830 bit 7).
    pub fn sram_enabled(&self) -> bool {
        self.sram_enable & 0x80 != 0
    }

    /// Start on the directory entry that $4801-$4804 select. The data is there at once.
    ///
    /// With $480B bit 1 the stream starts `target` rows of 8 pixels in: as many bytes in mode
    /// 0, twice as many in mode 1 and four times in mode 2. fullsnes reports that the offset
    /// skips bytes; Super Power League 4 computes it as a tile's number times 8 whatever the
    /// tile's depth (C0:1271-129C), and draws its teams' names right only this way, in modes
    /// 1 and 2. No recorded play has an offset in mode 0, where a row is taken to be a byte.
    fn start(&mut self, data: &[u8]) {
        let entry = self.directory.wrapping_add(u32::from(self.index) * 4);
        let mode = data_byte(data, entry);
        let byte = |i: u32| u32::from(data_byte(data, entry.wrapping_add(i)));
        let src = byte(1) << 16 | byte(2) << 8 | byte(3);
        self.decompressor.start(mode, src, data);
        if self.control & 2 != 0 {
            for _ in 0..u32::from(self.target) << mode.min(2) {
                self.decompressor.next_byte(data);
            }
        }
        self.ready = true;
        self.started = true;
    }

    /// $4800, which bank $50 reads as: the next byte of the stream.
    pub(crate) fn stream(&mut self, data: &[u8]) -> u8 {
        self.length = self.length.wrapping_sub(1);
        if self.started { self.decompressor.next_byte(data) } else { 0 }
    }

    /// A register's value, with what reading it does; `None` for an address that holds none.
    /// `data` is the data ROM, `rtc_now` the clock's crystal tick.
    pub fn read(&mut self, reg: u16, data: &[u8], rtc_now: u64) -> Option<u8> {
        let m = &self.muldiv;
        Some(match reg {
            0x4800 => self.stream(data),
            0x4801..=0x4803 => (self.directory >> (8 * (reg - 0x4801))) as u8,
            0x4804 => self.index,
            0x4805 => self.target as u8,
            0x4806 => (self.target >> 8) as u8,
            0x4807 => self.r4807,
            0x4808 => self.r4808,
            0x4809 => self.length as u8,
            0x480A => (self.length >> 8) as u8,
            0x480B => self.control,
            // "cleared after successful read".
            0x480C => u8::from(std::mem::take(&mut self.ready)) << 7,
            0x4810 => self.port.read(data),
            0x4811..=0x4813 => (self.port.base >> (8 * (reg - 0x4811))) as u8,
            0x4814 => self.port.offset as u8,
            0x4815 => (self.port.offset >> 8) as u8,
            0x4816 => self.port.step as u8,
            0x4817 => (self.port.step >> 8) as u8,
            0x4818 => self.port.mode,
            0x481A => self.port.read_offset(data),
            0x4820..=0x4823 => (m.dividend >> (8 * (reg - 0x4820))) as u8,
            0x4824 => m.multiplier as u8,
            0x4825 => (m.multiplier >> 8) as u8,
            0x4826 => m.divisor as u8,
            0x4827 => (m.divisor >> 8) as u8,
            0x4828..=0x482B => (m.result >> (8 * (reg - 0x4828))) as u8,
            0x482C => m.remainder as u8,
            0x482D => (m.remainder >> 8) as u8,
            0x482E => m.control,
            // Never busy (see [`MulDiv`]).
            0x482F => 0,
            0x4830 => self.sram_enable,
            0x4831..=0x4833 => self.banks[usize::from(reg - 0x4831)],
            0x4834 => self.sram_bank,
            0x4840 => self.rtc_select,
            0x4841 => self.rtc.as_mut().map_or(0, |rtc| rtc.read(rtc_now)),
            // Always ready: the game polls it around each transfer, and the documentation gives
            // no time for one.
            0x4842 => 0x80,
            _ => return None,
        })
    }

    /// Write a register. `data` is the data ROM, `rtc_now` the clock's crystal tick.
    pub fn write(&mut self, reg: u16, v: u8, data: &[u8], rtc_now: u64) {
        let set = |word: u32, byte: u16| word & !(0xFF << (8 * byte)) | u32::from(v) << (8 * byte);
        match reg {
            0x4801..=0x4803 => self.directory = set(self.directory, reg - 0x4801),
            0x4804 => self.index = v,
            0x4805 => self.target = self.target & 0xFF00 | u16::from(v),
            0x4806 => {
                self.target = self.target & 0xFF | u16::from(v) << 8;
                // "decompression mode is activated after writing to $4806".
                self.start(data);
            }
            0x4807 => self.r4807 = v,
            0x4808 => self.r4808 = v,
            0x4809 => self.length = self.length & 0xFF00 | u16::from(v),
            0x480A => self.length = self.length & 0xFF | u16::from(v) << 8,
            0x480B => self.control = v,
            0x4811..=0x4813 => {
                self.port.base = set(self.port.base, reg - 0x4811);
                // "One of the ways to activate direct reads is to write a non-zero value to
                // $4813".
                self.port.active |= reg == 0x4813 && v != 0;
            }
            0x4814 => {
                self.port.offset = self.port.offset & 0xFF00 | u16::from(v);
                self.port.offset_written(1);
            }
            0x4815 => {
                self.port.offset = self.port.offset & 0xFF | u16::from(v) << 8;
                self.port.offset_written(2);
            }
            0x4816 => self.port.step = self.port.step & 0xFF00 | u16::from(v),
            0x4817 => self.port.step = self.port.step & 0xFF | u16::from(v) << 8,
            0x4818 => self.port.mode = v,
            0x4820..=0x4823 => self.muldiv.dividend = set(self.muldiv.dividend, reg - 0x4820),
            0x4824 => self.muldiv.multiplier = self.muldiv.multiplier & 0xFF00 | u16::from(v),
            0x4825 => {
                self.muldiv.multiplier = self.muldiv.multiplier & 0xFF | u16::from(v) << 8;
                self.muldiv.multiply();
            }
            0x4826 => self.muldiv.divisor = self.muldiv.divisor & 0xFF00 | u16::from(v),
            0x4827 => {
                self.muldiv.divisor = self.muldiv.divisor & 0xFF | u16::from(v) << 8;
                self.muldiv.divide();
            }
            0x482E => self.muldiv.control = v,
            0x4830 => self.sram_enable = v,
            0x4831..=0x4833 => self.banks[usize::from(reg - 0x4831)] = v,
            0x4834 => self.sram_bank = v,
            0x4840 => {
                self.rtc_select = v;
                if let Some(rtc) = &mut self.rtc {
                    rtc.select(v & 1 != 0, rtc_now);
                }
            }
            0x4841 => {
                if let Some(rtc) = &mut self.rtc {
                    rtc.write(v, rtc_now);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The worked example of "SNES Cart SPC7110 Notes".
    const PLAIN: &[u8; 64] = b"Test123.ABCDABCDAAAAAAAAaaaabbbbccccdddd7654321076543210.Test123";
    const MODE0: &[u8] = &[
        0x68, 0x91, 0x36, 0x15, 0xF8, 0xBF, 0x42, 0x35, 0x2F, 0x67, 0x3D, 0xB7, 0xAA, 0x05, 0xB4, 0xF7, 0x70, 0x7A,
        0x26, 0x20, 0xEA, 0x58, 0x2C, 0x09, 0x61, 0x00, 0xC5, 0x00, 0x8C, 0x6F, 0xFF, 0xD1, 0x42, 0x9D, 0xEE, 0x7F,
        0x72, 0x87, 0xDF, 0xD6, 0x5F, 0x92, 0x65, 0x00, 0x00,
    ];
    const MODE1: &[u8] = &[
        0x4B, 0xF6, 0x80, 0x1E, 0x3A, 0x4C, 0x42, 0x6C, 0xDA, 0x16, 0x0F, 0xC6, 0x44, 0xED, 0x64, 0x10, 0x77, 0xAF,
        0x50, 0x00, 0x05, 0xC0, 0x01, 0x27, 0x22, 0xB0, 0x83, 0x51, 0x05, 0x32, 0x4A, 0x1E, 0x74, 0x93, 0x08, 0x76,
        0x07, 0xE5, 0x32, 0x12, 0xB4, 0x99, 0x9E, 0x55, 0xA3, 0xF8, 0x00,
    ];
    const MODE2: &[u8] = &[
        0x13, 0xB3, 0x27, 0xA6, 0xF4, 0x5C, 0xD8, 0xED, 0x6C, 0x6D, 0xF8, 0x76, 0x80, 0xA7, 0x87, 0x20, 0x39, 0x4B,
        0x37, 0x1A, 0xCC, 0x3F, 0xE4, 0x3D, 0xBE, 0x65, 0x2D, 0x89, 0x7E, 0x0B, 0x0A, 0xD3, 0x46, 0xD5, 0x0C, 0x1F,
        0xD3, 0x81, 0xF3, 0xAD, 0xDD, 0xE8, 0x5C, 0xC0, 0xBD, 0x62, 0xAA, 0xCB, 0xF8, 0xB5, 0x38, 0x00,
    ];

    #[test]
    fn the_documented_examples_decompress() {
        for (mode, packed) in [(0, MODE0), (1, MODE1), (2, MODE2)] {
            let mut d = Decompressor::default();
            d.start(mode, 0, packed);
            let got: Vec<u8> = (0..64).map(|_| d.next_byte(packed)).collect();
            assert_eq!(got, PLAIN, "mode {mode}: {}", String::from_utf8_lossy(&got));
        }
    }

    /// A data ROM with a directory entry at $100 for `packed` at $200 in `mode`.
    fn rom_with(mode: u8, packed: &[u8]) -> Vec<u8> {
        let mut data = vec![0; 0x400];
        data[0x100..0x104].copy_from_slice(&[mode, 0x00, 0x02, 0x00]);
        data[0x200..0x200 + packed.len()].copy_from_slice(packed);
        data
    }

    fn write_all(chip: &mut Spc7110, data: &[u8], writes: &[(u16, u8)]) {
        for &(reg, v) in writes {
            chip.write(reg, v, data, 0);
        }
    }

    #[test]
    fn registers_read_as_the_check_program_wants_at_power_on() {
        let mut chip = Spc7110::new(false);
        let data = [0xAA; 16];
        for reg in
            (0x4801..=0x480C).chain(0x4811..=0x4818).chain(0x4820..=0x482F).chain([0x4834, 0x481A, 0x4800, 0x4810])
        {
            assert_eq!(chip.read(reg, &data, 0), Some(0), "${reg:04X}");
        }
        let banks: Vec<_> = (0x4830..=0x4833).map(|r| chip.read(r, &data, 0).unwrap()).collect();
        assert_eq!(banks, [0, 0, 1, 2]);
        assert_eq!(chip.read(0x4819, &data, 0), None, "no register there");
    }

    #[test]
    fn writing_4806_starts_on_the_directory_entry() {
        let data = rom_with(1, MODE1);
        let mut chip = Spc7110::new(false);
        write_all(&mut chip, &data, &[(0x4801, 0xF8), (0x4802, 0x00), (0x4803, 0x00), (0x4804, 2), (0x4806, 0)]);
        assert_eq!(chip.read(0x480C, &data, 0), Some(0x80), "ready");
        assert_eq!(chip.read(0x480C, &data, 0), Some(0), "cleared by the read");
        let got: Vec<u8> = (0..64).map(|_| chip.read(0x4800, &data, 0).unwrap()).collect();
        assert_eq!(got, PLAIN);
        assert_eq!(chip.length, 0u16.wrapping_sub(64), "each byte counts the length down");
    }

    #[test]
    fn the_offset_counts_rows_of_pixels() {
        for (mode, packed, row) in [(0u8, MODE0, 1), (1, MODE1, 2), (2, MODE2, 4)] {
            let data = rom_with(mode, packed);
            let mut chip = Spc7110::new(false);
            let start =
                [(0x4801, 0x00), (0x4802, 0x01), (0x4803, 0x00), (0x4804, 0), (0x480B, 2), (0x4805, 2), (0x4806, 0)];
            write_all(&mut chip, &data, &start);
            assert_eq!(chip.read(0x4800, &data, 0), Some(PLAIN[2 * row]), "mode {mode}");
        }
    }

    #[test]
    fn without_480b_bit_1_the_offset_is_ignored() {
        let data = rom_with(0, MODE0);
        let mut chip = Spc7110::new(false);
        write_all(&mut chip, &data, &[(0x4802, 0x01), (0x4805, 5), (0x4806, 0)]);
        assert_eq!(chip.read(0x4800, &data, 0), Some(PLAIN[0]));
    }

    /// A data port on a ROM whose bytes are their offsets' low bytes, with `mode` and the
    /// pointer, step and offset written as the check program does.
    fn port(mode: u8, base: u32, step: u16, offset: u16) -> (Spc7110, Vec<u8>) {
        let data: Vec<u8> = (0..0x2_0000u32).map(|i| i as u8).collect();
        let mut chip = Spc7110::new(false);
        let [s0, s1] = step.to_le_bytes();
        let [o0, o1] = offset.to_le_bytes();
        let writes = [
            (0x4818, mode),
            (0x4811, base as u8),
            (0x4812, (base >> 8) as u8),
            (0x4813, (base >> 16) as u8),
            (0x4816, s0),
            (0x4817, s1),
            (0x4814, o0),
            (0x4815, o1),
        ];
        write_all(&mut chip, &data, &writes);
        (chip, data)
    }

    #[test]
    fn the_data_port_starts_inactive() {
        let data = vec![0x55; 16];
        let mut chip = Spc7110::new(false);
        assert_eq!(chip.read(0x4810, &data, 0), Some(0));
        assert_eq!(chip.read(0x481A, &data, 0), Some(0));
        chip.write(0x4813, 1, &data, 0);
        chip.write(0x4813, 0, &data, 0);
        assert_eq!(chip.read(0x4810, &data, 0), Some(0x55), "a non-zero write to $4813 activates it");
    }

    #[test]
    fn the_data_port_steps_the_pointer_or_the_offset() {
        // By 1.
        let (mut c, d) = port(0x00, 0x1000, 8, 0x2000);
        assert_eq!(c.read(0x4810, &d, 0), Some(0x00));
        assert_eq!(c.port.base, 0x1001);
        // By the step, sign-extended with bit 2.
        let (mut c, d) = port(0x01, 0x1000, 8, 0);
        c.read(0x4810, &d, 0);
        assert_eq!(c.port.base, 0x1008);
        let (mut c, d) = port(0x05, 0x1000, 0xFFFF, 0);
        c.read(0x4810, &d, 0);
        assert_eq!(c.port.base, 0x0FFF);
        // Read at pointer + offset, with the step going to the offset.
        let (mut c, d) = port(0x12, 0x1000, 8, 0x0034);
        assert_eq!(c.read(0x4810, &d, 0), Some(0x34));
        assert_eq!((c.port.base, c.port.offset), (0x1000, 0x0035));
        let (mut c, d) = port(0x15, 0x1000, 0xFFFF, 0x2000);
        c.read(0x4810, &d, 0);
        assert_eq!((c.port.base, c.port.offset), (0x1000, 0x1FFF));
    }

    #[test]
    fn the_special_actions_add_the_offset_once() {
        // 1: 8 bits of it, as written in either order; sign-extended with bit 3.
        let (c, _) = port(0x22, 0x9_0000, 8, 0x2010);
        assert_eq!(c.port.base, 0x9_0010);
        let (c, _) = port(0x2A, 0x9_0000, 8, 0xFFFF);
        assert_eq!(c.port.base, 0x8_FFFF);
        // 2: all 16 bits.
        let (c, _) = port(0x42, 0x9_0000, 8, 0x2000);
        assert_eq!(c.port.base, 0x9_2000);
        let (c, _) = port(0x4A, 0x9_0000, 8, 0xFFFF);
        assert_eq!(c.port.base, 0x8_FFFF);
        // 3: as $481A is read, which reads at pointer + offset.
        let (mut c, d) = port(0x62, 0x1000, 8, 0x0234);
        assert_eq!(c.port.base, 0x1000);
        assert_eq!(c.read(0x481A, &d, 0), Some(0x34));
        assert_eq!(c.port.base, 0x1234);
        // 0: $481A leaves the pointer.
        let (mut c, d) = port(0x0A, 0x1000, 8, 0xFFFF);
        assert_eq!(c.read(0x481A, &d, 0), Some(0xFF));
        assert_eq!(c.port.base, 0x1000);
    }

    #[test]
    fn the_mode_takes_effect_as_it_is_written() {
        let (mut c, d) = port(0x12, 0x1000, 0, 0x0034);
        c.write(0x4818, 0, &d, 0);
        assert_eq!(c.read(0x4810, &d, 0), Some(0x00), "at the pointer, with no write to the offset");
        assert_eq!(c.port.base, 0x1001);
    }

    #[test]
    fn it_multiplies_and_divides() {
        let data = [];
        let mut c = Spc7110::new(false);
        write_all(&mut c, &data, &[(0x4820, 0x34), (0x4821, 0x12), (0x4824, 0x78), (0x4825, 0x56)]);
        assert_eq!(c.muldiv.result, 0x1234 * 0x5678);
        assert_eq!(c.read(0x482B, &data, 0), Some(((0x1234u32 * 0x5678) >> 24) as u8));
        // Signed with $482E bit 0.
        write_all(&mut c, &data, &[(0x482E, 1), (0x4820, 0xFE), (0x4821, 0xFF), (0x4824, 3), (0x4825, 0)]);
        assert_eq!(c.muldiv.result as i32, -6);
        // Unsigned division.
        let dividend = [(0x4820, 0x78), (0x4821, 0x56), (0x4822, 0x34), (0x4823, 0x12)];
        write_all(&mut c, &data, &[(0x482E, 0)]);
        write_all(&mut c, &data, &dividend);
        write_all(&mut c, &data, &[(0x4826, 0x10), (0x4827, 0x27)]);
        assert_eq!((c.muldiv.result, c.muldiv.remainder), (0x1234_5678 / 10_000, (0x1234_5678 % 10_000) as u16));
        // By zero.
        write_all(&mut c, &data, &[(0x4826, 0), (0x4827, 0)]);
        assert_eq!((c.muldiv.result, c.muldiv.remainder), (0, 0x5678));
        // Signed division.
        let dividend = (-100i32).to_le_bytes();
        let writes = [(0x4820, dividend[0]), (0x4821, dividend[1]), (0x4822, dividend[2]), (0x4823, dividend[3])];
        write_all(&mut c, &data, &writes);
        write_all(&mut c, &data, &[(0x482E, 1), (0x4826, 7), (0x4827, 0)]);
        assert_eq!((c.muldiv.result as i32, c.muldiv.remainder as i16), (-14, -2));
    }

    /// Write `values` to the clock's registers from `index`.
    fn rtc_write(rtc: &mut Rtc4513, index: u8, values: &[u8], now: u64) {
        rtc.select(true, now);
        for &v in [3, index].iter().chain(values) {
            rtc.write(v, now);
        }
        rtc.select(false, now);
    }

    /// The registers from `index` on, read in one access.
    fn rtc_read(rtc: &mut Rtc4513, index: u8, count: usize, now: u64) -> Vec<u8> {
        rtc.select(true, now);
        rtc.write(0xC, now);
        rtc.write(index, now);
        let v = (0..count).map(|_| rtc.read(now)).collect();
        rtc.select(false, now);
        v
    }

    /// A clock counting in 24-hour mode from the time and date in `regs`.
    fn clock_at(regs: &[u8; 13]) -> Rtc4513 {
        let mut rtc = Rtc4513::default();
        rtc_write(&mut rtc, 0xD, &[1, 0xF, 7], 0);
        rtc_write(&mut rtc, 0, regs, 0);
        rtc_write(&mut rtc, 0xF, &[4], 0);
        rtc_write(&mut rtc, 0xD, &[2], 0);
        rtc
    }

    #[test]
    fn the_clock_starts_with_the_lost_flag() {
        let mut rtc = Rtc4513::default();
        let regs = rtc_read(&mut rtc, 0, 16, 0);
        assert_eq!(regs[1], 8);
        assert_eq!(regs.iter().filter(|&&r| r != 0).count(), 1);
    }

    #[test]
    fn the_clock_rolls_over_the_end_of_a_year() {
        // 23:59:59 on 31 December 99, the check program's test (table at CF:F107).
        let mut rtc = clock_at(&[9, 5, 9, 5, 3, 2, 1, 3, 2, 1, 9, 9, 6]);
        assert_eq!(rtc_read(&mut rtc, 0, 2, RTC_HZ - 1), [9, 5], "not yet");
        assert_eq!(rtc_read(&mut rtc, 0, 13, RTC_HZ), [0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn months_have_their_days() {
        // 28 February 95 at the day's last second, then of the leap year 96.
        let mut rtc = clock_at(&[9, 5, 9, 5, 3, 2, 8, 2, 2, 0, 5, 9, 0]);
        assert_eq!(rtc_read(&mut rtc, 6, 4, RTC_HZ), [1, 0, 3, 0], "1 March");
        let mut rtc = clock_at(&[9, 5, 9, 5, 3, 2, 8, 2, 2, 0, 6, 9, 0]);
        assert_eq!(rtc_read(&mut rtc, 6, 4, RTC_HZ), [9, 2, 2, 0], "29 February");
    }

    #[test]
    fn twelve_hour_mode_turns_pm_at_noon_and_the_day_at_midnight() {
        // 11:59:59 AM, in 12-hour mode.
        let mut rtc = clock_at(&[9, 5, 9, 5, 1, 1, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xF, &[0], 0);
        assert_eq!(rtc_read(&mut rtc, 4, 4, RTC_HZ), [2, 1 | 4, 1, 0], "12 PM, the same day");
        // 11:59:59 PM.
        let mut rtc = clock_at(&[9, 5, 9, 5, 1, 1 | 4, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xF, &[0], 0);
        assert_eq!(rtc_read(&mut rtc, 4, 4, RTC_HZ), [2, 1, 2, 0], "12 AM, the next day");
    }

    #[test]
    fn stop_and_reset_hold_the_clock() {
        let mut rtc = clock_at(&[5, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xF, &[4 | 2], 0);
        assert_eq!(rtc_read(&mut rtc, 0, 1, 10 * RTC_HZ), [5], "STOP");
        rtc_write(&mut rtc, 0xF, &[4 | 1], 10 * RTC_HZ);
        assert_eq!(rtc_read(&mut rtc, 0, 1, 10 * RTC_HZ), [0], "RESET clears the seconds");
        assert_eq!(rtc_read(&mut rtc, 0xF, 1, 10 * RTC_HZ), [4], "and clears itself as CE goes low");
    }

    #[test]
    fn hold_keeps_a_second_for_later() {
        let mut rtc = clock_at(&[5, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xD, &[2 | 1], 0);
        assert_eq!(rtc_read(&mut rtc, 0, 1, 3 * RTC_HZ), [5], "held");
        rtc_write(&mut rtc, 0xD, &[2], 3 * RTC_HZ);
        assert_eq!(rtc_read(&mut rtc, 0, 1, 3 * RTC_HZ), [6], "one second more as HOLD clears");
    }

    #[test]
    fn wrap_tells_of_a_second_during_an_access() {
        let mut rtc = clock_at(&[5, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc.select(true, RTC_HZ - 1);
        rtc.write(0xC, RTC_HZ - 1);
        rtc.write(0xC, RTC_HZ - 1);
        assert_eq!(rtc.read(RTC_HZ - 1) & 8, 0);
        rtc.select(false, RTC_HZ - 1);
        rtc.select(true, RTC_HZ);
        rtc.write(0xC, RTC_HZ);
        rtc.write(0xC, RTC_HZ);
        assert_eq!(rtc.read(RTC_HZ) & 8, 0, "the second went by with CE low");
        rtc.select(false, RTC_HZ);
        rtc.select(true, RTC_HZ);
        rtc.write(0xC, 2 * RTC_HZ);
        rtc.write(0xC, 2 * RTC_HZ);
        assert_eq!(rtc.read(2 * RTC_HZ) & 8, 8, "the second went by during the access");
        rtc.select(false, 2 * RTC_HZ);
        assert_eq!(rtc_read(&mut rtc, 0xC, 1, 2 * RTC_HZ)[0] & 8, 0, "CE low clears it");
    }

    #[test]
    fn thirty_second_adjust_rounds_to_the_minute() {
        let mut rtc = clock_at(&[0, 3, 7, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xD, &[2 | 8], 0);
        assert_eq!(rtc_read(&mut rtc, 0, 3, 0), [0, 0, 8]);
        let mut rtc = clock_at(&[9, 2, 7, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xD, &[2 | 8], 0);
        assert_eq!(rtc_read(&mut rtc, 0, 3, 0), [0, 0, 7]);
    }

    #[test]
    fn the_interrupt_flag_follows_rate_duty_and_mask() {
        let mut rtc = clock_at(&[0; 13]);
        // Once a second, until read.
        rtc_write(&mut rtc, 0xE, &[0b0110], 0);
        assert_eq!(rtc_read(&mut rtc, 0xD, 1, RTC_HZ - 1)[0] & 4, 0);
        assert_eq!(rtc_read(&mut rtc, 0xD, 1, RTC_HZ)[0] & 4, 4);
        assert_eq!(rtc_read(&mut rtc, 0xD, 1, RTC_HZ)[0] & 4, 0, "reading it clears it");
        // Every 1/64 s, for 7.8 ms.
        rtc_write(&mut rtc, 0xE, &[0b0000], RTC_HZ);
        assert_eq!(rtc_read(&mut rtc, 0xD, 1, RTC_HZ + 512)[0] & 4, 4);
        assert_eq!(rtc_read(&mut rtc, 0xD, 1, RTC_HZ + 512 + 256)[0] & 4, 0, "the pulse ended");
        // MASK.
        rtc_write(&mut rtc, 0xE, &[0b0001], RTC_HZ + 1024);
        assert_eq!(rtc_read(&mut rtc, 0xD, 1, RTC_HZ + 2048)[0] & 4, 0);
    }

    #[test]
    fn the_index_wraps_and_writes_keep_wrap_bits_out() {
        let mut rtc = Rtc4513::default();
        rtc_write(&mut rtc, 0xF, &[4, 1], 0);
        assert_eq!(rtc_read(&mut rtc, 0xF, 2, 0), [4, 1], "from $F to 0");
        rtc_write(&mut rtc, 3, &[0xF], 0);
        assert_eq!(rtc_read(&mut rtc, 3, 1, 0), [7], "WRAP is not written");
    }

    #[test]
    fn the_battery_file_keeps_the_registers() {
        let rtc = clock_at(&[9, 5, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        let file = rtc.battery(RTC_HZ);
        assert_eq!(file[..2], [0, 0], "counted up to the moment asked for");
        assert_eq!(file[2], 1);
        let mut other = Rtc4513::default();
        other.load_battery(&file, 100);
        assert_eq!(other.battery(100), file);
        // A power cycle: the master clock starts over, the time does not.
        let on = rtc.after_power_cycle(RTC_HZ);
        assert_eq!(on.battery(0), file);
    }

    #[test]
    fn the_clock_counts_while_the_console_is_off() {
        // 23:59:59 on 28 February 96, a Sunday.
        let mut rtc = clock_at(&[9, 5, 9, 5, 3, 2, 8, 2, 2, 0, 6, 9, 0]);
        rtc.elapse(365 * 86_400 + 1);
        // 29 February 96 is a leap day, and 365 days after it comes 28 February 97.
        assert_eq!(rtc_read(&mut rtc, 0, 13, 0), [0, 0, 0, 0, 0, 0, 8, 2, 2, 0, 7, 9, 2]);
        let mut rtc = clock_at(&[0, 3, 2, 1, 5, 1, 1, 0, 1, 0, 0, 0, 0]);
        rtc.elapse(3 * 3600 + 30);
        assert_eq!(rtc_read(&mut rtc, 0, 6, 0), [0, 0, 3, 1, 8, 1], "18:13:00 after 15:12:30");
    }

    #[test]
    fn a_stopped_or_held_clock_does_not_count_while_off() {
        let mut rtc = clock_at(&[5, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xF, &[4 | 2], 0);
        rtc.elapse(1000);
        assert_eq!(rtc_read(&mut rtc, 0, 3, 0), [5, 0, 0], "STOP");
        let mut rtc = clock_at(&[5, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
        rtc_write(&mut rtc, 0xD, &[2 | 1], 0);
        rtc.elapse(1000);
        assert_eq!(rtc_read(&mut rtc, 0, 3, 0), [5, 0, 0], "HOLD");
        rtc_write(&mut rtc, 0xD, &[2], 0);
        assert_eq!(rtc_read(&mut rtc, 0, 3, 0), [6, 0, 0], "one second more as HOLD clears");
    }

    #[test]
    fn an_interrupt_while_off_leaves_the_flag_of_duty_1() {
        let flag = |e: u8, seconds: u64| {
            let mut rtc = clock_at(&[0, 5, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]);
            rtc_write(&mut rtc, 0xE, &[e], 0);
            rtc.elapse(seconds);
            rtc_read(&mut rtc, 0xD, 1, 0)[0] & 4
        };
        // Once a minute, at :00.
        assert_eq!(flag(0b1010, 5), 0, "not yet due");
        assert_eq!(flag(0b1010, 10), 4);
        assert_eq!(flag(0b1010, 2 * 86_400), 4, "within whole days");
        assert_eq!(flag(0b1000, 10), 0, "the pulse of DUTY 0 is over");
        assert_eq!(flag(0b1011, 10), 0, "MASK");
    }

    #[test]
    fn the_reset_button_clears_the_registers_but_not_the_clock() {
        let data = [0u8; 16];
        let mut c = Spc7110::new(true);
        write_all(&mut c, &data, &[(0x4831, 3), (0x4830, 0x80), (0x4820, 1), (0x4840, 1)]);
        c.rtc.as_mut().unwrap().regs[0] = 7;
        c.reset(0);
        assert_eq!((c.banks, c.sram_enable, c.muldiv.dividend, c.rtc_select), ([0, 1, 2], 0, 0, 0));
        let rtc = c.rtc.as_ref().unwrap();
        assert_eq!(rtc.regs[0], 7);
        assert!(!rtc.selected, "CE went low");
    }
}
