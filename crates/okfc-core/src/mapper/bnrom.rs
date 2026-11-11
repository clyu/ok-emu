//! Mapper 34: two unrelated boards that share the number. BNROM and Irem's I-IM (Deadly
//! Towers, Mashou) are NES 2.0 submapper 2; American Video Entertainment's NINA-001 and
//! NINA-002 (Impossible Mission II) submapper 1. Images without a valid submapper (every iNES
//! 1.0 image) are BNROM with up to 8 KiB of CHR, and NINA-001 with more (NESdev wiki, "INES
//! Mapper 034").
//!
//! On both:
//!
//! * $8000-$FFFF: one switchable 32 KiB PRG-ROM bank, so the code doing the switch is replaced
//!   too. A 16 KiB image is mirrored like NROM.
//! * Fixed mirroring from the header (a solder pad on BNROM, wired on the NINA boards).
//! * The power-on bank is undefined, which is why games put their reset code in every bank.
//!
//! # BNROM
//!
//! One latch, written anywhere in $8000-$FFFF, whose bits 0-1 select the PRG bank: 128 KiB.
//! Oversize images use the other bits too, as an 8-bit latch on the same lines would, for up
//! to 8 MiB; the bank number keeps as many bits as the image needs. The board always has
//! AND-type bus conflicts: the ROM drives the data bus during the write, so the latch gets the
//! written value ANDed with the ROM byte at that address. Mashou writes a byte that holds the
//! value itself. The pattern tables are 8 KiB of unbanked CHR-RAM (or CHR-ROM in an image
//! that has it); the board has no PRG-RAM, and okfc maps the header's, as on the other
//! discrete boards.
//!
//! # NINA-001
//!
//! * $6000-$7FFF: 8 KiB of PRG-RAM.
//! * Pattern tables: two switchable 4 KiB CHR-ROM banks at $0000 and $1000.
//!
//! Three write-only registers sit on top of the RAM, which takes every write to them as well,
//! so a read of one returns the last value written to it:
//!
//! * $7FFD bit 0: the PRG bank (64 KiB).
//! * $7FFE bits 0-3: the CHR bank at PPU $0000 (64 KiB).
//! * $7FFF bits 0-3: the CHR bank at PPU $1000.
//!
//! The board selects them from the RAM's chip select, the write signal and A2-A12 all high,
//! then A0-A1: they are fully decoded, and $7FFC, the fourth combination, is only RAM. Impossible
//! Mission II reads $7FFD back to return to the bank it came from, writes $7FFC, and switches
//! banks from routines it copies into the RAM. No ROM answers at the registers, so there are no
//! bus conflicts. Oversize images use 8-bit registers, as the wiki's oversize definition
//! (74'374s in place of the flip-flops) does, for up to 8 MiB of PRG-ROM and 1 MiB of CHR-ROM.
//!
//! The arena maps memory in 2 KiB pages, so $7800-$7FFF is mapped read-only: reads take the fast
//! path, and writes reach the board, which stores them in the RAM and the registers.

use std::io;

use super::common::{Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x8000;
const CHR_BANK: usize = 0x1000;
/// The most PRG-ROM and CHR that 8-bit bank registers reach.
const PRG_MAX: usize = 256 * PRG_BANK;
const CHR_MAX: usize = 256 * CHR_BANK;
/// The NINA-001's registers: the PRG bank, then the CHR banks at PPU $0000 and $1000.
const PRG_REG: u16 = 0x7FFD;
const CHR_REGS: u16 = 0x7FFE;
/// The guest page that holds the NINA-001's registers, which the arena maps read-only.
const REG_PAGE: usize = PRG_REG as usize / GUEST_PAGE_SIZE;
/// Power-on CHR banks: the first 8 KiB, as BNROM shows them.
const LINEAR: [usize; 2] = [0, 1];

/// Board state for mapper 34.
#[derive(Debug, Clone)]
pub struct Bnrom {
    /// The NINA-001 or NINA-002 (submapper 1), else BNROM.
    nina: bool,
    prg_rom_len: usize,
    /// Number of 32 KiB PRG-ROM banks (a power of two; 1 for a 16 KiB image).
    prg_banks: usize,
    /// PRG bank mapped at $8000-$FFFF.
    prg_bank: usize,
    /// Number of 4 KiB CHR banks (a power of two).
    chr_bank_count: usize,
    /// 4 KiB CHR banks mapped at PPU $0000 and $1000; always [`LINEAR`] on BNROM.
    chr_banks: [usize; 2],
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Bnrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let nina = match h.submapper {
            1 => true,
            2 => false,
            _ => cart.chr_rom.len() > 0x2000,
        };
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=PRG_MAX).contains(&len)) {
            return Err(MapperError::Invalid("mapper 34 PRG-ROM must be a power of two from 16 KiB to 8 MiB"));
        }
        let chr = Chr::new(cart)?;
        if nina && !(2 * CHR_BANK..=CHR_MAX).contains(&chr.len()) {
            return Err(MapperError::Invalid("NINA-001 CHR must be from 8 KiB to 1 MiB"));
        }
        if !nina && chr.len() != 2 * CHR_BANK {
            return Err(MapperError::Invalid("BNROM CHR must be 8 KiB"));
        }
        Ok(Self {
            nina,
            prg_rom_len: len,
            prg_banks: len.div_ceil(PRG_BANK),
            prg_bank: 0,
            chr_bank_count: chr.len() / CHR_BANK,
            chr_banks: LINEAR,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        34
    }

    pub fn name(&self) -> &'static str {
        if self.nina { "NINA-001" } else { "BNROM" }
    }

    /// Is this the NINA-001 (or NINA-002), rather than BNROM?
    pub fn is_nina(&self) -> bool {
        self.nina
    }

    /// 32 KiB bank currently mapped at $8000-$FFFF.
    pub fn prg_bank(&self) -> usize {
        self.prg_bank
    }

    /// 4 KiB CHR banks currently mapped at PPU $0000 and $1000.
    pub fn chr_banks(&self) -> [usize; 2] {
        self.chr_banks
    }

    /// Power-on register state: PRG bank 0, and the first 8 KiB of CHR in order. The registers
    /// are undefined on hardware; the games set them in their reset code.
    pub fn power_on(&mut self) {
        self.prg_bank = 0;
        self.chr_banks = LINEAR;
    }

    fn map_bank(&self, arena: &mut Arena) -> io::Result<()> {
        // $8000-$FFFF: one 32 KiB bank, or a 16 KiB image mirrored twice.
        let pages = self.prg_rom_len.min(PRG_BANK) / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, self.prg_bank * PRG_BANK, Access::Read)?;
        }
        Ok(())
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        if self.nina {
            // Writes to the registers' page have to reach the board.
            arena.set_access(REG_PAGE, 1, Access::Read)?;
        }
        self.map_bank(arena)
    }

    fn set_prg_bank(&mut self, arena: &mut Arena, value: u8) {
        // The bank count is a power of two, so this keeps the low bits like the latch does.
        let bank = usize::from(value) & (self.prg_banks - 1);
        if bank == self.prg_bank {
            return;
        }
        self.prg_bank = bank;
        if let Err(e) = self.map_bank(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("mapper 34 bank switch failed: {e}");
        }
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if !self.nina {
            if addr >= 0x8000 {
                let value = value & arena.peek(addr).unwrap_or(0xFF);
                self.set_prg_bank(arena, value);
            }
            return;
        }
        if !(0x6000..0x8000).contains(&addr) {
            return;
        }
        // The RAM takes the write too, if the image has any: only its read-only page, the
        // registers' page, arrives here.
        arena.poke(addr, value);
        match addr {
            PRG_REG => self.set_prg_bank(arena, value),
            CHR_REGS..=0x7FFF => {
                self.chr_banks[usize::from(addr - CHR_REGS)] = usize::from(value) & (self.chr_bank_count - 1);
            }
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: a write to a NINA-001 CHR bank register.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        self.nina && (CHR_REGS..=0x7FFF).contains(&addr)
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        self.chr_banks[usize::from(addr >> 12) & 1] * CHR_BANK + usize::from(addr & 0x0FFF)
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
        let bases = self.chr_banks.map(|b| b * CHR_BANK);
        self.chr.view(std::array::from_fn(|w| bases[w / 4] + w % 4 * 0x400))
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
        MapperSnapshot::Bnrom {
            prg_bank: self.prg_bank as u32,
            chr_banks: self.chr_banks.map(|b| b as u32),
            chr_ram: self.chr.snapshot(),
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Bnrom { prg_bank, chr_banks, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        let prg_bank = *prg_bank as usize;
        let chr_banks = chr_banks.map(|b| b as usize);
        let chr_ok = if self.nina { chr_banks.iter().all(|&b| b < self.chr_bank_count) } else { chr_banks == LINEAR };
        if prg_bank >= self.prg_banks || !chr_ok {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.prg_bank = prg_bank;
        self.chr_banks = chr_banks;
        Ok(())
    }
}
