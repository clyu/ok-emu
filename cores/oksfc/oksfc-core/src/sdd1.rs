//! The S-DD1, which unpacks graphics on their way from ROM to DMA and maps the ROM of its
//! boards.
//!
//! A game programs a channel of general DMA as usual, from the address of compressed data in
//! ROM, and sets the channel's bit in $4800 and in $4801. While that channel moves its bytes,
//! each one it reads from ROM is the next byte that the S-DD1 unpacks ([`Decompressor`]) from
//! the data that starts at the address the transfer started from. The channel's bit in $4801
//! clears as the transfer ends, $4800 keeps its bits. $4804-$4807 choose the 1 MiB blocks of
//! ROM in banks $C0-$FF (see [`crate::cart::MapMode::Sdd1`]).
//!
//! References: fullsnes, "SNES Cart S-DD1 (Data Decompressor)" and "SNES Cart S-DD1
//! Decompression Algorithm"; for the map and the registers' bits, tests on the hardware
//! reported in the nesdev forum's thread "SDD1 mapping" (2016).

use std::hint::select_unpredictable;

use serde::{Deserialize, Serialize};

use crate::cart::SDD1_BANKS;

/// "EvolutionCodeSize": the order of the Golomb code of each state's symbols.
const CODE_SIZE: [u8; 33] =
    [0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 0, 1, 2, 3, 4, 5, 6, 7];
/// "EvolutionMpsNext": the state after a run of more probable symbols that a codeword ends
/// without the less probable one.
const MPS_NEXT: [u8; 33] = [
    25, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 24, 26, 27, 28, 29, 30, 31,
    32, 24,
];
/// "EvolutionLpsNext": the state after the less probable symbol.
const LPS_NEXT: [u8; 33] = [
    25, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 1, 2, 4, 8, 12, 16, 18,
    22,
];

/// The S-DD1's registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sdd1 {
    /// $4800: the channels whose transfers it may unpack.
    pub dma_enable: u8,
    /// $4801: the channels whose next transfer it unpacks if $4800 has them too. A channel's
    /// bit clears as its transfer ends.
    pub dma_next: u8,
    /// $4804-$4807: in bits 0-3, the 1 MiB block of ROM that banks $C0-$CF, $D0-$DF, $E0-$EF
    /// and $F0-$FF show; bit 7 of $4805 and of $4807 has banks $20-$3F and $A0-$BF show what
    /// $00-$1F and $80-$9F do. Bits 4-6 read back clear.
    pub banks: [u8; 4],
}

impl Default for Sdd1 {
    fn default() -> Self {
        Self { dma_enable: 0, dma_next: 0, banks: SDD1_BANKS }
    }
}

impl Sdd1 {
    /// Read register `reg` of $4800-$480F; `None` for $4802-$4803 and $4808-$480F, which read
    /// as the ROM byte at their LoROM offset, as if A15 were set.
    pub fn read(&self, reg: u16) -> Option<u8> {
        match reg {
            0x4800 => Some(self.dma_enable),
            0x4801 => Some(self.dma_next),
            0x4804..=0x4807 => Some(self.banks[usize::from(reg - 0x4804)]),
            _ => None,
        }
    }

    /// Write register `reg` of $4800-$480F; the ones besides $4800, $4801 and $4804-$4807
    /// change nothing.
    pub fn write(&mut self, reg: u16, value: u8) {
        match reg {
            0x4800 => self.dma_enable = value,
            0x4801 => self.dma_next = value,
            0x4804..=0x4807 => self.banks[usize::from(reg - 0x4804)] = value & 0x8F,
            _ => {}
        }
    }

    /// It unpacks the next transfer of channel `ch`.
    pub fn unpacks(&self, ch: usize) -> bool {
        self.dma_enable & self.dma_next & 1 << ch != 0
    }

    /// The transfer of channel `ch` that it unpacked has ended.
    pub fn transfer_done(&mut self, ch: usize) {
        self.dma_next &= !(1 << ch);
    }
}

/// A context, in state `state` with the more probable symbol `mps`: the code size of its symbols
/// in bits 8-10, the state in bits 1-6 and the symbol in bit 0.
const fn context(state: u8, mps: u8) -> u16 {
    (CODE_SIZE[state as usize] as u16) << 8 | (state as u16) << 1 | mps as u16
}

/// What a symbol makes of its context, by the context's bits 0-6: the same while its codeword
/// goes on (0) or moved on by the end of a run without the less probable symbol (1) or by the
/// less probable symbol (2), which in state 0 or 1 becomes the more probable. The last row is
/// only there for any two bits to index the table without a check of its bounds.
const STEPS: [[u16; 128]; 4] = {
    let mut steps = [[0; 128]; 4];
    let mut i = 0;
    while i < 2 * CODE_SIZE.len() {
        let (state, mps) = (i >> 1, (i & 1) as u8);
        steps[0][i] = context(state as u8, mps);
        steps[1][i] = context(MPS_NEXT[state], mps);
        steps[2][i] = context(LPS_NEXT[state], if state < 2 { mps ^ 1 } else { mps });
        i += 1;
    }
    steps
};

/// The codeword of each code size that the next 8 bits of the data start with ("GetCodeword"):
/// 0 for 2^size more probable symbols, or 1 and `size` bits more for as many as they give,
/// inverted, the first the lowest, before a less probable one. Its length is in bits 12-15,
/// and what it stands for in bits 0-11, as in [`Symbols::runs`].
const CODEWORDS: [[u16; 256]; 8] = {
    let mut words = [[0; 256]; 8];
    let mut i = 0;
    while i < 8 * 256 {
        let (size, bits) = (i >> 8, i as u8);
        words[size][bits as usize] = if bits < 0x80 {
            1 << 12 | 2 << size
        } else {
            let mps = !(bits << 1).reverse_bits() as u16 & ((1 << size) - 1);
            (1 + size as u16) << 12 | mps << 1 | 1
        };
        i += 1;
    }
    words
};

/// The unpacking of one transfer ("SNES Cart S-DD1 Decompression Algorithm"): the bytes that
/// the compressed data at an address of ROM stands for.
///
/// The data's first byte tells in bits 7-6 how the bytes come from bitplanes, and in bits 5-4
/// which earlier bits of a plane choose the context of its next bit. From its bit 3 on, the
/// data is a stream of bits, the highest of each byte first, of Golomb codewords ([`Symbols`]).
#[derive(Debug, Clone)]
pub struct Decompressor {
    symbols: Symbols,
    /// The pairs of planes that the bytes take in turn, 1, 2 or 4; 0 for bytes of 8 bits of a
    /// pixel.
    pairs: u8,
    /// The rows of 16 bits so far, 8 of each pair of planes in turn.
    row: u8,
    /// The byte of the last row's odd plane, until it is given.
    odd: Option<u8>,
    /// The earlier bits of a plane that choose its context: bits 8-6 or fewer, to bits 3-1 of
    /// the context, and bit 0 or bits 1-0, as they are.
    high_bits: u16,
    low_bits: u16,
    /// The bits of each pair's planes so far, the last in bit 0.
    prev: [[u16; 2]; 4],
}

impl Decompressor {
    /// Start on the compressed data at `src` ("decompress_init"), which `fetch` reads a byte
    /// at a time by its address.
    pub fn new(src: u32, fetch: impl FnOnce(u32) -> u8) -> Self {
        let header = fetch(src);
        let (high_bits, low_bits) = match header >> 4 & 3 {
            0 => (0x01C0, 0x0001),
            1 => (0x0180, 0x0001),
            2 => (0x00C0, 0x0001),
            _ => (0x0180, 0x0003),
        };
        Self {
            symbols: Symbols {
                src: next_address(src),
                bits: u64::from(header) << 60,
                len: 4,
                runs: [0; 8],
                contexts: [context(0, 0); 32],
            },
            pairs: [1, 4, 2, 0][usize::from(header >> 6)],
            row: 0,
            odd: None,
            high_bits,
            low_bits,
            prev: [[0; 2]; 4],
        }
    }

    /// The next byte ("decompress_byte"). Bytes of planes come in pairs, an even plane's 8
    /// bits of a row of a tile, the first the highest, and the next plane's. After the 8 rows
    /// of a pair of planes, the next pair, back to planes 0 and 1 after the last. Bytes of 8
    /// bits of a pixel have them from planes 0 to 7, the first in bit 0.
    ///
    /// `fetch` is asked for up to 8 bytes of data before their bits are due.
    pub fn next(&mut self, fetch: impl Fn(u32) -> u8) -> u8 {
        if self.pairs == 0 {
            return self.pixel(fetch);
        }
        if let Some(v) = self.odd.take() {
            return v;
        }
        let [even, odd] = self.row(fetch);
        self.odd = Some(odd);
        even
    }

    /// The next row of a pair of planes: 16 bits, which alternate between the two.
    fn row(&mut self, fetch: impl Fn(u32) -> u8) -> [u8; 2] {
        let pair = &mut self.prev[usize::from(self.row >> 3 & (self.pairs - 1))];
        self.row = self.row.wrapping_add(1);
        let [mut even, mut odd] = *pair;
        if (even | odd) & 0x1FF == 0 && self.symbols.zeros() {
            *pair = [0; 2];
            return [0; 2];
        }
        let (high, low) = (self.high_bits, self.low_bits);
        for _ in 0..8 {
            self.symbols.fill(&fetch);
            even = even << 1 | self.symbols.next(plane_context(even, high, low));
            odd = odd << 1 | self.symbols.next(16 | plane_context(odd, high, low));
        }
        *pair = [even, odd];
        [even as u8, odd as u8]
    }

    /// The next byte of 8 bits of a pixel.
    fn pixel(&mut self, fetch: impl Fn(u32) -> u8) -> u8 {
        let mut v = 0;
        for [even, odd] in &mut self.prev {
            self.symbols.fill(&fetch);
            *even = *even << 1 | self.symbols.next(plane_context(*even, self.high_bits, self.low_bits));
            *odd = *odd << 1 | self.symbols.next(16 | plane_context(*odd, self.high_bits, self.low_bits));
            v = v >> 2 | (*even as u8 & 1) << 6 | (*odd as u8) << 7;
        }
        v
    }
}

/// The context of the next bit of an even plane ("GetBit"), which its earlier bits `prev`
/// choose by the masks `high` and `low`; an odd plane's is 16 further.
#[inline(always)]
fn plane_context(prev: u16, high: u16, low: u16) -> usize {
    usize::from((prev & high) >> 5 | prev & low)
}

/// The symbols that the codewords stand for, by contexts. Each of the 32 contexts has a state,
/// which gives the code size of its symbols, and a more probable symbol; the contexts whose
/// states have the same code size take their symbols in turn from the codewords of that size.
#[derive(Debug, Clone)]
struct Symbols {
    /// The address of the next byte of compressed data, on the A-bus.
    src: u32,
    /// The bits of compressed data before it that are still to be read, the next in bit 63,
    /// and how many they are.
    bits: u64,
    len: u32,
    /// What is left of each code size's last codeword: twice the more probable symbols still
    /// to come, and 1 more if the less probable one follows them.
    runs: [u16; 8],
    /// The contexts, as [`context`] has them.
    contexts: [u16; 32],
}

impl Symbols {
    /// Have the bits for two symbols, whose codewords are of 8 bits at the most.
    #[inline(always)]
    fn fill(&mut self, fetch: &impl Fn(u32) -> u8) {
        if self.len >= 16 {
            return;
        }
        while self.len <= 56 {
            self.bits |= u64::from(fetch(self.src)) << (56 - self.len);
            self.src = next_address(self.src);
            self.len += 8;
        }
    }

    /// The next bit of context `context` ("ProbGetBit"): the next symbol of its code size's
    /// codeword, which is its more probable symbol or the other. The codeword's end moves the
    /// state of the context whose symbol it was.
    ///
    /// Nothing here branches on the data: compressed as it is, no branch predictor foretells
    /// it, and with branches, mispredictions took a good part of Star Ocean's slowest frames.
    #[inline(always)]
    fn next(&mut self, context: usize) -> u16 {
        let state = self.contexts[context];
        let size = usize::from(state >> 8 & 7);
        let run = self.runs[size];
        let word = CODEWORDS[size][(self.bits >> 56) as usize];
        let read = select_unpredictable(run == 0, u32::from(word >> 12), 0);
        let run = select_unpredictable(run == 0, word & 0xFFF, run);
        self.bits <<= read;
        self.len -= read;
        let lps = u16::from(run == 1);
        let left = run.saturating_sub(2);
        self.runs[size] = left;
        let end = u16::from(left == 0) + lps;
        self.contexts[context] = STEPS[usize::from(end)][usize::from(state & 0x7F)];
        state & 1 ^ lps
    }

    /// Whether the next 16 symbols, 8 of context 0 and 8 of context 16 in turn, are 0 and end
    /// no codeword; if so, it goes past them. A row of nothing but 0 after more of the same
    /// mostly has these, and 61% of the rows that Star Ocean unpacks in play are 0.
    #[inline(always)]
    fn zeros(&mut self) -> bool {
        let (even, odd) = (self.contexts[0], self.contexts[16]);
        let sizes = [even, odd].map(|c| usize::from(c >> 8 & 7));
        let symbols = if sizes[0] == sizes[1] { 16 } else { 8 };
        if (even | odd) & 1 != 0 || sizes.iter().any(|&s| self.runs[s] <= 2 * symbols) {
            return false;
        }
        for s in sizes {
            self.runs[s] -= 2 * 8;
        }
        true
    }
}

/// The address after `addr` on the 24-bit A-bus. Whether the S-DD1 goes on into the next bank
/// or wraps in the bank is not known; the games' streams stay in theirs.
fn next_address(addr: u32) -> u32 {
    addr.wrapping_add(1) & 0xFF_FFFF
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first `n` bytes that `data`, at address 0, unpacks to; bytes after it read as 0.
    fn unpack(data: &[u8], n: usize) -> Vec<u8> {
        let fetch = |addr: u32| data.get(addr as usize).copied().unwrap_or(0);
        let mut d = Decompressor::new(0, fetch);
        (0..n).map(|_| d.next(fetch)).collect()
    }

    /// The first `n` bytes that `data`, at address 0, unpacks to as the documentation's
    /// pseudocode has it, which reads the data a bit at a time; bits after it read as 0.
    fn unpack_by_bits(data: &[u8], n: usize) -> Vec<u8> {
        let (planes, contexts) = (data[0] >> 6, data[0] >> 4 & 3);
        let mut at = 4;
        let mut input = || {
            let bit = data.get(at / 8).map_or(0, |b| b >> (7 - at % 8) & 1);
            at += 1;
            bit
        };
        // More probable symbols still to come of each code size, and whether the less probable
        // one follows; each context's state and more probable symbol; each plane's bits.
        let mut runs = [(0u8, false); 8];
        let (mut states, mut mps) = ([0u8; 32], [0u8; 32]);
        let mut prev = [0u16; 8];
        let mut bit = |plane: usize| {
            let p = usize::from(prev[plane]);
            let context = (plane & 1) << 4
                | match contexts {
                    0 => (p >> 6 & 7) << 1 | p & 1,
                    1 => (p >> 7 & 3) << 2 | p & 1,
                    2 => (p >> 6 & 3) << 1 | p & 1,
                    _ => (p >> 7 & 3) << 2 | p & 3,
                };
            let state = usize::from(states[context]);
            let size = CODE_SIZE[state];
            let run = &mut runs[usize::from(size)];
            if *run == (0, false) {
                *run = if input() == 0 { (1 << size, false) } else { (0, true) };
                if run.1 {
                    run.0 = (0..size).fold(0, |n, i| n | (input() ^ 1) << i);
                }
            }
            let mut v = mps[context];
            if run.0 > 0 {
                run.0 -= 1;
                if *run == (0, false) {
                    states[context] = MPS_NEXT[state];
                }
            } else {
                run.1 = false;
                states[context] = LPS_NEXT[state];
                v ^= 1;
                if state < 2 {
                    mps[context] = v;
                }
            }
            prev[plane] = prev[plane] << 1 | u16::from(v);
            v
        };
        let mut out = Vec::new();
        if planes == 3 {
            out.extend((0..n).map(|_| (0..8).fold(0, |v, plane| v | bit(plane) << plane)));
        }
        let pairs = [1, 4, 2, 0][usize::from(planes)];
        while out.len() < n {
            let plane = out.len() / 16 % pairs * 2;
            let row = (0..8).fold([0; 2], |[a, b], _| [a << 1 | bit(plane), b << 1 | bit(plane + 1)]);
            out.extend(row);
        }
        out.truncate(n);
        out
    }

    /// Data of every header, with codewords from short ones to nothing but long runs, whose
    /// rows of 0 go by at once.
    #[test]
    fn data_unpacks_as_by_bits() {
        let mut seed = 0x9E37_79B9u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            (seed >> 11) as u8
        };
        let mut zeros = 0;
        for header in 0..16u8 {
            // A bit of the data is 1 in 1 of 2, 4, ..., 256, or 0 in as many.
            for density in 1..=8 {
                for ones in [0x00, 0xFF] {
                    let mut data: Vec<u8> =
                        (0..2048).map(|_| (0..density).fold(0xFF, |v, _| v & random()) ^ ones).collect();
                    data[0] = header << 4 | data[0] & 0x0F;
                    let out = unpack(&data, 0x1800);
                    assert!(out == unpack_by_bits(&data, 0x1800), "header ${:02X}, density {density}", data[0]);
                    zeros += out.windows(32).filter(|w| w.iter().all(|&b| b == 0)).count();
                }
            }
        }
        assert!(zeros > 0x800, "{zeros} stretches of 32 bytes of 0");
    }

    #[test]
    fn codewords_of_nothing_but_runs_unpack_to_zeros() {
        for header in [0x00, 0x40, 0x80, 0xC0, 0x30] {
            assert!(unpack(&[header], 256).iter().all(|&b| b == 0), "header ${header:02X}");
        }
    }

    /// Two planes, the context of 3 bits above and the last: a less probable symbol as plane
    /// 0's first bit makes 1 plane 0's more probable symbol in context 0, which its even bits
    /// take (their previous bit 0), while its odd bits stay in context 1 with 0, and its 8th
    /// in context 3 (bit 6 of the earlier bits set). Plane 1 has nothing but 0.
    #[test]
    fn a_less_probable_symbol_in_state_0_swaps_the_symbols() {
        assert_eq!(unpack(&[0x08], 2), [0xAA, 0x00]);
    }

    /// 8 bits of a pixel a byte, the first in bit 0: the codewords of sizes 0, 1 and 2 in turn
    /// as the states of contexts 0 (even planes) and 16 (odd planes) move, traced by hand from
    /// the documentation's pseudocode.
    #[test]
    fn bytes_of_a_pixel_take_their_bits_from_the_lowest() {
        assert_eq!(unpack(&[0xC4, 0x76, 0x80], 2), [0xEA, 0x15]);
    }

    /// The same data as 2, 4 or 8 planes: their first 16 bytes are planes 0 and 1 of a tile's
    /// 8 rows; 4 and 8 planes go on to planes 2 and 3, and then back to 0 and 1, or to 4 and 5.
    #[test]
    fn the_planes_take_turns_by_tiles() {
        let mut data: Vec<u8> = (0..512u32).map(|i| (i.wrapping_mul(0x9E37_79B9) >> 13) as u8).collect();
        let mut with = |header: u8| {
            data[0] = header | data[0] & 0x0F;
            unpack(&data, 48)
        };
        let (two, four, eight) = (with(0x00), with(0x80), with(0x40));
        assert_eq!(two[..16], four[..16]);
        assert_eq!(four[..32], eight[..32]);
        assert_ne!(two[16..32], four[16..32], "planes 2 and 3 start with no earlier bits");
        assert_ne!(four[32..48], eight[32..48]);
    }

    #[test]
    fn registers_read_back_their_bits() {
        let mut chip = Sdd1::default();
        assert_eq!(chip.banks, [0, 1, 2, 3]);
        chip.write(0x4804, 0xFF);
        chip.write(0x4800, 0x81);
        chip.write(0x4801, 0x03);
        assert_eq!(chip.read(0x4804), Some(0x8F), "bits 4-6 are not there");
        assert_eq!((chip.read(0x4800), chip.read(0x4801)), (Some(0x81), Some(0x03)));
        assert_eq!(chip.read(0x4802), None);
        assert!(chip.unpacks(0) && !chip.unpacks(1) && !chip.unpacks(7));
        chip.transfer_done(0);
        assert_eq!((chip.dma_enable, chip.dma_next), (0x81, 0x02));
    }
}
