//! Mapper 0: NROM (NROM-128 / NROM-256), no bank switching.

use std::io;

use super::{MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

/// First guest page of $6000.
const PRG_RAM_PAGE: usize = 0x6000 / GUEST_PAGE_SIZE;
/// First guest page of $8000.
const PRG_ROM_PAGE: usize = 0x8000 / GUEST_PAGE_SIZE;

/// NROM board state.
#[derive(Debug, Clone)]
pub struct Nrom {
    prg_rom_len: usize,
    prg_ram_len: usize,
    chr: Box<[u8]>,
    chr_is_ram: bool,
    mirroring: Mirroring,
}

impl Nrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("NROM PRG-ROM must be 16 or 32 KiB"));
        }
        let prg_ram_len = h.total_prg_ram();
        if prg_ram_len != 0 && (!prg_ram_len.is_multiple_of(GUEST_PAGE_SIZE) || prg_ram_len > 0x2000) {
            return Err(MapperError::Invalid("unsupported NROM PRG-RAM size"));
        }
        let (chr, chr_is_ram) = if cart.chr_rom.is_empty() {
            let len = h.total_chr_ram().max(0x2000);
            (vec![0u8; len].into_boxed_slice(), true)
        } else {
            (cart.chr_rom.clone(), false)
        };
        if !chr.len().is_power_of_two() {
            return Err(MapperError::Invalid("CHR size must be a power of two"));
        }
        Ok(Self { prg_rom_len: h.prg_rom_size, prg_ram_len, chr, chr_is_ram, mirroring: h.mirroring })
    }

    pub fn number(&self) -> u16 {
        0
    }

    pub fn name(&self) -> &'static str {
        "NROM"
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        // $6000-$7FFF: PRG-RAM (mirrored if smaller than 8 KiB) or open bus.
        if self.prg_ram_len == 0 {
            arena.unmap(PRG_RAM_PAGE, 4)?;
        } else {
            for i in 0..4 {
                let off = (i * GUEST_PAGE_SIZE) % self.prg_ram_len;
                arena.map(PRG_RAM_PAGE + i, 1, Region::PrgRam, off, Access::ReadWrite)?;
            }
        }
        // $8000-$FFFF: 32 KiB linear, or 16 KiB mirrored twice.
        let pages = self.prg_rom_len / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, 0, Access::Read)?;
        }
        Ok(())
    }

    pub fn cpu_write(&mut self, _arena: &mut Arena, _addr: u16, _value: u8) {
        // NROM has no registers; writes to ROM are ignored.
    }

    pub fn cpu_read(&mut self, _addr: u16) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16) -> Option<u8> {
        None
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.ppu_peek(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr[usize::from(addr & 0x1FFF) & (self.chr.len() - 1)]
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        if self.chr_is_ram {
            let mask = self.chr.len() - 1;
            self.chr[usize::from(addr & 0x1FFF) & mask] = value;
        }
    }

    pub fn chr_poke(&mut self, addr: u16, value: u8) {
        let mask = self.chr.len() - 1;
        self.chr[usize::from(addr) & mask] = value;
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
        MapperSnapshot::Nrom { chr_ram: self.chr_is_ram.then(|| self.chr.to_vec()) }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Nrom { chr_ram } = snap;
        match (chr_ram, self.chr_is_ram) {
            (Some(data), true) if data.len() == self.chr.len() => {
                self.chr.copy_from_slice(data);
                Ok(())
            }
            (None, false) => Ok(()),
            _ => Err(MapperError::StateMismatch),
        }
    }
}
