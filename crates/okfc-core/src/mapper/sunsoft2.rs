//! Mapper 93: the Sunsoft-2 on the Sunsoft-3R board (Fantasy Zone, Shanghai).
//!
//! * $8000-$BFFF: switchable 16 KiB PRG-ROM bank, selected by writing anywhere in
//!   $8000-$FFFF: `.PPP ...E`. Three bank bits, so up to 128 KiB.
//! * $C000-$FFFF: fixed to the last 16 KiB bank.
//! * Pattern tables: 8 KiB of CHR-RAM, unbanked. E (bit 0) enables it: the chip puts it out on
//!   CHR A13, which the board wires to the RAM's positive chip enable, so while it is clear
//!   writes are ignored and reads are open bus, the low byte of the address as on mapper 185
//!   (NESdev wiki, "INES Mapper 093" and "Sunsoft 2 pinout"). The wiki knows no game that
//!   turns the RAM off; every entry of Shanghai's bank table has bit 0 set. An image with 8 KiB
//!   of CHR-ROM instead (no game) is taken the same way.
//! * Fixed mirroring from the header: the 3R board is jumpered for it, and does not use the
//!   chip's one-screen output, nor its CHR bank bits, which only the CHR-ROM of the Sunsoft-3
//!   board (mapper 89) has.
//!
//! The board has AND-type bus conflicts: the ROM drives the data bus during the register
//! write, so the latched value is the written value ANDed with the ROM byte at that address.
//! The games write to a table that holds each value in the fixed bank. NES 2.0 defines no
//! submapper for the board.
//!
//! The latch is undefined at power-on; Shanghai writes it first thing in its reset code, before
//! it fills the CHR-RAM.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, chr_open_bus, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x4000;
/// The CHR memory: a single RAM chip, unbanked.
const CHR_SIZE: usize = 0x2000;
/// The register bits the board uses: the PRG-ROM bank and the CHR-RAM enable.
const LATCH_BITS: u8 = PRG_BITS | CHR_ENABLE;
/// Register bits that select the 16 KiB bank at $8000.
const PRG_BITS: u8 = 0x70;
const PRG_SHIFT: u8 = 4;
/// Register bit that enables the CHR-RAM.
const CHR_ENABLE: u8 = 0x01;

/// Sunsoft-2 (Sunsoft-3R) board state.
#[derive(Debug, Clone)]
pub struct Sunsoft2 {
    /// Number of 16 KiB PRG-ROM banks (a power of two).
    banks: usize,
    /// The register bits the board uses ([`LATCH_BITS`]), as last written.
    latch: u8,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Sunsoft2 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (PRG_BANK..=8 * PRG_BANK).contains(&len)) {
            return Err(MapperError::Invalid("mapper 93 PRG-ROM must be a power of two from 16 to 128 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() != CHR_SIZE {
            return Err(MapperError::Invalid("mapper 93 boards have 8 KiB of CHR"));
        }
        let mut board =
            Self { banks: len / PRG_BANK, latch: 0, prg_ram_len: prg_ram_len(cart)?, chr, mirroring: h.mirroring };
        board.power_on();
        Ok(board)
    }

    pub fn number(&self) -> u16 {
        93
    }

    pub fn name(&self) -> &'static str {
        "Sunsoft-2 (Sunsoft-3R)"
    }

    /// The register bits the board uses ([`LATCH_BITS`]), as last written.
    pub fn latch(&self) -> u8 {
        self.latch
    }

    /// 16 KiB bank currently mapped at $8000-$BFFF.
    pub fn bank(&self) -> usize {
        // The bank count is a power of two: smaller PRG-ROM ignores the high lines, as its
        // board leaves them unconnected.
        usize::from(self.latch >> PRG_SHIFT) & (self.banks - 1)
    }

    /// Does the CHR-RAM answer?
    #[inline]
    pub fn chr_enabled(&self) -> bool {
        self.latch & CHR_ENABLE != 0
    }

    /// Power-on register state: latch 0, so bank 0 at $8000 and the CHR-RAM off.
    pub fn power_on(&mut self) {
        self.latch = 0;
    }

    fn map_switchable(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, self.bank() * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_switchable(arena)?;
        let last = (self.banks - 1) * PRG_BANK;
        arena.map(PRG_ROM_PAGE + PAGES_PER_16K, PAGES_PER_16K, Region::PrgRom, last, Access::Read)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let value = value & arena.peek(addr).unwrap_or(0xFF) & LATCH_BITS;
        let old_bank = self.bank();
        self.latch = value;
        if self.bank() != old_bank
            && let Err(e) = self.map_switchable(arena)
        {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("Sunsoft-2 bank switch failed: {e}");
        }
    }

    /// Every register write may turn the CHR-RAM on or off, so the PPU has to be caught up
    /// first. Even a write that keeps bit 0 may clear it through a bus conflict, and the ROM
    /// byte is not known here.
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
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.ppu_peek(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        if self.chr_enabled() { self.chr.read(addr) } else { addr as u8 }
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        if self.chr_enabled() {
            self.chr.write(addr, value);
        }
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        if self.chr_enabled() { self.chr.view(CHR_UNBANKED) } else { chr_open_bus() }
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
        MapperSnapshot::Sunsoft2 { latch: self.latch, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Sunsoft2 { latch, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if latch & !LATCH_BITS != 0 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.latch = *latch;
        Ok(())
    }
}
