//! Mapper 77: Irem's LROG017 board (Napoleon Senki).
//!
//! * $8000-$FFFF: one switchable 32 KiB PRG-ROM bank.
//! * PPU $0000-$07FF: a switchable 2 KiB CHR-ROM bank.
//! * PPU $0800-$1FFF: 6 KiB of CHR-RAM, fixed.
//! * Four nametables: $2000-$27FF in the board's RAM, $2800-$2FFF in CIRAM.
//! * PPU $3000-$3FFF: nothing answers.
//! * No PRG-RAM.
//!
//! Two 74HC161s latch a write anywhere in $8000-$FFFF, `CCCC PPPP`: P selects the PRG bank and
//! C the CHR-ROM bank (NESdev wiki, "INES Mapper 077"), for up to 512 KiB of PRG-ROM and 32 KiB
//! of CHR-ROM; smaller images keep as many bank bits as they need. Napoleon Senki has 128 KiB
//! and 32 KiB.
//!
//! A 74HC138 splits the PPU's 16 KiB address space into eight 2 KiB regions: the one at $0000
//! selects the CHR-ROM, the one at $2800 CIRAM, and a 74HC21 (two 4-input AND gates) joins the
//! four from $0800 to $27FF into the select of an 8 KiB SRAM (NesCartDB lists the chips). PPU
//! A0-A12 address the SRAM, so its first 2 KiB are the nametables at $2000-$27FF and the rest
//! the pattern tables at $0800-$1FFF. The NES 2.0 header gives the whole SRAM as 8 KiB of
//! CHR-RAM; the board has it whatever the header says. okfc keeps the 6 KiB of pattern tables
//! after the CHR-ROM ([`Chr::rom_and_ram`]) and the 2 KiB of nametables in the PPU, as the two
//! pages that four-screen boards add to CIRAM: [`Mirroring::FourScreen`], whatever the header
//! says (the wiki notes that the order of the SRAM's banks does not matter to emulation).
//!
//! The regions at $3000 and $3800 select nothing, so where other boards repeat the nametables,
//! PPU reads find the low byte of the address that the PPU has just put on the bus it shares
//! with the data (see [`super::common::chr_open_bus`]), and writes are lost
//! ([`Lrog017::nametable`]). The CPU only meets this through $2007: rendering fetches its
//! nametables below $3000, and the buffer filled by a read of the palette takes the open bus.
//!
//! The ROM drives the data bus during the latch write (AND-type bus conflicts: the latch gets
//! the written value ANDed with the ROM byte at that address; the wiki lists the board among
//! those with bus conflicts). Napoleon Senki writes to a table at $FC84 that holds each value
//! itself, `LDA $FC84,X` / `STA $FC84,X`.
//!
//! The latch comes up undefined. okfc starts it at 0. Every bank of Napoleon Senki holds the
//! same vectors and reset code, which writes 0 to the latch before it switches banks.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PRG_ROM_PAGE, map_prg_ram};
use super::{ChrView, MapperError, MapperSnapshot, Nametable};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x8000;
/// The CHR-ROM bank at PPU $0000-$07FF.
const CHR_BANK: usize = 0x800;
/// The SRAM's pattern tables at PPU $0800-$1FFF.
const CHR_RAM: usize = 0x1800;
/// Latch bits that select the PRG bank.
const PRG_BITS: u8 = 0x0F;
/// The CHR bank number starts at this latch bit.
const CHR_SHIFT: u8 = 4;

/// Mutable board state: the latch as last written (after the bus conflict).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lrog017State {
    pub latch: u8,
}

/// Irem LROG017 board state.
#[derive(Debug, Clone)]
pub struct Lrog017 {
    /// Number of 32 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    /// Number of 2 KiB CHR-ROM banks (a power of two).
    chr_banks: usize,
    state: Lrog017State,
    /// The CHR-ROM, then the 6 KiB of CHR-RAM.
    pub(super) chr: Chr,
}

impl Lrog017 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let len = cart.header.prg_rom_size;
        if !(len.is_power_of_two() && (PRG_BANK..=16 * PRG_BANK).contains(&len)) {
            return Err(MapperError::Invalid("mapper 77 PRG-ROM must be a power of two from 32 to 512 KiB"));
        }
        let rom = cart.chr_rom.len();
        if !(rom.is_power_of_two() && (CHR_BANK..=16 * CHR_BANK).contains(&rom)) {
            return Err(MapperError::Invalid("mapper 77 CHR-ROM must be a power of two from 2 to 32 KiB"));
        }
        Ok(Self {
            prg_banks: len / PRG_BANK,
            chr_banks: rom / CHR_BANK,
            state: Lrog017State::default(),
            chr: Chr::rom_and_ram(cart, CHR_RAM)?,
        })
    }

    pub fn number(&self) -> u16 {
        77
    }

    pub fn name(&self) -> &'static str {
        "Irem LROG017"
    }

    pub fn state(&self) -> Lrog017State {
        self.state
    }

    /// Size of the PRG-RAM region: none, whatever the header says (iNES 1.0 headers give
    /// 8 KiB).
    pub fn prg_ram_size(&self) -> usize {
        0
    }

    /// 32 KiB bank currently mapped at $8000-$FFFF.
    pub fn prg_bank(&self) -> usize {
        usize::from(self.state.latch & PRG_BITS) & (self.prg_banks - 1)
    }

    /// 2 KiB CHR-ROM bank currently mapped at PPU $0000-$07FF.
    pub fn chr_bank(&self) -> usize {
        usize::from(self.state.latch >> CHR_SHIFT) & (self.chr_banks - 1)
    }

    /// Power-on register state: the latch clear (see the module documentation).
    pub fn power_on(&mut self) {
        self.state = Lrog017State::default();
    }

    fn map_bank(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(PRG_ROM_PAGE, PRG_BANK / GUEST_PAGE_SIZE, Region::PrgRom, self.prg_bank() * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, 0)?;
        self.map_bank(arena)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let old_bank = self.prg_bank();
        self.state.latch = value & arena.peek(addr).unwrap_or(0xFF);
        if self.prg_bank() != old_bank
            && let Err(e) = self.map_bank(arena)
        {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("mapper 77 bank switch failed: {e}");
        }
    }

    /// Every latch write may switch the CHR bank, so the PPU has to be caught up first. Even a
    /// write that keeps the CHR bits may change them through a bus conflict, and the ROM byte
    /// is not known here.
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

    /// Offset in [`Self::chr`] of pattern address `addr`: the CHR-ROM bank below $0800, the
    /// CHR-RAM above, which starts with $0800.
    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        let addr = usize::from(addr & 0x1FFF);
        if addr < CHR_BANK { self.chr_bank() * CHR_BANK + addr } else { self.chr.ram_start() - CHR_BANK + addr }
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    /// Stored above $0800; the CHR-ROM ignores it.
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
        self.chr.view(std::array::from_fn(|w| self.chr_offset(w as u16 * 0x400)))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        Mirroring::FourScreen
    }

    /// Where nametable `table` lives (see [`super::Mapper::nametable`]): the four pages of a
    /// four-screen board, except that with PPU A12 set (`table & 4`, $3000-$3FFF) nothing
    /// answers, which [`Self::nt_read`] gives.
    #[inline]
    pub fn nametable(&self, table: u16) -> Nametable {
        if table & 4 != 0 { Nametable::Board } else { Nametable::Ciram((table & 3) as u8) }
    }

    /// Read of PPU $3000-$3FFF, where nothing answers: the low byte of the address, left on
    /// the bus.
    pub fn nt_read(&self, addr: u16) -> u8 {
        addr as u8
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Lrog017 { state: self.state, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Lrog017 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        self.chr.restore(chr_ram.as_ref())?;
        self.state = *state;
        Ok(())
    }
}
