//! Mappers 206 and 88: Namco 108 and its relatives (Namco 109, 118, 119, Tengen MIMIC-1), on
//! Namco's 34xx boards and Nintendo's DxROM, and Namco's 3433 and 3443 boards (mapper 88),
//! which give the chip twice as much CHR-ROM.
//!
//! * $8000-$9FFF and $A000-$BFFF: switchable 8 KiB PRG-ROM banks.
//! * $C000-$FFFF: fixed to the last two 8 KiB banks.
//! * Pattern tables: two switchable 2 KiB CHR banks at $0000 and $0800, and four 1 KiB banks
//!   at $1000-$1C00.
//! * Mirroring wired on the board: horizontal, vertical, or four-screen with RAM on the board
//!   (DRROM, Gauntlet's).
//!
//! The chip is the MMC3's predecessor, and has its bank registers without the rest: no IRQ,
//! no mirroring or PRG-RAM control, and no PRG or CHR mode bits. It decodes CPU A0, A13 and
//! A14 in $8000-$9FFF; writes to $A000-$FFFF reach nothing:
//!
//! * $8000 (even) `.... .RRR`: the register that $8001 writes.
//! * $8001 (odd): R0, R1: 2 KiB CHR banks at PPU $0000 and $0800 (bits 1-5, in 1 KiB units:
//!   bit 0 does not count); R2-R5: 1 KiB CHR banks at $1000-$1C00 (bits 0-5); R6, R7: PRG banks
//!   at $8000 and $A000 (bits 0-3).
//!
//! That makes up to 128 KiB of PRG-ROM and 64 KiB of CHR; smaller images keep as many bank
//! bits as they need. Mapper 88 connects PPU A12 to CHR A16, so that the 2 KiB banks come from
//! the first 64 KiB of 128 KiB and the 1 KiB banks from the second; with 64 KiB or less it is
//! mapper 206.
//!
//! Namco's 3407, 3417 and 3451 boards (NES 2.0 submapper 1) connect CPU A13 and A14 to their
//! 32 KiB of PRG-ROM directly: it is not banked, whatever the game writes to R6 and R7.
//!
//! The boards have no PRG-RAM; only the prototype of Magical Puzzle Popils has 8 KiB, which the
//! header gives. Some Namco 108s see CPU writes to $0000-$1FFF made while the CPU runs from
//! $8000-$9FFF as register writes; that is not emulated. (The NESdev wiki, "INES Mapper 206",
//! "INES Mapper 088", "DxROM" and "NES 2.0 submappers".)
//!
//! Many images of DxROM games give mapper 4 instead, as the MMC3 runs them the same where the
//! mirroring is right (Gauntlet with four screens, for one).

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x2000;
/// Bits of each bank register that the chip keeps: R0 and R1 drop bit 0 of 1 KiB bank numbers.
const REG_BITS: [u8; 8] = [0x3E, 0x3E, 0x3F, 0x3F, 0x3F, 0x3F, 0x0F, 0x0F];
/// Mapper 88: 1 KiB CHR bank bit set by PPU A12, which the 1 KiB banks at $1000-$1FFF have.
const CHR_A16: usize = 0x40;

/// Registers: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Namco108State {
    /// The register that $8001 writes (bits 0-2 of $8000).
    pub select: u8,
    /// R0-R7, holding only the bits the chip keeps.
    pub regs: [u8; 8],
}

impl Namco108State {
    /// The power-on contents are undefined; these give PRG banks 0 and 1 at $8000 and $A000
    /// and a linear CHR layout. The games' reset code runs from the fixed banks and selects
    /// all banks itself.
    fn power_on() -> Self {
        Self { select: 0, regs: [0, 2, 4, 5, 6, 7, 0, 1] }
    }
}

/// Namco 108 board.
#[derive(Debug, Clone)]
pub struct Namco108 {
    /// Mapper 88: PPU A12 drives CHR A16.
    chr_a16: bool,
    /// Submapper 1 of mapper 206: PRG-ROM is not banked.
    unbanked_prg: bool,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    mirroring: Mirroring,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    s: Namco108State,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl Namco108 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let chr_a16 = h.mapper == 88;
        let unbanked_prg = !chr_a16 && h.submapper == 1;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (2 * PRG_BANK..=0x20000).contains(&len)) {
            return Err(MapperError::Invalid(if chr_a16 {
                "mapper 88 PRG-ROM must be a power of two from 16 to 128 KiB"
            } else {
                "mapper 206 PRG-ROM must be a power of two from 16 to 128 KiB"
            }));
        }
        if unbanked_prg && len > 0x8000 {
            return Err(MapperError::Invalid("mapper 206 submapper 1 PRG-ROM must be at most 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr_a16 && chr.len() > 0x20000 {
            return Err(MapperError::Invalid("mapper 88 CHR must be at most 128 KiB"));
        }
        if !chr_a16 && chr.len() > 0x10000 {
            return Err(MapperError::Invalid("mapper 206 CHR must be at most 64 KiB"));
        }
        let mut m = Self {
            chr_a16,
            unbanked_prg,
            prg_banks: len / PRG_BANK,
            mirroring: h.mirroring,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            s: Namco108State::power_on(),
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.chr_a16 { 88 } else { 206 }
    }

    pub fn name(&self) -> &'static str {
        match (self.chr_a16, self.unbanked_prg) {
            (true, _) => "Namco 108 (CHR A16 from PPU A12)",
            (false, true) => "Namco 108 (unbanked PRG)",
            (false, false) => "Namco 108",
        }
    }

    pub fn state(&self) -> &Namco108State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Namco108State::power_on();
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG bank (8 KiB units) shown in window `slot` (0 = $8000 ... 3 = $E000).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = match slot {
            _ if self.unbanked_prg => slot,
            0 | 1 => usize::from(self.s.regs[6 + slot]),
            _ => self.prg_banks - 4 + slot,
        };
        bank & (self.prg_banks - 1)
    }

    /// 1 KiB CHR bank shown in window `window` (0 = PPU $0000 ... 7 = $1C00).
    pub fn chr_bank(&self, window: usize) -> usize {
        self.chr_map[window] / 0x400
    }

    fn update_chr(&mut self) {
        let r = self.s.regs.map(usize::from);
        let high = if self.chr_a16 { CHR_A16 } else { 0 };
        let banks = [r[0], r[0] | 1, r[1], r[1] | 1, r[2] | high, r[3] | high, r[4] | high, r[5] | high];
        // CHR memory is a power of two in size.
        let mask = self.chr.len() - 1;
        self.chr_map = banks.map(|b| (b * 0x400) & mask);
    }

    fn map_prg_slot(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        (0..4).try_for_each(|slot| self.map_prg_slot(arena, slot))
    }

    // ------------------------------------------------------------------ CPU side

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        match addr & 0xE001 {
            0x8000 => self.s.select = value & 7,
            0x8001 => {
                let reg = usize::from(self.s.select);
                self.s.regs[reg] = value & REG_BITS[reg];
                if reg < 6 {
                    self.update_chr();
                } else if let Err(e) = self.map_prg_slot(arena, reg - 6) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("mapper {} bank switch failed: {e}", self.number());
                }
            }
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: $8001 while it selects a CHR bank.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr & 0xE001 == 0x8001 && self.s.select < 6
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
        self.mirroring
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Namco108 { state: self.s, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Namco108 { state, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.s = *state;
        self.update_chr();
        Ok(())
    }
}
