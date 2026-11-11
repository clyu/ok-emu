//! Mapper 75: Konami VRC1 (King Kong 2 - Ikari no Megaton Punch, Ganbare Goemon! Karakuri
//! Douchuu, Exciting Boxing).
//!
//! * $8000-$DFFF: three switchable 8 KiB PRG-ROM banks; $E000-$FFFF shows the last one.
//! * Pattern tables: two switchable 4 KiB CHR banks, at PPU $0000 and $1000. They bank
//!   CHR-RAM too.
//! * Nametables: vertical or horizontal mirroring, switchable.
//!
//! Registers, decoded by A12-A15:
//!
//! * $8000, $A000, $C000: the PRG-ROM bank at $8000, $A000 and $C000 (bits 0-3, 128 KiB).
//! * $9000: bit 0 the mirroring, vertical (clear) or horizontal; bits 1 and 2 the high bit of
//!   the CHR bank at PPU $0000 and at $1000.
//! * $E000, $F000: the low 4 bits of the CHR bank at PPU $0000 and at $1000, which with the bit
//!   from $9000 reach 128 KiB.
//! * $B000 and $D000 decode nothing.
//!
//! The board has no IRQ, no PRG-RAM (a header that gives some gets it, always enabled, like
//! on the other boards without a RAM enable) and no bus conflicts. Vs. System boards wire 4
//! KiB of nametable RAM, where the mirroring bit does nothing: a four-screen header keeps it.
//!
//! The power-on contents of the registers are undefined; games set them from the fixed bank
//! before they use the others.
//!
//! Reference: <https://www.nesdev.org/wiki/VRC1>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// Size of a CHR bank, each half of the pattern tables.
const CHR_BANK: usize = 0x1000;
/// $9000 bit 0: horizontal mirroring.
const MISC_HORIZONTAL: u8 = 0x01;
/// $9000 bits 1 and 2: bit 4 of the CHR bank at PPU $0000 and at $1000.
const MISC_CHR_HIGH: u8 = 0x06;

/// Registers: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc1State {
    /// $8000, $A000 and $C000: the 8 KiB PRG-ROM banks at $8000, $A000 and $C000 (bits 0-3).
    pub prg_banks: [u8; 3],
    /// $9000: bit 0 horizontal mirroring, bits 1 and 2 the high bits of the CHR banks.
    pub misc: u8,
    /// $E000 and $F000: the low 4 bits of the CHR banks at PPU $0000 and $1000.
    pub chr_low: [u8; 2],
}

impl Vrc1State {
    fn power_on() -> Self {
        Self { prg_banks: [0; 3], misc: 0, chr_low: [0; 2] }
    }
}

/// Konami VRC1 board.
#[derive(Debug, Clone)]
pub struct Vrc1 {
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    /// Number of 4 KiB CHR banks (a power of two).
    chr_banks: usize,
    prg_ram_len: usize,
    four_screen: bool,
    pub(super) chr: Chr,
    s: Vrc1State,
}

impl Vrc1 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x20000).contains(&len)) {
            return Err(MapperError::Invalid("VRC1 PRG-ROM must be a power of two from 16 to 128 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=0x20000).contains(&chr.len()) {
            return Err(MapperError::Invalid("VRC1 CHR must be from 4 to 128 KiB"));
        }
        Ok(Self {
            prg_banks: len / 0x2000,
            chr_banks: chr.len() / CHR_BANK,
            prg_ram_len: prg_ram_len(cart)?,
            four_screen: h.mirroring == Mirroring::FourScreen,
            chr,
            s: Vrc1State::power_on(),
        })
    }

    pub fn number(&self) -> u16 {
        75
    }

    pub fn name(&self) -> &'static str {
        "Konami VRC1"
    }

    /// Registers.
    pub fn state(&self) -> &Vrc1State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Vrc1State::power_on();
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        match self.s.prg_banks.get(slot) {
            Some(&bank) => usize::from(bank) & (self.prg_banks - 1),
            None => self.prg_banks - 1,
        }
    }

    fn map_prg_rom(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        (0..4).try_for_each(|slot| self.map_prg_rom(arena, slot))
    }

    /// 4 KiB CHR bank shown at PPU $0000 (`half` 0) or $1000 (1).
    #[inline]
    pub fn chr_bank(&self, half: usize) -> usize {
        let high = self.s.misc >> (half + 1) & 1;
        usize::from(high << 4 | self.s.chr_low[half]) & (self.chr_banks - 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF without PRG-RAM.
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        let slot = match addr & 0xF000 {
            0x8000 => 0,
            0xA000 => 1,
            0xC000 => 2,
            0x9000 => {
                s.misc = value & (MISC_CHR_HIGH | MISC_HORIZONTAL);
                return;
            }
            0xE000 | 0xF000 => {
                s.chr_low[usize::from(addr >> 12 & 1)] = value & 0x0F;
                return;
            }
            // $B000, $D000, and $6000-$7FFF without RAM.
            _ => return,
        };
        s.prg_banks[slot] = value & 0x0F;
        if let Err(e) = self.map_prg_rom(arena, slot) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("VRC1 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: $9000 (mirroring, CHR) and the CHR registers.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        matches!(addr & 0xF000, 0x9000 | 0xE000 | 0xF000)
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    // ------------------------------------------------------------------ PPU side

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        self.chr_bank(usize::from(addr >> 12) & 1) * CHR_BANK + usize::from(addr & 0x0FFF)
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
        let [lo, hi] = [0, 1].map(|half| self.chr_bank(half) * CHR_BANK);
        self.chr.view([lo, lo + 0x400, lo + 0x800, lo + 0xC00, hi, hi + 0x400, hi + 0x800, hi + 0xC00])
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    /// $9000 bit 0, unless the board has four nametables.
    pub fn mirroring(&self) -> Mirroring {
        if self.four_screen {
            Mirroring::FourScreen
        } else if self.s.misc & MISC_HORIZONTAL == 0 {
            Mirroring::Vertical
        } else {
            Mirroring::Horizontal
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Vrc1 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Vrc1 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent = state.prg_banks.iter().chain(&state.chr_low).all(|&b| b <= 0x0F)
            && state.misc & !(MISC_CHR_HIGH | MISC_HORIZONTAL) == 0;
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
