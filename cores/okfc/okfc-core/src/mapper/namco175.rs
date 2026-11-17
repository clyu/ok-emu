//! Mapper 210: Namco 175 (NES 2.0 submapper 1) and Namco 340 (submapper 2), cost-reduced
//! Namco 163s without its IRQ counter, sound, chip RAM and CIRAM banking.
//!
//! Each register spans $800 bytes:
//!
//! * $8000-$BFFF: 1 KiB CHR banks at PPU $0000, $0400, ..., $1C00 (all eight bits: up to
//!   256 KiB).
//! * $C000 (175 only): bit 0 enables writes to the PRG-RAM at $6000-$7FFF; clear, it is
//!   read-only.
//! * $E000, $E800, $F000: 8 KiB PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5: up to
//!   512 KiB). $E000-$FFFF shows the last bank. On the 340, bits 6-7 of $E000 select the
//!   mirroring: 0 one-screen CIRAM page 0, 1 vertical, 2 one-screen page 1, 3 horizontal.
//!
//! The rest reaches nothing, the 163's registers included ($4800-$5FFF, $C800-$DFFF, $F800):
//! Splatterhouse and Famista '91 set all of them on reset, and Splatterhouse writes the 163's
//! nametable registers every frame.
//!
//! The 175 has its mirroring wired on the board (the header's); its games write the matching
//! bits to $E000 anyway. It takes up to 8 KiB of PRG-RAM, mirrored through $6000-$7FFF if
//! smaller: Family Circuit '91 has 2 KiB, Splatterworld 8 KiB. The 340 has none, whatever the
//! header says.
//!
//! The enable bit only write-protects. The NESdev wiki says no more than "1: Enable PRG RAM";
//! naruko's notes on the 175 and 340 (2013), which it was transcribed from, list the function
//! as write protect control of the external RAM, the term they use for the 163's $F800, whose
//! protected RAM reads as RAM. Family Circuit '91 reads its save's signature at $7F80 with the
//! bit clear, sets it only around its writes and clears it after them: with reads cut off it
//! would erase its battery save on every power-on.
//!
//! Submapper 0 means the 175 if a NES 2.0 header gives PRG-RAM or an iNES 1.0 header the
//! battery flag, and the 340 otherwise, which suits all the commercial games. (The NESdev wiki,
//! "INES Mapper 210" and "NES 2.0 submappers".)
//!
//! Many images of these games give mapper 19 (Namco 163) instead.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, HeaderFormat, Mirroring};

const PRG_BANK: usize = 0x2000;

/// Registers: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Namco175State {
    /// $8000-$BFFF: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// $E000, $E800, $F000 as written.
    pub prg_registers: [u8; 3],
    /// $C000 bit 0 (175 only): the PRG-RAM takes writes.
    pub prg_ram_enabled: bool,
}

impl Namco175State {
    /// The power-on contents are undefined; these give PRG banks 0-2, a linear CHR layout,
    /// one-screen mirroring on the 340 and the PRG-RAM read-only. Splatterhouse and Dream Master
    /// set the banks and the mirroring from the fixed bank before they turn rendering on.
    fn power_on() -> Self {
        Self { chr_banks: [0, 1, 2, 3, 4, 5, 6, 7], prg_registers: [0, 1, 2], prg_ram_enabled: false }
    }
}

/// Namco 175 or 340 board.
#[derive(Debug, Clone)]
pub struct Namco175 {
    /// The Namco 340: mirroring from $E000, no PRG-RAM.
    n340: bool,
    /// Number of 8 KiB PRG-ROM banks.
    prg_banks: usize,
    /// The 175's mirroring, wired on the board.
    wired: Mirroring,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    s: Namco175State,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl Namco175 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let n340 = match h.submapper {
            0 if h.format == HeaderFormat::Nes20 => h.total_prg_ram() == 0,
            0 => !h.battery,
            1 => false,
            2 => true,
            _ => return Err(MapperError::Invalid("unknown mapper 210 submapper")),
        };
        let len = h.prg_rom_size;
        if len == 0 || !len.is_multiple_of(PRG_BANK) || len > 0x80000 {
            return Err(MapperError::Invalid("mapper 210 PRG-ROM must be 8-512 KiB in 8 KiB banks"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("mapper 210 CHR must be 1-256 KiB"));
        }
        if !n340 && h.mirroring == Mirroring::FourScreen {
            return Err(MapperError::Invalid("the Namco 175 is wired for horizontal or vertical mirroring"));
        }
        let mut m = Self {
            n340,
            prg_banks: len / PRG_BANK,
            wired: h.mirroring,
            prg_ram_len: if n340 { 0 } else { prg_ram_len(cart)? },
            chr,
            s: Namco175State::power_on(),
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        210
    }

    pub fn name(&self) -> &'static str {
        if self.n340 { "Namco 340" } else { "Namco 175" }
    }

    /// The board is a Namco 340, not a 175.
    pub fn is_340(&self) -> bool {
        self.n340
    }

    pub fn state(&self) -> &Namco175State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Namco175State::power_on();
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        match slot {
            0..=2 => usize::from(self.s.prg_registers[slot] & 0x3F) % self.prg_banks,
            _ => self.prg_banks - 1,
        }
    }

    /// 1 KiB CHR bank shown in window `window` (0 = PPU $0000 ... 7 = $1C00).
    pub fn chr_bank(&self, window: usize) -> usize {
        self.chr_map[window] / 0x400
    }

    /// Size of the PRG-RAM at $6000-$7FFF in bytes (0 on the 340).
    pub fn prg_ram_size(&self) -> usize {
        self.prg_ram_len
    }

    fn update_chr(&mut self) {
        // CHR memory is a power of two in size.
        let mask = self.chr.len() - 1;
        self.chr_map = self.s.chr_banks.map(|b| (usize::from(b) * 0x400) & mask);
    }

    fn map_prg_slot(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * PRG_BANK, Access::Read)
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.s.prg_ram_enabled { Access::ReadWrite } else { Access::Read };
        map_prg_ram_with(arena, self.prg_ram_len, access)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_prg_ram(arena)?;
        (0..4).try_for_each(|slot| self.map_prg_slot(arena, slot))
    }

    // ------------------------------------------------------------------ CPU side

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let result = match addr {
            0x8000..=0xBFFF => {
                self.s.chr_banks[usize::from((addr - 0x8000) >> 11)] = value;
                self.update_chr();
                Ok(())
            }
            0xC000..=0xC7FF if !self.n340 => {
                self.s.prg_ram_enabled = value & 1 != 0;
                self.map_prg_ram(arena)
            }
            0xE000..=0xF7FF => {
                let slot = usize::from((addr - 0xE000) >> 11);
                self.s.prg_registers[slot] = value;
                self.map_prg_slot(arena, slot)
            }
            // The 163's registers, and writes to write-protected PRG-RAM.
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("mapper 210 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks, and on the 340 a write to
    /// $E000 that changes the mirroring.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        match addr {
            0x8000..=0xBFFF => true,
            0xE000..=0xE7FF => self.n340 && (value ^ self.s.prg_registers[0]) & 0xC0 != 0,
            _ => false,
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
        if !self.n340 {
            return self.wired;
        }
        match self.s.prg_registers[0] >> 6 {
            0 => Mirroring::SingleScreenLow,
            1 => Mirroring::Vertical,
            2 => Mirroring::SingleScreenHigh,
            _ => Mirroring::Horizontal,
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Namco175 { state: self.s, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Namco175 { state, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.s = *state;
        self.update_chr();
        Ok(())
    }
}
