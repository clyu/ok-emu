//! Mapper 87: J87 (Jaleco's JF-0x and JF-10, Taito's FC-009, Konami's MF4034), the latch
//! that CNROM later cost-reduced.
//!
//! * $8000-$FFFF: 16 or 32 KiB PRG-ROM, unbanked (16 KiB is mirrored), like NROM.
//! * Pattern tables: one switchable 8 KiB CHR bank, selected by writing anywhere in
//!   $6000-$7FFF. The latch has two bits, wired in reverse: bit 0 is the high bit of the bank
//!   number and bit 1 the low one (`---- --LH`). Most boards have 16 KiB of CHR-ROM, where only
//!   bit 1 matters; JF-09 and JF-10 have 32 KiB.
//! * Fixed mirroring from the header.
//! * No PRG-RAM: the latch takes $6000-$7FFF, and reads there are open bus. No ROM answers
//!   there either, so there are no bus conflicts.
//!
//! Mapper 101 is the same board for a misdump that put the CHR banks in the order of the latch
//! bits; [`super::Mapper::new`] refuses it as deprecated.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PRG_ROM_PAGE, map_prg_ram};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const CHR_BANK: usize = 0x2000;
/// The CHR the two latch bits can address.
const CHR_MAX: usize = 4 * CHR_BANK;

/// J87 board state.
#[derive(Debug, Clone)]
pub struct J87 {
    prg_rom_len: usize,
    /// Number of 8 KiB CHR banks (1, 2 or 4).
    banks: usize,
    /// CHR bank mapped at PPU $0000.
    bank: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl J87 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("mapper 87 PRG-ROM must be 16 or 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=CHR_MAX).contains(&chr.len()) {
            return Err(MapperError::Invalid("mapper 87 CHR must be 8 to 32 KiB"));
        }
        Ok(Self { prg_rom_len: h.prg_rom_size, banks: chr.len() / CHR_BANK, bank: 0, chr, mirroring: h.mirroring })
    }

    pub fn number(&self) -> u16 {
        87
    }

    pub fn name(&self) -> &'static str {
        "J87"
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

    /// Size of the PRG-RAM region: none, whatever the header says (iNES 1.0 headers give
    /// 8 KiB, which would hide the latch).
    pub fn prg_ram_size(&self) -> usize {
        0
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        // $6000-$7FFF stays unmapped, so that writes there reach the latch.
        map_prg_ram(arena, 0)?;
        // $8000-$FFFF: 32 KiB linear, or 16 KiB mirrored twice.
        let pages = self.prg_rom_len / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, 0, Access::Read)?;
        }
        Ok(())
    }

    pub fn cpu_write(&mut self, _arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if !Self::is_latch(addr) {
            return;
        }
        let bank = usize::from(value & 1) << 1 | usize::from(value >> 1 & 1);
        // The bank count is a power of two: smaller CHR ignores the high bit, as its board
        // leaves it unconnected.
        self.bank = bank & (self.banks - 1);
    }

    #[inline]
    fn is_latch(addr: u16) -> bool {
        (0x6000..0x8000).contains(&addr)
    }

    /// Every latch write may switch the CHR bank, so the PPU has to be caught up first.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        Self::is_latch(addr)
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
        MapperSnapshot::J87 { bank: self.bank as u32, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::J87 { bank, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let bank = *bank as usize;
        if bank >= self.banks {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.bank = bank;
        Ok(())
    }
}
