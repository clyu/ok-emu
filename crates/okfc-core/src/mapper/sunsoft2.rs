//! Mappers 89 and 93: the Sunsoft-2 on the Sunsoft-3 board (Tenka no Goikenban: Mito Koumon)
//! and on the Sunsoft-3R board (Fantasy Zone, Shanghai). The two boards are the same but for
//! the settings of nine jumpers: the 3 for 128 KiB of CHR-ROM, the 3R for 8 KiB of CHR-RAM
//! (NESdev wiki, "Sunsoft 2 pinout").
//!
//! The chip has one register, written anywhere in $8000-$FFFF:
//!
//! * $8000-$BFFF: switchable 16 KiB PRG-ROM bank, bits 4-6, so up to 128 KiB.
//! * $C000-$FFFF: fixed to the last 16 KiB bank (the chip ORs CPU A14 into its bank lines).
//!
//! Its other bits drive CHR A13-A16 and CIRAM A10, which the boards use differently:
//!
//! * Mapper 89, `CPPP MCCC` (NESdev wiki, "INES Mapper 089"): the 8 KiB CHR-ROM bank, with
//!   bits 0-2 on CHR A13-A15 and bit 7 on A16, so bank `C << 3 | CCC`, up to 128 KiB; the ROM's
//!   chip select is PPU /RD OR PPU A13, so it always answers. Bit 3 (M) drives CIRAM A10: the
//!   page shown in all four nametables, 0 = page 0, 1 = page 1. The header's mirroring is
//!   ignored; Mito Koumon's says horizontal.
//! * Mapper 93, `.PPP ...E` ("INES Mapper 093"): 8 KiB of CHR-RAM, unbanked. E (bit 0, CHR
//!   A13) enables it: the board wires CHR A13 to the RAM's positive chip enable, so while it is
//!   clear writes are ignored and reads are open bus, the low byte of the address as on mapper
//!   185. The wiki knows no game that turns the RAM off; every entry of Shanghai's bank table
//!   has bit 0 set. An image with 8 KiB of CHR-ROM instead (no game) is taken the same way.
//!   The mirroring is fixed, from the header: the 3R board is jumpered for it, and does not use
//!   the chip's one-screen output, nor its other CHR bank bits.
//!
//! The boards have AND-type bus conflicts: the ROM drives the data bus during the register
//! write, so the latched value is the written value ANDed with the ROM byte at that address.
//! The games write to a table that holds each value in the fixed bank: Mito Koumon $C000 +
//! value. NES 2.0 defines no submapper for either board.
//!
//! The latch is undefined at power-on. Shanghai writes it first thing in its reset code, before
//! it fills the CHR-RAM. Mito Koumon's reset code, which keeps its fields in RAM, clears that
//! RAM, then clears both CIRAM pages, selecting each with bit 3, and selects PRG bank 2 before
//! it first calls into $8000-$BFFF.

use std::io;

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, chr_open_bus, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x4000;
const CHR_BANK: usize = 0x2000;
/// The register bits the Sunsoft-3R board (mapper 93) uses: the PRG-ROM bank and the CHR-RAM
/// enable. The Sunsoft-3 board (mapper 89) uses all eight.
const LATCH_BITS_93: u8 = PRG_BITS | CHR_ENABLE;
/// Register bits that select the 16 KiB bank at $8000.
const PRG_BITS: u8 = 0x70;
const PRG_SHIFT: u8 = 4;
/// Register bit that enables the CHR-RAM on mapper 93.
const CHR_ENABLE: u8 = 0x01;
/// Register bits of the CHR bank on mapper 89 that drive CHR A13-A15.
const CHR_LOW_BITS: u8 = 0x07;
/// Register bit of the CHR bank on mapper 89 that drives CHR A16.
const CHR_HIGH_BIT: u8 = 0x80;
/// Register bit that drives CIRAM A10 on mapper 89: the page shown in all four nametables.
pub const PAGE_BIT: u8 = 0x08;

/// Sunsoft-2 (Sunsoft-3 or Sunsoft-3R) board state.
#[derive(Debug, Clone)]
pub struct Sunsoft2 {
    /// The header's mapper number: 89 for the Sunsoft-3 board, 93 for the Sunsoft-3R.
    number: u16,
    /// Number of 16 KiB PRG-ROM banks (a power of two).
    banks: usize,
    /// Number of 8 KiB CHR banks (a power of two; 1 on mapper 93).
    chr_banks: usize,
    /// The register bits the board uses ([`Self::latch_bits`]), as last written.
    latch: u8,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    /// The mirroring of the Sunsoft-3R board; `None` on the Sunsoft-3, whose latch selects it.
    fixed_mirroring: Option<Mirroring>,
}

impl Sunsoft2 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let sunsoft3 = h.mapper == 89;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (PRG_BANK..=8 * PRG_BANK).contains(&len)) {
            return Err(MapperError::Invalid(if sunsoft3 {
                "mapper 89 PRG-ROM must be a power of two from 16 to 128 KiB"
            } else {
                "mapper 93 PRG-ROM must be a power of two from 16 to 128 KiB"
            }));
        }
        let chr = Chr::new(cart)?;
        if sunsoft3 && !(CHR_BANK..=16 * CHR_BANK).contains(&chr.len()) {
            return Err(MapperError::Invalid("mapper 89 takes 8 to 128 KiB of CHR"));
        }
        if !sunsoft3 && chr.len() != CHR_BANK {
            return Err(MapperError::Invalid("mapper 93 boards have 8 KiB of CHR"));
        }
        let mut board = Self {
            number: h.mapper,
            banks: len / PRG_BANK,
            chr_banks: chr.len() / CHR_BANK,
            latch: 0,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            fixed_mirroring: (!sunsoft3).then_some(h.mirroring),
        };
        board.power_on();
        Ok(board)
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    pub fn name(&self) -> &'static str {
        if self.number == 89 { "Sunsoft-2 (Sunsoft-3)" } else { "Sunsoft-2 (Sunsoft-3R)" }
    }

    /// The register bits the board uses: all eight on mapper 89, [`LATCH_BITS_93`] on 93.
    fn latch_bits(&self) -> u8 {
        if self.number == 89 { 0xFF } else { LATCH_BITS_93 }
    }

    /// The register bits the board uses, as last written.
    pub fn latch(&self) -> u8 {
        self.latch
    }

    /// 16 KiB bank currently mapped at $8000-$BFFF.
    pub fn bank(&self) -> usize {
        // The bank count is a power of two: smaller PRG-ROM ignores the high lines, as its
        // board leaves them unconnected.
        usize::from((self.latch & PRG_BITS) >> PRG_SHIFT) & (self.banks - 1)
    }

    /// 8 KiB CHR bank currently mapped at PPU $0000-$1FFF (always 0 on mapper 93). Smaller
    /// CHR-ROM ignores the high lines.
    #[inline]
    pub fn chr_bank(&self) -> usize {
        let bank = usize::from(self.latch & CHR_HIGH_BIT) >> 4 | usize::from(self.latch & CHR_LOW_BITS);
        if self.number == 89 { bank & (self.chr_banks - 1) } else { 0 }
    }

    /// Does the CHR memory answer? Always on mapper 89, whose bit 0 is a bank bit.
    #[inline]
    pub fn chr_enabled(&self) -> bool {
        self.number == 89 || self.latch & CHR_ENABLE != 0
    }

    /// Power-on register state: latch 0, so bank 0 at $8000, and CHR bank 0 and CIRAM page 0 on
    /// mapper 89, the CHR-RAM off on mapper 93.
    pub fn power_on(&mut self) {
        self.latch = 0;
    }

    fn map_switchable(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, self.bank() * PRG_BANK, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_switchable(arena)?;
        let last = (self.banks - 1) * PRG_BANK;
        arena.map(PRG_ROM_PAGE + PAGES_PER_16K, PAGES_PER_16K, Region::PrgRom, last, Access::Read)
    }

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let value = value & arena.peek(addr).unwrap_or(0xFF) & self.latch_bits();
        let old_bank = self.bank();
        self.latch = value;
        if self.bank() != old_bank
            && let Err(e) = self.map_switchable(arena)
        {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("mapper {} bank switch failed: {e}", self.number);
        }
    }

    /// Every register write may switch the CHR bank or the CIRAM page (mapper 89) or turn the
    /// CHR-RAM on or off (mapper 93), so the PPU has to be caught up first. Even a write that
    /// keeps those bits may change them through a bus conflict, and the ROM byte is not known
    /// here.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr >= 0x8000
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        self.chr_bank() * CHR_BANK + usize::from(addr & 0x1FFF)
    }

    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.ppu_peek(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        if self.chr_enabled() { self.chr.peek(self.chr_offset(addr)) } else { addr as u8 }
    }

    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        if self.chr_enabled() {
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
        if !self.chr_enabled() {
            return chr_open_bus();
        }
        let base = self.chr_bank() * CHR_BANK;
        self.chr.view(CHR_UNBANKED.map(|w| base + w))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        match self.fixed_mirroring {
            Some(m) => m,
            None if self.latch & PAGE_BIT != 0 => Mirroring::SingleScreenHigh,
            None => Mirroring::SingleScreenLow,
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Sunsoft2 { latch: self.latch, chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Sunsoft2 { latch, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if latch & !self.latch_bits() != 0 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.latch = *latch;
        Ok(())
    }
}
