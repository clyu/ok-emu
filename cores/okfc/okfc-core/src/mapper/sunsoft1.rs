//! Mapper 184: the Sunsoft-1 on the SUNSOFT-K board (Atlantis no Nazo, Kanshakudama Nage
//! Kantarou no Toukaidou Gojuusan Tsugi, The Wing of Madoola).
//!
//! * $8000-$FFFF: 16 or 32 KiB PRG-ROM, unbanked (16 KiB is mirrored), like NROM.
//! * Pattern tables: two switchable 4 KiB CHR banks, selected by writing anywhere in
//!   $6000-$7FFF: `.1HH .LLL`, LLL for $0000-$0FFF and 1HH for $1000-$1FFF. The chip latches
//!   D0-D2 and D4-D5 only, and drives CHR A12-A14 from one group or the other as PPU A12
//!   selects, with A14 high for $1000-$1FFF: D6 is not connected, so the bank there is always
//!   one of 4-7 (NESdev wiki, "Sunsoft 1 pinout"). Madoola writes D6 set anyway; Atlantis and
//!   Kantarou write it clear, which their 16 KiB of CHR-ROM, with no A14, cannot tell. Three
//!   address lines: up to 32 KiB of CHR.
//! * Fixed mirroring from the header.
//! * No PRG-RAM: the latch takes $6000-$7FFF, and reads there are open bus. No ROM answers
//!   there either, so there are no bus conflicts.

use std::io;

use super::common::{Chr, PRG_ROM_PAGE, map_prg_ram};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

const CHR_BANK: usize = 0x1000;
/// The CHR the three CHR address lines can address.
const CHR_MAX: usize = 8 * CHR_BANK;
/// The data bits the chip latches: D0-D2 for $0000-$0FFF, D4-D5 for $1000-$1FFF.
const LATCH_BITS: u8 = 0x37;
/// CHR A14 while PPU A12 is high, where D6 would be.
const HIGH_HALF: usize = 4;

/// Sunsoft-1 board state.
#[derive(Debug, Clone)]
pub struct Sunsoft1 {
    prg_rom_len: usize,
    /// Number of 4 KiB CHR banks (2, 4 or 8).
    banks: usize,
    /// The latched bits ([`LATCH_BITS`]).
    latch: u8,
    /// 4 KiB CHR banks mapped at PPU $0000 and $1000, from `latch`.
    chr_banks: [usize; 2],
    pub(super) chr: Chr,
    mirroring: Mirroring,
}

impl Sunsoft1 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if !matches!(h.prg_rom_size, 0x4000 | 0x8000) {
            return Err(MapperError::Invalid("mapper 184 PRG-ROM must be 16 or 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(2 * CHR_BANK..=CHR_MAX).contains(&chr.len()) {
            return Err(MapperError::Invalid("mapper 184 CHR must be 8 to 32 KiB"));
        }
        let mut board = Self {
            prg_rom_len: h.prg_rom_size,
            banks: chr.len() / CHR_BANK,
            latch: 0,
            chr_banks: [0; 2],
            chr,
            mirroring: h.mirroring,
        };
        board.power_on();
        Ok(board)
    }

    pub fn number(&self) -> u16 {
        184
    }

    pub fn name(&self) -> &'static str {
        "Sunsoft-1"
    }

    /// The latched bits of the last write ([`LATCH_BITS`]).
    pub fn latch(&self) -> u8 {
        self.latch
    }

    /// 4 KiB CHR banks currently mapped at PPU $0000 and $1000.
    pub fn chr_banks(&self) -> [usize; 2] {
        self.chr_banks
    }

    /// Power-on register state: latch 0, so banks 0 and 4 (or the bank that 4 wraps to in
    /// smaller CHR). The latch is undefined on hardware; games write it before turning
    /// rendering on.
    pub fn power_on(&mut self) {
        self.set_latch(0);
    }

    fn set_latch(&mut self, value: u8) {
        self.latch = value & LATCH_BITS;
        let low = usize::from(self.latch & 7);
        let high = HIGH_HALF | usize::from(self.latch >> 4);
        // The bank count is a power of two: smaller CHR ignores the high lines, as its board
        // leaves them unconnected.
        self.chr_banks = [low, high].map(|b| b & (self.banks - 1));
    }

    /// Size of the PRG-RAM region: none, whatever the header says (iNES 1.0 headers give
    /// 8 KiB, which would hide the latch).
    pub fn prg_ram_size(&self) -> usize {
        0
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        // $6000-$7FFF stays unmapped, so that writes there reach the latch.
        map_prg_ram(arena, 0)?;
        // $8000-$FFFF: 32 KiB linear, or 16 KiB mirrored twice.
        let pages = self.prg_rom_len / GUEST_PAGE_SIZE;
        for start in (0..16).step_by(pages) {
            arena.map(PRG_ROM_PAGE + start, pages, Region::PrgRom, 0, Access::Read)?;
        }
        Ok(())
    }

    pub fn cpu_write(&mut self, _arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if Self::is_latch(addr) {
            self.set_latch(value);
        }
    }

    #[inline]
    fn is_latch(addr: u16) -> bool {
        (0x6000..0x8000).contains(&addr)
    }

    /// Every latch write may switch the CHR banks, so the PPU has to be caught up first.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        Self::is_latch(addr)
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
        MapperSnapshot::Sunsoft1 { latch: self.latch, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Sunsoft1 { latch, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if latch & !LATCH_BITS != 0 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.set_latch(*latch);
        Ok(())
    }
}
