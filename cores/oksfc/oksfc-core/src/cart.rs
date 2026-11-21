//! Cartridge images: the internal header, which says how the board maps the ROM and the
//! SRAM onto the S-CPU's bus, found by scoring the places it can be; and the firmware of a
//! DSP-1 board's µPD77C25, which [`Cartridge::load`] looks for next to the ROM.
//!
//! References: the SNESdev wiki (<https://snes.nesdev.org/wiki/ROM_header>,
//! <https://snes.nesdev.org/wiki/Memory_map>) and fullsnes ("SNES Cartridges", "SNES Cart
//! SA-1" for the SA-1's map, and "SNES Cart DSP-n/ST010/ST011" for the DSP-1's).

use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::spc7110::{DATA_BANKS, PROGRAM_SIZE};
use crate::upd77c25::{Firmware, FirmwareError, Port};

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
    /// Mode 2A: HiROM whose banks $D0-$FF show the blocks of data ROM that the SPC7110's
    /// registers choose (see [`crate::spc7110`]).
    Spc7110,
}

impl MapMode {
    /// File offset of the header at $00:FFC0 of the bus.
    fn header_offset(self) -> usize {
        match self {
            MapMode::LoRom | MapMode::Sa1 => 0x7FC0,
            MapMode::HiRom | MapMode::Spc7110 => 0xFFC0,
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
            MapMode::Spc7110 => 0xA,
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
            MapMode::Spc7110 => "SPC7110",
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
    #[error("{}: {source}", path.display())]
    Firmware { path: PathBuf, source: FirmwareError },
}

/// The firmware of a DSP-1 board's µPD77C25: the DSP-1's (the DSP-1A's is the same) or that
/// of the DSP-1B, which fixes bugs of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DspChip {
    Dsp1,
    Dsp1b,
}

impl DspChip {
    /// The name of the files that hold it, without their extensions: `dsp1.bin`, or
    /// `dsp1.program.bin` and `dsp1.data.bin`.
    pub fn file_stem(self) -> &'static str {
        match self {
            DspChip::Dsp1 => "dsp1",
            DspChip::Dsp1b => "dsp1b",
        }
    }

    /// The other revision.
    pub fn other(self) -> Self {
        match self {
            DspChip::Dsp1 => DspChip::Dsp1b,
            DspChip::Dsp1b => DspChip::Dsp1,
        }
    }
}

impl fmt::Display for DspChip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DspChip::Dsp1 => "DSP-1",
            DspChip::Dsp1b => "DSP-1B",
        })
    }
}

/// The DSP-1 of a board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dsp {
    /// The firmware that the game came with.
    pub chip: DspChip,
    /// The firmware that runs, and whose it is: the game's, or the other's if only that one
    /// is there ([`Cartridge::load`]). None for an image that was not loaded from a file.
    pub firmware: Option<(DspChip, Firmware)>,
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
    /// The DSP-1, on a board that has one.
    pub dsp: Option<Dsp>,
}

impl fmt::Debug for Cartridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cartridge")
            .field("rom", &self.rom.len())
            .field("header", &self.header)
            .field("dsp", &self.dsp)
            .finish()
    }
}

/// Where a byte of the bus lies on the cartridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CartTarget {
    Rom(usize),
    Sram(usize),
    /// A register of the DSP-1's µPD77C25.
    Dsp(Port),
    /// The SPC7110's decompressed data, which bank $50 shows as $4800 does.
    Spc7110Data,
}

/// Where a DSP-1 board puts the µPD77C25's DR and SR, in banks $00-$7F and again in $80-$FF
/// (fullsnes, "DSPn/ST010/ST011 - SNES I/O Ports").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DspMap {
    /// LoROM of up to 1 MiB: $8000-$FFFF of banks `first_bank` to $3F ($30, or $20 on the
    /// boards with SRAM), A14 choosing SR.
    LoRom { first_bank: u8 },
    /// LoROM of 2 MiB: $0000-$7FFF of banks $60-$6F, A14 choosing SR.
    LoRom2M,
    /// HiROM: $6000-$7FFF of banks $00-$1F, A12 choosing SR.
    HiRom,
}

impl DspMap {
    /// The register at `addr`, if it is one.
    fn port(self, addr: u32) -> Option<Port> {
        let bank = (addr >> 16) as u8 & 0x7F;
        let a = addr as u16;
        let (banks, range, status) = match self {
            DspMap::LoRom { first_bank } => (first_bank..=0x3F, 0x8000..=0xFFFF, 0x4000),
            DspMap::LoRom2M => (0x60..=0x6F, 0x0000..=0x7FFF, 0x4000),
            DspMap::HiRom => (0x00..=0x1F, 0x6000..=0x7FFF, 0x1000),
        };
        let port = if a & status != 0 { Port::Status } else { Port::Data };
        (banks.contains(&bank) && range.contains(&a)).then_some(port)
    }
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
    /// The DSP-1's registers, on a board that has one.
    pub dsp: Option<DspMap>,
    /// The SPC7110's windows: the 1 MiB blocks of data ROM in banks $D0-$DF, $E0-$EF and
    /// $F0-$FF ($4831-$4833). These are the values at power-on on other boards too.
    pub data_banks: [u8; 3],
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
        let (map, _) = [MapMode::LoRom, MapMode::Sa1, MapMode::HiRom, MapMode::Spc7110, MapMode::ExHiRom]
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
        if matches!(map, MapMode::HiRom | MapMode::Spc7110) {
            // Likewise the SPC7110, whose chipset byte other custom chips share.
            header.map = if is_spc7110(rom, &header) { MapMode::Spc7110 } else { MapMode::HiRom };
        }
        let dsp = coprocessor(&header)?.map(|chip| Dsp { chip, firmware: None });
        let mut sha = sha1_smol::Sha1::new();
        sha.update(rom);
        Ok(Self { rom: rom.to_vec(), header, sha1: sha.digest().bytes(), dsp })
    }

    /// Load the image in the file at `path`, and for a board with a DSP-1 its firmware from
    /// the same directory: the file of the firmware that the game came with
    /// ([`DspChip::file_stem`]), or else of the other, or none if neither is there.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, LoadError> {
        let path = path.as_ref();
        let mut cart = Self::from_bytes(&std::fs::read(path)?)?;
        if let Some(dsp) = &mut cart.dsp {
            let dir = path.parent().unwrap_or(Path::new("."));
            for chip in [dsp.chip, dsp.chip.other()] {
                if let Some(firmware) = read_firmware(dir, chip)? {
                    dsp.firmware = Some((chip, firmware));
                    break;
                }
            }
        }
        Ok(cart)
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
            dsp: self.dsp.as_ref().map(|_| match self.header.map {
                MapMode::HiRom => DspMap::HiRom,
                _ if self.rom.len() > 0x10_0000 => DspMap::LoRom2M,
                _ => DspMap::LoRom { first_bank: if self.header.sram_size > 0 { 0x20 } else { 0x30 } },
            }),
            data_banks: DATA_BANKS,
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
        if let Some(port) = self.dsp.and_then(|m| m.port(addr)) {
            return Some(CartTarget::Dsp(port));
        }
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
            MapMode::Spc7110 => {
                if system {
                    if (0x6000..0x8000).contains(&a) { sram(a - 0x6000) } else { None }
                } else if bank == 0x50 {
                    Some(CartTarget::Spc7110Data)
                } else if bank & 0x40 == 0 || bank >= 0xC0 {
                    Some(CartTarget::Rom(spc7110_rom_offset(addr, self.data_banks, self.rom_size)))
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

/// The offset in an image of `rom_size` bytes of ROM address `addr` of an SPC7110 board, whose
/// registers $4831-$4833 hold `banks`.
///
/// The image is the 1 MiB of program ROM followed by the data ROM. Banks $C0-$CF show the
/// program ROM, and $D0-$DF, $E0-$EF and $F0-$FF the 1 MiB block of the data ROM that $4831,
/// $4832 and $4833 choose (fullsnes, "SPC7110 Memory and I/O Map"). A register counts blocks of
/// the data ROM, not of the image: Far East of Eden Zero sets them to 1, 2 and 3 ($C0:0020) and
/// reads a table of 3-byte pointers at $FE:F8FA ($C0:38B1), which is at $4EF8FA of the image.
///
/// Banks $00-$3F and $80-$BF show the upper halves of the banks $C0-$FF with the same low six
/// bits, which fullsnes gives as "probably". The games confirm it for bank $00 (the vectors) and
/// $80-$8F: Zero calls its check program at $8F:E006 ($C1:05A5), which is at $0FE006. Their check
/// programs and the stretches of play tried do not depend on $01-$0F, $10-$3F or $90-$BF.
///
/// Nor do they depend on a block past the end of the data ROM, or on a register above 3, the
/// highest value that the games' direct writes to them store. A block past the end repeats as
/// the chips decode it ([`mirror`]), as the chip's own reads of the data ROM do, and a register's
/// low four bits count, which with a block's 20 bits make the 24 bits of the data ROM addresses
/// at $4811-$4813.
pub fn spc7110_rom_offset(addr: u32, banks: [u8; 3], rom_size: usize) -> usize {
    let bank = (addr >> 16) as usize;
    let in_block = (bank & 0x0F) << 16 | addr as usize & 0xFFFF;
    let window = (bank >> 4) & 3;
    if window == 0 || rom_size <= PROGRAM_SIZE {
        return mirror(in_block, rom_size.min(PROGRAM_SIZE));
    }
    let block = usize::from(banks[window - 1] & 0x0F);
    PROGRAM_SIZE + mirror(block << 20 | in_block, rom_size - PROGRAM_SIZE)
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
        // 9: with the battery, a real-time clock.
        battery: matches!(chipset & 0x0F, 2 | 5 | 6 | 9),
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

/// Whether the cartridge `rom`, with header `h`, is an SPC7110 board. Fullsnes ("SNES Cartridge
/// ROM Header") gives it three marks, which all three games carry: map mode $A in $FFD5 (with
/// bit 5 set and bits 7-6 clear, the speed in bit 4 being free); chipset $F5, or $F9 with the
/// RTC-4513; and, as chipsets $Fx are "custom" chips told apart by it, sub-type 0 in $FFBF
/// (1 is the ST010/ST011, 2 the ST018, $10 the Cx4).
fn is_spc7110(rom: &[u8], h: &Header) -> bool {
    let at = MapMode::Spc7110.header_offset();
    rom[at + 0x15] & 0xEF == 0x20 | MapMode::Spc7110.code() && matches!(h.chipset, 0xF5 | 0xF9) && rom[at - 1] == 0
}

/// The DSP-1 that the header asks for, if any; an error for an enhancement chip that oksfc
/// does not emulate.
fn coprocessor(h: &Header) -> Result<Option<DspChip>, CartError> {
    if h.chipset & 0x0F < 3 || h.map == MapMode::Sa1 && is_sa1(h) || h.map == MapMode::Spc7110 {
        return Ok(None);
    }
    if h.chipset >> 4 == 0 && h.map != MapMode::ExHiRom {
        return dsp_chip(&h.title).map(Some);
    }
    Err(CartError::Coprocessor(match h.chipset >> 4 {
        0x0 => "DSP coprocessor on an ExHiROM board",
        0x1 => "Super FX",
        0x2 => "OBC1",
        0x3 => "SA-1",
        0x4 => "S-DD1",
        0x5 => "S-RTC",
        0xE => "Super Game Boy or Satellaview interface",
        0xF => "custom chip (Cx4 or ST01x)",
        _ => "enhancement chip",
    }))
}

/// The firmware of the µPD77C25 that the game titled `title` came with, as the header does not
/// tell (fullsnes, "List of Games using that chips"). Pilotwings came with the DSP-1, whose
/// bug in command $28 shows in its demo; the other games get the DSP-1B, the later revision,
/// as of the games that came with the DSP-1 fullsnes names no other that shows its bugs. The
/// games with a DSP-2, DSP-3 or DSP-4, the same chip with firmware of their own, which oksfc
/// does not run, are told by their titles too: Dungeon Master, SD Gundam GX and Top Gear
/// 3000.
fn dsp_chip(title: &str) -> Result<DspChip, CartError> {
    Ok(match title {
        "PILOTWINGS" => DspChip::Dsp1,
        t if t.starts_with("DUNGEON MASTER") => return Err(CartError::Coprocessor("DSP-2")),
        t if t.contains("GUNDAM GX") => return Err(CartError::Coprocessor("DSP-3")),
        t if t.contains("TOP GEAR 3000") || t.contains("TG3000") => return Err(CartError::Coprocessor("DSP-4")),
        _ => DspChip::Dsp1b,
    })
}

/// The firmware of `chip` in `dir`: `<stem>.bin` with both ROMs, or else `<stem>.program.bin`
/// and `<stem>.data.bin` ([`DspChip::file_stem`]); `None` if neither is there.
fn read_firmware(dir: &Path, chip: DspChip) -> Result<Option<Firmware>, LoadError> {
    let stem = chip.file_stem();
    let read = |name: &str| match std::fs::read(dir.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let bad = |name: &str| {
        let path = dir.join(name);
        move |source| LoadError::Firmware { path, source }
    };
    let image = format!("{stem}.bin");
    if let Some(bytes) = read(&image)? {
        return Firmware::from_image(&bytes).map(Some).map_err(bad(&image));
    }
    let (program, data) = (format!("{stem}.program.bin"), format!("{stem}.data.bin"));
    match (read(&program)?, read(&data)?) {
        (Some(p), Some(d)) => Firmware::from_parts(&p, &d).map(Some).map_err(bad(&program)),
        _ => Ok(None),
    }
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
        MapMode::HiRom | MapMode::Spc7110 => usize::from(reset),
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
            MapMode::HiRom | MapMode::Spc7110 => 0x8000,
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

    /// `rom` titled `title`.
    fn titled(mut rom: Vec<u8>, map: MapMode, title: &str) -> Vec<u8> {
        let at = map.header_offset();
        rom[at..at + 21].copy_from_slice(format!("{title:21}").as_bytes());
        rom
    }

    #[test]
    fn a_dsp_chipset_makes_a_dsp1_board_by_its_title() {
        let cart = Cartridge::from_bytes(&image(MapMode::LoRom, 0x8_0000, 0x05, 0x01)).unwrap();
        assert_eq!(cart.dsp, Some(Dsp { chip: DspChip::Dsp1b, firmware: None }));
        assert!(cart.header.battery);
        assert_eq!(cart.header.sram_size, 2 * 1024);
        let pilotwings =
            Cartridge::from_bytes(&titled(image(MapMode::LoRom, 0x8_0000, 0x03, 0), MapMode::LoRom, "PILOTWINGS"));
        assert_eq!(pilotwings.unwrap().dsp.unwrap().chip, DspChip::Dsp1);
        for (title, chip) in [("DUNGEON MASTER", "DSP-2"), ("SD GUNDAM GX", "DSP-3"), ("TOP GEAR 3000", "DSP-4")] {
            let rom = titled(image(MapMode::LoRom, 0x10_0000, 0x03, 0), MapMode::LoRom, title);
            assert_eq!(Cartridge::from_bytes(&rom), Err(CartError::Coprocessor(chip)));
        }
        assert!(matches!(
            Cartridge::from_bytes(&image(MapMode::ExHiRom, 0x60_0000, 0x03, 0)),
            Err(CartError::Coprocessor(_))
        ));
        assert_eq!(Cartridge::from_bytes(&image(MapMode::LoRom, 0x8_0000, 0x02, 0x03)).unwrap().dsp, None);
    }

    #[test]
    fn dsp1_boards_put_dr_and_sr_where_fullsnes_says() {
        use crate::upd77c25::Port::{Data, Status};
        let dsp = |port| Some(CartTarget::Dsp(port));
        // LoROM of 1 MiB without SRAM: banks $30-$3F.
        let board = Cartridge::from_bytes(&image(MapMode::LoRom, 0x10_0000, 0x03, 0)).unwrap().board();
        assert_eq!(board.dsp, Some(DspMap::LoRom { first_bank: 0x30 }));
        assert_eq!(board.target(0x30_8000), dsp(Data));
        assert_eq!(board.target(0x3F_BFFF), dsp(Data));
        assert_eq!(board.target(0x3F_C000), dsp(Status));
        assert_eq!(board.target(0xB5_FFFF), dsp(Status));
        assert_eq!(board.target(0x2F_8000), Some(CartTarget::Rom(0x17_8000 % 0x10_0000)));
        assert_eq!(board.target(0x30_6000), None);
        // With SRAM: banks $20-$3F, and the SRAM where LoROM has it.
        let board = Cartridge::from_bytes(&image(MapMode::LoRom, 0x8_0000, 0x05, 0x01)).unwrap().board();
        assert_eq!(board.target(0x20_8000), dsp(Data));
        assert_eq!(board.target(0xA0_C001), dsp(Status));
        assert_eq!(board.target(0x1F_8000), Some(CartTarget::Rom(0x7_8000)));
        assert_eq!(board.target(0x70_0001), Some(CartTarget::Sram(1)));
        // LoROM of 2 MiB: banks $60-$6F below $8000.
        let board = Cartridge::from_bytes(&image(MapMode::LoRom, 0x20_0000, 0x05, 0x03)).unwrap().board();
        assert_eq!(board.dsp, Some(DspMap::LoRom2M));
        assert_eq!(board.target(0x60_0000), dsp(Data));
        assert_eq!(board.target(0xEF_7FFF), dsp(Status));
        assert_eq!(board.target(0x60_8000), Some(CartTarget::Rom(0x10_0000)));
        assert_eq!(board.target(0x3F_C000), Some(CartTarget::Rom(0x1F_C000)));
        assert_eq!(board.target(0x70_0000), Some(CartTarget::Sram(0)));
        // HiROM: $6000-$7FFF of banks $00-$1F, SRAM in $20-$3F.
        let board = Cartridge::from_bytes(&image(MapMode::HiRom, 0x20_0000, 0x05, 0x01)).unwrap().board();
        assert_eq!(board.dsp, Some(DspMap::HiRom));
        assert_eq!(board.target(0x00_6000), dsp(Data));
        assert_eq!(board.target(0x9F_6FFF), dsp(Data));
        assert_eq!(board.target(0x10_7000), dsp(Status));
        assert_eq!(board.target(0x20_6000), Some(CartTarget::Sram(0)));
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0x8000)));
    }

    #[test]
    fn load_finds_the_firmware_next_to_the_rom() {
        let dir = std::env::temp_dir().join(format!("oksfc-dsp-firmware-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rom = dir.join("game.sfc");
        std::fs::write(&rom, image(MapMode::LoRom, 0x8_0000, 0x03, 0)).unwrap();
        assert_eq!(Cartridge::load(&rom).unwrap().dsp.unwrap().firmware, None);
        // Only the other revision's, split in two.
        let fw = Firmware::new(&[0x97_C000, 1, 2], &[3, 4]);
        let program: Vec<u8> = fw.program.iter().flat_map(|w| w.to_le_bytes()[..3].to_vec()).collect();
        let data: Vec<u8> = fw.data.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::write(dir.join("dsp1.program.bin"), &program).unwrap();
        std::fs::write(dir.join("dsp1.data.bin"), &data).unwrap();
        assert_eq!(Cartridge::load(&rom).unwrap().dsp.unwrap().firmware, Some((DspChip::Dsp1, fw.clone())));
        // The game's own, in one file.
        std::fs::write(dir.join("dsp1b.bin"), [program, data].concat()).unwrap();
        assert_eq!(Cartridge::load(&rom).unwrap().dsp.unwrap().firmware, Some((DspChip::Dsp1b, fw)));
        std::fs::write(dir.join("dsp1b.bin"), [0; 100]).unwrap();
        let err = Cartridge::load(&rom).unwrap_err();
        assert!(
            matches!(&err, LoadError::Firmware { path, source: FirmwareError::Size(100) } if path.ends_with("dsp1b.bin")),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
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

    /// An SPC7110 image of `size` bytes with chipset `chipset` and sub-type `subtype`.
    fn spc7110_image(size: usize, chipset: u8, subtype: u8) -> Vec<u8> {
        let mut rom = image(MapMode::Spc7110, size, chipset, 0x03);
        rom[0xFFBF] = subtype;
        rom
    }

    #[test]
    fn the_header_marks_an_spc7110_board() {
        for chipset in [0xF5, 0xF9] {
            let cart = Cartridge::from_bytes(&spc7110_image(0x20_0000, chipset, 0)).unwrap();
            assert_eq!(cart.header.map, MapMode::Spc7110);
            assert_eq!(cart.header.sram_size, 8 * 1024);
            assert_eq!(cart.dsp, None);
        }
        // The fast variant of the map mode byte, which the three games have.
        let mut rom = spc7110_image(0x20_0000, 0xF5, 0);
        rom[0xFFD5] = 0x3A;
        assert_eq!(Cartridge::from_bytes(&rom).unwrap().header.map, MapMode::Spc7110);
    }

    #[test]
    fn other_cartridges_are_no_spc7110_boards() {
        // Other custom chips, by sub-type or chipset, with the SPC7110's map mode.
        for (chipset, subtype) in [(0xF5, 0x02), (0xF6, 0x01), (0xF3, 0x10), (0xF3, 0x00)] {
            let rom = spc7110_image(0x20_0000, chipset, subtype);
            assert!(
                matches!(Cartridge::from_bytes(&rom), Err(CartError::Coprocessor(_))),
                "{chipset:02X}.{subtype:02X}"
            );
        }
        // The SPC7110's chipset on a plain HiROM map mode.
        let mut rom = spc7110_image(0x20_0000, 0xF5, 0);
        rom[0xFFD5] = 0x31;
        assert!(matches!(Cartridge::from_bytes(&rom), Err(CartError::Coprocessor(_))));
        // The map mode without a custom chip: a HiROM board.
        let rom = spc7110_image(0x20_0000, 0x02, 0);
        assert_eq!(Cartridge::from_bytes(&rom).unwrap().header.map, MapMode::HiRom);
        let plain = image(MapMode::HiRom, 0x20_0000, 0x02, 0x03);
        assert_eq!(Cartridge::from_bytes(&plain).unwrap().header.map, MapMode::HiRom);
    }

    #[test]
    fn spc7110_banks_c0_to_cf_show_the_program_rom() {
        let (banks, size) = ([1, 2, 3], 0x50_0000);
        assert_eq!(spc7110_rom_offset(0xC0_0000, banks, size), 0);
        assert_eq!(spc7110_rom_offset(0xCF_FFFF, banks, size), 0xF_FFFF);
        assert_eq!(spc7110_rom_offset(0x00_FFC0, banks, size), 0xFFC0);
        assert_eq!(spc7110_rom_offset(0x05_8000, banks, size), 0x5_8000);
        // Where Far East of Eden Zero calls its check program.
        assert_eq!(spc7110_rom_offset(0x8F_E006, banks, size), 0xF_E006);
    }

    #[test]
    fn spc7110_windows_count_blocks_of_the_data_rom() {
        // What Far East of Eden Zero reads with $4831-$4833 at 1, 2 and 3.
        let (banks, size) = ([1, 2, 3], 0x50_0000);
        assert_eq!(spc7110_rom_offset(0xDF_2DB9, banks, size), 0x2F_2DB9);
        assert_eq!(spc7110_rom_offset(0xE1_F2D8, banks, size), 0x31_F2D8);
        assert_eq!(spc7110_rom_offset(0xFE_F8FA, banks, size), 0x4E_F8FA);
        // At power-on the windows show blocks 0, 1 and 2.
        assert_eq!(spc7110_rom_offset(0xD0_0000, DATA_BANKS, size), 0x10_0000);
        assert_eq!(spc7110_rom_offset(0xE0_0000, DATA_BANKS, size), 0x20_0000);
        assert_eq!(spc7110_rom_offset(0xF0_0000, DATA_BANKS, size), 0x30_0000);
    }

    #[test]
    fn spc7110_low_banks_show_the_upper_halves_of_the_windows() {
        let (banks, size) = ([1, 2, 3], 0x50_0000);
        for (low, high) in [
            (0x1F_8000, 0xDF_8000),
            (0x20_9000, 0xE0_9000),
            (0x3E_FFFF, 0xFE_FFFF),
            (0x91_8000, 0xD1_8000),
            (0xBF_C000, 0xFF_C000),
        ] {
            assert_eq!(spc7110_rom_offset(low, banks, size), spc7110_rom_offset(high, banks, size));
        }
    }

    #[test]
    fn spc7110_blocks_past_the_data_rom_repeat_it() {
        // 1 MiB of data ROM: every block is block 0.
        assert_eq!(spc7110_rom_offset(0xE0_1234, DATA_BANKS, 0x20_0000), 0x10_1234);
        assert_eq!(spc7110_rom_offset(0xF0_1234, DATA_BANKS, 0x20_0000), 0x10_1234);
        // 2 MiB: block 2 is block 0, block 3 block 1.
        assert_eq!(spc7110_rom_offset(0xD0_0000, [2, 0, 0], 0x30_0000), 0x10_0000);
        assert_eq!(spc7110_rom_offset(0xD0_0000, [3, 0, 0], 0x30_0000), 0x20_0000);
        // The high bits of a register do not count, and no value leaves the image.
        assert_eq!(spc7110_rom_offset(0xD0_0000, [0x13, 0, 0], 0x50_0000), 0x40_0000);
        for value in 0..=255 {
            assert!(spc7110_rom_offset(0xDF_FFFF, [value, 0, 0], 0x30_0000) < 0x30_0000);
        }
        // An image without a data ROM stays within itself.
        assert_eq!(spc7110_rom_offset(0xD0_0010, DATA_BANKS, PROGRAM_SIZE), 0x10);
        assert!(spc7110_rom_offset(0xFF_FFFF, DATA_BANKS, 0x8_0000) < 0x8_0000);
    }

    #[test]
    fn an_spc7110_board_reaches_the_windows_through_its_target() {
        let cart = Cartridge::from_bytes(&spc7110_image(0x30_0000, 0xF5, 0)).unwrap();
        let mut board = cart.board();
        assert_eq!(board.target(0xC0_8000), Some(CartTarget::Rom(0x8000)));
        assert_eq!(board.target(0xD0_0000), Some(CartTarget::Rom(0x10_0000)));
        board.data_banks = [1, 0, 0];
        assert_eq!(board.target(0xD0_0000), Some(CartTarget::Rom(0x20_0000)));
        assert_eq!(board.target(0x50_1234), Some(CartTarget::Spc7110Data));
    }
}
