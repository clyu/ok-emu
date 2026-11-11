//! Mapper 7: AxROM (ANROM, AN1ROM, AMROM, AOROM).
//!
//! * $8000-$FFFF: one switchable 32 KiB PRG-ROM bank, so the code doing the switch is
//!   replaced too (games keep a copy of their switching code at the same address in every
//!   bank). A 16 KiB image is mirrored like NROM.
//! * Pattern tables: 8 KiB CHR-RAM (or CHR-ROM in an image that has it), no CHR banking.
//! * Single-screen mirroring: all four nametables show the same 1 KiB of CIRAM, selected
//!   with the bank. The header's mirroring is ignored.
//!
//! One latch, written anywhere in $8000-$FFFF: bits 0-2 select the PRG bank (bit 3 too, for
//! oversize 512 KiB images as other emulators do), bit 4 the nametable page.
//!
//! AMROM and some AOROM boards have AND-type bus conflicts (the ROM drives the data bus
//! during the write, so the latch gets the written value ANDed with the ROM byte); ANROM and
//! AN1ROM disable the ROM during writes. NES 2.0 submapper 2 has the conflicts. Submapper 0
//! (every iNES 1.0 image) is emulated without them, as the NES 2.0 definition recommends:
//! some ANROM and AOROM games glitch with them, and retail games are believed to run
//! correctly without.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x8000;
/// Latch bits that select the PRG bank.
const BANK_BITS: u8 = 0x0F;
/// Latch bit that selects the nametable page.
const NAMETABLE_BIT: u8 = 0x10;

/// AxROM board state.
#[derive(Debug, Clone)]
pub struct Axrom {
    prg_rom_len: usize,
    /// Number of 32 KiB PRG-ROM banks (1 for a 16 KiB image).
    banks: usize,
    /// Bank mapped at $8000-$FFFF.
    bank: usize,
    /// Nametable page (CIRAM $000 or $400) shown at $2000-$2FFF.
    nametable: u8,
    bus_conflicts: bool,
    prg_ram_len: usize,
    pub(super) chr: Chr,
}

impl Axrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len == 0x4000 || (len.is_multiple_of(PRG_BANK) && (PRG_BANK..=0x80000).contains(&len))) {
            return Err(MapperError::Invalid("AxROM PRG-ROM must be 16 KiB or 32-512 KiB in 32 KiB units"));
        }
        Ok(Self {
            prg_rom_len: len,
            banks: len.div_ceil(PRG_BANK),
            bank: 0,
            nametable: 0,
            bus_conflicts: h.submapper == 2,
            prg_ram_len: prg_ram_len(cart)?,
            chr: Chr::new(cart)?,
        })
    }

    pub fn number(&self) -> u16 {
        7
    }

    pub fn name(&self) -> &'static str {
        "AxROM"
    }

    /// 32 KiB bank currently mapped at $8000-$FFFF.
    pub fn bank(&self) -> usize {
        self.bank
    }

    /// Power-on register state: bank 0 and nametable page 0. The latch is undefined on
    /// hardware, which is why games put their reset code in every bank.
    pub fn power_on(&mut self) {
        self.bank = 0;
        self.nametable = 0;
    }

    fn map_bank(&self, arena: &mut Arena) -> io::Result<()> {
        // $8000-$FFFF: one 32 KiB bank, or a 16 KiB image mirrored twice.
        let pages = self.prg_rom_len.min(PRG_BANK) / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, self.bank * PRG_BANK, Access::Read)?;
        }
        Ok(())
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_bank(arena)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let value = if self.bus_conflicts { value & arena.peek(addr).unwrap_or(0xFF) } else { value };
        self.nametable = u8::from(value & NAMETABLE_BIT != 0);
        let bank = usize::from(value & BANK_BITS) % self.banks;
        if bank == self.bank {
            return;
        }
        self.bank = bank;
        if let Err(e) = self.map_bank(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("AxROM bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: a write that may switch the nametable page.
    /// A bus conflict can only clear the written bit, so with conflicts a set bit may still
    /// land as clear.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        let high = value & NAMETABLE_BIT != 0;
        let current = self.nametable != 0;
        addr >= 0x8000 && if self.bus_conflicts { high || current } else { high != current }
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.chr.read(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.read(addr)
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        self.chr.write(addr, value);
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        self.chr.view(CHR_UNBANKED)
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        if self.nametable == 0 { Mirroring::SingleScreenLow } else { Mirroring::SingleScreenHigh }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Axrom { bank: self.bank as u32, nametable: self.nametable, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Axrom { bank, nametable, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        let bank = *bank as usize;
        if bank >= self.banks || *nametable > 1 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.bank = bank;
        self.nametable = *nametable;
        Ok(())
    }
}
