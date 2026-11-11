//! Mappers 70 and 152: Bandai's latch boards (Kamen Rider Club, Family Trainer games;
//! Gegege no Kitarou 2, Arkanoid II).
//!
//! * $8000-$BFFF: switchable 16 KiB PRG-ROM bank.
//! * $C000-$FFFF: fixed to the last 16 KiB bank.
//! * Pattern tables: one switchable 8 KiB CHR bank.
//!
//! A latch written anywhere in $8000-$FFFF selects the banks: mapper 78 with the nibbles
//! swapped. Its low four bits select the CHR bank, up to 128 KiB. The high ones differ:
//!
//! * Mapper 70, `PPPP CCCC`: the PRG bank, up to 256 KiB. The mirroring is fixed by the
//!   board, as the header says.
//! * Mapper 152, `MPPP CCCC`: bits 4-6 select the PRG bank, up to 128 KiB, and bit 7 the page
//!   of CIRAM shown in all four nametables: 0 = page 0, 1 = page 1.
//!
//! Smaller images keep as many bank bits as they need. Before mapper 152 was assigned, images
//! of its board were given mapper 70 with the four-screen bit set, which no board of mapper 70
//! has: such images get the board of mapper 152.
//!
//! The ROM drives the data bus during the latch write (AND-type bus conflicts: the latch gets
//! the written value ANDed with the ROM byte at that address). The games write to a table at
//! $C000 that holds each value itself.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x4000;
const CHR_BANK: usize = 0x2000;
/// The PRG bank number starts at this latch bit.
const PRG_SHIFT: u8 = 4;
/// Latch bit that selects the CIRAM page on mapper 152.
pub const PAGE_BIT: u8 = 0x80;

/// Mutable board state: the latch as last written (after the bus conflict).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bandai74161State {
    pub latch: u8,
}

/// Bandai latch board state.
#[derive(Debug, Clone)]
pub struct Bandai74161 {
    /// The header's mapper number, 70 or 152.
    number: u16,
    /// Number of 16 KiB PRG-ROM banks (a power of two, at most 8 on mapper 152, so that the
    /// PRG bank mask leaves out bit 7).
    prg_banks: usize,
    /// Number of 8 KiB CHR banks (a power of two, at most 16).
    chr_banks: usize,
    /// The mirroring of mapper 70's board; `None` on mapper 152's, whose latch selects it.
    fixed_mirroring: Option<Mirroring>,
    state: Bandai74161State,
    prg_ram_len: usize,
    pub(super) chr: Chr,
}

impl Bandai74161 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let fixed_mirroring = match (h.mapper, h.mirroring) {
            (70, Mirroring::Horizontal | Mirroring::Vertical) => Some(h.mirroring),
            _ => None,
        };
        let len = h.prg_rom_size;
        let max = if fixed_mirroring.is_some() { 0x40000 } else { 0x20000 };
        if !(len.is_power_of_two() && (PRG_BANK..=max).contains(&len)) {
            return Err(MapperError::Invalid(if fixed_mirroring.is_some() {
                "mapper 70 PRG-ROM must be a power of two from 16 to 256 KiB"
            } else {
                "mapper 152 (or 70 with the four-screen bit) PRG-ROM must be a power of two from 16 to 128 KiB"
            }));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=0x20000).contains(&chr.len()) {
            return Err(MapperError::Invalid("mappers 70 and 152 take 8 to 128 KiB of CHR"));
        }
        Ok(Self {
            number: h.mapper,
            prg_banks: len / PRG_BANK,
            chr_banks: chr.len() / CHR_BANK,
            fixed_mirroring,
            state: Bandai74161State::default(),
            prg_ram_len: prg_ram_len(cart)?,
            chr,
        })
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    pub fn name(&self) -> &'static str {
        if self.fixed_mirroring.is_some() { "Bandai 74161/32" } else { "Bandai 74161/32 (one-screen)" }
    }

    pub fn state(&self) -> Bandai74161State {
        self.state
    }

    /// 16 KiB bank currently mapped at $8000-$BFFF.
    pub fn prg_bank(&self) -> usize {
        usize::from(self.state.latch >> PRG_SHIFT) & (self.prg_banks - 1)
    }

    /// 8 KiB bank currently mapped at PPU $0000-$1FFF.
    pub fn chr_bank(&self) -> usize {
        usize::from(self.state.latch) & (self.chr_banks - 1)
    }

    /// Power-on register state: banks 0, CIRAM page 0. The latch is undefined on hardware;
    /// the games' reset code runs from the fixed bank and selects the banks itself.
    pub fn power_on(&mut self) {
        self.state = Bandai74161State::default();
    }

    fn map_switchable(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, self.prg_bank() * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_switchable(arena)?;
        let last = (self.prg_banks - 1) * PRG_BANK;
        arena.map(PRG_ROM_PAGE + PAGES_PER_16K, PAGES_PER_16K, Region::PrgRom, last, Access::Read)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let old_bank = self.prg_bank();
        self.state.latch = value & arena.peek(addr).unwrap_or(0xFF);
        if self.prg_bank() == old_bank {
            return;
        }
        if let Err(e) = self.map_switchable(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("mapper {} bank switch failed: {e}", self.number());
        }
    }

    /// Every register write may switch the CHR bank or the mirroring, so the PPU has to be
    /// caught up first. Even a write that keeps those bits may change them through a bus
    /// conflict, and the ROM byte is not known here.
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
        self.chr_bank() * CHR_BANK + usize::from(addr & 0x1FFF)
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
        let base = self.chr_bank() * CHR_BANK;
        self.chr.view(CHR_UNBANKED.map(|w| base + w))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        match self.fixed_mirroring {
            Some(m) => m,
            None if self.state.latch & PAGE_BIT != 0 => Mirroring::SingleScreenHigh,
            None => Mirroring::SingleScreenLow,
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Bandai74161 { state: self.state, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Bandai74161 { state, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.state = *state;
        Ok(())
    }
}
