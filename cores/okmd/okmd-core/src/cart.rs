//! Cartridges: ROM images and what their header says.
//!
//! References: <https://plutiedev.com/rom-header>, and <https://plutiedev.com/beyond-4mb> for the
//! banks.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The largest image that loads: 8 MiB, behind bank registers.
pub const MAX_ROM: usize = 0x80_0000;

/// What keeps an image from loading.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CartError {
    #[error("the image has {0} bytes, too few for a header and vectors")]
    TooSmall(usize),
    #[error("the image has {0} bytes, more than the {MAX_ROM} that a cartridge can hold")]
    TooLarge(usize),
}

/// The consoles that differ in timing and in what the version register says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Region {
    Japan,
    Americas,
    Europe,
}

impl Region {
    pub const ALL: [Region; 3] = [Region::Japan, Region::Americas, Region::Europe];

    /// 50 frames a second rather than 60.
    pub fn pal(self) -> bool {
        self == Region::Europe
    }

    pub fn name(self) -> &'static str {
        match self {
            Region::Japan => "japan",
            Region::Americas => "americas",
            Region::Europe => "europe",
        }
    }

    /// The letter of the region in a header.
    fn letter(self) -> u8 {
        match self {
            Region::Japan => b'J',
            Region::Americas => b'U',
            Region::Europe => b'E',
        }
    }
}

impl std::str::FromStr for Region {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|r| r.name() == s)
            .ok_or_else(|| format!("no region is named '{s}'; the regions are japan, americas and europe"))
    }
}

/// Memory of the cartridge that is written: where it is, and on which half of the data bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sram {
    /// The first and the last address.
    pub first: u32,
    pub last: u32,
    pub width: SramWidth,
    /// It keeps what it holds without power.
    pub battery: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SramWidth {
    Both,
    Even,
    Odd,
}

impl Sram {
    /// Bytes between the two addresses, and of those that the memory answers to.
    pub fn span(&self) -> usize {
        (self.last - self.first + 1) as usize
    }

    /// Whether the memory answers to an address.
    pub fn holds(&self, addr: u32) -> bool {
        (self.first..=self.last).contains(&addr)
            && match self.width {
                SramWidth::Both => true,
                SramWidth::Even => addr & 1 == 0,
                SramWidth::Odd => addr & 1 != 0,
            }
    }
}

/// What the header at $100 says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Header {
    pub console: String,
    pub copyright: String,
    pub domestic_title: String,
    pub overseas_title: String,
    pub serial: String,
    pub checksum: u16,
    pub devices: String,
    pub regions: String,
    pub sram: Option<Sram>,
}

/// A cartridge.
#[derive(Debug, Clone)]
pub struct Cartridge {
    /// The bytes in the order of their addresses.
    pub rom: Vec<u8>,
    pub header: Header,
    /// The ROM is switched in banks of 512 KiB by registers at $A130F3 to $A130FF.
    pub banked: bool,
    /// Of `rom`.
    pub sha1: [u8; 20],
}

impl Cartridge {
    /// Reads an image: the plain bytes, or those that a Super Magic Drive copier writes, with a
    /// header of 512 bytes and the odd and even bytes of each 16 KiB apart.
    pub fn parse(image: &[u8]) -> Result<Self, CartError> {
        let mut rom = deinterleave(image).unwrap_or_else(|| image.to_vec());
        if rom.len() < 0x200 {
            return Err(CartError::TooSmall(image.len()));
        }
        if rom.len() > MAX_ROM {
            return Err(CartError::TooLarge(image.len()));
        }
        if !rom.len().is_multiple_of(2) {
            rom.push(0xFF);
        }
        let header = Header::parse(&rom);
        let banked = rom.len() > 0x40_0000 || header.console.starts_with("SEGA SSF");
        let sha1 = sha1_smol::Sha1::from(&rom).digest().bytes();
        Ok(Self { rom, header, banked, sha1 })
    }

    /// The checksum of the words after the header, which the header should give.
    pub fn checksum(&self) -> u16 {
        self.rom[0x200..].as_chunks::<2>().0.iter().fold(0, |sum, &w| sum.wrapping_add(u16::from_be_bytes(w)))
    }

    /// The console to run it on: the first of the Americas, Japan and Europe that it names, or
    /// the Americas' if it names none.
    pub fn region(&self) -> Region {
        let letters = self.header.regions.as_bytes();
        let order = [Region::Americas, Region::Japan, Region::Europe];
        if let Some(region) = order.into_iter().find(|r| letters.contains(&r.letter())) {
            return region;
        }
        // Later headers have one hexadecimal digit, with a bit for each.
        let digit = letters.first().and_then(|&c| char::from(c).to_digit(16)).filter(|_| letters.len() == 1);
        match digit {
            Some(d) if d & 4 != 0 => Region::Americas,
            Some(d) if d & 1 != 0 => Region::Japan,
            Some(d) if d & 8 != 0 => Region::Europe,
            _ => Region::Americas,
        }
    }
}

/// The bytes of a Super Magic Drive copier's image, if `image` is one.
fn deinterleave(image: &[u8]) -> Option<Vec<u8>> {
    const BLOCK: usize = 0x4000;
    let body = image.get(0x200..)?;
    let marked = image[8..11] == [0xAA, 0xBB, 0x06];
    if image.len() % BLOCK != 0x200 || !marked && image[0x100..].starts_with(b"SEGA") {
        return None;
    }
    let rom: Vec<u8> = body
        .chunks_exact(BLOCK)
        .flat_map(|block| {
            let (odd, even) = block.split_at(BLOCK / 2);
            even.iter().zip(odd).flat_map(|(&e, &o)| [e, o])
        })
        .collect();
    (marked || rom.get(0x100..0x104) == Some(b"SEGA")).then_some(rom)
}

/// Printable text of a header's field, with runs of spaces as one.
fn text(bytes: &[u8]) -> String {
    let text: String = bytes.iter().map(|&b| if (0x20..0x7F).contains(&b) { char::from(b) } else { ' ' }).collect();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Header {
    fn parse(rom: &[u8]) -> Self {
        let field = |from: usize, length: usize| text(&rom[from..from + length]);
        Self {
            console: field(0x100, 16),
            copyright: field(0x110, 16),
            domestic_title: field(0x120, 48),
            overseas_title: field(0x150, 48),
            serial: field(0x180, 14),
            checksum: u16::from_be_bytes([rom[0x18E], rom[0x18F]]),
            devices: field(0x190, 16),
            regions: field(0x1F0, 16),
            sram: Self::sram(rom),
        }
    }

    fn sram(rom: &[u8]) -> Option<Sram> {
        let at = |i: usize| u32::from_be_bytes(rom[i..i + 4].try_into().expect("four bytes")) & 0xFF_FFFF;
        // $20 is RAM; $40 would be a serial EEPROM.
        if &rom[0x1B0..0x1B2] != b"RA" || rom[0x1B3] != 0x20 {
            return None;
        }
        let kind = rom[0x1B2];
        let width = match kind >> 3 & 3 {
            2 => SramWidth::Even,
            3 => SramWidth::Odd,
            _ => SramWidth::Both,
        };
        // Whole words, whichever half of them the memory has.
        let (first, last) = (at(0x1B4) & !1, at(0x1B8) | 1);
        ((0x20_0000..0x40_0000).contains(&first) && first < last && last < 0x40_0000 && last - first < 0x1_0000)
            .then_some(Sram { first, last, width, battery: kind & 0x40 != 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image() -> Vec<u8> {
        let mut rom: Vec<u8> = (0..0x8000_u32).map(|i| ((i * 7) >> 3) as u8).collect();
        rom[0x100..0x110].copy_from_slice(b"SEGA GENESIS    ");
        rom[0x1B0..0x1BC].copy_from_slice(&[b'R', b'A', 0xF8, 0x20, 0, 0x20, 0, 1, 0, 0x20, 0x3F, 0xFF]);
        rom[0x1F0..0x200].copy_from_slice(b"JE              ");
        rom
    }

    #[test]
    fn a_header_tells_region_and_sram() {
        let cart = Cartridge::parse(&image()).unwrap();
        assert_eq!(cart.header.console, "SEGA GENESIS");
        assert_eq!(cart.region(), Region::Japan);
        let sram = cart.header.sram.unwrap();
        assert_eq!((sram.first, sram.last, sram.width, sram.battery), (0x20_0000, 0x20_3FFF, SramWidth::Odd, true));
        assert!(sram.holds(0x20_0001) && !sram.holds(0x20_0002));
    }

    #[test]
    fn a_copiers_image_is_put_in_order() {
        let rom = image();
        let mut smd = vec![0; 0x200];
        smd[8..11].copy_from_slice(&[0xAA, 0xBB, 6]);
        for block in rom.chunks(0x4000) {
            smd.extend(block.iter().skip(1).step_by(2));
            smd.extend(block.iter().step_by(2));
        }
        assert_eq!(Cartridge::parse(&smd).unwrap().rom, rom);
    }

    #[test]
    fn a_region_can_be_a_digit() {
        let mut rom = image();
        rom[0x1F0..0x200].copy_from_slice(b"8               ");
        assert_eq!(Cartridge::parse(&rom).unwrap().region(), Region::Europe);
        assert_eq!(Cartridge::parse(&rom[..0x100]).unwrap_err(), CartError::TooSmall(0x100));
    }
}
