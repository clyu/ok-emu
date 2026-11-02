//! Mapper 3: CNROM (and oversize iNES variants with more CHR).
//!
//! * $8000-$FFFF: 16 or 32 KiB PRG-ROM, unbanked (16 KiB is mirrored), like NROM.
//! * Pattern tables: one switchable 8 KiB CHR bank, selected by writing anywhere in
//!   $8000-$FFFF. The original boards decode two bits (32 KiB); iNES images use as many bits
//!   as the CHR size needs, up to 2 MiB.
//! * Fixed mirroring from the header.
//!
//! NES 2.0 submapper 2 boards have AND-type bus conflicts: the ROM drives the data bus
//! during the register write, so the latched value is the written value ANDed with the ROM
//! byte at that address. Games avoid surprises by writing to a table that holds the bank
//! number itself. Submappers 0 (unspecified) and 1 are emulated without conflicts, like
//! UxROM.
//!
//! Boards that use the upper latch bits as a CHR enable for copy protection have their own
//! mapper number (185) and are not handled here.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const CHR_BANK: usize = 0x2000;

/// CNROM board state.
#[derive(Debug, Clone)]
pub struct Cnrom {
    prg_rom_len: usize,
    /// Number of 8 KiB CHR banks (a power of two).
    banks: usize,
    /// CHR bank mapped at PPU $0000.
    bank: usize,
    bus_conflicts: bool,
    prg_ram_len: usize,
    chr: Chr,
    mirroring: Mirroring,
}

impl Cnrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("CNROM PRG-ROM must be 16 or 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() < CHR_BANK {
            return Err(MapperError::Invalid("CNROM CHR must be at least 8 KiB"));
        }
        Ok(Self {
            prg_rom_len: h.prg_rom_size,
            banks: chr.len() / CHR_BANK,
            bank: 0,
            bus_conflicts: h.submapper == 2,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        3
    }

    pub fn name(&self) -> &'static str {
        "CNROM"
    }

    /// CHR bank currently mapped at PPU $0000-$1FFF.
    pub fn bank(&self) -> usize {
        self.bank
    }

    /// Power-on register state: CHR bank 0. The latch is undefined on hardware; games write
    /// it before turning rendering on.
    pub fn power_on(&mut self) {
        self.bank = 0;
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
        let value = if self.bus_conflicts { value & arena.peek(addr).unwrap_or(0xFF) } else { value };
        // The bank count is a power of two, so this keeps the low bits like the board does.
        self.bank = usize::from(value) & (self.banks - 1);
    }

    /// Every register write may switch the CHR bank, so the PPU has to be caught up first.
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
        self.bank * CHR_BANK + usize::from(addr & 0x1FFF)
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
        self.chr.view(CHR_UNBANKED.map(|w| self.bank * CHR_BANK + w))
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
        MapperSnapshot::Cnrom { bank: self.bank as u32, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Cnrom { bank, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let bank = *bank as usize;
        if bank >= self.banks {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.bank = bank;
        Ok(())
    }
}
