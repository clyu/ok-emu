//! Mappers 2 (UxROM: UNROM, UOROM and larger NES 2.0 variants), 94 (UN1ROM) and 180 (the
//! UNROM of Crazy Climber).
//!
//! * $8000-$BFFF: switchable 16 KiB PRG-ROM bank, selected by writing anywhere in
//!   $8000-$FFFF.
//! * $C000-$FFFF: fixed to the last 16 KiB bank.
//! * Pattern tables: 8 KiB CHR-RAM (CHR-ROM on a few boards), no CHR banking.
//! * Fixed mirroring from the header.
//!
//! NES 2.0 submapper 2 boards have AND-type bus conflicts: the ROM drives the data bus
//! during the register write, so the latched value is the written value ANDed with the ROM
//! byte at that address. Games avoid surprises by writing to a table that holds the bank
//! number itself. Submappers 0 (unspecified) and 1 are emulated without conflicts.
//!
//! Mapper 180 is an UNROM board whose 74HC08 ANDs CPU A14 with the latch where UNROM's
//! 74HC32 ORs them: $8000-$BFFF is fixed to the first bank, and the latch switches
//! $C000-$FFFF, vectors included. Its only game, Crazy Climber, has the same vectors in every
//! bank, pointing into the fixed bank. The board has bus conflicts, which NES 2.0 has no
//! submapper to leave out, so they are always emulated; the game writes the bank number to a
//! table that holds it.
//!
//! Mapper 94 is UN1ROM (HVC-UN1ROM), the board of Senjou no Ookami: UNROM with the bank number
//! in bits 2-4 of the written value (`xxxP PPxx` on the NESdev wiki), for 128 KiB of PRG-ROM.
//! It has bus conflicts, always emulated too; the game writes the bank number shifted left by
//! two to a table at $FF00 that holds it so.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// The mapper number of the board with the first bank fixed.
const FIXED_FIRST: u16 = 180;
/// The mapper number of UN1ROM, which takes the bank number from bits 2-4.
const UN1ROM: u16 = 94;

/// UxROM board state.
#[derive(Debug, Clone)]
pub struct Uxrom {
    /// iNES mapper number: 2, [`UN1ROM`] or [`FIXED_FIRST`].
    number: u16,
    /// Number of 16 KiB PRG-ROM banks.
    banks: usize,
    /// Bank mapped at the switchable window.
    bank: usize,
    /// Mapper 180: the first bank is fixed at $8000 and the latch switches $C000-$FFFF.
    fixed_first: bool,
    /// Bit of the written value that the bank number starts at: 2 on UN1ROM, else 0.
    shift: u32,
    bus_conflicts: bool,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Uxrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if h.prg_rom_size == 0 || !h.prg_rom_size.is_multiple_of(0x4000) {
            return Err(MapperError::Invalid("UxROM PRG-ROM must be a multiple of 16 KiB"));
        }
        let fixed_first = h.mapper == FIXED_FIRST;
        let un1rom = h.mapper == UN1ROM;
        Ok(Self {
            number: h.mapper,
            banks: h.prg_rom_size / 0x4000,
            bank: 0,
            fixed_first,
            shift: if un1rom { 2 } else { 0 },
            bus_conflicts: fixed_first || un1rom || h.submapper == 2,
            prg_ram_len: prg_ram_len(cart)?,
            chr: Chr::new(cart)?,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    pub fn name(&self) -> &'static str {
        match self.number {
            FIXED_FIRST => "UxROM (first bank fixed)",
            UN1ROM => "UN1ROM",
            _ => "UxROM",
        }
    }

    /// Bank currently mapped at the switchable window ([`Uxrom::window`]).
    pub fn bank(&self) -> usize {
        self.bank
    }

    /// CPU address of the switchable bank: $8000, or $C000 on mapper 180.
    pub fn window(&self) -> u16 {
        if self.fixed_first { 0xC000 } else { 0x8000 }
    }

    /// First arena pages of the switchable and the fixed bank.
    fn pages(&self) -> (usize, usize) {
        let (low, high) = (PRG_ROM_PAGE, PRG_ROM_PAGE + PAGES_PER_16K);
        if self.fixed_first { (high, low) } else { (low, high) }
    }

    fn map_switchable(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(self.pages().0, PAGES_PER_16K, Region::PrgRom, self.bank * 0x4000, Access::Read)
    }

    /// Power-on register state: bank 0 in the switchable window.
    pub fn power_on(&mut self) {
        self.bank = 0;
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_switchable(arena)?;
        let fixed = if self.fixed_first { 0 } else { (self.banks - 1) * 0x4000 };
        arena.map(self.pages().1, PAGES_PER_16K, Region::PrgRom, fixed, Access::Read)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let value = if self.bus_conflicts { value & arena.peek(addr).unwrap_or(0xFF) } else { value };
        let bank = usize::from(value >> self.shift) % self.banks;
        if bank == self.bank {
            return;
        }
        self.bank = bank;
        if let Err(e) = self.map_switchable(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("UxROM bank switch failed: {e}");
        }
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
        MapperSnapshot::Uxrom { bank: self.bank as u32, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Uxrom { bank, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let bank = *bank as usize;
        if bank >= self.banks {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.bank = bank;
        Ok(())
    }
}
