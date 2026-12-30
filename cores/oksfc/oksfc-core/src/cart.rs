//! Cartridge images: the internal header, which says how the board maps the ROM and the
//! SRAM onto the S-CPU's bus, found by scoring the places it can be; and the firmware of a
//! DSP-n board's µPD77C25, which [`Cartridge::load`] looks for.
//!
//! References: the SNESdev wiki (<https://snes.nesdev.org/wiki/ROM_header>,
//! <https://snes.nesdev.org/wiki/Memory_map>) and fullsnes ("SNES Cartridges", "SNES Cart
//! SA-1" for the SA-1's map, "SNES Cart DSP-n/ST010/ST011" for the DSP-n's, "SNES Cart
//! SPC7110 Memory and I/O Map" for the SPC7110's and "SNES Cart GSU-n Memory Map" for the
//! Super FX's); for the S-DD1's map, tests on the hardware reported in the nesdev forum's thread
//! "SDD1 mapping" (2016).

use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    /// Mode $3A: the SPC7110's boards, HiROM with 1 MiB of program ROM in banks $C0-$CF and
    /// three 1 MiB windows on the data ROM after it in $D0-$FF, which its registers choose;
    /// 8 KiB of SRAM at $6000-$7FFF (fullsnes, "SNES Cart SPC7110 Memory and I/O Map"; see
    /// [`crate::spc7110`]).
    Spc7110,
    /// The Super FX's boards, whose header says LoROM: ROM in LoROM fashion in banks $00-$3F
    /// and $80-$BF and whole, 64 KiB a bank, in $40-$5F and $C0-$DF; the GSU's RAM in banks
    /// $70-$71 and $F0-$F1, its first 8 KiB at $6000-$7FFF of the system banks (fullsnes,
    /// "SNES Cart GSU-n Memory Map", GSU1's; see [`crate::gsu`]).
    SuperFx,
    /// Mode 22: the S-DD1's boards. The first 2 MiB of ROM in LoROM fashion in banks $00-$3F
    /// and $80-$BF, but for banks $20-$3F and $A0-$BF, which show what $00-$1F and $80-$9F do
    /// while bit 7 of $4805 or of $4807 is set; 1 MiB blocks of ROM, which $4804-$4807 choose,
    /// 64 KiB a bank in $C0-$CF, $D0-$DF, $E0-$EF and $F0-$FF; no ROM in $40-$7D. SRAM at
    /// $6000-$7FFF of the system banks and in banks $70-$73 (see [`crate::sdd1`]).
    Sdd1,
    /// The Cx4's boards, whose header says LoROM: ROM in LoROM fashion in banks $00-$3F and
    /// $80-$BF; the Cx4's RAM and ports at $6000-$7FFF of those banks, and its space for the
    /// RAM that no board has in banks $70-$77 (fullsnes, "CX4 Memory Map"; see [`crate::cx4`]).
    Cx4,
    /// The OBC1's board, whose header says LoROM: ROM and SRAM as on LoROM boards, and the 8 KiB
    /// of SRAM also at $6000-$7FFF of banks $00-$3F and $80-$BF, through the OBC1, whose ports are
    /// among its last bytes (fullsnes, "SNES Cart OBC1"; see [`crate::obc1`]).
    Obc1,
}

impl MapMode {
    /// File offset of the header at $00:FFC0 of the bus.
    fn header_offset(self) -> usize {
        match self {
            MapMode::LoRom | MapMode::Sa1 | MapMode::SuperFx | MapMode::Sdd1 | MapMode::Cx4 | MapMode::Obc1 => 0x7FC0,
            MapMode::HiRom | MapMode::Spc7110 => 0xFFC0,
            MapMode::ExHiRom => 0x40_FFC0,
        }
    }

    /// The low nibble of the map mode byte that names it.
    fn code(self) -> u8 {
        match self {
            MapMode::LoRom | MapMode::SuperFx | MapMode::Cx4 | MapMode::Obc1 => 0,
            MapMode::HiRom => 1,
            MapMode::Sdd1 => 2,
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
            MapMode::SuperFx => "Super FX",
            MapMode::Sdd1 => "S-DD1",
            MapMode::Cx4 => "Cx4",
            MapMode::Obc1 => "OBC1",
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

/// The firmware of a DSP-n board's µPD77C25, the same chip on each: the DSP-1's (the
/// DSP-1A's is the same) or that of the DSP-1B, which fixes bugs of it; or the DSP-2's, the
/// DSP-3's or the DSP-4's, each of which one game has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DspChip {
    Dsp1,
    Dsp1b,
    Dsp2,
    Dsp3,
    Dsp4,
}

impl DspChip {
    /// The name of the files that hold it, without their extensions: `dsp1.bin`, or
    /// `dsp1.program.bin` and `dsp1.data.bin`.
    pub fn file_stem(self) -> &'static str {
        match self {
            DspChip::Dsp1 => "dsp1",
            DspChip::Dsp1b => "dsp1b",
            DspChip::Dsp2 => "dsp2",
            DspChip::Dsp3 => "dsp3",
            DspChip::Dsp4 => "dsp4",
        }
    }

    /// The other revision of the same firmware, which runs the game in its stead: the DSP-1's
    /// and the DSP-1B's are each other's; the others have none.
    pub fn other(self) -> Option<Self> {
        match self {
            DspChip::Dsp1 => Some(DspChip::Dsp1b),
            DspChip::Dsp1b => Some(DspChip::Dsp1),
            DspChip::Dsp2 | DspChip::Dsp3 | DspChip::Dsp4 => None,
        }
    }
}

impl fmt::Display for DspChip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DspChip::Dsp1 => "DSP-1",
            DspChip::Dsp1b => "DSP-1B",
            DspChip::Dsp2 => "DSP-2",
            DspChip::Dsp3 => "DSP-3",
            DspChip::Dsp4 => "DSP-4",
        })
    }
}

/// The DSP-n of a board.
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
    /// The DSP-n, on a board that has one.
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
    /// A register of the DSP-n's µPD77C25.
    Dsp(Port),
    /// The Cx4's RAM and ports ([`crate::cx4::Cx4::read`]).
    Cx4,
    /// Bank $50 of an SPC7110 board: the stream of decompressed data ($4800).
    Decompressed,
}

/// Where a DSP-n board puts the µPD77C25's DR and SR, in banks $00-$7F and again in $80-$FF
/// (fullsnes, "DSPn/ST010/ST011 - SNES I/O Ports"). The games with a DSP-2, DSP-3 or DSP-4 are
/// on LoROM boards of 1 MiB, Dungeon Master's and SD Gundam GX's with SRAM ("DSP Mapping").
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
    /// 8 KiB block of BW-RAM at $6000 ($2224, BMAPS). On an SPC7110 board, `banks[1..]` are
    /// its data ROM banks ($4831-$4833); on an S-DD1 board, `banks` are its registers
    /// $4804-$4807. Other boards have none; these are the values at power-on.
    pub banks: [u8; 4],
    pub bw_block: u8,
    /// The DSP-n's registers, on a board that has one.
    pub dsp: Option<DspMap>,
}

/// The SA-1's Super MMC registers at power-on: banks C to F show blocks 0 to 3.
pub const SA1_BANKS: [u8; 4] = [0, 1, 2, 3];
/// The SPC7110's data ROM banks at power-on, in `Board::banks[1..]`: $4831-$4833 hold 0, 1, 2
/// (fullsnes, "Memory Mapping").
pub const SPC7110_BANKS: [u8; 4] = [0, 0, 1, 2];
/// The S-DD1's $4804-$4807 at power-on, which no source gives: banks $C0-$FF show the first
/// 4 MiB in order, as on the SA-1.
pub const SDD1_BANKS: [u8; 4] = [0, 1, 2, 3];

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
            // gives; and only such a board. So do the Super FX, the S-DD1, the Cx4 and the OBC1.
            header.map = if is_sa1(&header) {
                MapMode::Sa1
            } else if is_superfx(&header) {
                MapMode::SuperFx
            } else if is_sdd1(&header) {
                MapMode::Sdd1
            } else if is_cx4(rom, &header) {
                MapMode::Cx4
            } else if is_obc1(&header) {
                MapMode::Obc1
            } else {
                MapMode::LoRom
            };
        }
        if header.map == MapMode::SuperFx {
            header.sram_size = superfx_ram(rom);
            // $x5: "ROM+GSU+RAM+Battery"; $xA: Stunt Race FX's, which has one.
            header.battery = matches!(header.chipset & 0x0F, 0x5 | 0xA);
        }
        if header.map == MapMode::Obc1 {
            // The board's, which the chip's ports take, whatever the header says.
            header.sram_size = crate::obc1::SRAM;
        }
        if matches!(map, MapMode::HiRom | MapMode::Spc7110) {
            // Only the board whose chipset names the SPC7110 has it, whatever the map mode.
            header.map = if is_spc7110(rom, &header) { MapMode::Spc7110 } else { MapMode::HiRom };
        }
        let dsp = coprocessor(&header)?.map(|chip| Dsp { chip, firmware: None });
        let mut sha = sha1_smol::Sha1::new();
        sha.update(rom);
        Ok(Self { rom: rom.to_vec(), header, sha1: sha.digest().bytes(), dsp })
    }

    /// Load the image in the file at `path`, and for a board with a DSP-n its firmware from the
    /// first directory that has it: that of the image, `bios` there, then each of
    /// `firmware_dirs`. It is the firmware that the game came with ([`DspChip::file_stem`]), or
    /// if no directory has that, the other revision ([`DspChip::other`]), or else none.
    pub fn load(path: impl AsRef<Path>, firmware_dirs: &[PathBuf]) -> Result<Self, LoadError> {
        let path = path.as_ref();
        let mut cart = Self::from_bytes(&std::fs::read(path)?)?;
        if let Some(dsp) = &mut cart.dsp {
            let dir = path.parent().unwrap_or(Path::new("."));
            let dirs = [&[dir.to_owned(), dir.join("bios")], firmware_dirs].concat();
            for chip in std::iter::once(dsp.chip).chain(dsp.chip.other()) {
                if let Some(firmware) = find_firmware(&dirs, chip)? {
                    dsp.firmware = Some((chip, firmware));
                    break;
                }
            }
        }
        Ok(cart)
    }

    /// The version of the Super FX, on a board that has one: the MC1 on Star Fox's boards, the
    /// GSU-2 on the others, whose GSU-1 reads the same version (fullsnes, "List of Games,
    /// Chips, and PCB versions"). Star Fox's is the board of up to 1 MiB of ROM with no extended
    /// header ($FFDA not $33) and the GSU with nothing more in its chipset ($13): the other
    /// games without one, Star Fox 2 and Powerslide, have a battery.
    pub fn gsu_version(&self) -> u8 {
        let mc1 = self.header.chipset == 0x13 && self.rom[0x7FDA] != 0x33 && self.rom.len() <= 0x10_0000;
        if mc1 { crate::gsu::MC1 } else { crate::gsu::GSU2 }
    }

    /// The board has the RTC-4513: the SPC7110's with chipset $F9.
    pub fn has_rtc(&self) -> bool {
        self.header.map == MapMode::Spc7110 && self.header.chipset == 0xF9
    }

    /// The board has the S-RTC ([`crate::srtc`]), on the map that the header gives: Dai Kaiju
    /// Monogatari 2's is ExHiROM.
    pub fn has_srtc(&self) -> bool {
        is_srtc(&self.header)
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
            banks: match self.header.map {
                MapMode::Spc7110 => SPC7110_BANKS,
                MapMode::Sdd1 => SDD1_BANKS,
                _ => SA1_BANKS,
            },
            bw_block: 0,
            dsp: self.dsp.as_ref().map(|_| match self.header.map {
                MapMode::HiRom => DspMap::HiRom,
                _ if self.rom.len() > 0x10_0000 => DspMap::LoRom2M,
                _ => DspMap::LoRom { first_bank: if self.header.sram_size > 0 { 0x20 } else { 0x30 } },
            }),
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
        // SRAM repeats over its space. Its sizes are powers of two, whose remainder is a mask:
        // a division by a size not known when compiling, for each byte that DMA moves from
        // the Super FX's RAM, took a third of the time of this function in Star Fox.
        let sram = |offset: usize| {
            let size = self.sram_size;
            let offset = if size.is_power_of_two() { offset & (size - 1) } else { offset.checked_rem(size)? };
            Some(CartTarget::Sram(offset))
        };
        let system = bank & 0x40 == 0 && a < 0x8000;
        match self.map {
            // The OBC1 decodes SRAM's addresses ([`crate::obc1`]).
            MapMode::Obc1 if system => {
                if (0x6000..0x8000).contains(&a) {
                    sram(a - 0x6000)
                } else {
                    None
                }
            }
            MapMode::LoRom | MapMode::Obc1 => {
                let b = bank & 0x7F;
                if (0x70..0x7E).contains(&b) && a < 0x8000 {
                    // SRAM; a LoROM board with none leaves the space open. The OBC1's game keeps
                    // its saved data at $70:6000.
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
                } else if (0x7E..0x80).contains(&bank) {
                    None
                } else if bank == 0x50 {
                    // "decompressed data is mapped to $50:0000" (fullsnes, $480B): Far East of
                    // Eden Zero has DMA read its tiles from there (C0:16D9-16EF).
                    Some(CartTarget::Decompressed)
                } else {
                    rom(spc7110_rom_offset(addr, self.banks, self.rom_size))
                }
            }
            MapMode::SuperFx => {
                let b = bank & 0x7F;
                if system {
                    if (0x6000..0x8000).contains(&a) { sram(a - 0x6000) } else { None }
                } else if b < 0x40 {
                    rom(b * 0x8000 + (a - 0x8000))
                } else if b < 0x60 {
                    rom((b - 0x40) * 0x1_0000 + a)
                } else if b == 0x70 || b == 0x71 {
                    sram((b - 0x70) << 16 | a)
                } else {
                    None
                }
            }
            MapMode::Sdd1 => match sdd1_bank_register(bank) {
                _ if system => {
                    if (0x6000..0x8000).contains(&a) {
                        sram(a - 0x6000)
                    } else {
                        None
                    }
                }
                Some(r) if bank >= 0xC0 => rom(usize::from(self.banks[r] & 0x0F) << 20 | (bank & 0x0F) << 16 | a),
                Some(r) => {
                    let shown = if self.banks[r] & 0x80 != 0 { bank & !0x20 } else { bank };
                    rom((shown & 0x3F) * 0x8000 + (a - 0x8000))
                }
                None if (0x70..0x74).contains(&bank) => sram((bank - 0x70) << 16 | a),
                None => None,
            },
            MapMode::Cx4 => {
                let b = bank & 0x7F;
                if system && a < 0x6000 {
                    None
                } else if system || (0x70..0x78).contains(&b) && a < 0x8000 {
                    Some(CartTarget::Cx4)
                } else if b < 0x40 {
                    rom(b * 0x8000 + (a - 0x8000))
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

/// The bank register of an S-DD1 board ($4804-$4807 as 0-3) that what `bank` shows of ROM
/// follows, if it shows ROM: banks $C0-$CF follow bits 0-3 of $4804, which choose their MiB,
/// $D0-$DF those of $4805 and so on; banks $00-$3F follow bit 7 of $4805, which has banks
/// $20-$3F show the ROM of $00-$1F, and banks $80-$BF bit 7 of $4807.
pub fn sdd1_bank_register(bank: usize) -> Option<usize> {
    if bank >= 0xC0 {
        Some((bank >> 4) & 3)
    } else if bank & 0x40 == 0 {
        Some(1 | (bank >> 6) & 2)
    } else {
        None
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

/// The offset in ROM that an SPC7110 board gives ROM address `addr`, with the data ROM banks
/// of $4831-$4833 in `banks[1..]`: banks $C0-$CF (and their mirrors) are the program ROM, and
/// $D0-$DF, $E0-$EF and $F0-$FF each a 1 MiB window on the data ROM after it.
pub fn spc7110_rom_offset(addr: u32, banks: [u8; 4], rom_size: usize) -> usize {
    let bank = (addr >> 16) as usize;
    let inner = (bank & 0x0F) << 16 | addr as usize & 0xFFFF;
    match (bank >> 4) & 3 {
        0 => inner,
        w => {
            let data = rom_size.saturating_sub(crate::spc7110::PROGRAM_ROM).max(1);
            crate::spc7110::PROGRAM_ROM + (usize::from(banks[w]) << 20 | inner) % data
        }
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
        // Low nibble 9: "ROM+Co-processor+RAM+Battery+RTC-4513" (fullsnes, "Chipset").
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

/// The chipset byte names a Super FX (high nibble 1) with the ROM (low nibble 3 or more).
fn is_superfx(h: &Header) -> bool {
    h.chipset >> 4 == 1 && h.chipset & 0x0F >= 3
}

/// The chipset byte names an S-DD1 (high nibble 4) with the ROM (low nibble 3 or more).
fn is_sdd1(h: &Header) -> bool {
    h.chipset >> 4 == 4 && h.chipset & 0x0F >= 3
}

/// The chipset byte names a custom chip (high nibble $F) with the ROM (low nibble 3 or more),
/// and the sub-type of the extended header ($FFBF) the Cx4 ($10; fullsnes, "SNES Cartridge ROM
/// Header").
fn is_cx4(rom: &[u8], h: &Header) -> bool {
    h.chipset >> 4 == 0xF && h.chipset & 0x0F >= 3 && rom[MapMode::Cx4.header_offset() - 1] == 0x10
}

/// The Super FX's RAM of `rom`, which the expansion RAM size of the extended header gives ($FFBD,
/// 1 KiB shifted left by it; fullsnes, "GSU Cartridge Header"), present if $FFDA holds $33.
/// Star Fox has no extended header: 32 KiB.
fn superfx_ram(rom: &[u8]) -> usize {
    match rom[0x7FBD] {
        n @ 1..=7 if rom[0x7FDA] == 0x33 => 1024 << n,
        _ => 32 * 1024,
    }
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

/// The chipset byte names the OBC1 (high nibble 2) with the ROM (low nibble 3 or more; $25,
/// "ROM+OBC1+RAM+Battery", is the one game's).
fn is_obc1(h: &Header) -> bool {
    h.chipset >> 4 == 2 && h.chipset & 0x0F >= 3
}

/// The chipset byte names the S-RTC (high nibble 5) with the ROM (low nibble 3 or more; $55,
/// "ROM+S-RTC+RAM+Battery", is the one game's).
fn is_srtc(h: &Header) -> bool {
    h.chipset >> 4 == 5 && h.chipset & 0x0F >= 3
}

/// The DSP-n that the header asks for, if any; an error for an enhancement chip that oksfc
/// does not emulate.
fn coprocessor(h: &Header) -> Result<Option<DspChip>, CartError> {
    if h.chipset & 0x0F < 3
        || h.map == MapMode::Sa1 && is_sa1(h)
        || matches!(h.map, MapMode::Spc7110 | MapMode::SuperFx | MapMode::Sdd1 | MapMode::Cx4 | MapMode::Obc1)
        || is_srtc(h)
    {
        return Ok(None);
    }
    if h.chipset >> 4 == 0 && h.map != MapMode::ExHiRom {
        return Ok(Some(dsp_chip(&h.title)));
    }
    Err(CartError::Coprocessor(match h.chipset >> 4 {
        0x0 => "DSP coprocessor on an ExHiROM board",
        0x1 => "Super FX",
        0x3 => "SA-1",
        0x4 => "S-DD1",
        0xE => "Super Game Boy or Satellaview interface",
        0xF => "custom chip (ST010, ST011 or ST018)",
        _ => "enhancement chip",
    }))
}

/// The firmware of the µPD77C25 that the game titled `title` came with, as the header does not
/// tell (fullsnes, "List of Games using that chips"). The DSP-2, the DSP-3 and the DSP-4 each
/// came with one game: Dungeon Master; SD Gundam GX, titled "SDｶﾞﾝﾀﾞﾑGX" with six bytes of
/// half-width katakana, which [`Header::title`] reads as '?'; and Top Gear 3000, titled
/// "PLANETS CHAMP TG3000" in Japan. Pilotwings came with the DSP-1, whose bug in command $28
/// shows in its demo; the other games get the DSP-1B, the later revision, as of the games that
/// came with the DSP-1 fullsnes names no other that shows its bugs.
fn dsp_chip(title: &str) -> DspChip {
    match title {
        "PILOTWINGS" => DspChip::Dsp1,
        t if t.starts_with("DUNGEON MASTER") => DspChip::Dsp2,
        t if t.starts_with("SD") && t.ends_with("GX") => DspChip::Dsp3,
        t if t.contains("TOP GEAR 3000") || t.contains("TG3000") => DspChip::Dsp4,
        _ => DspChip::Dsp1b,
    }
}

/// The firmware of `chip` in the first of `dirs` that has it, in the files that
/// [`DspChip::file_stem`] names.
pub fn find_firmware(dirs: &[PathBuf], chip: DspChip) -> Result<Option<Firmware>, LoadError> {
    dirs.iter().find_map(|dir| read_firmware(dir, chip).transpose()).transpose()
}

/// The firmware of `chip` in `dir`: `<stem>.bin` with both ROMs, or else `<stem>.program.bin`
/// and `<stem>.data.bin` ([`DspChip::file_stem`]); `None` if neither is there, or no directory.
fn read_firmware(dir: &Path, chip: DspChip) -> Result<Option<Firmware>, LoadError> {
    let stem = chip.file_stem();
    let read = |name: &str| match std::fs::read(dir.join(name)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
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
        MapMode::LoRom | MapMode::Sa1 | MapMode::SuperFx | MapMode::Sdd1 | MapMode::Cx4 | MapMode::Obc1 => {
            usize::from(reset) - 0x8000
        }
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
            MapMode::LoRom | MapMode::Sa1 | MapMode::SuperFx | MapMode::Sdd1 | MapMode::Cx4 | MapMode::Obc1 => 0,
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
        let rom = image(MapMode::LoRom, 0x8_0000, 0xF5, 0x05);
        assert_eq!(Cartridge::from_bytes(&rom), Err(CartError::Coprocessor("custom chip (ST010, ST011 or ST018)")));
        assert_eq!(Cartridge::from_bytes(&[0; 100]), Err(CartError::TooSmall(100)));
    }

    #[test]
    fn the_chipset_names_the_s_rtc_on_its_map() {
        // Dai Kaiju Monogatari 2: ExHiROM of 5 MiB, 2 KiB of SRAM with a battery.
        let cart = Cartridge::from_bytes(&image(MapMode::ExHiRom, 0x50_0000, 0x55, 0x01)).unwrap();
        assert_eq!(cart.header.map, MapMode::ExHiRom);
        assert!(cart.has_srtc());
        assert!(cart.header.battery);
        assert_eq!(cart.header.sram_size, 2 * 1024);
        assert_eq!(cart.dsp, None);
        assert_eq!(cart.target(0x00_2800), None, "its ports are no memory of the board");
        let lorom = Cartridge::from_bytes(&image(MapMode::LoRom, 0x8_0000, 0x55, 0x01)).unwrap();
        assert_eq!(lorom.header.map, MapMode::LoRom);
        assert!(lorom.has_srtc());
        assert!(!Cartridge::from_bytes(&image(MapMode::ExHiRom, 0x50_0000, 0x02, 0x01)).unwrap().has_srtc());
    }

    #[test]
    fn the_obc1_s_board_has_its_sram_in_the_system_banks_and_where_lorom_boards_have_it() {
        // Metal Combat: LoROM of 2 MiB, 8 KiB of SRAM with a battery.
        let cart = Cartridge::from_bytes(&image(MapMode::LoRom, 0x20_0000, 0x25, 0x03)).unwrap();
        assert_eq!(cart.header.map, MapMode::Obc1);
        assert!(cart.header.battery);
        assert_eq!(cart.header.sram_size, 8 * 1024);
        assert_eq!(cart.dsp, None);
        assert_eq!(cart.target(0x00_6000), Some(CartTarget::Sram(0)));
        assert_eq!(
            cart.target(0xBF_7FF0),
            Some(CartTarget::Sram(0x1FF0)),
            "the ports, which the bus sends to the chip"
        );
        assert_eq!(cart.target(0x20_5FFF), None);
        assert_eq!(cart.target(0x70_6002), Some(CartTarget::Sram(2)), "where the game keeps its saved data");
        assert_eq!(cart.target(0xFD_7FFF), Some(CartTarget::Sram(0x1FFF)));
        assert_eq!(cart.target(0x7E_0000), None, "WRAM's");
        assert_eq!(cart.target(0x80_8000), Some(CartTarget::Rom(0)));
        assert_eq!(cart.target(0x3F_FFFF), Some(CartTarget::Rom(0x1F_FFFF)));
        assert_eq!(cart.target(0x40_1234), Some(CartTarget::Rom(0x20_1234 % 0x20_0000)));
        // A header that says less SRAM: the chip's ports still reach the table at $7C00.
        let small = Cartridge::from_bytes(&image(MapMode::LoRom, 0x20_0000, 0x25, 0x01)).unwrap();
        assert_eq!(small.header.sram_size, 8 * 1024);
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
    fn a_superfx_chipset_makes_a_superfx_board() {
        // Star Fox's header: no extended header, 32 KiB of RAM without a battery.
        let cart = Cartridge::from_bytes(&image(MapMode::LoRom, 0x10_0000, 0x13, 0)).unwrap();
        assert_eq!(cart.header.map, MapMode::SuperFx);
        assert_eq!((cart.header.sram_size, cart.header.battery), (32 * 1024, false));
        assert_eq!(cart.gsu_version(), crate::gsu::MC1);
        // An extended header with 64 KiB; and Stunt Race FX's chipset, with a battery.
        let mut rom = image(MapMode::LoRom, 0x10_0000, 0x1A, 0);
        (rom[0x7FDA], rom[0x7FBD]) = (0x33, 6);
        let cart = Cartridge::from_bytes(&rom).unwrap();
        assert_eq!((cart.header.sram_size, cart.header.battery), (64 * 1024, true));
        assert_eq!(cart.gsu_version(), crate::gsu::GSU2);
    }

    #[test]
    fn a_superfx_board_maps_rom_twice_and_ram_at_70() {
        let board = Cartridge::from_bytes(&image(MapMode::LoRom, 0x20_0000, 0x15, 0)).unwrap().board();
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0x3F_FFFF), Some(CartTarget::Rom(0x1F_FFFF)));
        assert_eq!(board.target(0x41_8000), Some(CartTarget::Rom(0x1_8000)), "HiROM's view");
        assert_eq!(board.target(0xC0_0000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0x70_1234), Some(CartTarget::Sram(0x1234)));
        assert_eq!(board.target(0x71_0001), Some(CartTarget::Sram(0x1)), "32 KiB repeats");
        assert_eq!(board.target(0x80_6001), Some(CartTarget::Sram(1)), "the first 8 KiB");
        assert_eq!(board.target(0x00_3000), None, "the GSU's registers");
        assert_eq!(board.target(0x60_0000), None);
    }

    /// `rom` titled `title`, spaces after it.
    fn titled(mut rom: Vec<u8>, map: MapMode, title: &[u8]) -> Vec<u8> {
        let at = map.header_offset();
        rom[at..at + 21].fill(b' ');
        rom[at..at + title.len()].copy_from_slice(title);
        rom
    }

    #[test]
    fn a_dsp_chipset_makes_a_dsp_board_whose_firmware_its_title_tells() {
        let cart = Cartridge::from_bytes(&image(MapMode::LoRom, 0x8_0000, 0x05, 0x01)).unwrap();
        assert_eq!(cart.dsp, Some(Dsp { chip: DspChip::Dsp1b, firmware: None }));
        assert!(cart.header.battery);
        assert_eq!(cart.header.sram_size, 2 * 1024);
        // The games that came with other firmware, with their chipsets and SRAM, and the banks
        // where their boards put the registers.
        for (title, chipset, sram, chip, first_bank) in [
            (&b"PILOTWINGS"[..], 0x03, 0, DspChip::Dsp1, 0x30),
            (b"DUNGEON MASTER", 0x05, 0x05, DspChip::Dsp2, 0x20),
            (b"SD\xB6\xDE\xDD\xC0\xDE\xD1GX", 0x05, 0x03, DspChip::Dsp3, 0x20),
            (b"TOP GEAR 3000", 0x03, 0, DspChip::Dsp4, 0x30),
            (b"PLANETS CHAMP TG3000", 0x03, 0, DspChip::Dsp4, 0x30),
        ] {
            let cart =
                Cartridge::from_bytes(&titled(image(MapMode::LoRom, 0x10_0000, chipset, sram), MapMode::LoRom, title))
                    .unwrap();
            assert_eq!(cart.dsp.as_ref().map(|d| d.chip), Some(chip), "{}", cart.header.title);
            assert_eq!(cart.board().dsp, Some(DspMap::LoRom { first_bank }), "{}", cart.header.title);
        }
        assert!(matches!(
            Cartridge::from_bytes(&image(MapMode::ExHiRom, 0x60_0000, 0x03, 0)),
            Err(CartError::Coprocessor(_))
        ));
        assert_eq!(Cartridge::from_bytes(&image(MapMode::LoRom, 0x8_0000, 0x02, 0x03)).unwrap().dsp, None);
    }

    #[test]
    fn dsp_boards_put_dr_and_sr_where_fullsnes_says() {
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
        assert_eq!(Cartridge::load(&rom, &[]).unwrap().dsp.unwrap().firmware, None);
        // Only the other revision's, split in two.
        let fw = Firmware::new(&[0x97_C000, 1, 2], &[3, 4]);
        let program: Vec<u8> = fw.program.iter().flat_map(|w| w.to_le_bytes()[..3].to_vec()).collect();
        let data: Vec<u8> = fw.data.iter().flat_map(|w| w.to_le_bytes()).collect();
        std::fs::write(dir.join("dsp1.program.bin"), &program).unwrap();
        std::fs::write(dir.join("dsp1.data.bin"), &data).unwrap();
        assert_eq!(Cartridge::load(&rom, &[]).unwrap().dsp.unwrap().firmware, Some((DspChip::Dsp1, fw.clone())));
        // A game with a DSP-4 runs no other firmware.
        let tg3000 = dir.join("tg3000.sfc");
        std::fs::write(&tg3000, titled(image(MapMode::LoRom, 0x10_0000, 0x03, 0), MapMode::LoRom, b"TOP GEAR 3000"))
            .unwrap();
        assert_eq!(Cartridge::load(&tg3000, &[]).unwrap().dsp.unwrap().firmware, None);
        std::fs::write(dir.join("dsp4.bin"), [&program[..], &data[..]].concat()).unwrap();
        assert_eq!(Cartridge::load(&tg3000, &[]).unwrap().dsp.unwrap().firmware, Some((DspChip::Dsp4, fw.clone())));
        // The game's own, in one file.
        std::fs::write(dir.join("dsp1b.bin"), [program, data].concat()).unwrap();
        assert_eq!(Cartridge::load(&rom, &[]).unwrap().dsp.unwrap().firmware, Some((DspChip::Dsp1b, fw)));
        std::fs::write(dir.join("dsp1b.bin"), [0; 100]).unwrap();
        let err = Cartridge::load(&rom, &[]).unwrap_err();
        assert!(
            matches!(&err, LoadError::Firmware { path, source: FirmwareError::Size(100) } if path.ends_with("dsp1b.bin")),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_searches_the_directories_of_firmware_in_order() {
        let root = std::env::temp_dir().join(format!("oksfc-dsp-search-{}", std::process::id()));
        let dirs = ["game", "game/bios", "bios", "a"].map(|dir| root.join(dir));
        // Each directory's firmware tells it by its data.
        let fw = |n: usize| Firmware::new(&[0x97_C000], &[n as u16]);
        let write = |n: usize, name: &str| {
            let fw = fw(n);
            let program = fw.program.iter().flat_map(|w| w.to_le_bytes()[..3].to_vec());
            let data = fw.data.iter().flat_map(|w| w.to_le_bytes());
            std::fs::write(dirs[n].join(name), program.chain(data).collect::<Vec<u8>>()).unwrap();
        };
        for (n, dir) in dirs.iter().enumerate() {
            std::fs::create_dir_all(dir).unwrap();
            write(n, "dsp1.bin");
            write(n, "dsp1b.bin");
        }
        let rom = dirs[0].join("game.sfc");
        std::fs::write(&rom, image(MapMode::LoRom, 0x8_0000, 0x03, 0)).unwrap();
        let load = || Cartridge::load(&rom, &dirs[2..]).unwrap().dsp.unwrap().firmware;
        // The game's own in any of them, before the other revision's in the first.
        for (chip, name) in [(DspChip::Dsp1b, "dsp1b.bin"), (DspChip::Dsp1, "dsp1.bin")] {
            for (n, dir) in dirs.iter().enumerate() {
                assert_eq!(load(), Some((chip, fw(n))), "{name} {n}");
                std::fs::remove_file(dir.join(name)).unwrap();
            }
        }
        assert_eq!(load(), None);
        // A file with the name of a directory has none.
        std::fs::remove_dir(&dirs[1]).unwrap();
        std::fs::write(&dirs[1], "").unwrap();
        assert_eq!(load(), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_cx4_sub_type_makes_a_cx4_board() {
        let mut rom = image(MapMode::LoRom, 0x20_0000, 0xF3, 0);
        assert_eq!(Cartridge::from_bytes(&rom), Err(CartError::Coprocessor("custom chip (ST010, ST011 or ST018)")));
        rom[0x7FBF] = 0x10;
        let cart = Cartridge::from_bytes(&rom).unwrap();
        assert_eq!((cart.header.map, cart.header.sram_size, cart.dsp.is_none()), (MapMode::Cx4, 0, true));
        let board = cart.board();
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0xBF_FFFF), Some(CartTarget::Rom(0x1F_FFFF)));
        assert_eq!(board.target(0x00_6000), Some(CartTarget::Cx4));
        assert_eq!(board.target(0xA5_7F5E), Some(CartTarget::Cx4));
        assert_eq!(board.target(0x77_7FFF), Some(CartTarget::Cx4), "the RAM that no board has");
        assert_eq!(board.target(0x77_8000), None);
        assert_eq!(board.target(0x40_8000), None);
        assert_eq!(board.target(0xC0_0000), None);
    }

    #[test]
    fn an_sdd1_chipset_makes_an_sdd1_board() {
        // Star Ocean's header: map mode $32, chipset $45, 8 KiB of SRAM.
        let mut rom = image(MapMode::Sdd1, 0x60_0000, 0x45, 0x03);
        rom[0x7FD5] = 0x32;
        let cart = Cartridge::from_bytes(&rom).unwrap();
        assert_eq!(cart.header.map, MapMode::Sdd1);
        assert!(cart.header.fast_rom);
        assert_eq!((cart.header.sram_size, cart.header.battery), (8 * 1024, true));
        assert_eq!(cart.board().banks, SDD1_BANKS);
        // Street Fighter Zero 2's: chipset $43, no SRAM.
        let cart = Cartridge::from_bytes(&image(MapMode::Sdd1, 0x40_0000, 0x43, 0)).unwrap();
        assert_eq!((cart.header.map, cart.header.sram_size, cart.header.battery), (MapMode::Sdd1, 0, false));
        // The chipset on a LoROM map mode; the map mode without the chipset.
        let lorom = Cartridge::from_bytes(&image(MapMode::LoRom, 0x20_0000, 0x43, 0)).unwrap();
        assert_eq!(lorom.header.map, MapMode::Sdd1);
        let plain = Cartridge::from_bytes(&image(MapMode::Sdd1, 0x20_0000, 0x02, 0x03)).unwrap();
        assert_eq!(plain.header.map, MapMode::LoRom);
        // On a HiROM board it is no S-DD1 board.
        let hirom = image(MapMode::HiRom, 0x20_0000, 0x43, 0);
        assert_eq!(Cartridge::from_bytes(&hirom), Err(CartError::Coprocessor("S-DD1")));
    }

    #[test]
    fn an_sdd1_board_maps_lorom_and_blocks_of_1_mib() {
        let mut board = Cartridge::from_bytes(&image(MapMode::Sdd1, 0x60_0000, 0x45, 0x03)).unwrap().board();
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0x3F_FFFF), Some(CartTarget::Rom(0x1F_FFFF)), "the first 2 MiB");
        assert_eq!(board.target(0xA0_8000), Some(CartTarget::Rom(0x10_0000)));
        assert_eq!(board.target(0xC0_0000), Some(CartTarget::Rom(0)));
        assert_eq!(board.target(0xD1_2345), Some(CartTarget::Rom(0x11_2345)));
        assert_eq!(board.target(0xFF_FFFF), Some(CartTarget::Rom(0x3F_FFFF)));
        board.banks = [5, 0x84, 6, 0x87];
        assert_eq!(board.target(0xC0_0001), Some(CartTarget::Rom(0x50_0001)));
        assert_eq!(board.target(0xD0_0001), Some(CartTarget::Rom(0x40_0001)), "bit 7 is no block bit");
        assert_eq!(board.target(0xE0_0001), Some(CartTarget::Rom(0x40_0001)), "6 MiB: block 6 is 4's");
        assert_eq!(board.target(0x00_8000), Some(CartTarget::Rom(0)), "the blocks leave LoROM alone");
        assert_eq!(board.target(0x20_8000), Some(CartTarget::Rom(0)), "bit 7 of $4805: banks $00-$1F's");
        assert_eq!(board.target(0x9F_8000), Some(CartTarget::Rom(0xF_8000)));
        assert_eq!(board.target(0xA1_8000), Some(CartTarget::Rom(0x8000)), "bit 7 of $4807: banks $80-$9F's");
        assert_eq!(board.target(0x40_8000), None, "no ROM in $40-$7D");
        assert_eq!(board.target(0x00_6001), Some(CartTarget::Sram(1)));
        assert_eq!(board.target(0xBF_7FFF), Some(CartTarget::Sram(0x1FFF)));
        assert_eq!(board.target(0x73_FFFF), Some(CartTarget::Sram(0x1FFF)), "8 KiB repeat over $70-$73");
        assert_eq!(board.target(0x74_0000), None);
        assert_eq!(board.target(0xF0_0000), Some(CartTarget::Rom(0x50_0000)), "ROM, not SRAM, in $F0-$F3");
        assert_eq!(board.target(0x00_5000), None);
        let sfz2 = Cartridge::from_bytes(&image(MapMode::Sdd1, 0x40_0000, 0x43, 0)).unwrap().board();
        assert_eq!(sfz2.target(0x00_6000), None, "no SRAM: open bus");
        assert_eq!(sfz2.target(0x70_0000), None);
    }

    /// An SPC7110 image of `size` bytes with chipset `chipset`.
    fn spc7110_image(size: usize, chipset: u8) -> Vec<u8> {
        let mut rom = image(MapMode::Spc7110, size, chipset, 0x03);
        rom[0xFFD5] = 0x3A;
        rom[0xFFBF] = 0;
        rom
    }

    #[test]
    fn the_chipset_makes_an_spc7110_board() {
        let cart = Cartridge::from_bytes(&spc7110_image(0x30_0000, 0xF5)).unwrap();
        assert_eq!(cart.header.map, MapMode::Spc7110);
        assert!(cart.header.battery);
        assert!(!cart.has_rtc());
        let clock = Cartridge::from_bytes(&spc7110_image(0x50_0000, 0xF9)).unwrap();
        assert_eq!(clock.header.map, MapMode::Spc7110);
        assert!(clock.header.battery, "chipset $F9 has a battery");
        assert!(clock.has_rtc());
        // Chipset $F5 with another sub-type is the ST018's, which oksfc does not run.
        let mut st018 = spc7110_image(0x20_0000, 0xF5);
        st018[0xFFBF] = 0x02;
        assert!(matches!(Cartridge::from_bytes(&st018), Err(CartError::Coprocessor(_))));
        // The chipset on a plain HiROM map mode is no SPC7110 board.
        let mut hirom = spc7110_image(0x20_0000, 0xF5);
        hirom[0xFFD5] = 0x31;
        assert!(matches!(Cartridge::from_bytes(&hirom), Err(CartError::Coprocessor(_))));
    }

    #[test]
    fn an_spc7110_board_maps_program_rom_and_windows_on_the_data_rom() {
        let mut board = Cartridge::from_bytes(&spc7110_image(0x50_0000, 0xF9)).unwrap().board();
        assert_eq!(board.banks[1..], [0, 1, 2], "$4831-$4833 at power-on");
        assert_eq!(board.target(0xC1_2345), Some(CartTarget::Rom(0x1_2345)), "program ROM");
        assert_eq!(board.target(0x00_FFC0), Some(CartTarget::Rom(0xFFC0)), "HiROM's upper halves");
        assert_eq!(board.target(0xD0_0001), Some(CartTarget::Rom(0x10_0001)), "data ROM's first MiB");
        assert_eq!(board.target(0xE3_0000), Some(CartTarget::Rom(0x23_0000)));
        assert_eq!(board.target(0xFF_FFFF), Some(CartTarget::Rom(0x3F_FFFF)));
        board.banks[1..].copy_from_slice(&[3, 0, 1]);
        assert_eq!(board.target(0xD0_0001), Some(CartTarget::Rom(0x40_0001)), "$4831 picks the MiB");
        assert_eq!(board.target(0x91_8000), Some(CartTarget::Rom(0x41_8000)), "and its mirrors follow");
        assert_eq!(board.target(0x61_0000), Some(CartTarget::Rom(0x11_0000)), "banks $40-$7D too: window E, bank 0");
        assert_eq!(board.target(0x50_1234), Some(CartTarget::Decompressed));
        assert_eq!(board.target(0x30_6000), Some(CartTarget::Sram(0)));
        assert_eq!(board.target(0x80_7FFF), Some(CartTarget::Sram(0x1FFF)));
        assert_eq!(board.target(0x00_5000), None);
        assert_eq!(board.target(0x7E_0000), None, "WRAM");
    }

    #[test]
    fn the_windows_repeat_over_a_smaller_data_rom() {
        let mut board = Cartridge::from_bytes(&spc7110_image(0x20_0000, 0xF5)).unwrap().board();
        board.banks[1..].copy_from_slice(&[0, 1, 2]);
        // 1 MiB of data ROM: every window shows it.
        for bank in [0xD0, 0xE0, 0xF0] {
            assert_eq!(board.target(bank << 16 | 0x10), Some(CartTarget::Rom(0x10_0010)));
        }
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
