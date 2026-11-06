//! Mapper 33: Taito TC0190 (Akira), and the TC0350 of Don Doko Don, which the game uses as one.
//!
//! * $8000-$9FFF and $A000-$BFFF: switchable 8 KiB PRG-ROM banks.
//! * $C000-$FFFF: fixed to the last two 8 KiB banks.
//! * Pattern tables: two switchable 2 KiB CHR banks at $0000 and $0800, and four 1 KiB banks
//!   at $1000-$1C00.
//! * Mirroring switched between horizontal and vertical.
//!
//! The chip sees CPU A13, A14, A1 and A0, so its eight registers repeat every four bytes in
//! $8000-$9FFF and $A000-$BFFF; writes to $C000-$FFFF reach none:
//!
//! * $8000 `.MPP PPPP`: PRG bank at $8000; M = mirroring (0 = vertical, 1 = horizontal).
//! * $8001 `..PP PPPP`: PRG bank at $A000.
//! * $8002, $8003: 2 KiB CHR banks at PPU $0000 and $0800, in 2 KiB units: all eight bits
//!   count (no low bit is dropped), so they reach 512 KiB of CHR.
//! * $A000-$A003: 1 KiB CHR banks at PPU $1000, $1400, $1800 and $1C00, which reach the first
//!   256 KiB.
//!
//! Six PRG bank bits make up to 512 KiB of PRG-ROM; smaller images keep as many bank bits as
//! they need. The boards have no PRG-RAM and no IRQ. (The NESdev wiki, "INES Mapper 033", and
//! the chips' pinouts there.)

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x2000;
/// Bits of the PRG bank registers.
const PRG_BITS: u8 = 0x3F;
/// $8000 bit that selects horizontal mirroring.
pub const HORIZONTAL_BIT: u8 = 0x40;

/// Registers: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tc0190State {
    /// PRG banks at $8000 and $A000 ($8000 and $8001, bits 0-5).
    pub prg_banks: [u8; 2],
    /// CHR banks: 2 KiB ones at $0000 and $0800 ($8002, $8003), then 1 KiB ones at $1000-$1C00
    /// ($A000-$A003).
    pub chr_banks: [u8; 6],
    /// $8000 bit 6.
    pub horizontal: bool,
}

impl Tc0190State {
    /// The power-on contents are undefined; these give PRG banks 0 and 1 at $8000 and $A000 and
    /// a linear CHR layout. The games' reset code runs from the fixed banks and selects all
    /// banks itself.
    fn power_on() -> Self {
        Self { prg_banks: [0, 1], chr_banks: [0, 1, 4, 5, 6, 7], horizontal: false }
    }
}

/// Taito TC0190 board.
#[derive(Debug, Clone)]
pub struct Tc0190 {
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    chr: Chr,
    s: Tc0190State,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl Tc0190 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let len = cart.header.prg_rom_size;
        if !(len.is_power_of_two() && (2 * PRG_BANK..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("mapper 33 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() > 0x80000 {
            return Err(MapperError::Invalid("mapper 33 CHR must be at most 512 KiB"));
        }
        let mut m = Self {
            prg_banks: len / PRG_BANK,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            s: Tc0190State::power_on(),
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        33
    }

    pub fn name(&self) -> &'static str {
        "Taito TC0190"
    }

    pub fn state(&self) -> &Tc0190State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Tc0190State::power_on();
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG bank (8 KiB units) shown in window `slot` (0 = $8000 ... 3 = $E000).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = match slot {
            0 | 1 => usize::from(self.s.prg_banks[slot]),
            _ => self.prg_banks - 4 + slot,
        };
        bank & (self.prg_banks - 1)
    }

    /// 1 KiB CHR bank shown in window `window` (0 = PPU $0000 ... 7 = $1C00).
    pub fn chr_bank(&self, window: usize) -> usize {
        self.chr_map[window] / 0x400
    }

    fn update_chr(&mut self) {
        let c = self.s.chr_banks.map(usize::from);
        let banks = [2 * c[0], 2 * c[0] + 1, 2 * c[1], 2 * c[1] + 1, c[2], c[3], c[4], c[5]];
        // CHR memory is a power of two in size.
        let mask = self.chr.len() - 1;
        self.chr_map = banks.map(|b| (b * 0x400) & mask);
    }

    fn map_prg_slot(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        (0..4).try_for_each(|slot| self.map_prg_slot(arena, slot))
    }

    // ------------------------------------------------------------------ CPU side

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr & 0xC000 != 0x8000 {
            return;
        }
        match addr & 0xA003 {
            reg @ (0x8000 | 0x8001) => {
                let slot = usize::from(reg & 1);
                self.s.prg_banks[slot] = value & PRG_BITS;
                if slot == 0 {
                    self.s.horizontal = value & HORIZONTAL_BIT != 0;
                }
                if let Err(e) = self.map_prg_slot(arena, slot) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("mapper 33 bank switch failed: {e}");
                }
            }
            reg => {
                let i = match reg {
                    0x8002 => 0,
                    0x8003 => 1,
                    _ => 2 + usize::from(reg & 3),
                };
                self.s.chr_banks[i] = value;
                self.update_chr();
            }
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: $8000 for its mirroring bit, and the CHR
    /// banks.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        match addr & 0xE003 {
            0x8000 => (value & HORIZONTAL_BIT != 0) != self.s.horizontal,
            0x8001 => false,
            a => a & 0xC000 == 0x8000,
        }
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
        self.chr_map[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF)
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
        self.chr.view(self.chr_map)
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        if self.s.horizontal { Mirroring::Horizontal } else { Mirroring::Vertical }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Tc0190 { state: self.s, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Tc0190 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        self.chr.restore(chr_ram.as_ref())?;
        self.s = *state;
        self.update_chr();
        Ok(())
    }
}
