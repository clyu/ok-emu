//! Mapper 0: NROM (NROM-128 / NROM-256), no bank switching.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

/// NROM board state.
#[derive(Debug, Clone)]
pub struct Nrom {
    prg_rom_len: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Nrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("NROM PRG-ROM must be 16 or 32 KiB"));
        }
        Ok(Self {
            prg_rom_len: h.prg_rom_size,
            prg_ram_len: prg_ram_len(cart)?,
            chr: Chr::new(cart)?,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        0
    }

    pub fn name(&self) -> &'static str {
        "NROM"
    }

    pub fn power_on(&mut self) {}

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        // $8000-$FFFF: 32 KiB linear, or 16 KiB mirrored twice.
        let pages = self.prg_rom_len / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, 0, Access::Read)?;
        }
        Ok(())
    }

    pub fn cpu_write(&mut self, _arena: &mut Arena, _addr: u16, _value: u8, _follows_write: bool) {
        // NROM has no registers; writes to ROM are ignored.
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.chr.read(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.read(addr)
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        self.chr.write(addr, value);
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        self.chr.view(CHR_UNBANKED)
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
        MapperSnapshot::Nrom { chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Nrom { chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        self.chr.restore(chr_ram.as_ref())
    }
}
