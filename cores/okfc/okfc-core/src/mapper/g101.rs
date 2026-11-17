//! Mapper 32: Irem G-101 (Image Fight, Major League, Kaiketsu Yanchamaru 2, Paaman, Ai Sensei
//! no Oshiete).
//!
//! * $6000-$7FFF: 8 KiB of PRG-RAM, if the header gives any (Image Fight's does; the board has
//!   no enable).
//! * $8000-$FFFF: four 8 KiB PRG-ROM windows. $A000 shows the bank of register $A000 and $E000
//!   the last bank. Of $8000 and $C000, one shows the bank of register $8000 and the other
//!   the second-to-last bank, as $9000 says.
//! * Pattern tables: eight 1 KiB CHR banks.
//!
//! Of the CPU address, the chip sees A14-A12 and A2-A0 (with /ROMSEL); A2-A0 only matter at
//! $B000. Registers:
//!
//! * $8000-$8FFF: bits 0-4, the switchable 8 KiB PRG-ROM bank at $8000 or $C000.
//! * $9000-$9FFF: bit 0 the mirroring: vertical (0) or horizontal (1). Bit 1 the PRG mode:
//!   clear, register $8000 switches $8000 and $C000 shows the second-to-last bank; set, the
//!   other way round.
//! * $A000-$AFFF: bits 0-4, the 8 KiB PRG-ROM bank at $A000.
//! * $B000-$B007: the 1 KiB CHR banks at PPU $0000, $0400, ..., $1C00, mirrored up to $BFFF.
//!
//! $C000-$FFFF decode nothing. Image Fight writes the registers at $8FFF, $9FFF, $AFFF and
//! $BFF0-$BFF7. The chip has five PRG-ROM address lines and eight CHR ones, for 256 KiB of
//! each. Only Ai Sensei no Oshiete sets PRG mode 1.
//!
//! The wiki gives no power-on state, and the games set every register they use in their
//! reset code, which runs from the fixed last bank. The registers at $8000 and $A000 start as
//! 0 and 1, the PRG mode as 0, the CHR banks as 0-7 and the mirroring as the header says.
//!
//! # Major League (NES 2.0 submapper 1)
//!
//! Major League's board ties CIRAM A10 high rather than to the chip, which gives one screen
//! on CIRAM page 1, and ties the chip's mode input low, which turns $9000 off altogether: the
//! PRG mode stays 0. An iNES 1.0 header cannot say so, nor does anything else in the image;
//! such images of Major League need a NES 2.0 header with submapper 1.
//!
//! References: <https://www.nesdev.org/wiki/INES_Mapper_032>,
//! <https://www.nesdev.org/wiki/Irem_G-101_pinout>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $9000 bit 0: horizontal mirroring (else vertical).
pub const HORIZONTAL: u8 = 0x01;
/// $9000 bit 1: register $8000 switches $C000, and $8000 shows the second-to-last bank.
pub const PRG_SWAP: u8 = 0x02;
/// The bits of the PRG bank registers that reach PRG-ROM A13-A17.
const PRG_BITS: u8 = 0x1F;

/// Registers: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct G101State {
    /// $8000 and $A000: the switchable 8 KiB PRG-ROM banks (bits 0-4).
    pub prg_banks: [u8; 2],
    /// $9000 bits 0-1 ([`HORIZONTAL`], [`PRG_SWAP`]); the other bits are not kept. Always 0
    /// on Major League's board.
    pub control: u8,
    /// $B000-$B007: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
}

impl G101State {
    fn power_on(control: u8) -> Self {
        Self { prg_banks: [0, 1], control, chr_banks: [0, 1, 2, 3, 4, 5, 6, 7] }
    }
}

/// Irem G-101 board.
#[derive(Debug, Clone)]
pub struct G101 {
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    /// Major League's board (submapper 1): one screen on CIRAM page 1, and $9000 ignored.
    one_screen: bool,
    /// $9000 at power-on (the header's mirroring).
    initial_control: u8,
    s: G101State,
}

impl G101 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let one_screen = match h.submapper {
            0 => false,
            1 => true,
            _ => return Err(MapperError::Invalid("unknown mapper 32 submapper (there are 0 and 1)")),
        };
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x40000).contains(&len)) {
            return Err(MapperError::Invalid("G-101 PRG-ROM must be a power of two from 16 to 256 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("G-101 CHR memory must be from 1 to 256 KiB"));
        }
        let horizontal = !one_screen && h.mirroring == Mirroring::Horizontal;
        let initial_control = if horizontal { HORIZONTAL } else { 0 };
        Ok(Self {
            prg_banks: len / 0x2000,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            one_screen,
            initial_control,
            s: G101State::power_on(initial_control),
        })
    }

    pub fn number(&self) -> u16 {
        32
    }

    pub fn name(&self) -> &'static str {
        "Irem G-101"
    }

    /// Registers.
    pub fn state(&self) -> &G101State {
        &self.s
    }

    /// Major League's board: one screen on CIRAM page 1, and no $9000.
    pub fn is_one_screen(&self) -> bool {
        self.one_screen
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = G101State::power_on(self.initial_control);
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let swapped = self.s.control & PRG_SWAP != 0;
        let bank = match slot {
            1 => usize::from(self.s.prg_banks[1]),
            3 => self.prg_banks - 1,
            // Slot 0 or 2: the register's in one, the second-to-last bank in the other.
            _ if (slot == 2) == swapped => usize::from(self.s.prg_banks[0]),
            _ => self.prg_banks - 2,
        };
        bank & (self.prg_banks - 1)
    }

    fn map_prg_rom(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        (0..4).try_for_each(|slot| self.map_prg_rom(arena, slot))
    }

    /// 1 KiB CHR bank shown in window `w` (0-7) of the pattern tables.
    #[inline]
    pub fn chr_bank(&self, w: usize) -> usize {
        usize::from(self.s.chr_banks[w]) & (self.chr.len() / 0x400 - 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF without RAM.
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        let remap: &[usize] = match addr & 0xF000 {
            0x8000 => {
                s.prg_banks[0] = value & PRG_BITS;
                if s.control & PRG_SWAP != 0 { &[2] } else { &[0] }
            }
            0x9000 if !self.one_screen => {
                let old = std::mem::replace(&mut s.control, value & (HORIZONTAL | PRG_SWAP));
                if (old ^ s.control) & PRG_SWAP != 0 { &[0, 2] } else { &[] }
            }
            0xA000 => {
                s.prg_banks[1] = value & PRG_BITS;
                &[1]
            }
            0xB000 => {
                s.chr_banks[usize::from(addr & 7)] = value;
                &[]
            }
            // $9000 on Major League's board, $C000-$FFFF, and $6000-$7FFF without RAM.
            _ => &[],
        };
        for &slot in remap {
            if let Err(e) = self.map_prg_rom(arena, slot) {
                // Only fails if the host refuses to mmap; nothing sensible to recover.
                panic!("G-101 bank switch failed: {e}");
            }
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        match addr & 0xF000 {
            0xB000 => true,
            0x9000 => !self.one_screen,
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
        self.chr_bank(usize::from(addr >> 10) & 7) * 0x400 + usize::from(addr & 0x3FF)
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
        self.chr.view(std::array::from_fn(|w| self.chr_bank(w) * 0x400))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        if self.one_screen {
            Mirroring::SingleScreenHigh
        } else if self.s.control & HORIZONTAL != 0 {
            Mirroring::Horizontal
        } else {
            Mirroring::Vertical
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::G101 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::G101 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent = state.prg_banks.iter().all(|&b| b & !PRG_BITS == 0)
            && state.control & !(HORIZONTAL | PRG_SWAP) == 0
            && !(self.one_screen && state.control != 0);
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
