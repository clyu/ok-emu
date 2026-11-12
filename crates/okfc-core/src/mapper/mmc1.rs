//! Mapper 1: MMC1 (SxROM boards: SNROM, SLROM, SKROM, SUROM, SOROM, SXROM, SZROM, ...), and
//! mapper 155: the same boards with the MMC1A (see below).
//!
//! The registers are loaded through a serial port at $8000-$FFFF: a write with bit 7 set
//! clears the shift register and sets PRG mode 3; otherwise bit 0 is shifted in, LSB first,
//! and the fifth write copies the five bits into the register selected by address bits 14-13:
//!
//! * $8000-$9FFF control: mirroring (bits 0-1: one-screen low/high, vertical, horizontal),
//!   PRG mode (bits 2-3: 0-1 switch 32 KiB, 2 fix the first bank at $8000, 3 fix the last
//!   bank at $C000) and CHR mode (bit 4: 8 KiB or two 4 KiB banks).
//! * $A000-$BFFF / $C000-$DFFF: CHR banks for PPU $0000 / $1000 (4 KiB units).
//! * $E000-$FFFF: 16 KiB PRG bank (bits 0-3) and PRG-RAM disable (bit 4).
//!
//! # MMC1A
//!
//! Mapper 1 is the MMC1B and later revisions, which the description above follows. On the
//! earlier MMC1A (mapper 155), PRG-RAM is always enabled, and $E000 bit 4 instead makes bit 3
//! drive PRG A17 in both windows, past the fixed-bank logic, which then only sets A16-A14: in
//! mode 2 the fixed bank at $8000 is 0 or 8, in mode 3 the one at $C000 7 or 15. Tatakae!!
//! Rahmen Man writes $E000 values with bit 4 set and keeps using its PRG-RAM.
//!
//! # Board variants
//!
//! Boards with 8 KiB of CHR leave the upper CHR bank bits free and reuse them, which the
//! header sizes identify: with 512 KiB of PRG-ROM (SUROM, SXROM) bit 4 selects the 256 KiB
//! half, the fixed bank included; with 32 KiB of PRG-RAM (SXROM) bits 2-3 select the 8 KiB RAM
//! bank, with 16 KiB bit 3 (SOROM) or, with 16 KiB or more of CHR, bit 4 (SZROM). The real
//! boards take these bits from whichever CHR register PPU A12 currently selects; games keep
//! both registers equal (or use 8 KiB CHR mode), so this emulation always uses $A000.
//!
//! SOROM and SZROM have two 8 KiB RAM chips but connect the battery only to the second one
//! (bank 1), so with both volatile RAM and NVRAM in the header the NVRAM is the upper part.
//!
//! SNROM also uses bit 4 as an extra PRG-RAM disable. It only protects the save RAM from
//! stray writes and is not emulated (the `mmc1_a12` test ROM, which uses it to watch PPU A12,
//! waits forever).
//!
//! NES 2.0 submapper 5 (SEROM, SHROM, SH1ROM) wires PRG A14 directly to the CPU: 32 KiB are
//! mapped unbanked. The deprecated submappers are refused: 1, 2 and 4, names for boards that
//! submapper 0 tells apart by their sizes, and 3, a name for the MMC1A (mapper 155). So are
//! the Famicom Network System's 2ME (6) and the KS-7058 clone (7). Mapper 155 takes 0 and 5.
//!
//! # Consecutive writes
//!
//! The serial port ignores a data write on the cycle right after another write, which
//! happens for the second (real) write of a read-modify-write instruction. Games rely on it:
//! `INC` on a ROM byte holding $FF resets the port with the dummy write of $FF and must not
//! shift in the $00 that follows. Resets (bit 7) are never ignored.

use std::io;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram_at};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

/// Registers: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mmc1State {
    /// Bits shifted in so far (LSB first).
    pub shift: u8,
    /// Number of bits in `shift` (0-4).
    pub shift_count: u8,
    /// $8000: mirroring (bits 0-1), PRG mode (bits 2-3), CHR mode (bit 4).
    pub control: u8,
    /// $A000 and $C000: CHR banks (4 KiB units), plus PRG-RAM/ROM bank bits on some boards.
    pub chr: [u8; 2],
    /// $E000: PRG bank (bits 0-3), PRG-RAM disable (bit 4).
    pub prg: u8,
}

impl Mmc1State {
    pub(super) fn power_on() -> Self {
        // Hardware tests mostly found PRG mode 3 (last bank at $C000) at power-on, which is
        // what games' reset vectors expect. The other registers are undefined.
        Self { shift: 0, shift_count: 0, control: 0x0C, chr: [0, 0], prg: 0 }
    }

    /// A CPU write to the serial port ($8000-$FFFF); `follows_write` as for
    /// [`super::Mapper::cpu_write`]. Returns whether the registers changed: a fifth bit loaded
    /// one, or a reset changed the PRG mode.
    pub(super) fn serial_write(&mut self, addr: u16, value: u8, follows_write: bool) -> bool {
        if value & 0x80 != 0 {
            self.shift = 0;
            self.shift_count = 0;
            if self.control & 0x0C == 0x0C {
                return false;
            }
            self.control |= 0x0C;
            return true;
        }
        if follows_write {
            return false;
        }
        self.shift |= (value & 1) << self.shift_count;
        self.shift_count += 1;
        if self.shift_count < 5 {
            return false;
        }
        let v = self.shift;
        self.shift = 0;
        self.shift_count = 0;
        match addr & 0x6000 {
            0x0000 => self.control = v,
            0x2000 => self.chr[0] = v,
            0x4000 => self.chr[1] = v,
            _ => self.prg = v,
        }
        true
    }

    /// Does a write of `value` load a register (the fifth serial write, not a reset)?
    pub(super) fn loads_register(&self, value: u8) -> bool {
        value & 0x80 == 0 && self.shift_count == 4
    }

    /// The 16 KiB bank that the chip's PRG A14-A17 outputs select in window `slot` (0 = $8000,
    /// 1 = $C000), from the PRG mode and the $E000 register; boards wire them as they like.
    pub(super) fn prg_bank(&self, slot: usize) -> usize {
        let reg = usize::from(self.prg & 0x0F);
        match (self.control >> 2) & 3 {
            0 | 1 => (reg & !1) | slot,
            2 => [0, reg][slot],
            _ => [reg, 0x0F][slot],
        }
    }

    pub(super) fn mirroring(&self) -> Mirroring {
        match self.control & 3 {
            0 => Mirroring::SingleScreenLow,
            1 => Mirroring::SingleScreenHigh,
            2 => Mirroring::Vertical,
            _ => Mirroring::Horizontal,
        }
    }
}

/// Which bits of the $A000 register select the 8 KiB PRG-RAM bank: `(shift, mask)`.
fn prg_ram_bank_bits(prg_ram_len: usize, chr_len: usize) -> (u8, u8) {
    match prg_ram_len {
        0x8000 => (2, 3),                      // SXROM
        0x4000 if chr_len >= 0x4000 => (4, 1), // SZROM
        0x4000 => (3, 1),                      // SOROM
        _ => (0, 0),
    }
}

/// MMC1 board.
#[derive(Debug, Clone)]
pub struct Mmc1 {
    /// Number of 16 KiB PRG-ROM banks.
    prg_banks: usize,
    /// Number of 4 KiB CHR banks.
    chr_banks: usize,
    prg_ram_len: usize,
    /// $A000 bits selecting the PRG-RAM bank: `(shift, mask)`.
    ram_bank_bits: (u8, u8),
    /// SEROM/SHROM/SH1ROM: 32 KiB of PRG-ROM, not banked (submapper 5).
    fixed_prg: bool,
    /// MMC1A (mapper 155): $E000 bit 4 routes bit 3 to A17 rather than disabling PRG-RAM.
    mmc1a: bool,
    pub(super) chr: Chr,
    s: Mmc1State,
    /// Offset into CHR memory of the 4 KiB windows at $0000 and $1000 (derived from `s`).
    chr_map: [usize; 2],
}

impl Mmc1 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let mmc1a = h.mapper == 155;
        let refused = match h.submapper {
            0 | 5 => None,
            _ if mmc1a => Some("mapper 155 takes submapper 0, or 5 for SEROM/SHROM/SH1ROM"),
            1 => Some("mapper 1 submapper 1 is deprecated; SUROM is submapper 0, told apart by its sizes"),
            2 => Some("mapper 1 submapper 2 is deprecated; SOROM is submapper 0, told apart by its sizes"),
            3 => Some("mapper 1 submapper 3 is deprecated; the MMC1A is mapper 155"),
            4 => Some("mapper 1 submapper 4 is deprecated; SXROM is submapper 0, told apart by its sizes"),
            6 => Some("2ME (mapper 1, submapper 6) is not supported"),
            7 => Some("KS-7058 (mapper 1, submapper 7) is not supported"),
            _ => None,
        };
        if let Some(why) = refused {
            return Err(MapperError::Invalid(why));
        }
        if h.prg_rom_size == 0 || !h.prg_rom_size.is_multiple_of(0x4000) || h.prg_rom_size > 0x80000 {
            return Err(MapperError::Invalid("MMC1 PRG-ROM must be a multiple of 16 KiB, at most 512 KiB"));
        }
        let fixed_prg = h.submapper == 5;
        if fixed_prg && h.prg_rom_size != 0x8000 {
            return Err(MapperError::Invalid("MMC1 submapper 5 needs 32 KiB of PRG-ROM"));
        }
        let prg_ram_len = h.total_prg_ram();
        let ram_ok = match prg_ram_len {
            0x4000 | 0x8000 => true,
            n => n <= 0x2000 && n.is_multiple_of(GUEST_PAGE_SIZE),
        };
        if !ram_ok {
            return Err(MapperError::Invalid("MMC1 PRG-RAM must be at most 8 KiB, or 16 or 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        let mut m = Self {
            prg_banks: h.prg_rom_size / 0x4000,
            chr_banks: (chr.len() / 0x1000).max(1),
            prg_ram_len,
            ram_bank_bits: prg_ram_bank_bits(prg_ram_len, chr.len()),
            fixed_prg,
            mmc1a,
            chr,
            s: Mmc1State::power_on(),
            chr_map: [0; 2],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.mmc1a { 155 } else { 1 }
    }

    pub fn name(&self) -> &'static str {
        if self.mmc1a { "MMC1A" } else { "MMC1" }
    }

    /// Registers.
    pub fn state(&self) -> &Mmc1State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Mmc1State::power_on();
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG bank (16 KiB units) shown in window `slot` (0 = $8000, 1 = $C000).
    pub fn prg_bank(&self, slot: usize) -> usize {
        if self.fixed_prg {
            return slot;
        }
        let mut inner = self.s.prg_bank(slot);
        if self.mmc1a && self.s.prg & 0x10 != 0 {
            // Bit 3 drives A17 past the fixed-bank logic.
            inner = (inner & 7) | usize::from(self.s.prg & 8);
        }
        // SUROM/SXROM: the outer 256 KiB bank.
        let outer = if self.prg_banks > 16 { usize::from(self.s.chr[0] & 0x10) } else { 0 };
        (outer | inner) % self.prg_banks
    }

    /// Is PRG-RAM enabled ($E000 bit 4 clear, or always on the MMC1A)?
    pub fn prg_ram_enabled(&self) -> bool {
        self.mmc1a || self.s.prg & 0x10 == 0
    }

    /// PRG-RAM bank (8 KiB units) mapped at $6000.
    pub fn prg_ram_bank(&self) -> usize {
        let (shift, mask) = self.ram_bank_bits;
        usize::from((self.s.chr[0] >> shift) & mask)
    }

    /// Bytes of PRG-RAM kept by the battery, given the header's PRG-NVRAM size: the end of
    /// the RAM (see the module docs on SOROM and SZROM).
    pub fn battery_prg_ram(&self, nvram: usize) -> Range<usize> {
        self.prg_ram_len - nvram.min(self.prg_ram_len)..self.prg_ram_len
    }

    fn update_chr(&mut self) {
        let [r0, r1] = self.s.chr;
        let banks = if self.s.control & 0x10 != 0 { [r0, r1] } else { [r0 & !1, r0 | 1] };
        for (map, b) in self.chr_map.iter_mut().zip(banks) {
            *map = (usize::from(b) % self.chr_banks) * 0x1000;
        }
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.prg_ram_enabled() { Access::ReadWrite } else { Access::None };
        map_prg_ram_at(arena, self.prg_ram_len, self.prg_ram_bank() * 0x2000, access)?;
        for slot in 0..2 {
            let page = PRG_ROM_PAGE + slot * PAGES_PER_16K;
            arena.map(page, PAGES_PER_16K, Region::PrgRom, self.prg_bank(slot) * 0x4000, Access::Read)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ CPU side

    /// See [`super::Mapper::cpu_write`].
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, follows_write: bool) {
        if addr < 0x8000 {
            // A write to disabled PRG-RAM.
            return;
        }
        if !self.s.serial_write(addr, value, follows_write) {
            return;
        }
        self.update_chr();
        // The arena skips pages whose mapping did not change, so re-applying everything only
        // costs system calls for the windows that actually moved.
        if let Err(e) = self.apply_mappings(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("MMC1 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the fifth serial write to the control
    /// (mirroring, CHR mode) or a CHR bank register.
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        (0x8000..0xE000).contains(&addr) && self.s.loads_register(value)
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
        self.chr_map[usize::from(addr >> 12) & 1] + usize::from(addr & 0xFFF)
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
        let [lo, hi] = self.chr_map;
        self.chr.view([lo, lo + 0x400, lo + 0x800, lo + 0xC00, hi, hi + 0x400, hi + 0x800, hi + 0xC00])
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        self.s.mirroring()
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Mmc1 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Mmc1 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.shift_count > 4 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s = state.clone();
        self.update_chr();
        Ok(())
    }
}
