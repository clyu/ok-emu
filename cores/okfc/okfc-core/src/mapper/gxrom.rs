//! Mappers 66 (GxROM: GNROM, MHROM), 140 (Jaleco JF-11 and JF-14) and 86 (Jaleco JF-13).
//!
//! * $8000-$FFFF: one switchable 32 KiB PRG-ROM bank, so the code doing the switch is
//!   replaced too (games keep their switching code at the same address in every bank). A
//!   16 KiB image is mirrored like NROM.
//! * Pattern tables: one switchable 8 KiB CHR bank.
//! * Fixed mirroring from the header (solder pads on the board).
//!
//! One latch, written anywhere in $8000-$FFFF: bits 4-5 select the PRG bank and bits 0-1 the
//! CHR bank, for up to 128 KiB of PRG-ROM and 32 KiB of CHR (MHROM leaves out bit 5 and has
//! 64 KiB). Oversize images also use bits 6-7 and 2-3, as an 8-bit latch on the same lines
//! would, for up to 512 KiB and 128 KiB; like CNROM, the bank numbers keep as many bits as
//! the image needs.
//!
//! GNROM and MHROM have AND-type bus conflicts: the ROM drives the data bus during the write,
//! so the latch gets the written value ANDed with the ROM byte at that address. Games write to
//! a byte that holds the value itself. NES 2.0 defines no submapper without them (unlike
//! UxROM, CNROM and AxROM, where submapper 0 leaves it open), so they are always emulated.
//!
//! Mapper 140, `..PP CCCC` (Bio Senshi Dan, Mississippi Satsujin Jiken, Youkai Club), is the
//! same latch written anywhere in $6000-$7FFF instead, with four CHR bits: up to 128 KiB of
//! PRG-ROM and 128 KiB of CHR. No ROM answers there, so there are no bus conflicts, and the
//! board has no PRG-RAM: reads there are open bus, whatever the header says (iNES 1.0 headers
//! give 8 KiB, which would hide the latch).
//!
//! Mapper 86, `.CPP ..CC` (JF-13: Moero!! Pro Yakyuu), is a register written anywhere in
//! $6000-$6FFF: bits 4-5 select the PRG bank, and bits 6, 1 and 0, from the high bit down, the
//! CHR bank, for up to 128 KiB of PRG-ROM and 64 KiB of CHR. Writes to $7000-$7FFF go to a NEC
//! uPD7756C, which plays speech recorded in its own mask ROM (`..RP TTTT`: bit 5 low resets
//! it, bit 4 low starts track TTTT). The image does not hold that ROM, so these writes do
//! nothing here and the game plays without its voices; its code is the same either way, as
//! the board decodes writes only and the game cannot read whether the chip is busy. No
//! PRG-RAM and no bus conflicts, as on mapper 140. The decoder also answers writes to
//! $E000-$FFFF, as it sees /ROMSEL high in the first half of every cycle (NESdev wiki); the
//! game writes to $6000 and $7000 only, so they are left out.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x8000;
const CHR_BANK: usize = 0x2000;
/// The PRG bank number starts at this latch bit.
const PRG_SHIFT: u8 = 4;
/// Latch bits that select the CHR bank.
const CHR_BITS: u8 = 0x0F;

/// The board, from the header's mapper number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Board {
    /// Mapper 66: the latch at $8000-$FFFF, with bus conflicts.
    Gxrom,
    /// Mapper 140: the latch at $6000-$7FFF.
    Jf11,
    /// Mapper 86: the register at $6000-$6FFF, the speech chip at $7000-$7FFF.
    Jf13,
}

/// GxROM board state.
#[derive(Debug, Clone)]
pub struct Gxrom {
    board: Board,
    prg_rom_len: usize,
    /// Number of 32 KiB PRG-ROM banks (a power of two; 1 for a 16 KiB image).
    prg_banks: usize,
    /// PRG bank mapped at $8000-$FFFF.
    prg_bank: usize,
    /// Number of 8 KiB CHR banks (a power of two).
    chr_banks: usize,
    /// CHR bank mapped at PPU $0000-$1FFF.
    chr_bank: usize,
    /// Always 0 on mappers 140 and 86.
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Gxrom {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let board = match h.mapper {
            140 => Board::Jf11,
            86 => Board::Jf13,
            _ => Board::Gxrom,
        };
        // The most each latch addresses, and what to say when an image has more.
        let (prg_max, chr_max, prg_error, chr_error) = match board {
            Board::Gxrom => (
                0x80000,
                0x20000,
                "GxROM PRG-ROM must be a power of two from 16 to 512 KiB",
                "GxROM CHR must be from 8 to 128 KiB",
            ),
            Board::Jf11 => (
                0x20000,
                0x20000,
                "mapper 140 PRG-ROM must be a power of two from 16 to 128 KiB",
                "mapper 140 CHR must be from 8 to 128 KiB",
            ),
            Board::Jf13 => (
                0x20000,
                0x10000,
                "mapper 86 PRG-ROM must be a power of two from 16 to 128 KiB",
                "mapper 86 CHR must be from 8 to 64 KiB",
            ),
        };
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=prg_max).contains(&len)) {
            return Err(MapperError::Invalid(prg_error));
        }
        let chr = Chr::new(cart)?;
        if !(CHR_BANK..=chr_max).contains(&chr.len()) {
            return Err(MapperError::Invalid(chr_error));
        }
        Ok(Self {
            board,
            prg_rom_len: len,
            prg_banks: len.div_ceil(PRG_BANK),
            prg_bank: 0,
            chr_banks: chr.len() / CHR_BANK,
            chr_bank: 0,
            prg_ram_len: if board == Board::Gxrom { prg_ram_len(cart)? } else { 0 },
            chr,
            mirroring: h.mirroring,
        })
    }

    pub fn number(&self) -> u16 {
        match self.board {
            Board::Gxrom => 66,
            Board::Jf11 => 140,
            Board::Jf13 => 86,
        }
    }

    pub fn name(&self) -> &'static str {
        match self.board {
            Board::Gxrom => "GxROM",
            Board::Jf11 => "Jaleco JF-11/JF-14",
            Board::Jf13 => "Jaleco JF-13",
        }
    }

    /// Size of the PRG-RAM region: the header's, except on mappers 140 and 86, which have none.
    pub fn prg_ram_size(&self) -> usize {
        self.prg_ram_len
    }

    /// 32 KiB bank currently mapped at $8000-$FFFF.
    pub fn prg_bank(&self) -> usize {
        self.prg_bank
    }

    /// 8 KiB bank currently mapped at PPU $0000-$1FFF.
    pub fn chr_bank(&self) -> usize {
        self.chr_bank
    }

    /// Power-on register state: both banks 0. The latch is undefined on hardware, which is why
    /// games put their reset code in every bank.
    pub fn power_on(&mut self) {
        self.prg_bank = 0;
        self.chr_bank = 0;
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
        self.map_bank(arena)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if !self.is_latch(addr) {
            return;
        }
        let (prg_bank, chr_bank) = match self.board {
            Board::Gxrom => {
                let value = value & arena.peek(addr).unwrap_or(0xFF);
                (value >> PRG_SHIFT, value & CHR_BITS)
            }
            // No ROM under these.
            Board::Jf11 => (value >> PRG_SHIFT, value & CHR_BITS),
            Board::Jf13 => (value >> PRG_SHIFT & 3, value >> 4 & 4 | value & 3),
        };
        // The bank counts are powers of two, so this keeps the low bits like the latch does.
        self.chr_bank = usize::from(chr_bank) & (self.chr_banks - 1);
        let prg_bank = usize::from(prg_bank) & (self.prg_banks - 1);
        if prg_bank == self.prg_bank {
            return;
        }
        self.prg_bank = prg_bank;
        if let Err(e) = self.map_bank(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("GxROM bank switch failed: {e}");
        }
    }

    /// Whether a write to `addr` reaches the bank latch (and not the speech chip of mapper 86).
    #[inline]
    fn is_latch(&self, addr: u16) -> bool {
        match self.board {
            Board::Gxrom => addr >= 0x8000,
            Board::Jf11 => (0x6000..0x8000).contains(&addr),
            Board::Jf13 => (0x6000..0x7000).contains(&addr),
        }
    }

    /// Every register write may switch the CHR bank, so the PPU has to be caught up first.
    /// Even a write that keeps the CHR bits may change them through a bus conflict, and the
    /// ROM byte is not known here.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        self.is_latch(addr)
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        self.chr_bank * CHR_BANK + usize::from(addr & 0x1FFF)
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
        self.chr.view(CHR_UNBANKED.map(|w| self.chr_bank * CHR_BANK + w))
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
        MapperSnapshot::Gxrom {
            prg_bank: self.prg_bank as u32,
            chr_bank: self.chr_bank as u32,
            chr_ram: self.chr.snapshot(),
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Gxrom { prg_bank, chr_bank, chr_ram } = snap else {
            return Err(MapperError::StateMismatch);
        };
        let (prg_bank, chr_bank) = (*prg_bank as usize, *chr_bank as usize);
        if prg_bank >= self.prg_banks || chr_bank >= self.chr_banks {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.prg_bank = prg_bank;
        self.chr_bank = chr_bank;
        Ok(())
    }
}
