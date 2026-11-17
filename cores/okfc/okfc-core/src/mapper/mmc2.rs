//! Mappers 9 and 10: Nintendo MMC2 (PNROM, PEEOROM) and MMC4 (FJROM, FKROM).
//!
//! Both chips switch the 4 KiB halves of the pattern tables by themselves while the PPU
//! renders: each half has two CHR bank registers and a latch that picks one of them, which the
//! PPU sets by fetching tile $FD or $FE. Games put such a tile where the picture is to change
//! banks, which gives more than 256 tiles per pattern table.
//!
//! Registers, decoded by A12-A15 in $A000-$FFFF:
//!
//! * $A000: PRG-ROM bank (bits 0-3). The MMC2 shows it as 8 KiB at $8000, and the last three
//!   8 KiB banks at $A000-$FFFF; the MMC4 shows it as 16 KiB at $8000, and the last 16 KiB at
//!   $C000.
//! * $B000 and $C000: the 4 KiB CHR bank (bits 0-4) at PPU $0000 while latch 0 holds $FD and
//!   $FE. $D000 and $E000: the same for PPU $1000 and latch 1. They bank CHR-RAM too.
//! * $F000: mirroring, vertical (bit 0 clear) or horizontal.
//!
//! # The latches
//!
//! A PPU read of $1FD8-$1FDF sets latch 1 to $FD, and one of $1FE8-$1FEF sets it to $FE: the
//! high plane of tile $FD or $FE in the right pattern table. The MMC4 does the same for latch
//! 0 at $0FD8-$0FDF and $0FE8-$0FEF; the MMC2 only at $0FD8 and $0FE8, so its left table
//! switches only on the top row of the tile, which suits sprites. The latch changes after the
//! read, so the tile itself still comes from the old bank. Every PPU read counts: background
//! and sprite fetches, those of empty sprite slots (with 8x16 sprites they set latch 1 to $FE
//! on some lines), and $2007 reads.
//!
//! Pattern reads therefore change the banks, and the PPU makes them through
//! [`Mmc2::ppu_read`], one by one in the order of the fetches, instead of reading a
//! [`ChrView`] for a whole line as for other boards.
//!
//! # PRG-RAM
//!
//! The MMC4 boards have 8 KiB of PRG-RAM at $6000-$7FFF, battery-backed for the save games of
//! Fire Emblem and Famicom Wars. The MMC2 has none except on the PlayChoice-10 board of
//! Punch-Out!!. Either way the header's size goes, always enabled.
//!
//! The power-on state of the registers and latches is undefined. Games set the registers before
//! they render, and the first $FD or $FE tile sets the latches.
//!
//! Reference: <https://www.nesdev.org/wiki/MMC2>, <https://www.nesdev.org/wiki/MMC4>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// Size of a CHR bank, which is also each latch's half of the pattern tables.
const CHR_BANK: usize = 0x1000;

/// Registers and latches: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mmc2State {
    /// $A000: PRG-ROM bank (8 KiB on the MMC2, 16 KiB on the MMC4).
    pub prg_bank: u8,
    /// 4 KiB CHR banks: `[half][latch is $FE]`, from $B000, $C000, $D000 and $E000.
    pub chr_banks: [[u8; 2]; 2],
    /// $F000 bit 0: horizontal mirroring.
    pub mirroring: u8,
    /// Latch of PPU $0000-$0FFF and of $1000-$1FFF: $FD or $FE.
    pub latches: [u8; 2],
}

impl Mmc2State {
    fn power_on() -> Self {
        Self { prg_bank: 0, chr_banks: [[0, 0], [0, 0]], mirroring: 0, latches: [0xFE, 0xFE] }
    }
}

/// MMC2 or MMC4 board.
#[derive(Debug, Clone)]
pub struct Mmc2 {
    /// An MMC4: 16 KiB PRG banks, and latch 0 set by every row of tiles $FD and $FE.
    mmc4: bool,
    /// Number of PRG-ROM banks of the chip's size (a power of two).
    prg_banks: usize,
    /// Number of 4 KiB CHR banks (a power of two).
    chr_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    s: Mmc2State,
}

impl Mmc2 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let mmc4 = h.mapper == 10;
        let len = h.prg_rom_size;
        // At least the fixed banks and the switchable one; at most what 4 bank bits reach.
        let (bank, max) = if mmc4 { (0x4000, 0x40000) } else { (0x2000, 0x20000) };
        if !(len.is_power_of_two() && (0x8000..=max).contains(&len)) {
            return Err(MapperError::Invalid(if mmc4 {
                "MMC4 PRG-ROM must be a power of two from 32 to 256 KiB"
            } else {
                "MMC2 PRG-ROM must be a power of two from 32 to 128 KiB"
            }));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=0x20000).contains(&chr.len()) {
            return Err(MapperError::Invalid("MMC2/MMC4 CHR must be from 4 to 128 KiB"));
        }
        Ok(Self {
            mmc4,
            prg_banks: len / bank,
            chr_banks: chr.len() / CHR_BANK,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            s: Mmc2State::power_on(),
        })
    }

    pub fn number(&self) -> u16 {
        if self.mmc4 { 10 } else { 9 }
    }

    pub fn name(&self) -> &'static str {
        if self.mmc4 { "MMC4" } else { "MMC2" }
    }

    /// Registers and latches.
    pub fn state(&self) -> &Mmc2State {
        &self.s
    }

    /// Is the chip an MMC4?
    pub fn is_mmc4(&self) -> bool {
        self.mmc4
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Mmc2State::power_on();
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let selected = usize::from(self.s.prg_bank) & (self.prg_banks - 1);
        if self.mmc4 {
            let bank = if slot < 2 { selected } else { self.prg_banks - 1 };
            bank * 2 + slot % 2
        } else if slot == 0 {
            selected
        } else {
            self.prg_banks - 4 + slot
        }
    }

    fn map_prg_rom(&self, arena: &mut Arena) -> io::Result<()> {
        if self.mmc4 {
            for slot in 0..2 {
                let page = PRG_ROM_PAGE + slot * PAGES_PER_16K;
                arena.map(page, PAGES_PER_16K, Region::PrgRom, self.prg_bank(slot * 2) * 0x2000, Access::Read)?;
            }
        } else {
            for slot in 0..4 {
                let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
                arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)?;
            }
        }
        Ok(())
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_prg_rom(arena)
    }

    /// 4 KiB CHR bank shown at PPU $0000 (`half` 0) or $1000 (1), as the latch now selects.
    #[inline]
    pub fn chr_bank(&self, half: usize) -> usize {
        let fe = self.s.latches[half] == 0xFE;
        usize::from(self.s.chr_banks[half][usize::from(fe)]) & (self.chr_banks - 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF without PRG-RAM.
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        match addr & 0xF000 {
            0xA000 => {
                s.prg_bank = value & 0x0F;
                if let Err(e) = self.map_prg_rom(arena) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("MMC2/MMC4 bank switch failed: {e}");
                }
            }
            0xB000 => s.chr_banks[0][0] = value & 0x1F,
            0xC000 => s.chr_banks[0][1] = value & 0x1F,
            0xD000 => s.chr_banks[1][0] = value & 0x1F,
            0xE000 => s.chr_banks[1][1] = value & 0x1F,
            0xF000 => s.mirroring = value & 1,
            // $6000-$9FFF.
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR registers and the mirroring.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr >= 0xB000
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

    /// The latch that a PPU read of `addr` sets after it, and its new value.
    #[inline]
    fn latch_set_by(&self, addr: u16) -> Option<(usize, u8)> {
        let half = usize::from(addr >> 12) & 1;
        // The MMC2 checks the row of the left table's tiles too: only row 0 sets latch 0.
        if half == 0 && !self.mmc4 && addr & 7 != 0 {
            return None;
        }
        match addr & 0x0FF8 {
            0x0FD8 => Some((half, 0xFD)),
            0x0FE8 => Some((half, 0xFE)),
            _ => None,
        }
    }

    /// PPU read of a pattern table: the byte from the banks the latches select, then the latch
    /// update that the read makes.
    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        let value = self.chr.peek(self.chr_offset(addr));
        if let Some((half, latch)) = self.latch_set_by(addr) {
            self.s.latches[half] = latch;
        }
        value
    }

    /// [`Mmc2::ppu_read`] without the latch update.
    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.peek(self.chr_offset(addr))
    }

    /// The latches only watch reads.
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

    /// The pattern tables as the latches select them now, until the next pattern read.
    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        let [lo, hi] = [0, 1].map(|half| self.chr_bank(half) * CHR_BANK);
        self.chr.view([lo, lo + 0x400, lo + 0x800, lo + 0xC00, hi, hi + 0x400, hi + 0x800, hi + 0xC00])
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    /// $F000.
    pub fn mirroring(&self) -> Mirroring {
        if self.s.mirroring == 0 { Mirroring::Vertical } else { Mirroring::Horizontal }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Mmc2 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Mmc2 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.latches.iter().any(|&l| l != 0xFD && l != 0xFE) {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
