//! Mapper 3: CNROM (and oversize iNES variants with more CHR), and mapper 185: CNROM boards
//! whose latch only enables the CHR-ROM, as copy protection.
//!
//! * $8000-$FFFF: 16 or 32 KiB PRG-ROM, unbanked (16 KiB is mirrored), like NROM.
//! * Pattern tables: one switchable 8 KiB CHR bank, selected by writing anywhere in
//!   $8000-$FFFF. The original boards decode two bits (32 KiB); iNES images use as many bits
//!   as the CHR size needs, up to 2 MiB.
//! * Fixed mirroring from the header.
//!
//! NES 2.0 submapper 2 boards have AND-type bus conflicts: the ROM drives the data bus
//! during the register write, so the latched value is the written value ANDed with the ROM
//! byte at that address. Games avoid surprises by writing to a table that holds the bank
//! number itself. Submappers 0 (unspecified) and 1 are emulated without conflicts, like
//! UxROM.
//!
//! # Mapper 185
//!
//! These boards mount 8 KiB of CHR-ROM in a chip whose pins for A13 and A14 are chip selects,
//! programmed at manufacture and wired to latch bits 0 and 1: the ROM answers only while they
//! hold the one value its mask chose. With any other, nothing drives the PPU data bus, on
//! which the PPU has just put the low byte of the address, so a pattern read returns that
//! byte (NESdev wiki, "CNROM" and "Open bus behavior"). The games latch a wrong value, check
//! through $2007 that the pattern data has gone, then latch the right one; NES 2.0 submappers
//! 4-7 give the right value as 0-3. Latch bits 4 and 5 drive security diodes, which games do
//! not see. Bus conflicts are always AND-type.
//!
//! An image without a submapper (submapper 0, as every iNES 1.0 image) does not say which
//! value is right. CHR-ROM then stays off for the first two reads of $2007 after power-on or
//! reset, the reads of every known game's check, and is on from then on, whatever the latch
//! holds; the PPU reports the reads ([`Cnrom::ppu_data_read`]).
//!
//! The first revision of the Japanese Mighty Bomb Jack checks PPU $0000, whose low address
//! byte is the $00 it must not read: its board pulls D0 up, which is not emulated.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const CHR_BANK: usize = 0x2000;

/// Reads of $2007 after power-on or reset that see no CHR-ROM on a mapper 185 image without a
/// submapper.
const MASKED_READS: u8 = 2;

/// What pattern reads return while nothing drives the PPU data bus: the low byte of the
/// address, for each offset in a 1 KiB window.
static OPEN_BUS: [u8; 0x400] = {
    let mut bytes = [0; 0x400];
    let mut i = 0;
    while i < bytes.len() {
        bytes[i] = i as u8;
        i += 1;
    }
    bytes
};

/// What decides whether the CHR-ROM answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChrEnable {
    /// Mapper 3: it always does.
    Always,
    /// Mapper 185, submappers 4-7: while latch bits 0-1 hold this value.
    ChipSelect(u8),
    /// Mapper 185, submapper 0: after the first [`MASKED_READS`] reads of $2007.
    AfterReads,
}

/// CNROM board state.
#[derive(Debug, Clone)]
pub struct Cnrom {
    prg_rom_len: usize,
    /// Number of 8 KiB CHR banks (a power of two; 1 on mapper 185).
    banks: usize,
    /// CHR bank mapped at PPU $0000.
    bank: usize,
    bus_conflicts: bool,
    enable: ChrEnable,
    /// Latch bits 0-1 on mapper 185, the chip selects.
    chip_select: u8,
    /// Reads of $2007 left before the CHR-ROM answers ([`ChrEnable::AfterReads`]).
    masked_reads: u8,
    /// Does the CHR-ROM answer, as `enable` decides from the fields above?
    chr_on: bool,
    prg_ram_len: usize,
    chr: Chr,
    mirroring: Mirroring,
}

impl Cnrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("CNROM PRG-ROM must be 16 or 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() < CHR_BANK {
            return Err(MapperError::Invalid("CNROM CHR must be at least 8 KiB"));
        }
        let enable = if h.mapper == 185 {
            if cart.chr_rom.len() != CHR_BANK {
                return Err(MapperError::Invalid("mapper 185 boards have 8 KiB of CHR-ROM"));
            }
            match h.submapper {
                0 => ChrEnable::AfterReads,
                sub @ 4..=7 => ChrEnable::ChipSelect(sub - 4),
                _ => return Err(MapperError::Invalid("unknown mapper 185 submapper (there are 0 and 4-7)")),
            }
        } else {
            ChrEnable::Always
        };
        let mut board = Self {
            prg_rom_len: h.prg_rom_size,
            banks: chr.len() / CHR_BANK,
            bank: 0,
            bus_conflicts: h.submapper == 2 || enable != ChrEnable::Always,
            enable,
            chip_select: 0,
            masked_reads: 0,
            chr_on: true,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            mirroring: h.mirroring,
        };
        board.power_on();
        Ok(board)
    }

    pub fn number(&self) -> u16 {
        if self.enable == ChrEnable::Always { 3 } else { 185 }
    }

    pub fn name(&self) -> &'static str {
        if self.enable == ChrEnable::Always { "CNROM" } else { "CNROM (CHR enable)" }
    }

    /// CHR bank currently mapped at PPU $0000-$1FFF.
    pub fn bank(&self) -> usize {
        self.bank
    }

    /// Mapper 185: latch bits 0-1 (the CHR-ROM's chip selects), and whether the CHR-ROM
    /// answers; `None` on mapper 3.
    pub fn chr_enable(&self) -> Option<(u8, bool)> {
        (self.enable != ChrEnable::Always).then_some((self.chip_select, self.chr_on))
    }

    /// Power-on register state: CHR bank 0, and latch bits 0-1 clear on mapper 185. The latch
    /// is undefined on hardware; games write it before turning rendering on.
    pub fn power_on(&mut self) {
        self.bank = 0;
        self.chip_select = 0;
        self.reset();
    }

    /// The reset button, which leaves the latch alone: a mapper 185 image without a submapper
    /// counts the reads of $2007 of its check again.
    pub fn reset(&mut self) {
        self.masked_reads = if self.enable == ChrEnable::AfterReads { MASKED_READS } else { 0 };
        self.update_chr_on();
    }

    fn update_chr_on(&mut self) {
        self.chr_on = match self.enable {
            ChrEnable::Always => true,
            ChrEnable::ChipSelect(on) => self.chip_select == on,
            ChrEnable::AfterReads => self.masked_reads == 0,
        };
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        // $8000-$FFFF: 32 KiB linear, or 16 KiB mirrored twice.
        let pages = self.prg_rom_len / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, 0, Access::Read)?;
        }
        Ok(())
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let value = if self.bus_conflicts { value & arena.peek(addr).unwrap_or(0xFF) } else { value };
        if self.enable == ChrEnable::Always {
            // The bank count is a power of two, so this keeps the low bits like the board does.
            self.bank = usize::from(value) & (self.banks - 1);
        } else {
            self.chip_select = value & 3;
            self.update_chr_on();
        }
    }

    /// Every register write may switch the CHR bank, so the PPU has to be caught up first.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr >= 0x8000
    }

    /// The CPU has read $2007, and the PPU its memory for it: the CHR-ROM of a mapper 185 image
    /// without a submapper answers from the third read on.
    #[inline]
    pub fn ppu_data_read(&mut self) {
        if self.masked_reads != 0 {
            self.masked_reads -= 1;
            self.update_chr_on();
        }
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        self.bank * CHR_BANK + usize::from(addr & 0x1FFF)
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.ppu_peek(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        if self.chr_on { self.chr.peek(self.chr_offset(addr)) } else { addr as u8 }
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        if self.chr_on {
            let off = self.chr_offset(addr);
            self.chr.write_at(off, value);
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
        if !self.chr_on {
            return ChrView { data: &OPEN_BUS, windows: [0; 8] };
        }
        self.chr.view(CHR_UNBANKED.map(|w| self.bank * CHR_BANK + w))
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
        if self.enable == ChrEnable::Always {
            MapperSnapshot::Cnrom { bank: self.bank as u32, chr_ram: self.chr.snapshot() }
        } else {
            MapperSnapshot::Cnrom185 { chip_select: self.chip_select, masked_reads: self.masked_reads }
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        match *snap {
            MapperSnapshot::Cnrom { bank, ref chr_ram } if self.enable == ChrEnable::Always => {
                let bank = bank as usize;
                if bank >= self.banks {
                    return Err(MapperError::StateMismatch);
                }
                self.chr.restore(chr_ram.as_ref())?;
                self.bank = bank;
            }
            MapperSnapshot::Cnrom185 { chip_select, masked_reads } if self.enable != ChrEnable::Always => {
                let max_reads = if self.enable == ChrEnable::AfterReads { MASKED_READS } else { 0 };
                if chip_select > 3 || masked_reads > max_reads {
                    return Err(MapperError::StateMismatch);
                }
                self.chip_select = chip_select;
                self.masked_reads = masked_reads;
                self.update_chr_on();
            }
            _ => return Err(MapperError::StateMismatch),
        }
        Ok(())
    }
}
