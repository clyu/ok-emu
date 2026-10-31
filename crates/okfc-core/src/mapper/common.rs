//! Building blocks shared by the boards: unbanked pattern memory and PRG-RAM at $6000.

use std::io;

use super::MapperError;
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::Cartridge;

/// First guest page of $6000.
pub const PRG_RAM_PAGE: usize = 0x6000 / GUEST_PAGE_SIZE;
/// First guest page of $8000.
pub const PRG_ROM_PAGE: usize = 0x8000 / GUEST_PAGE_SIZE;
/// Guest pages per 16 KiB PRG bank.
pub const PAGES_PER_16K: usize = 0x4000 / GUEST_PAGE_SIZE;

/// Pattern memory without CHR banking: CHR-ROM, or CHR-RAM (8 KiB unless the header asks
/// for more).
#[derive(Debug, Clone)]
pub struct Chr {
    data: Box<[u8]>,
    ram: bool,
}

impl Chr {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let (data, ram) = if cart.chr_rom.is_empty() {
            (vec![0u8; cart.header.total_chr_ram().max(0x2000)].into_boxed_slice(), true)
        } else {
            (cart.chr_rom.clone(), false)
        };
        if !data.len().is_power_of_two() {
            return Err(MapperError::Invalid("CHR size must be a power of two"));
        }
        Ok(Self { data, ram })
    }

    #[inline]
    pub fn read(&self, addr: u16) -> u8 {
        self.data[usize::from(addr & 0x1FFF) & (self.data.len() - 1)]
    }

    /// PPU write: stored for CHR-RAM, ignored for CHR-ROM.
    #[inline]
    pub fn write(&mut self, addr: u16, value: u8) {
        if self.ram {
            self.poke(addr, value);
        }
    }

    /// Debugger write, even to CHR-ROM.
    pub fn poke(&mut self, addr: u16, value: u8) {
        let mask = self.data.len() - 1;
        self.data[usize::from(addr) & mask] = value;
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// CHR-RAM contents for save states (`None` for CHR-ROM).
    pub fn snapshot(&self) -> Option<Vec<u8>> {
        self.ram.then(|| self.data.to_vec())
    }

    pub fn restore(&mut self, snap: Option<&Vec<u8>>) -> Result<(), MapperError> {
        match (snap, self.ram) {
            (Some(data), true) if data.len() == self.data.len() => {
                self.data.copy_from_slice(data);
                Ok(())
            }
            (None, false) => Ok(()),
            _ => Err(MapperError::StateMismatch),
        }
    }
}

/// Validate the PRG-RAM size for boards with an optional, always-enabled 8 KiB window.
pub fn prg_ram_len(cart: &Cartridge) -> Result<usize, MapperError> {
    let len = cart.header.total_prg_ram();
    if len != 0 && (!len.is_multiple_of(GUEST_PAGE_SIZE) || len > 0x2000) {
        return Err(MapperError::Invalid("unsupported PRG-RAM size"));
    }
    Ok(len)
}

/// Map $6000-$7FFF to PRG-RAM (mirrored if smaller than 8 KiB), or leave it open bus.
pub fn map_prg_ram(arena: &mut Arena, len: usize) -> io::Result<()> {
    if len == 0 {
        return arena.unmap(PRG_RAM_PAGE, 4);
    }
    for i in 0..4 {
        let off = (i * GUEST_PAGE_SIZE) % len;
        arena.map(PRG_RAM_PAGE + i, 1, Region::PrgRam, off, Access::ReadWrite)?;
    }
    Ok(())
}
