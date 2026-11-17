//! Mapper 78: Irem 74HC161/32 (Holy Diver's IF-12) and Jaleco JF-16 (Uchuusen: Cosmo Carrier).
//!
//! * $8000-$BFFF: switchable 16 KiB PRG-ROM bank.
//! * $C000-$FFFF: fixed to the last 16 KiB bank.
//! * Pattern tables: one switchable 8 KiB CHR bank.
//! * Mirroring switched by the latch, wired differently on the two boards (see below).
//!
//! The hardware is a UNROM and a CNROM put together: two 74HC161 form an 8-bit latch, written
//! anywhere in $8000-$FFFF, `CCCC MPPP`. Bits 0-2 select the PRG bank, through a 74HC32 that
//! forces them high while CPU A14 is, which fixes the last bank at $C000; bits 4-7 select the
//! CHR bank. That makes up to 128 KiB of each; smaller images keep as many bank bits as they
//! need.
//!
//! Bit 3 is the mirroring, which the two boards wire differently, so that each game runs
//! with major glitches on the other's board:
//!
//! * Holy Diver (NES 2.0 submapper 3) muxes PPU A10 and A11 into CIRAM A10 with a 74HC00:
//!   0 = horizontal, 1 = vertical.
//! * Cosmo Carrier (submapper 1) connects the bit to CIRAM A10 directly, as AxROM does:
//!   0 = single-screen page 0, 1 = page 1.
//!
//! iNES 1.0 headers cannot say which, but Holy Diver images historically set the four-screen
//! bit and Cosmo Carrier images clear it, so submapper 0 follows that bit. Submapper 2, a
//! deprecated variant with fixed vertical mirroring and PRG-RAM of which no image is known, is
//! refused.
//!
//! The ROM drives the data bus during the latch write (AND-type bus conflicts: the latch gets
//! the written value ANDed with the ROM byte at that address). Holy Diver writes to a table
//! at $FEF0 that holds each value itself. No submapper is defined without them.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x4000;
const CHR_BANK: usize = 0x2000;
/// Latch bits that select the PRG bank at $8000.
const PRG_BITS: u8 = 0x07;
/// Latch bit that selects the mirroring.
pub const MIRRORING_BIT: u8 = 0x08;
/// The CHR bank number starts at this latch bit.
const CHR_SHIFT: u8 = 4;

/// How the board wires the mirroring bit of the latch to CIRAM A10.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirroringWiring {
    /// Holy Diver: 0 = horizontal, 1 = vertical.
    HorizontalVertical,
    /// Cosmo Carrier: 0 = single-screen page 0, 1 = page 1.
    SingleScreen,
}

/// Mutable board state: the latch as last written (after the bus conflict).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Irem74161State {
    pub latch: u8,
}

/// Irem 74HC161/32 board state.
#[derive(Debug, Clone)]
pub struct Irem74161 {
    /// Number of 16 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    /// Number of 8 KiB CHR banks (a power of two).
    chr_banks: usize,
    wiring: MirroringWiring,
    state: Irem74161State,
    prg_ram_len: usize,
    pub(super) chr: Chr,
}

impl Irem74161 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if h.submapper == 2 {
            return Err(MapperError::Invalid("mapper 78 submapper 2 is deprecated; no image of it is known"));
        }
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (PRG_BANK..=0x20000).contains(&len)) {
            return Err(MapperError::Invalid("mapper 78 PRG-ROM must be a power of two from 16 to 128 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=0x20000).contains(&chr.len()) {
            return Err(MapperError::Invalid("mapper 78 CHR must be from 8 to 128 KiB"));
        }
        let wiring = match h.submapper {
            1 => MirroringWiring::SingleScreen,
            3 => MirroringWiring::HorizontalVertical,
            _ if h.mirroring == Mirroring::FourScreen => MirroringWiring::HorizontalVertical,
            _ => MirroringWiring::SingleScreen,
        };
        Ok(Self {
            prg_banks: len / PRG_BANK,
            chr_banks: chr.len() / CHR_BANK,
            wiring,
            state: Irem74161State::default(),
            prg_ram_len: prg_ram_len(cart)?,
            chr,
        })
    }

    pub fn number(&self) -> u16 {
        78
    }

    pub fn name(&self) -> &'static str {
        match self.wiring {
            MirroringWiring::HorizontalVertical => "Irem 74HC161/32",
            MirroringWiring::SingleScreen => "Jaleco JF-16",
        }
    }

    pub fn state(&self) -> Irem74161State {
        self.state
    }

    pub fn wiring(&self) -> MirroringWiring {
        self.wiring
    }

    /// 16 KiB bank currently mapped at $8000-$BFFF.
    pub fn prg_bank(&self) -> usize {
        usize::from(self.state.latch & PRG_BITS) & (self.prg_banks - 1)
    }

    /// 8 KiB bank currently mapped at PPU $0000-$1FFF.
    pub fn chr_bank(&self) -> usize {
        usize::from(self.state.latch >> CHR_SHIFT) & (self.chr_banks - 1)
    }

    /// Power-on register state: banks 0, mirroring bit clear. The latch is undefined on
    /// hardware; Holy Diver's reset code runs from the fixed bank and selects its banks itself.
    pub fn power_on(&mut self) {
        self.state = Irem74161State::default();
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
            panic!("mapper 78 bank switch failed: {e}");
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
        let set = self.state.latch & MIRRORING_BIT != 0;
        match (self.wiring, set) {
            (MirroringWiring::HorizontalVertical, false) => Mirroring::Horizontal,
            (MirroringWiring::HorizontalVertical, true) => Mirroring::Vertical,
            (MirroringWiring::SingleScreen, false) => Mirroring::SingleScreenLow,
            (MirroringWiring::SingleScreen, true) => Mirroring::SingleScreenHigh,
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Irem74161 { state: self.state, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Irem74161 { state, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.state = *state;
        Ok(())
    }
}
