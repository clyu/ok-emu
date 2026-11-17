//! Mapper 13: NES-CPROM, whose only known game is Videomation (NESdev wiki, "CPROM").
//!
//! * $8000-$FFFF: 32 KiB PRG-ROM, unbanked (a 16 KiB image is mirrored, as on NROM).
//! * Pattern tables: 16 KiB of CHR-RAM in four 4 KiB pages. PPU $0000-$0FFF always shows the
//!   first; $1000-$1FFF shows the one that the latch selects.
//! * Fixed mirroring from the header (vertical on the board).
//!
//! The latch, a 74HC161 written anywhere in $8000-$FFFF, keeps bits 0-1: the page at $1000.
//! The board has AND-type bus conflicts, as the ROM drives the data bus during the write.
//! Videomation writes each value N to $8000+N, where a table holds N itself. Its canvas takes
//! all four pages: timed from a sprite 0 hit on line 40, its NMI handler switches the page at
//! $1000 on lines 47, 111 and 175, and it reads and writes the canvas through $2007 while
//! rendering is off. The latch is undefined at power-on on hardware.
//!
//! The board has no PRG-RAM, and okfc maps the header's, as on the other discrete boards.
//! An iNES 1.0 header cannot give the 16 KiB of CHR-RAM (without CHR-ROM it reads as 8 KiB),
//! so the board always has its 16 KiB, whatever the header says.

use std::io;

use super::common::{Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const CHR_PAGE: usize = 0x1000;
/// The board's CHR-RAM: four pages.
const CHR_RAM: usize = 4 * CHR_PAGE;
/// Latch bits that select the page at PPU $1000.
const PAGE_BITS: u8 = 0x03;

/// CPROM board state.
#[derive(Debug, Clone)]
pub struct Cprom {
    prg_rom_len: usize,
    /// CHR-RAM page shown at PPU $1000-$1FFF.
    page: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Cprom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("CPROM PRG-ROM must be 16 or 32 KiB"));
        }
        if !cart.chr_rom.is_empty() {
            return Err(MapperError::Invalid("CPROM has CHR-RAM, not CHR-ROM"));
        }
        Ok(Self {
            prg_rom_len: h.prg_rom_size,
            page: 0,
            prg_ram_len: prg_ram_len(cart)?,
            chr: Chr::ram_only(CHR_RAM)?,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        13
    }

    pub fn name(&self) -> &'static str {
        "CPROM"
    }

    /// CHR-RAM page currently shown at PPU $1000-$1FFF.
    pub fn page(&self) -> usize {
        self.page
    }

    /// Power-on register state: page 0 at $1000 too.
    pub fn power_on(&mut self) {
        self.page = 0;
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        // $8000-$FFFF: 32 KiB linear, or 16 KiB mirrored twice.
        let pages = self.prg_rom_len / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, 0, Access::Read)?;
        }
        Ok(())
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let value = value & arena.peek(addr).unwrap_or(0xFF);
        self.page = usize::from(value & PAGE_BITS);
    }

    /// Every latch write may switch the page at PPU $1000, so the PPU has to be caught up
    /// first.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr >= 0x8000
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        let page = if addr & 0x1000 != 0 { self.page } else { 0 };
        page * CHR_PAGE + usize::from(addr & 0x0FFF)
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        let off = self.chr_offset(addr);
        self.chr.write_at(off, value);
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        let high = self.page * CHR_PAGE;
        self.chr.view(std::array::from_fn(|w| if w < 4 { w * 0x400 } else { high + (w - 4) * 0x400 }))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        self.mirroring
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Cprom { page: self.page as u8, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Cprom { page, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        if *page & !PAGE_BITS != 0 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.page = usize::from(*page);
        Ok(())
    }
}
