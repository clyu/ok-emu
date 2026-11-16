//! Mapper 97: Irem TAM-S1 (Kaiketsu Yanchamaru).
//!
//! * $8000-$BFFF: fixed to the last 16 KiB bank.
//! * $C000-$FFFF: switchable 16 KiB PRG-ROM bank.
//! * Pattern tables: 8 KiB CHR-RAM, no CHR banking.
//! * Mirroring switched by the register.
//!
//! The register sits at $8000-$BFFF only, `M..P PPPP`: bits 0-4 select the bank at $C000 (up
//! to 512 KiB; smaller images keep as many bank bits as they need), bit 7 the mirroring (0 =
//! horizontal, 1 = vertical), and bits 5-6 do nothing. Writes to $C000-$FFFF are ignored. The
//! chip can be wired to fix the first bank at $C000 instead, or for more PRG-ROM or one-screen
//! mirroring, but the game's board uses none of that.
//!
//! The vectors are in the switchable bank: the game has them in every bank, pointing into the
//! fixed one, whose reset code selects its banks itself. The register is undefined at power-on
//! on hardware.
//!
//! The board has no bus conflicts. The game writes the register through a table at $8000 that
//! holds each value itself anyway: $40-$4F for horizontal mirroring and $80-$8F for vertical.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x4000;
/// Register bits that select the PRG bank at $C000.
const PRG_BITS: u8 = 0x1F;
/// Register bit that selects the mirroring.
pub const MIRRORING_BIT: u8 = 0x80;

/// Mutable board state: the register as last written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TamS1State {
    pub reg: u8,
}

/// Irem TAM-S1 board state.
#[derive(Debug, Clone)]
pub struct TamS1 {
    /// Number of 16 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    state: TamS1State,
    prg_ram_len: usize,
    pub(super) chr: Chr,
}

impl TamS1 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let len = cart.header.prg_rom_size;
        if !(len.is_power_of_two() && (PRG_BANK..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("mapper 97 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() != 0x2000 {
            return Err(MapperError::Invalid("mapper 97 CHR must be 8 KiB"));
        }
        Ok(Self { prg_banks: len / PRG_BANK, state: TamS1State::default(), prg_ram_len: prg_ram_len(cart)?, chr })
    }

    pub fn number(&self) -> u16 {
        97
    }

    pub fn name(&self) -> &'static str {
        "Irem TAM-S1"
    }

    pub fn state(&self) -> TamS1State {
        self.state
    }

    /// 16 KiB bank currently mapped at $C000-$FFFF.
    pub fn prg_bank(&self) -> usize {
        usize::from(self.state.reg & PRG_BITS) & (self.prg_banks - 1)
    }

    /// Power-on register state: bank 0 at $C000, horizontal mirroring.
    pub fn power_on(&mut self) {
        self.state = TamS1State::default();
    }

    fn map_switchable(&self, arena: &mut Arena) -> io::Result<()> {
        let page = PRG_ROM_PAGE + PAGES_PER_16K;
        arena.map(page, PAGES_PER_16K, Region::PrgRom, self.prg_bank() * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        let last = (self.prg_banks - 1) * PRG_BANK;
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, last, Access::Read)?;
        self.map_switchable(arena)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if !(0x8000..0xC000).contains(&addr) {
            return;
        }
        let old_bank = self.prg_bank();
        self.state.reg = value;
        if self.prg_bank() == old_bank {
            return;
        }
        if let Err(e) = self.map_switchable(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("mapper 97 bank switch failed: {e}");
        }
    }

    /// Only a register write that flips the mirroring bit changes what the PPU sees.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        (0x8000..0xC000).contains(&addr) && (value ^ self.state.reg) & MIRRORING_BIT != 0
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
        if self.state.reg & MIRRORING_BIT != 0 { Mirroring::Vertical } else { Mirroring::Horizontal }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::TamS1 { state: self.state, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::TamS1 { state, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.state = *state;
        Ok(())
    }
}
