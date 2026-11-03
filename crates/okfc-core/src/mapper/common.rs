//! Building blocks shared by the boards: pattern memory and PRG-RAM at $6000.

use std::io;

use super::{ChrView, MapperError, PagedView, PpuPage};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::Cartridge;

/// First guest page of $6000.
pub const PRG_RAM_PAGE: usize = 0x6000 / GUEST_PAGE_SIZE;
/// First guest page of $8000.
pub const PRG_ROM_PAGE: usize = 0x8000 / GUEST_PAGE_SIZE;
/// Guest pages per 16 KiB PRG bank.
pub const PAGES_PER_16K: usize = 0x4000 / GUEST_PAGE_SIZE;
/// Guest pages per 8 KiB PRG bank.
pub const PAGES_PER_8K: usize = 0x2000 / GUEST_PAGE_SIZE;

/// 1 KiB windows of an unbanked 8 KiB pattern memory (see [`Chr::view`]).
pub const CHR_UNBANKED: [usize; 8] = [0, 0x400, 0x800, 0xC00, 0x1000, 0x1400, 0x1800, 0x1C00];

/// Pattern memory: CHR-ROM, or CHR-RAM (8 KiB unless the header asks for more).
///
/// Unbanked boards read it with [`Chr::read`]; banked boards translate the PPU address
/// themselves and use the offset-based accessors.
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

    /// Unbanked PPU read: pattern address $0000-$1FFF, mirrored if the memory is smaller.
    #[inline]
    pub fn read(&self, addr: u16) -> u8 {
        self.peek(usize::from(addr & 0x1FFF))
    }

    /// Unbanked PPU write: stored for CHR-RAM, ignored for CHR-ROM.
    #[inline]
    pub fn write(&mut self, addr: u16, value: u8) {
        self.write_at(usize::from(addr & 0x1FFF), value);
    }

    /// Byte at `offset` (wrapped to the memory size).
    #[inline]
    pub fn peek(&self, offset: usize) -> u8 {
        self.data[offset & (self.data.len() - 1)]
    }

    /// PPU write at `offset`: stored for CHR-RAM, ignored for CHR-ROM.
    #[inline]
    pub fn write_at(&mut self, offset: usize, value: u8) {
        if self.ram {
            self.poke(offset, value);
        }
    }

    /// Debugger write at `offset`, even to CHR-ROM.
    pub fn poke(&mut self, offset: usize, value: u8) {
        let mask = self.data.len() - 1;
        self.data[offset & mask] = value;
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// The whole memory (a power of two in size).
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// The pattern tables as the PPU sees them when the 1 KiB windows of $0000-$1FFF start at
    /// the given offsets (multiples of 1 KiB inside the memory).
    #[inline]
    pub fn view(&self, windows: [usize; 8]) -> ChrView<'_> {
        debug_assert!(windows.iter().all(|&w| w % 0x400 == 0 && w + 0x400 <= self.data.len()));
        ChrView { data: &self.data, windows }
    }

    /// PPU $0000-$2FFF when its 1 KiB pages live where `pages` says (CHR offsets are multiples
    /// of 1 KiB inside the memory).
    #[inline]
    pub fn paged_view<'a>(&'a self, pages: &'a [PpuPage; 12]) -> PagedView<'a> {
        debug_assert!(pages.iter().all(|p| match *p {
            PpuPage::Chr(base) => base % 0x400 == 0 && base as usize + 0x400 <= self.data.len(),
            PpuPage::Ciram(page) => page < 2,
        }));
        PagedView { chr: &self.data, pages }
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
    map_prg_ram_with(arena, len, Access::ReadWrite)
}

/// [`map_prg_ram`] for boards that can disable or write-protect the RAM. Disabled RAM
/// (`Access::None`) stays mapped, so debugger peeks still see its contents, while CPU reads
/// take the slow path and return open bus.
pub fn map_prg_ram_with(arena: &mut Arena, len: usize, access: Access) -> io::Result<()> {
    map_prg_ram_at(arena, len, 0, access)
}

/// [`map_prg_ram_with`] for banked PRG-RAM: $6000 shows the 8 KiB starting at byte `base`.
pub fn map_prg_ram_at(arena: &mut Arena, len: usize, base: usize, access: Access) -> io::Result<()> {
    if len == 0 {
        return arena.unmap(PRG_RAM_PAGE, 4);
    }
    for i in 0..4 {
        let off = (base + i * GUEST_PAGE_SIZE) % len;
        arena.map(PRG_RAM_PAGE + i, 1, Region::PrgRam, off, access)?;
    }
    Ok(())
}
