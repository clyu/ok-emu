//! Cartridge images: the internal header, which says how the board maps the ROM and the
//! SRAM onto the S-CPU's bus, found by scoring the places it can be.
//!
//! References: the SNESdev wiki (<https://snes.nesdev.org/wiki/ROM_header>,
//! <https://snes.nesdev.org/wiki/Memory_map>) and fullsnes ("SNES Cartridges", and "SNES
//! Cart SA-1" for the SA-1's map).

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Length of the header that copier devices put before the ROM: a file whose length is 512
/// more than a multiple of 1 KiB has one.
pub const COPIER_HEADER: usize = 512;

/// Smallest image with a header at $7FC0-$7FFF.
const MIN_LEN: usize = 0x8000;

/// How the board maps the ROM and the SRAM ("map mode", the low bits of $FFD5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MapMode {
    /// Mode 20: 32 KiB of ROM in the upper half of each bank; SRAM in banks $70-$7D.
    LoRom,
    /// Mode 21: 64 KiB of ROM a bank; SRAM at $6000-$7FFF of banks $20-$3F.
    HiRom,
    /// Mode 25: HiROM with up to 8 MiB, the second 4 MiB in banks $00-$7D.
    ExHiRom,
    /// Mode 23: the SA-1's Super MMC maps 1 MiB blocks of ROM, which its registers choose,
    /// LoROM-like in banks $00-$3F and $80-$BF and 64 KiB a bank in $C0-$FF; its BW-RAM is
    /// at $6000-$7FFF of those banks (an 8 KiB block of it) and in banks $40-$4F (see
    /// [`crate::sa1`]).
    Sa1,
}

impl MapMode {
    /// File offset of the header at $00:FFC0 of the bus.
    fn header_offset(self) -> usize {
        match self {
            MapMode::LoRom | MapMode::Sa1 => 0x7FC0,
            MapMode::HiRom => 0xFFC0,
            MapMode::ExHiRom => 0x40_FFC0,
        }
    }

    /// The low nibble of the map mode byte that names it.
    fn code(self) -> u8 {
        match self {
            MapMode::LoRom => 0,
            MapMode::HiRom => 1,
            MapMode::Sa1 => 3,
            MapMode::ExHiRom => 5,
        }
    }
}

impl fmt::Display for MapMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            MapMode::LoRom => "LoROM",
            MapMode::HiRom => "HiROM",
            MapMode::ExHiRom => "ExHiROM",
            MapMode::Sa1 => "SA-1",
        })
    }
}

/// Video timing, from the country code of the header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Region {
    /// 60 Hz, 262 lines.
    #[default]
    Ntsc,
    /// 50 Hz, 312 lines.
    Pal,
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Region::Ntsc => "NTSC",
            Region::Pal => "PAL",
        })
    }
}

/// What cannot be loaded.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CartError {
    #[error("image too small for a SNES ROM: {0} bytes")]
    TooSmall(usize),
    #[error("no SNES ROM header found at $7FC0, $FFC0 or $40FFC0")]
    NoHeader,
    #[error("the cartridge has a {0}, which oksfc does not emulate")]
    Coprocessor(&'static str),
}

/// Reading a file failed, or the image in it.
#[derive(Debug, Error)]
pub enum LoadError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Cart(#[from] CartError),
}

/// The header, as far as running the game needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// The title, its trailing spaces cut.
    pub title: String,
    pub map: MapMode,
    /// The map mode byte says the game may run its code from ROM at 6 master cycles an
    /// access (it still has to switch MEMSEL on).
    pub fast_rom: bool,
    /// The chipset byte ($FFD6).
    pub chipset: u8,
    /// SRAM in bytes.
    pub sram_size: usize,
    /// The SRAM keeps its contents with a battery.
    pub battery: bool,
    /// The country code ($FFD9).
    pub country: u8,
    pub version: u8,
    pub checksum: u16,
    pub complement: u16,
}

/// A cartridge: its ROM image and the header that says how the board maps it.
#[derive(Clone, PartialEq, Eq)]
pub struct Cartridge {
    /// The ROM without a copier header.
    pub rom: Vec<u8>,
    pub header: Header,
    /// SHA-1 of [`Cartridge::rom`].
    pub sha1: [u8; 20],
}

impl fmt::Debug for Cartridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cartridge").field("rom", &self.rom.len()).field("header", &self.header).finish()
    }
}

/// Where a byte of the bus lies on the cartridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CartTarget {
    Rom(usize),
    Sram(usize),
}

/// How a board maps its memories onto the S-CPU's bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Board {
    pub map: MapMode,
    pub rom_size: usize,
    /// SRAM, or the SA-1's BW-RAM, in bytes.
    pub sram_size: usize,
    /// The SA-1's Super MMC: the ROM blocks of banks C, D, E and F ($2220-$2223), and the
    /// 8 KiB block of BW-RAM at $6000 ($2224, BMAPS). Other boards have none; these are the
    /// values at power-on.
    pub banks: [u8; 4],
    pub bw_block: u8,
}

/// The SA-1's Super MMC registers at power-on: banks C to F show blocks 0 to 3.
pub const SA1_BANKS: [u8; 4] = [0, 1, 2, 3];

impl Cartridge {
    /// Parse an image, which may start with a copier header.
    pub fn from_bytes(data: &[u8]) -> Result<Self, CartError> {
        let rom = if data.len() % 1024 == COPIER_HEADER { &data[COPIER_HEADER..] } else { data };
        if rom.len() < MIN_LEN {
            return Err(CartError::TooSmall(rom.len()));
        }
        let (map, _) = [MapMode::LoRom, MapMode::Sa1, MapMode::HiRom, MapMode::ExHiRom]
            .into_iter()
            .filter_map(|m| score(rom, m).map(|s| (m, s)))
            // The first of the best: LoROM wins a tie.
            .fold(None, |best: Option<(MapMode, i32)>, (m, s)| match best {
                Some((_, b)) if b >= s => best,
                _ => Some((m, s)),
            })
            .ok_or(CartError::NoHeader)?;
        let mut header = parse_header(rom, map);
        if matches!(map, MapMode::LoRom | MapMode::Sa1) {
            // The SA-1 maps the board whose chipset names it, whatever map mode the header
            // gives; and only such a board.
            header.map = if is_sa1(&header) { MapMode::Sa1 } else { MapMode::LoRom };
        }
        if let Some(chip) = coprocessor(&header) {
            return Err(CartError::Coprocessor(chip));
        }
        let mut sha = sha1_smol::Sha1::new();
        sha.update(rom);
        Ok(Self { rom: rom.to_vec(), header, sha1: sha.digest().bytes() })
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, LoadError> {
        Ok(Self::from_bytes(&std::fs::read(path)?)?)
    }

    pub fn sha1_hex(&self) -> String {
        self.sha1.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The video timing that the country code calls for.
    pub fn region(&self) -> Region {
        match self.header.country {
            // Europe and the countries of PAL TV sets, and Australia.
            0x02..=0x0C | 0x11 => Region::Pal,
            _ => Region::Ntsc,
        }
    }

    pub fn board(&self) -> Board {
        Board {
            map: self.header.map,
            rom_size: self.rom.len(),
            sram_size: self.header.sram_size,
            banks: SA1_BANKS,
            bw_block: 0,
        }
    }

    /// See [`Board::target`].
    pub fn target(&self, addr: u32) -> Option<CartTarget> {
        self.board().target(addr)
    }
}

impl Board {
    /// What the cartridge puts at `addr` of the S-CPU's bus (A-bus, 24 bits), if anything.
    /// The S-CPU's own regions (WRAM, I/O) are not asked: banks $00-$3F and $80-$BF below
    /// $8000 are the cartridge's only at $6000-$7FFF.
    pub fn target(&self, addr: u32) -> Option<CartTarget> {
        let bank = (addr >> 16) as usize & 0xFF;
        let a = addr as usize & 0xFFFF;
        let rom = |offset: usize| Some(CartTarget::Rom(mirror(offset, self.rom_size)));
        let sram = |offset: usize| {
            let size = self.sram_size;
            (size > 0).then(|| CartTarget::Sram(offset % size))
        };
        let system = bank & 0x40 == 0 && a < 0x8000;
        match self.map {
            MapMode::LoRom => {
                let b = bank & 0x7F;
                if (0x70..0x7E).contains(&b) && a < 0x8000 {
                    // SRAM; a LoROM board with none leaves the space open.
                    if self.sram_size > 0 { sram((b - 0x70) * 0x8000 + a) } else { None }
                } else if (0x7E..0x80).contains(&bank) || (system && a < 0x8000) {
                    None
                } else if a >= 0x8000 {
                    rom(b * 0x8000 + (a - 0x8000))
                } else {
                    // $40-$6F and $C0-$EF below $8000: the upper half's ROM again.
                    rom(b * 0x8000 + a)
                }
            }
            MapMode::Sa1 => {
                if system {
                    if (0x6000..0x8000).contains(&a) {
                        sram(usize::from(self.bw_block & 0x1F) * 0x2000 + (a - 0x6000))
                    } else {
                        None
                    }
                } else if bank & 0x40 == 0 || bank >= 0xC0 {
                    rom(sa1_rom_offset(addr, self.banks))
                } else if bank < 0x50 {
                    sram((bank & 0x0F) << 16 | a)
                } else {
                    None
                }
            }
            MapMode::HiRom | MapMode::ExHiRom => {
                let ex = self.map == MapMode::ExHiRom;
                // ExHiROM: the first 4 MiB in banks $80-$FF, the rest in $00-$7D.
                let high = if ex && bank & 0x80 == 0 { 0x40_0000 } else { 0 };
                if system {
                    if bank & 0x20 != 0 && (0x6000..0x8000).contains(&a) {
                        sram((bank & 0x1F) * 0x2000 + (a - 0x6000))
                    } else {
                        None
                    }
                } else if (0x7E..0x80).contains(&bank) {
                    None
                } else {
                    rom(high + (bank & 0x3F) * 0x1_0000 + a)
                }
            }
        }
    }
}

/// The offset in ROM, before [`mirror`], that the SA-1's Super MMC gives ROM address `addr`
/// (of banks $00-$3F and $80-$BF at $8000-$FFFF, or of banks $C0-$FF) with its registers
/// `banks` (CXB to FXB). Banks $C0-$CF show bank C's 1 MiB block (bits 0-2), $D0-$DF D's and
/// so on, 64 KiB a bank; banks $00-$1F show bank C's block too if its bit 7 is set, else
/// block 0, 32 KiB a bank in their upper halves, $20-$3F D's or block 1, $80-$9F E's or block
/// 2, $A0-$BF F's or block 3.
pub fn sa1_rom_offset(addr: u32, banks: [u8; 4]) -> usize {
    let bank = (addr >> 16) as usize & 0xFF;
    let a = addr as usize & 0xFFFF;
    if bank >= 0xC0 {
        usize::from(banks[(bank >> 4) & 3] & 7) << 20 | (bank & 0x0F) << 16 | a
    } else {
        let i = (bank >> 5) & 1 | (bank >> 6) & 2;
        let block = if banks[i] & 0x80 != 0 { usize::from(banks[i] & 7) } else { i };
        block << 20 | (bank & 0x1F) << 15 | (a & 0x7FFF)
    }
}

/// `offset` within ROM of `size` bytes as the board's chips decode it. A board with a ROM of
/// a size that is no power of two has a chip of the largest power of two below it and one or
/// more smaller ones after; each chip repeats over the part of the space it decodes.
pub fn mirror(mut offset: usize, mut size: usize) -> usize {
    if size == 0 {
        return 0;
    }
    let mut base = 0;
    let mut mask = 1 << 24;
    while offset >= size {
        while offset & mask == 0 {
            mask >>= 1;
        }
        offset -= mask;
        if size > mask {
            size -= mask;
            base += mask;
        }
        mask >>= 1;
    }
    base + offset
}

/// The header of `rom` read as `map` would place it.
fn parse_header(rom: &[u8], map: MapMode) -> Header {
    let h = &rom[map.header_offset()..map.header_offset() + 0x40];
    let title: String = h[..21].iter().map(|&b| if (0x20..0x7F).contains(&b) { b as char } else { '?' }).collect();
    let chipset = h[0x16];
    let has_ram = chipset & 0x0F != 0 && chipset & 0x0F != 3 && chipset & 0x0F != 6;
    Header {
        title: title.trim_end().to_owned(),
        map,
        fast_rom: h[0x15] & 0x10 != 0,
        chipset,
        sram_size: if has_ram && h[0x18] > 0 && h[0x18] <= 8 { 1024 << h[0x18] } else { 0 },
        battery: matches!(chipset & 0x0F, 2 | 5 | 6),
        country: h[0x19],
        version: h[0x1B],
        complement: u16::from_le_bytes([h[0x1C], h[0x1D]]),
        checksum: u16::from_le_bytes([h[0x1E], h[0x1F]]),
    }
}

/// The chipset byte names an SA-1 (high nibble 3) with the ROM (low nibble 3 or more).
fn is_sa1(h: &Header) -> bool {
    h.chipset >> 4 == 3 && h.chipset & 0x0F >= 3
}

/// The enhancement chip that the header asks for, if it is one oksfc does not emulate.
fn coprocessor(h: &Header) -> Option<&'static str> {
    if h.chipset & 0x0F < 3 || h.map == MapMode::Sa1 && is_sa1(h) {
        return None;
    }
    Some(match h.chipset >> 4 {
        0x0 => "DSP coprocessor",
        0x1 => "Super FX",
        0x2 => "OBC1",
        0x3 => "SA-1",
        0x4 => "S-DD1",
        0x5 => "S-RTC",
        0xE => "Super Game Boy or Satellaview interface",
        0xF => "custom chip (SPC7110, Cx4 or ST01x)",
        _ => "enhancement chip",
    })
}

/// How much the bytes where `map` puts the header look like one; `None` if the image has no
/// header there or the reset vector points below the ROM.
fn score(rom: &[u8], map: MapMode) -> Option<i32> {
    let at = map.header_offset();
    let h = rom.get(at..at + 0x40)?;
    let reset = u16::from_le_bytes([h[0x3C], h[0x3D]]);
    if reset < 0x8000 {
        return None;
    }
    let mut score = 0;
    let checksum = u16::from_le_bytes([h[0x1E], h[0x1F]]);
    let complement = u16::from_le_bytes([h[0x1C], h[0x1D]]);
    if checksum ^ complement == 0xFFFF {
        score += 8;
    }
    let mode = h[0x15];
    if mode & 0xE0 == 0x20 {
        score += 2;
        if mode & 0x0F == map.code() {
            score += 4;
        }
    }
    if h[0x17] >= 0x07 && h[0x17] <= 0x0D {
        score += 1;
    }
    if h[0x18] <= 0x07 {
        score += 1;
    }
    if h[0x19] <= 0x14 {
        score += 1;
    }
    if h[..21].iter().all(|&b| (0x20..0x7F).contains(&b)) {
        score += 2;
    }
    // The first instruction at the reset vector, in this mode's ROM at bank $00.
    let offset = match map {
        MapMode::LoRom | MapMode::Sa1 => usize::from(reset) - 0x8000,
        MapMode::HiRom => usize::from(reset),
        MapMode::ExHiRom => 0x40_0000 + usize::from(reset),
    };
    match rom.get(offset) {
        // SEI, CLC, SEP, REP, JML, JMP, STZ, LDX #, LDA #.
        Some(0x78 | 0x18 | 0xE2 | 0xC2 | 0x5C | 0x4C | 0x9C | 0xA2 | 0xA9) => score += 4,
        // BRK, COP, STP, WDM, or bytes of an erased chip: not where a game starts.
        Some(0x00 | 0x02 | 0xDB | 0x42 | 0xFF) => score -= 4,
        _ => {}
    }
    // An ExHiROM header only exists in an image larger than 4 MiB; a LoROM one is found in
    // every image, so HiROM needs the image to reach its header's 64 KiB.
    if map == MapMode::ExHiRom && rom.len() <= 0x40_0000 {
        return None;
    }
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image of `size` bytes with a header for `map` and a reset vector at $8000 whose
    /// code starts with SEI.
    pub fn image(map: MapMode, size: usize, chipset: u8, sram: u8) -> Vec<u8> {
        let mut rom = vec![0xFFu8; size];
        let at = map.header_offset();
        rom[at..at + 21].copy_from_slice(b"OKSFC TEST           ");
        rom[at + 0x15] = 0x20 | map.code();
        rom[at + 0x16] = chipset;
        rom[at + 0x17] = 0x0A;
        rom[at + 0x18] = sram;
        rom[at + 0x19] = 0x01;
        rom[at + 0x1C..at + 0x20].copy_from_slice(&[0x34, 0x12, 0xCB, 0xED]);
        rom[at + 0x3C..at + 0x3E].copy_from_slice(&[0x00, 0x80]);
        let code = match map {
            MapMode::LoRom | MapMode::Sa1 => 0,
            MapMode::HiRom => 0x8000,
            MapMode::ExHiRom => 0x40_8000,
        };
        rom[code] = 0x78;
        rom
    }

    #[test]
    fn the_header_tells_the_map_mode() {
        for (map, size) in [(MapMode::LoRom, 0x8_0000), (MapMode::HiRom, 0x10_0000), (MapMode::ExHiRom, 0x60_0000)] {
            let cart = Cartridge::from_bytes(&image(map, size, 0x02, 0x03)).unwrap();
            assert_eq!(cart.header.map, map);
            assert_eq!(cart.header.title, "OKSFC TEST");
            assert_eq!(cart.header.sram_size, 8 * 1024);
            assert!(cart.header.battery);
            assert_eq!(cart.region(), Region::Ntsc);
        }
    }

    #[test]
    fn a_copier_header_is_skipped_and_not_hashed() {
        let rom = image(MapMode::LoRom, 0x8_0000, 0, 0);
        let mut file = vec![0u8; COPIER_HEADER];
        file.extend_from_slice(&rom);
        let (plain, copied) = (Cartridge::from_bytes(&rom).unwrap(), Cartridge::from_bytes(&file).unwrap());
        assert_eq!(copied.rom, rom);
        assert_eq!(copied.sha1, plain.sha1);
    }

    #[test]
    fn coprocessors_are_refused() {
        let rom = image(MapMode::LoRom, 0x8_0000, 0x15, 0x05);
        assert_eq!(Cartridge::from_bytes(&rom), Err(CartError::Coprocessor("Super FX")));
        assert_eq!(Cartridge::from_bytes(&[0; 100]), Err(CartError::TooSmall(100)));
    }

    #[test]
    fn lorom_maps_32_kib_banks_and_sram() {
        let cart = Cartridge::from_bytes(&image(MapMode::LoRom, 0x10_0000, 0x02, 0x03)).unwrap();
        assert_eq!(cart.target(0x00_8000), Some(CartTarget::Rom(0)));
        assert_eq!(cart.target(0x81_9234), Some(CartTarget::Rom(0x9234)));
        assert_eq!(cart.target(0x40_1234), Some(CartTarget::Rom(0x10_1234 % 0x10_0000)));
        assert_eq!(cart.target(0x20_FFFF), Some(CartTarget::Rom(0x7FFF)), "1 MiB repeats");
        assert_eq!(cart.target(0x00_6000), None);
        assert_eq!(cart.target(0x70_0000), Some(CartTarget::Sram(0)));
        assert_eq!(cart.target(0x70_2001), Some(CartTarget::Sram(1)), "8 KiB repeats");
        assert_eq!(cart.target(0xF1_0005), Some(CartTarget::Sram(5)));
        assert_eq!(cart.target(0x7E_8000), None, "WRAM");
    }

    #[test]
    fn hirom_maps_64_kib_banks_and_sram_at_6000() {
        let cart = Cartridge::from_bytes(&image(MapMode::HiRom, 0x20_0000, 0x02, 0x01)).unwrap();
        assert_eq!(cart.target(0xC0_0000), Some(CartTarget::Rom(0)));
        assert_eq!(cart.target(0x00_8000), Some(CartTarget::Rom(0x8000)));
        assert_eq!(cart.target(0x41_0010), Some(CartTarget::Rom(0x1_0010)));
        assert_eq!(cart.target(0x00_7000), None, "no SRAM below bank $20");
        assert_eq!(cart.target(0x20_6000), Some(CartTarget::Sram(0)));
        assert_eq!(cart.target(0xA1_6801), Some(CartTarget::Sram(0x2801 % 0x800)), "2 KiB repeats");
        let ex = Cartridge::from_bytes(&image(MapMode::ExHiRom, 0x60_0000, 0, 0)).unwrap();
        assert_eq!(ex.target(0xC0_0000), Some(CartTarget::Rom(0)));
        assert_eq!(ex.target(0x40_0000), Some(CartTarget::Rom(0x40_0000)));
        assert_eq!(ex.target(0x00_FFC0), Some(CartTarget::Rom(0x40_FFC0)));
        assert_eq!(ex.target(0x80_FFC0), Some(CartTarget::Rom(0xFFC0)));
    }

    #[test]
    fn an_sa1_chipset_makes_an_sa1_board() {
        let cart = Cartridge::from_bytes(&image(MapMode::Sa1, 0x40_0000, 0x35, 0x05)).unwrap();
        assert_eq!(cart.header.map, MapMode::Sa1);
        assert_eq!(cart.header.sram_size, 32 * 1024);
        assert!(cart.header.battery);
        // A LoROM header with the SA-1's chipset, and the SA-1's map mode without it.
        let mut rom = image(MapMode::LoRom, 0x8_0000, 0x34, 0x03);
        assert_eq!(Cartridge::from_bytes(&rom).unwrap().header.map, MapMode::Sa1);
        rom[0x7FD6] = 0x02;
        rom[0x7FD5] = 0x23;
        assert_eq!(Cartridge::from_bytes(&rom).unwrap().header.map, MapMode::LoRom);
    }

    #[test]
    fn the_super_mmc_maps_blocks_of_1_mib() {
        let mut board = Cartridge::from_bytes(&image(MapMode::Sa1, 0x40_0000, 0x35, 0x05)).unwrap().board();
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0x21_8000), Some(CartTarget::Rom(0x10_8000)), "bank D: block 1");
        assert_eq!(board.target(0x9F_FFFF), Some(CartTarget::Rom(0x2F_FFFF)), "bank E: block 2");
        assert_eq!(board.target(0xF1_0000), Some(CartTarget::Rom(0x31_0000)), "bank F at $F0: block 3");
        board.banks = [0x83, 0x00, 0x02, 0x03];
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0x30_0000)), "bit 7: CXB's block");
        assert_eq!(board.target(0xC0_0000), Some(CartTarget::Rom(0x30_0000)));
        assert_eq!(board.target(0x20_8000), Some(CartTarget::Rom(0x10_0000)), "bit 7 clear: block 1");
        assert_eq!(board.target(0xD0_0000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0x40_1234), Some(CartTarget::Sram(0x1234)), "BW-RAM");
        assert_eq!(board.target(0x00_6010), Some(CartTarget::Sram(0x10)));
        board.bw_block = 3;
        assert_eq!(board.target(0x80_7FFF), Some(CartTarget::Sram(0x7FFF)), "BMAPS's block");
        assert_eq!(board.target(0x00_3000), None, "I-RAM is the chip's");
        assert_eq!(board.target(0x60_0000), None, "the bitmap view is the SA-1's");
    }

    #[test]
    fn rom_of_no_power_of_two_repeats_its_last_chip() {
        // 3 MiB: a 2 MiB chip and a 1 MiB one, which also answers in the fourth MiB.
        let size = 0x30_0000;
        assert_eq!(mirror(0x10_0000, size), 0x10_0000);
        assert_eq!(mirror(0x28_0000, size), 0x28_0000);
        assert_eq!(mirror(0x38_0000, size), 0x28_0000);
        // 1.25 MiB: 1 MiB, then 256 KiB repeated over the second MiB.
        assert_eq!(mirror(0x1C_0000, 0x14_0000), 0x10_0000);
        assert_eq!(mirror(0x50_0001, 0x10_0000), 1);
    }
}
