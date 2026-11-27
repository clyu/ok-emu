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

/// What is left of the last codeword of a code size.
#[derive(Debug, Clone, Copy, Default)]
struct Run {
    /// More probable symbols still to come.
    mps: u8,
    /// The less probable symbol follows them.
    lps: bool,
}

/// The unpacking of one transfer ("SNES Cart S-DD1 Decompression Algorithm"): the bytes that
/// the compressed data at an address of ROM stands for.
///
/// The data's first byte tells in bits 7-6 how the bytes come from bitplanes, and in bits 5-4
/// which earlier bits of a plane choose the context of its next bit. From its bit 3 on, the
/// data is a stream of bits, the highest of each byte first, of Golomb codewords. Each of the
/// 32 contexts has a state, which gives the code size of its symbols, and a more probable
/// symbol; the contexts whose states have the same code size take their symbols in turn from
/// the codewords of that size.
#[derive(Debug, Clone)]
pub struct Decompressor {
    /// The address of the next byte of compressed data, on the A-bus.
    src: u32,
    /// The byte of compressed data being read, and how many of its bits, the lowest, are
    /// still to be.
    byte: u8,
    bits: u8,
    /// The planes that the bytes take in turn, 2, 4 or 8; 0 for bytes of 8 bits of a pixel.
    planes: u8,
    /// The earlier bits of a plane that choose its context: bits 8-6 or fewer, to bits 3-1 of
    /// the context, and bit 0 or bits 1-0, as they are.
    high_bits: u16,
    low_bits: u16,
    /// What is left of each code size's last codeword.
    runs: [Run; 8],
    /// The bits of each plane so far, the last in bit 0.
    prev: [u16; 8],
    /// Each context's state and more probable symbol.
    states: [u8; 32],
    mps: [u8; 32],
    /// The plane of the next byte, and the row of the tile that it is in.
    plane: u8,
    row: u8,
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
            src: next_address(src),
            byte: header,
            bits: 4,
            planes: [2, 8, 4, 0][usize::from(header >> 6)],
            high_bits,
            low_bits,
            runs: [Run::default(); 8],
            prev: [0; 8],
            states: [0; 32],
            mps: [0; 32],
            plane: 0,
            row: 0,
        }
    }

    /// The next byte ("decompress_byte"). Bytes of planes come in pairs, an even plane's 8
    /// bits of a row of a tile, the first the highest, and the next plane's: the pair's 16
    /// bits alternate between the two. After the 8 rows of a pair of planes, the next pair,
    /// back to planes 0 and 1 after the last. Bytes of 8 bits of a pixel have them from
    /// planes 0 to 7, the first in bit 0.
    pub fn next(&mut self, mut fetch: impl FnMut(u32) -> u8) -> u8 {
        let fetch = &mut fetch;
        if self.planes == 0 {
            let mut raw = 0;
            for plane in 0..8 {
                raw = raw >> 1 | self.plane_bit(plane, fetch) << 7;
            }
            return raw;
        }
        let plane = usize::from(self.plane);
        if plane & 1 == 0 {
            for _ in 0..8 {
                self.plane_bit(plane, fetch);
                self.plane_bit(plane + 1, fetch);
            }
            self.plane += 1;
        } else {
            self.plane -= 1;
            self.row += 1;
            if self.row == 8 {
                self.row = 0;
                self.plane = (self.plane + 2) & (self.planes - 1);
            }
        }
        self.prev[plane] as u8
    }

    /// The next bit of plane `plane` ("GetBit"), in the context that its parity and its
    /// earlier bits give.
    fn plane_bit<F: FnMut(u32) -> u8>(&mut self, plane: usize, fetch: &mut F) -> u8 {
        let prev = self.prev[plane];
        let context = (plane & 1) << 4 | usize::from((prev & self.high_bits) >> 5 | prev & self.low_bits);
        let bit = self.context_bit(context, fetch);
        self.prev[plane] = prev << 1 | u16::from(bit);
        bit
    }

    /// The next bit of context `context` ("ProbGetBit"): the next symbol of its code size's
    /// codeword, which is its more probable symbol or the other. The codeword's end moves the
    /// state of the context whose symbol it was; the less probable symbol in state 0 or 1
    /// becomes the more probable.
    fn context_bit<F: FnMut(u32) -> u8>(&mut self, context: usize, fetch: &mut F) -> u8 {
        let state = usize::from(self.states[context]);
        let size = CODE_SIZE[state];
        let mut run = self.runs[usize::from(size)];
        if run.mps == 0 && !run.lps {
            run = self.codeword(size, fetch);
        }
        let mps = self.mps[context];
        let bit = if run.mps > 0 {
            run.mps -= 1;
            if run.mps == 0 && !run.lps {
                self.states[context] = MPS_NEXT[state];
            }
            mps
        } else {
            run.lps = false;
            self.states[context] = LPS_NEXT[state];
            if state < 2 {
                self.mps[context] ^= 1;
            }
            mps ^ 1
        };
        self.runs[usize::from(size)] = run;
        bit
    }

    /// A codeword of code size `size` ("GetCodeword"): 0 for 2^size more probable symbols,
    /// or 1 and `size` bits more for as many as they give, inverted, the first the lowest,
    /// before a less probable one.
    fn codeword<F: FnMut(u32) -> u8>(&mut self, size: u8, fetch: &mut F) -> Run {
        if self.input_bit(fetch) == 0 {
            return Run { mps: 1 << size, lps: false };
        }
        let mps = (0..size).fold(0, |n, i| n | (self.input_bit(fetch) ^ 1) << i);
        Run { mps, lps: true }
    }

    /// The next bit of compressed data.
    fn input_bit<F: FnMut(u32) -> u8>(&mut self, fetch: &mut F) -> u8 {
        if self.bits == 0 {
            self.byte = fetch(self.src);
            self.src = next_address(self.src);
            self.bits = 8;
        }
        self.bits -= 1;
        self.byte >> self.bits & 1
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
