//! The SPC7110's decompressed-data port: $4800-$480C (fullsnes, "SNES Cart SPC7110
//! Decompression I/O Ports"), around the stream decoder in [`super::decomp`].
//!
//! Fullsnes leaves $4805-$4806 and $480B open. What the games do settles them:
//!
//! - A write to $4806 opens the stream, as all three games' routines rely on (Momotarou
//!   Dentetsu Happy's at $C0:0544 writes it and not $4805).
//! - $480B bit 1 makes $4805-$4806 a count of rows to pass over before the first byte: Super
//!   Power League 4's loader at $C0:8ABC sets $480B to 2 exactly when that count is not 0.
//! - The count is in rows of 8 pixels, not in bytes. The same game fetches an animation from
//!   the stream of directory entry $08BD50, at 4 bits a pixel, in pieces of 128 bytes whose
//!   counts go $20, $40, $60...: $20 rows of 4 bytes. At 2 bits a pixel, the stream of entry
//!   $000204 is read 224 bytes at a time from counts $E0 and $150, $70 rows of 2 bytes apart.
//!   Counted in bytes, the batter's number on its title screen and the team's name in the
//!   scoreboard come out as other tiles.

use serde::{Deserialize, Serialize};

use super::data_rom_byte;
use super::decomp::Decoder;

/// $480C bit 7: a stream is ready to be read.
const READY: u8 = 0x80;

/// $480B bit 1: $4805-$4806 count rows of the stream to pass over.
const SKIP: u8 = 0x02;

/// A stream being read out through $4800.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stream {
    decoder: Decoder,
    /// The next byte's place in what is being handed out: a row at 2 bits a pixel, a tile of
    /// 32 bytes at 4.
    at: u8,
    /// The last row, plane by plane.
    row: [u8; 4],
    /// At 4 bits a pixel, the third and fourth planes of the tile's 8 rows, which the port
    /// hands out after the first and second planes of all of them.
    later: [u8; 16],
}

impl Stream {
    fn new(mode: u8, source: u32, rom: &[u8]) -> Self {
        let decoder = Decoder::new(mode, source, |a| data_rom_byte(rom, a));
        Self { decoder, at: 0, row: [0; 4], later: [0; 16] }
    }

    fn decode_row(&mut self, rom: &[u8]) {
        self.decoder.decode_row(|a| data_rom_byte(rom, a));
        self.row = self.decoder.row().to_le_bytes();
    }

    /// Pass over `rows` rows of 8 pixels. At 4 bits a pixel a tile's later planes still have to
    /// be kept, for a skip that ends inside a tile.
    fn skip_rows(&mut self, rows: u16, rom: &[u8]) {
        for _ in 0..rows {
            self.decode_row(rom);
            if self.decoder.bpp() == 4 {
                let at = usize::from(self.at);
                self.later[at] = self.row[2];
                self.later[at + 1] = self.row[3];
                self.at = (self.at + 2) & 15;
            }
        }
    }

    /// The next byte, without allocating: games read long runs of them.
    fn next(&mut self, rom: &[u8]) -> u8 {
        match self.decoder.bpp() {
            1 => {
                self.decode_row(rom);
                self.row[0]
            }
            2 => {
                if self.at == 0 {
                    self.decode_row(rom);
                }
                let value = self.row[usize::from(self.at)];
                self.at ^= 1;
                value
            }
            _ => {
                let at = usize::from(self.at);
                let value = if at >= 16 {
                    self.later[at - 16]
                } else {
                    if at & 1 == 0 {
                        self.decode_row(rom);
                        self.later[at] = self.row[2];
                        self.later[at + 1] = self.row[3];
                    }
                    self.row[at & 1]
                };
                self.at = (self.at + 1) & 31;
                value
            }
        }
    }
}

/// The port's registers and the stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Unpacker {
    /// $4801-$4803: the directory of streams in the data ROM.
    directory: u32,
    /// $4804.
    index: u8,
    /// $4805-$4806.
    skip: u16,
    /// $4807 and $4808, which only hold what is written.
    spare: [u8; 2],
    /// $4809-$480A, counted down by each byte read.
    length: u16,
    /// $480B.
    control: u8,
    stream: Option<Stream>,
}

impl Unpacker {
    pub(super) fn read(&mut self, reg: u16, rom: &[u8]) -> u8 {
        match reg {
            0x4800 => self.next(rom),
            0x4801..=0x4803 => (self.directory >> (8 * (reg - 0x4801))) as u8,
            0x4804 => self.index,
            0x4805 => self.skip as u8,
            0x4806 => (self.skip >> 8) as u8,
            0x4807 | 0x4808 => self.spare[usize::from(reg - 0x4807)],
            0x4809 => self.length as u8,
            0x480A => (self.length >> 8) as u8,
            0x480B => self.control,
            0x480C => {
                if self.stream.is_some() {
                    READY
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    pub(super) fn write(&mut self, reg: u16, value: u8, rom: &[u8]) {
        match reg {
            0x4801..=0x4803 => {
                let shift = 8 * u32::from(reg - 0x4801);
                self.directory = self.directory & !(0xFF << shift) | u32::from(value) << shift;
            }
            0x4804 => self.index = value,
            0x4805 => self.skip = self.skip & 0xFF00 | u16::from(value),
            0x4806 => {
                self.skip = self.skip & 0x00FF | u16::from(value) << 8;
                self.start(rom);
            }
            0x4807 | 0x4808 => self.spare[usize::from(reg - 0x4807)] = value,
            0x4809 => self.length = self.length & 0xFF00 | u16::from(value),
            0x480A => self.length = self.length & 0x00FF | u16::from(value) << 8,
            0x480B => self.control = value,
            _ => {}
        }
    }

    fn next(&mut self, rom: &[u8]) -> u8 {
        let Some(stream) = &mut self.stream else { return 0 };
        self.length = self.length.wrapping_sub(1);
        stream.next(rom)
    }

    /// A write to $4806 opens the stream that the directory entry names: its mode, then its
    /// address, high byte first.
    fn start(&mut self, rom: &[u8]) {
        let entry = self.directory.wrapping_add(u32::from(self.index) * 4) & 0xFF_FFFF;
        let byte = |n: u32| data_rom_byte(rom, entry.wrapping_add(n) & 0xFF_FFFF);
        let (mode, source) = (byte(0), u32::from(byte(1)) << 16 | u32::from(byte(2)) << 8 | u32::from(byte(3)));
        if mode > 2 {
            self.stream = None;
            return;
        }
        let mut stream = Stream::new(mode, source, rom);
        if self.control & SKIP != 0 {
            stream.skip_rows(self.skip, rom);
        }
        self.stream = Some(stream);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spc7110::PROGRAM_SIZE;

    /// What fullsnes's three examples ("SNES Cart SPC7110 Notes") compress.
    const PLAIN: &[u8; 64] = b"Test123.ABCDABCDAAAAAAAAaaaabbbbccccdddd7654321076543210.Test123";

    const MODE_0: &[u8] = &[
        0x68, 0x91, 0x36, 0x15, 0xF8, 0xBF, 0x42, 0x35, 0x2F, 0x67, 0x3D, 0xB7, 0xAA, 0x05, 0xB4, 0xF7, 0x70, 0x7A,
        0x26, 0x20, 0xEA, 0x58, 0x2C, 0x09, 0x61, 0x00, 0xC5, 0x00, 0x8C, 0x6F, 0xFF, 0xD1, 0x42, 0x9D, 0xEE, 0x7F,
        0x72, 0x87, 0xDF, 0xD6, 0x5F, 0x92, 0x65, 0x00, 0x00,
    ];
    const MODE_1: &[u8] = &[
        0x4B, 0xF6, 0x80, 0x1E, 0x3A, 0x4C, 0x42, 0x6C, 0xDA, 0x16, 0x0F, 0xC6, 0x44, 0xED, 0x64, 0x10, 0x77, 0xAF,
        0x50, 0x00, 0x05, 0xC0, 0x01, 0x27, 0x22, 0xB0, 0x83, 0x51, 0x05, 0x32, 0x4A, 0x1E, 0x74, 0x93, 0x08, 0x76,
        0x07, 0xE5, 0x32, 0x12, 0xB4, 0x99, 0x9E, 0x55, 0xA3, 0xF8, 0x00,
    ];
    const MODE_2: &[u8] = &[
        0x13, 0xB3, 0x27, 0xA6, 0xF4, 0x5C, 0xD8, 0xED, 0x6C, 0x6D, 0xF8, 0x76, 0x80, 0xA7, 0x87, 0x20, 0x39, 0x4B,
        0x37, 0x1A, 0xCC, 0x3F, 0xE4, 0x3D, 0xBE, 0x65, 0x2D, 0x89, 0x7E, 0x0B, 0x0A, 0xD3, 0x46, 0xD5, 0x0C, 0x1F,
        0xD3, 0x81, 0xF3, 0xAD, 0xDD, 0xE8, 0x5C, 0xC0, 0xBD, 0x62, 0xAA, 0xCB, 0xF8, 0xB5, 0x38, 0x00,
    ];

    /// An image with a directory at $40 of the data ROM, of the three examples.
    fn image() -> Vec<u8> {
        let mut rom = vec![0; PROGRAM_SIZE + 0x1000];
        for (n, data) in [MODE_0, MODE_1, MODE_2].into_iter().enumerate() {
            let at = 0x100 + 0x100 * n;
            rom[PROGRAM_SIZE + 0x40 + 4 * n..][..4].copy_from_slice(&[n as u8, 0, (at >> 8) as u8, at as u8]);
            rom[PROGRAM_SIZE + at..][..data.len()].copy_from_slice(data);
        }
        rom
    }

    /// Open stream `index` of the example directory, passing over `skip` rows.
    fn open(unpacker: &mut Unpacker, index: u8, skip: u16, rom: &[u8]) {
        unpacker.write(0x4801, 0x40, rom);
        unpacker.write(0x4804, index, rom);
        unpacker.write(0x480B, if skip != 0 { SKIP } else { 0 }, rom);
        unpacker.write(0x4805, skip as u8, rom);
        unpacker.write(0x4806, (skip >> 8) as u8, rom);
    }

    #[test]
    fn the_port_hands_out_each_example() {
        let rom = image();
        for index in 0..3 {
            let mut unpacker = Unpacker::default();
            assert_eq!(unpacker.read(0x480C, &rom), 0);
            open(&mut unpacker, index, 0, &rom);
            assert_eq!(unpacker.read(0x480C, &rom), READY);
            let out: Vec<u8> = (0..64).map(|_| unpacker.read(0x4800, &rom)).collect();
            assert_eq!(out, PLAIN, "stream {index}");
        }
    }

    #[test]
    fn a_skip_counts_rows_of_the_stream() {
        let rom = image();
        // Rows of 1, 2 and 4 bytes: eight of them are 8, 16 and 32 bytes of what the port gives.
        for (index, bytes) in [(0, 8), (1, 16), (2, 32)] {
            let mut unpacker = Unpacker::default();
            open(&mut unpacker, index, 8, &rom);
            let out: Vec<u8> = (bytes..64).map(|_| unpacker.read(0x4800, &rom)).collect();
            assert_eq!(out, PLAIN[bytes..], "stream {index}");
        }
    }

    #[test]
    fn the_skip_register_counts_only_with_its_control_bit() {
        let rom = image();
        let mut unpacker = Unpacker::default();
        unpacker.write(0x4801, 0x40, &rom);
        unpacker.write(0x4805, 8, &rom);
        unpacker.write(0x4806, 0, &rom);
        assert_eq!(unpacker.read(0x4800, &rom), PLAIN[0]);
    }

    #[test]
    fn the_length_counts_down_through_zero() {
        let rom = image();
        let mut unpacker = Unpacker::default();
        open(&mut unpacker, 0, 0, &rom);
        unpacker.write(0x4809, 0, &rom);
        unpacker.write(0x480A, 0, &rom);
        unpacker.read(0x4800, &rom);
        assert_eq!((unpacker.read(0x4809, &rom), unpacker.read(0x480A, &rom)), (0xFF, 0xFF));
    }

    #[test]
    fn nothing_comes_out_before_a_stream_is_opened() {
        let rom = image();
        let mut unpacker = Unpacker::default();
        unpacker.write(0x4809, 5, &rom);
        assert_eq!(unpacker.read(0x4800, &rom), 0);
        assert_eq!(unpacker.read(0x4809, &rom), 5);
    }
}
