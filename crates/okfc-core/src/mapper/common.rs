//! Building blocks shared by the boards: pattern memory and PRG-RAM at $6000.

use std::io;
use std::ops::Range;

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

/// What pattern reads return while nothing drives the PPU data bus: the low byte of the
/// address, which the PPU has just put on the bus it shares with the data (NESdev wiki, "Open
/// bus behavior"), for each offset in a 1 KiB window.
static OPEN_BUS: [u8; 0x400] = {
    let mut bytes = [0; 0x400];
    let mut i = 0;
    while i < bytes.len() {
        bytes[i] = i as u8;
        i += 1;
    }
    bytes
};

/// The pattern tables while no CHR memory answers (see [`OPEN_BUS`]), for boards that can turn
/// theirs off.
#[inline]
pub fn chr_open_bus() -> ChrView<'static> {
    ChrView { data: &OPEN_BUS, windows: [0; 8] }
}

/// Pattern memory: CHR-ROM, or CHR-RAM (8 KiB unless the header asks for more), or both
/// ([`Chr::rom_and_ram`]).
///
/// Unbanked boards read it with [`Chr::read`]; banked boards translate the PPU address
/// themselves and use the offset-based accessors.
#[derive(Debug, Clone)]
pub struct Chr {
    /// CHR-ROM, then CHR-RAM. With both, zeros follow up to a power of two, so that offsets
    /// wrap with a mask.
    data: Box<[u8]>,
    /// The CHR-RAM is `data[ram_start..len]`: none for CHR-ROM, where `ram_start` is `len`.
    /// `len` is the size of the memory. As two `u32`s, they keep the struct at the 24 bytes of
    /// a slice and a flag: 8 bytes more in every board made the [`super::Mapper`] enum larger,
    /// and games of every board took 1.5% more instructions on average.
    ram_start: u32,
    len: u32,
}

impl Chr {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let (data, ram_start) = if cart.chr_rom.is_empty() {
            (vec![0u8; cart.header.total_chr_ram().max(0x2000)].into_boxed_slice(), 0)
        } else {
            (cart.chr_rom.clone(), cart.chr_rom.len())
        };
        if !data.len().is_power_of_two() {
            return Err(MapperError::Invalid("CHR size must be a power of two"));
        }
        let len = data.len();
        Self::with_ram(data, ram_start..len)
    }

    fn with_ram(data: Box<[u8]>, ram: Range<usize>) -> Result<Self, MapperError> {
        let too_large = || MapperError::Invalid("CHR memory larger than 4 GiB");
        Ok(Self {
            data,
            ram_start: ram.start.try_into().map_err(|_| too_large())?,
            len: ram.end.try_into().map_err(|_| too_large())?,
        })
    }

    /// Where the CHR-RAM is (empty for CHR-ROM).
    #[inline]
    fn ram(&self) -> Range<usize> {
        self.ram_start as usize..self.len as usize
    }

    /// `len` bytes of CHR-RAM (a power of two), for boards whose RAM the header may not give:
    /// an iNES 1.0 header without CHR-ROM reads as 8 KiB.
    pub fn ram_only(len: usize) -> Result<Self, MapperError> {
        if !len.is_power_of_two() {
            return Err(MapperError::Invalid("CHR size must be a power of two"));
        }
        Self::with_ram(vec![0u8; len].into_boxed_slice(), 0..len)
    }

    /// CHR-ROM and `ram_len` bytes of CHR-RAM side by side, for boards that switch between
    /// them bank by bank (TQROM): the RAM starts at [`Chr::ram_start`]. The ROM must be a
    /// power of two in size.
    pub fn rom_and_ram(cart: &Cartridge, ram_len: usize) -> Result<Self, MapperError> {
        let rom = &cart.chr_rom;
        if !rom.len().is_power_of_two() {
            return Err(MapperError::Invalid("CHR-ROM size must be a power of two"));
        }
        let ram = rom.len()..rom.len() + ram_len;
        let mut data = vec![0u8; ram.end.next_power_of_two()];
        data[..rom.len()].copy_from_slice(rom);
        Self::with_ram(data.into_boxed_slice(), ram)
    }

    /// Power-on: the CHR-RAM forgets what it held. Nothing keeps CHR-NVRAM between runs of
    /// okfc either, so a new console starts with it cleared too.
    pub fn clear_ram(&mut self) {
        let ram = self.ram();
        self.data[ram].fill(0);
    }

    /// Offset of the CHR-RAM (the size of the CHR-ROM; 0 if there is no ROM).
    pub fn ram_start(&self) -> usize {
        self.ram_start as usize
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

    /// PPU write at `offset` (wrapped to the memory size): stored for CHR-RAM, ignored for
    /// CHR-ROM.
    #[inline]
    pub fn write_at(&mut self, offset: usize, value: u8) {
        let offset = offset & (self.data.len() - 1);
        if self.ram().contains(&offset) {
            self.data[offset] = value;
        }
    }

    /// Debugger write at `offset`, even to CHR-ROM.
    pub fn poke(&mut self, offset: usize, value: u8) {
        let mask = self.data.len() - 1;
        self.data[offset & mask] = value;
    }

    /// Size of the memory: the CHR-ROM and the CHR-RAM together.
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// The whole memory (a power of two in size; beyond [`Chr::len`], zeros).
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

    /// CHR-RAM contents for save states (`None` without CHR-RAM).
    pub fn snapshot(&self) -> Option<Vec<u8>> {
        let ram = self.ram();
        (!ram.is_empty()).then(|| self.data[ram].to_vec())
    }

    pub fn restore(&mut self, snap: Option<&Vec<u8>>) -> Result<(), MapperError> {
        let ram = self.ram();
        match snap {
            Some(data) if !ram.is_empty() && data.len() == ram.len() => {
                self.data[ram].copy_from_slice(data);
                Ok(())
            }
            None if ram.is_empty() => Ok(()),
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
