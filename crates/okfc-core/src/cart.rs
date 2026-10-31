//! Cartridge image parsing: iNES 1.0 / NES 2.0 (with archaic iNES fallback).
//!
//! References: <https://www.nesdev.org/wiki/INES>, <https://www.nesdev.org/wiki/NES_2.0>

use std::fmt;

use thiserror::Error;

/// Length of the iNES header.
pub const HEADER_LEN: usize = 16;
/// Length of the trainer (when present it sits between the header and PRG-ROM).
pub const TRAINER_LEN: usize = 512;
/// Default iNES 1.0 PRG-RAM size (a header value of 0 means 8 KiB).
pub const DEFAULT_PRG_RAM: usize = 8 * 1024;
/// Default CHR-RAM size when the cartridge has no CHR-ROM.
pub const DEFAULT_CHR_RAM: usize = 8 * 1024;

const MAGIC: &[u8; 4] = b"NES\x1A";

/// Header / image parsing errors.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CartError {
    #[error("not an iNES image (bad magic)")]
    BadMagic,
    #[error("image truncated: need {needed} bytes, got {actual}")]
    Truncated { needed: usize, actual: usize },
    #[error("PRG-ROM size is zero")]
    NoPrgRom,
    #[error("invalid ROM size field: {0}")]
    BadSize(&'static str),
}

/// Header flavour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderFormat {
    /// iNES from old tools that wrote junk into bytes 7–15 (e.g. "DiskDude!");
    /// only the low mapper nibble from byte 6 is trusted.
    ArchaicINes,
    INes,
    Nes20,
}

/// Nametable mirroring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mirroring {
    /// Horizontal arrangement: $2000=$2400, $2800=$2C00.
    Horizontal,
    /// Vertical arrangement: $2000=$2800, $2400=$2C00.
    Vertical,
    FourScreen,
    SingleScreenLow,
    SingleScreenHigh,
}

/// CPU/PPU timing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    Ntsc,
    Pal,
    MultiRegion,
    Dendy,
}

/// Console type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleType {
    Nes,
    VsSystem,
    Playchoice10,
    Extended(u8),
}

/// Parsed header information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CartHeader {
    pub format: HeaderFormat,
    pub mapper: u16,
    pub submapper: u8,
    pub prg_rom_size: usize,
    pub chr_rom_size: usize,
    /// Volatile PRG-RAM size in bytes.
    pub prg_ram_size: usize,
    /// Battery-backed PRG-RAM size in bytes.
    pub prg_nvram_size: usize,
    pub chr_ram_size: usize,
    pub chr_nvram_size: usize,
    pub mirroring: Mirroring,
    pub battery: bool,
    pub trainer: bool,
    pub timing: Timing,
    pub console: ConsoleType,
}

impl CartHeader {
    /// Parse a 16-byte header.
    pub fn parse(h: &[u8]) -> Result<Self, CartError> {
        if h.len() < HEADER_LEN {
            return Err(CartError::Truncated { needed: HEADER_LEN, actual: h.len() });
        }
        if &h[0..4] != MAGIC {
            return Err(CartError::BadMagic);
        }
        let flags6 = h[6];
        let flags7 = h[7];

        let format = if flags7 & 0x0C == 0x08 {
            HeaderFormat::Nes20
        } else if flags7 & 0x0C == 0x00 && h[12..16].iter().all(|&b| b == 0) {
            HeaderFormat::INes
        } else {
            HeaderFormat::ArchaicINes
        };

        let mirroring = if flags6 & 0x08 != 0 {
            Mirroring::FourScreen
        } else if flags6 & 0x01 != 0 {
            Mirroring::Vertical
        } else {
            Mirroring::Horizontal
        };
        let battery = flags6 & 0x02 != 0;
        let trainer = flags6 & 0x04 != 0;
        let mapper_lo = u16::from(flags6 >> 4);

        let console_of = |bits: u8| match bits & 0x03 {
            0 => ConsoleType::Nes,
            1 => ConsoleType::VsSystem,
            2 => ConsoleType::Playchoice10,
            _ => ConsoleType::Extended(h[13] & 0x0F),
        };

        match format {
            HeaderFormat::Nes20 => {
                let mapper = mapper_lo | u16::from(flags7 & 0xF0) | (u16::from(h[8] & 0x0F) << 8);
                let submapper = h[8] >> 4;
                let prg_rom_size = nes20_rom_size(h[4], h[9] & 0x0F, 16 * 1024)?;
                let chr_rom_size = nes20_rom_size(h[5], h[9] >> 4, 8 * 1024)?;
                let shift = |n: u8| if n == 0 { 0 } else { 64usize << n };
                let timing = match h[12] & 0x03 {
                    0 => Timing::Ntsc,
                    1 => Timing::Pal,
                    2 => Timing::MultiRegion,
                    _ => Timing::Dendy,
                };
                Ok(Self {
                    format,
                    mapper,
                    submapper,
                    prg_rom_size,
                    chr_rom_size,
                    prg_ram_size: shift(h[10] & 0x0F),
                    prg_nvram_size: shift(h[10] >> 4),
                    chr_ram_size: shift(h[11] & 0x0F),
                    chr_nvram_size: shift(h[11] >> 4),
                    mirroring,
                    battery,
                    trainer,
                    timing,
                    console: console_of(flags7),
                })
            }
            HeaderFormat::INes | HeaderFormat::ArchaicINes => {
                let archaic = format == HeaderFormat::ArchaicINes;
                let mapper = if archaic { mapper_lo } else { mapper_lo | u16::from(flags7 & 0xF0) };
                let prg_rom_size = usize::from(h[4]) * 16 * 1024;
                let chr_rom_size = usize::from(h[5]) * 8 * 1024;
                let ram = if archaic || h[8] == 0 { DEFAULT_PRG_RAM } else { usize::from(h[8]) * 8 * 1024 };
                let (prg_ram_size, prg_nvram_size) = if battery { (0, ram) } else { (ram, 0) };
                let timing = if !archaic && h[9] & 0x01 != 0 { Timing::Pal } else { Timing::Ntsc };
                Ok(Self {
                    format,
                    mapper,
                    submapper: 0,
                    prg_rom_size,
                    chr_rom_size,
                    prg_ram_size,
                    prg_nvram_size,
                    chr_ram_size: if chr_rom_size == 0 { DEFAULT_CHR_RAM } else { 0 },
                    chr_nvram_size: 0,
                    mirroring,
                    battery,
                    trainer,
                    timing,
                    console: if archaic { ConsoleType::Nes } else { console_of(flags7) },
                })
            }
        }
    }

    /// Minimum image length (header + trainer + PRG + CHR).
    pub fn image_len(&self) -> usize {
        HEADER_LEN + if self.trainer { TRAINER_LEN } else { 0 } + self.prg_rom_size + self.chr_rom_size
    }

    /// Total PRG-RAM (volatile + battery-backed).
    pub fn total_prg_ram(&self) -> usize {
        self.prg_ram_size + self.prg_nvram_size
    }

    /// Total CHR-RAM (volatile + battery-backed).
    pub fn total_chr_ram(&self) -> usize {
        self.chr_ram_size + self.chr_nvram_size
    }
}

/// NES 2.0 ROM size field; an MSB nibble of 0xF selects exponent-multiplier notation.
fn nes20_rom_size(lsb: u8, msb_nibble: u8, unit: usize) -> Result<usize, CartError> {
    if msb_nibble == 0x0F {
        let exp = u32::from(lsb >> 2);
        let mul = usize::from(lsb & 0x03) * 2 + 1;
        if exp > 40 {
            return Err(CartError::BadSize("NES 2.0 exponent too large"));
        }
        1usize.checked_shl(exp).and_then(|v| v.checked_mul(mul)).ok_or(CartError::BadSize("NES 2.0 exponent too large"))
    } else {
        Ok(((usize::from(msb_nibble) << 8) | usize::from(lsb)) * unit)
    }
}

/// A loaded cartridge image.
#[derive(Clone)]
pub struct Cartridge {
    pub header: CartHeader,
    pub trainer: Option<Box<[u8; TRAINER_LEN]>>,
    pub prg_rom: Box<[u8]>,
    pub chr_rom: Box<[u8]>,
    /// SHA-1 of PRG+CHR (header excluded); used as the key for cheats and saves.
    pub sha1: [u8; 20],
}

impl fmt::Debug for Cartridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cartridge")
            .field("header", &self.header)
            .field("trainer", &self.trainer.is_some())
            .field("prg_rom", &self.prg_rom.len())
            .field("chr_rom", &self.chr_rom.len())
            .field("sha1", &self.sha1_hex())
            .finish()
    }
}

impl Cartridge {
    /// Parse a cartridge from a complete file image.
    pub fn from_bytes(data: &[u8]) -> Result<Self, CartError> {
        let header = CartHeader::parse(data)?;
        if header.prg_rom_size == 0 {
            return Err(CartError::NoPrgRom);
        }
        let needed = header.image_len();
        if data.len() < needed {
            return Err(CartError::Truncated { needed, actual: data.len() });
        }
        let mut off = HEADER_LEN;
        let trainer = if header.trainer {
            let mut t = Box::new([0u8; TRAINER_LEN]);
            t.copy_from_slice(&data[off..off + TRAINER_LEN]);
            off += TRAINER_LEN;
            Some(t)
        } else {
            None
        };
        let prg_rom: Box<[u8]> = data[off..off + header.prg_rom_size].into();
        off += header.prg_rom_size;
        let chr_rom: Box<[u8]> = data[off..off + header.chr_rom_size].into();

        let mut hasher = sha1_smol::Sha1::new();
        hasher.update(&prg_rom);
        hasher.update(&chr_rom);
        let sha1 = hasher.digest().bytes();

        Ok(Self { header, trainer, prg_rom, chr_rom, sha1 })
    }

    /// Load a cartridge from a file path.
    pub fn load(path: impl AsRef<std::path::Path>) -> Result<Self, LoadError> {
        let data = std::fs::read(path)?;
        Ok(Self::from_bytes(&data)?)
    }

    /// SHA-1 as a lowercase hex string.
    pub fn sha1_hex(&self) -> String {
        self.sha1.iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// Errors that can occur when loading from a file.
#[derive(Debug, Error)]
pub enum LoadError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Cart(#[from] CartError),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(bytes: [u8; 12]) -> [u8; 16] {
        let mut h = [0u8; 16];
        h[0..4].copy_from_slice(MAGIC);
        h[4..16].copy_from_slice(&bytes);
        h
    }

    #[test]
    fn rejects_bad_magic() {
        assert_eq!(CartHeader::parse(&[0u8; 16]), Err(CartError::BadMagic));
        assert!(matches!(CartHeader::parse(b"NES\x1A"), Err(CartError::Truncated { .. })));
    }

    #[test]
    fn ines_basic() {
        // 2×16K PRG, 1×8K CHR, vertical mirroring + battery, mapper 0x41.
        let h = header([2, 1, 0x13, 0x40, 0, 0, 0, 0, 0, 0, 0, 0]);
        let c = CartHeader::parse(&h).unwrap();
        assert_eq!(c.format, HeaderFormat::INes);
        assert_eq!(c.mapper, 0x41);
        assert_eq!(c.prg_rom_size, 32 * 1024);
        assert_eq!(c.chr_rom_size, 8 * 1024);
        assert_eq!(c.mirroring, Mirroring::Vertical);
        assert!(c.battery);
        assert_eq!(c.prg_nvram_size, 8 * 1024);
        assert_eq!(c.prg_ram_size, 0);
        assert_eq!(c.chr_ram_size, 0);
    }

    #[test]
    fn archaic_ines_ignores_flags7() {
        let mut h = header([1, 0, 0x10, 0x44, 0, 0, 0, 0, 0, 0, 0, 0]);
        h[10..16].copy_from_slice(b"Dude!!");
        let c = CartHeader::parse(&h).unwrap();
        assert_eq!(c.format, HeaderFormat::ArchaicINes);
        assert_eq!(c.mapper, 1);
        assert_eq!(c.chr_ram_size, DEFAULT_CHR_RAM);
    }

    #[test]
    fn nes20_fields() {
        // Mapper 0x105 / submapper 3, PRG size via MSB nibble, PAL, 8K PRG-NVRAM, 8K CHR-RAM.
        let h = header([0x00, 0x00, 0x51, 0x08, 0x31, 0x01, 0x70, 0x07, 0x01, 0, 0, 0]);
        let c = CartHeader::parse(&h).unwrap();
        assert_eq!(c.format, HeaderFormat::Nes20);
        assert_eq!(c.mapper, 0x105);
        assert_eq!(c.submapper, 3);
        assert_eq!(c.prg_rom_size, 0x100 * 16 * 1024);
        assert_eq!(c.chr_rom_size, 0);
        assert_eq!(c.prg_nvram_size, 64 << 7);
        assert_eq!(c.chr_ram_size, 64 << 7);
        assert_eq!(c.timing, Timing::Pal);
        assert_eq!(c.mirroring, Mirroring::Vertical);
    }

    #[test]
    fn nes20_exponent_size() {
        // E=10, MM=1 → 2^10 * 3 = 3072 bytes.
        assert_eq!(nes20_rom_size((10 << 2) | 1, 0x0F, 16 * 1024), Ok(3072));
    }

    #[test]
    fn truncated_image() {
        let h = header([2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert!(matches!(Cartridge::from_bytes(&h), Err(CartError::Truncated { .. })));
    }

    #[test]
    fn trainer_is_split_out() {
        let h = header([1, 0, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let mut img = h.to_vec();
        img.extend(std::iter::repeat_n(0xAA, TRAINER_LEN));
        img.extend(std::iter::repeat_n(0x55, 16 * 1024));
        let c = Cartridge::from_bytes(&img).unwrap();
        assert!(c.trainer.as_ref().unwrap().iter().all(|&b| b == 0xAA));
        assert!(c.prg_rom.iter().all(|&b| b == 0x55));
    }
}
