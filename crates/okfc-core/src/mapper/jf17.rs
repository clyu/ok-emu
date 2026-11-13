//! Mapper 72: Jaleco's JF-17 board (Moero!! Juudou Warriors, Moero!! Pro Tennis, Pinball
//! Quest).
//!
//! * $8000-$BFFF: switchable 16 KiB PRG-ROM bank, up to 128 KiB.
//! * $C000-$FFFF: fixed to the last 16 KiB bank.
//! * Pattern tables: one switchable 8 KiB CHR bank, up to 128 KiB.
//! * Fixed mirroring from the header: the board selects it with a cuttable trace.
//! * No PRG-RAM.
//!
//! A write anywhere in $8000-$FFFF, `PCRS BBBB`, reaches a 74161 that keeps its high nibble, as
//! on Nintendo's discrete boards. Its P and C outputs clock two 74174s, each of which takes the
//! low nibble of the data bus when its clock rises (NESdev wiki, "INES Mapper 072"):
//!
//! * P (bit 7) set after a write that left it clear loads the PRG bank from bits 0-2: three of
//!   a 7432's OR gates make the PRG-ROM lines A14-A16, so the board has three bank bits.
//! * C (bit 6) set after a write that left it clear loads the CHR bank from bits 0-3.
//! * R (bit 5) and S (bit 4) drive the /RESET and /START inputs of the µPD7756C speech chip
//!   that Moero!! Pro Tennis has, which plays the sound that A4-A0 of the write select. okfc
//!   does not emulate the chip, whose ADPCM samples the image does not hold (the wiki notes
//!   that the chip of mapper 86 takes a separate set of sample files), so the game plays
//!   without speech.
//!
//! A write with P or C already set loads nothing, so the games write each bank number twice,
//! with the bit set and then with it clear: Juudou Warriors `$B0 | bank` then `$30 | bank` for
//! the PRG bank, `$70 | bank` then `$30 | bank` for the CHR bank.
//!
//! The ROM drives the data bus during the write (AND-type bus conflicts: both chips take the
//! written value ANDed with the ROM byte at that address). The games write to tables in the
//! fixed bank that hold each value: $C000 + value in the Moero!! games, $40-$4F, $00-$0F and
//! $80-$87 in a row from $C05E in Pinball Quest, which the wiki says sometimes writes other
//! values there, on bits that end up not mattering.
//!
//! The chips come up undefined. okfc starts them clear (banks 0, P and C clear), so the first
//! write that sets P or C loads its bank. The Moero!! games write both bits clear in their reset
//! code before they switch banks; the first write of Pinball Quest sets P to load PRG bank 0.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x4000;
const CHR_BANK: usize = 0x2000;
/// Latch bit whose rise loads the PRG bank.
pub const PRG_STROBE: u8 = 0x80;
/// Latch bit whose rise loads the CHR bank.
pub const CHR_STROBE: u8 = 0x40;
/// The bits the 74161 keeps: the strobes and the speech chip's /RESET and /START.
const LATCH_BITS: u8 = 0xF0;
/// The bits of the PRG bank register (the 74174's fourth one drives nothing).
const PRG_BITS: u8 = 0x07;
const CHR_BITS: u8 = 0x0F;

/// Mutable board state, after the bus conflicts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Jf17State {
    /// The 74161: the high nibble of the last write, low nibble 0.
    pub latch: u8,
    /// PRG bank register (bits 0-2).
    pub prg_bank: u8,
    /// CHR bank register (bits 0-3).
    pub chr_bank: u8,
}

/// JF-17 board state.
#[derive(Debug, Clone)]
pub struct Jf17 {
    /// Number of 16 KiB PRG-ROM banks (a power of two, at most 8).
    prg_banks: usize,
    /// Number of 8 KiB CHR banks (a power of two, at most 16).
    chr_banks: usize,
    state: Jf17State,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Jf17 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (PRG_BANK..=8 * PRG_BANK).contains(&len)) {
            return Err(MapperError::Invalid("mapper 72 PRG-ROM must be a power of two from 16 to 128 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=16 * CHR_BANK).contains(&chr.len()) {
            return Err(MapperError::Invalid("mapper 72 takes 8 to 128 KiB of CHR"));
        }
        Ok(Self {
            prg_banks: len / PRG_BANK,
            chr_banks: chr.len() / CHR_BANK,
            state: Jf17State::default(),
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        72
    }

    pub fn name(&self) -> &'static str {
        "Jaleco JF-17"
    }

    pub fn state(&self) -> Jf17State {
        self.state
    }

    /// 16 KiB bank currently mapped at $8000-$BFFF. Smaller PRG-ROM ignores the high bank
    /// lines.
    pub fn prg_bank(&self) -> usize {
        usize::from(self.state.prg_bank) & (self.prg_banks - 1)
    }

    /// 8 KiB bank currently mapped at PPU $0000-$1FFF.
    pub fn chr_bank(&self) -> usize {
        usize::from(self.state.chr_bank) & (self.chr_banks - 1)
    }

    /// Power-on register state: all clear (see the module documentation).
    pub fn power_on(&mut self) {
        self.state = Jf17State::default();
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
        let value = value & arena.peek(addr).unwrap_or(0xFF);
        let rising = value & !self.state.latch;
        self.state.latch = value & LATCH_BITS;
        if rising & CHR_STROBE != 0 {
            self.state.chr_bank = value & CHR_BITS;
        }
        if rising & PRG_STROBE != 0 {
            let old_bank = self.prg_bank();
            self.state.prg_bank = value & PRG_BITS;
            if self.prg_bank() != old_bank
                && let Err(e) = self.map_switchable(arena)
            {
                // Only fails if the host refuses to mmap; nothing sensible to recover.
                panic!("mapper 72 bank switch failed: {e}");
            }
        }
    }

    /// Only a write that sets C while the 74161 holds it clear can switch the CHR bank. A bus
    /// conflict can clear C in such a write too, and the ROM byte is not known here: the PPU is
    /// then caught up for nothing.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        addr >= 0x8000 && value & !self.state.latch & CHR_STROBE != 0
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
        self.mirroring
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Jf17 { state: self.state, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Jf17 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.latch & !LATCH_BITS != 0 || state.prg_bank & !PRG_BITS != 0 || state.chr_bank & !CHR_BITS != 0 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.state = *state;
        Ok(())
    }
}
