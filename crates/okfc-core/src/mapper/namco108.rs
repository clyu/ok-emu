//! Mappers 206, 88, 154, 76 and 95: Namco 108 and its relatives (Namco 109, 118, 119, Tengen
//! MIMIC-1), on Namco's 34xx boards and Nintendo's DxROM, Namco's 3433 and 3443 boards (mapper
//! 88), which give the chip twice as much CHR-ROM, Devil Man's NAMCOT-3453 (mapper 154), which
//! adds one-screen mirroring to mapper 88's board, Megami Tensei's NAMCOT-3446 (mapper 76),
//! which gets twice as much CHR-ROM with 2 KiB banks, and Dragon Buster's NAMCOT-3425 (mapper
//! 95), whose CHR banks select the nametables.
//!
//! * $8000-$9FFF and $A000-$BFFF: switchable 8 KiB PRG-ROM banks.
//! * $C000-$FFFF: fixed to the last two 8 KiB banks.
//! * Pattern tables: two switchable 2 KiB CHR banks at $0000 and $0800, and four 1 KiB banks
//!   at $1000-$1C00; four 2 KiB banks on mapper 76.
//! * Mirroring wired on the board: horizontal, vertical, or four-screen with RAM on the board
//!   (DRROM, Gauntlet's); selected by the CPU on mapper 154, and by the CHR banks on mapper 95.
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
//! Mapper 76's board rewires the chip's CHR side so that R2-R5 select 2 KiB banks, at PPU
//! $0000, $0800, $1000 and $1800, with their six bits: 128 KiB of CHR. R0 and R1 show nowhere.
//! (The board also has a 7432, for a 28-pin CHR-ROM.)
//!
//! Mapper 154's board latches bit 6 of every CPU write to $8000-$FFFF, the 108's own register
//! writes included: it selects the page of CIRAM shown in all four nametables (0 = page 0,
//! 1 = page 1). Devil Man keeps the bit in a variable that it ORs into every write to $8000
//! and $8001, and writes it alone to $C000; it switches pages mid-frame, from its status bar
//! on page 0 to the playfield on page 1 after a sprite 0 hit.
//!
//! Mapper 95's board connects the chip's CHR A15 output to CIRAM A10 instead of wiring the
//! mirroring, as the TxSROM boards do with the MMC3's CHR A17: bit 5 of the CHR bank that a
//! pattern address with the same PPU A10-A12 would select gives the CIRAM page of a nametable.
//! The chip sees PPU A10-A12 and not A13, so bit 5 of R0 selects the page of $2000 and $2400
//! and bit 5 of R1 that of $2800 and $2C00 (horizontal or one-screen mirroring, or horizontal
//! with the pages swapped); $3000-$3EFF, where A12 is high, takes the pages of R2-R5. Dragon
//! Buster's 32 KiB of CHR-ROM do not see CHR A15; larger images, up to 64 KiB, take it as their
//! CHR A15 too, as the wiki's page of the mapper has it. Dragon Buster shows its playfield on
//! page 0, and after a sprite 0 hit sets bit 5 of R0 and R1 for its status bar on page 1.
//!
//! Namco's 3407, 3417 and 3451 boards (NES 2.0 submapper 1) connect CPU A13 and A14 to their
//! 32 KiB of PRG-ROM directly: it is not banked, whatever the game writes to R6 and R7.
//!
//! The boards have no PRG-RAM; only the prototype of Magical Puzzle Popils has 8 KiB, which the
//! header gives. Some Namco 108s see CPU writes to $0000-$1FFF made while the CPU runs from
//! $8000-$9FFF as register writes; that is not emulated. (The NESdev wiki, "INES Mapper 206",
//! "INES Mapper 088", "INES Mapper 154", "INES Mapper 076", "INES Mapper 095", "Namcot 108
//! family pinout", "DxROM" and "NES 2.0 submappers".)
//!
//! Many images of DxROM games give mapper 4 instead, as the MMC3 runs them the same where the
//! mirroring is right (Gauntlet with four screens, for one).

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot, Nametable, ciram_nametable};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

const PRG_BANK: usize = 0x2000;
/// Bits of each bank register that the chip keeps: R0 and R1 drop bit 0 of 1 KiB bank numbers.
const REG_BITS: [u8; 8] = [0x3E, 0x3E, 0x3F, 0x3F, 0x3F, 0x3F, 0x0F, 0x0F];
/// Mappers 88 and 154: 1 KiB CHR bank bit set by PPU A12, which the 1 KiB banks at
/// $1000-$1FFF have.
const CHR_A16: usize = 0x40;
/// Mapper 154: the bit of writes to $8000-$FFFF that selects the CIRAM page.
const PAGE_BIT: u8 = 0x40;
/// Mapper 95: CHR A15, the bit of a 1 KiB bank number that drives CIRAM A10.
const CHR_A15_SHIFT: u32 = 5;

/// How the board connects the chip's CHR banks to the pattern tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChrWiring {
    /// Mapper 206: as the chip addresses them, up to 64 KiB.
    Direct,
    /// Mappers 88 and 154: PPU A12 drives CHR A16.
    A16FromA12,
    /// Mapper 76: R2-R5 select 2 KiB banks.
    Banks2k,
}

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
    chr_wiring: ChrWiring,
    /// Mapper 154: the CIRAM page (0 or 1) shown in all four nametables, from the last write
    /// to $8000-$FFFF; `None` on the other boards.
    page: Option<u8>,
    /// Mapper 95: CHR A15 drives CIRAM A10.
    ciram_from_chr: bool,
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
        let chr_wiring = match h.mapper {
            76 => ChrWiring::Banks2k,
            88 | 154 => ChrWiring::A16FromA12,
            _ => ChrWiring::Direct,
        };
        let page = (h.mapper == 154).then_some(0);
        let ciram_from_chr = h.mapper == 95;
        let unbanked_prg = h.mapper == 206 && h.submapper == 1;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (2 * PRG_BANK..=0x20000).contains(&len)) {
            return Err(MapperError::Invalid(match h.mapper {
                76 => "mapper 76 PRG-ROM must be a power of two from 16 to 128 KiB",
                88 => "mapper 88 PRG-ROM must be a power of two from 16 to 128 KiB",
                95 => "mapper 95 PRG-ROM must be a power of two from 16 to 128 KiB",
                154 => "mapper 154 PRG-ROM must be a power of two from 16 to 128 KiB",
                _ => "mapper 206 PRG-ROM must be a power of two from 16 to 128 KiB",
            }));
        }
        if unbanked_prg && len > 0x8000 {
            return Err(MapperError::Invalid("mapper 206 submapper 1 PRG-ROM must be at most 32 KiB"));
        }
        let chr = Chr::new(cart)?;
        let chr_max = if chr_wiring == ChrWiring::Direct { 0x10000 } else { 0x20000 };
        if chr.len() > chr_max {
            return Err(MapperError::Invalid(match h.mapper {
                76 => "mapper 76 CHR must be at most 128 KiB",
                88 => "mapper 88 CHR must be at most 128 KiB",
                95 => "mapper 95 CHR must be at most 64 KiB",
                154 => "mapper 154 CHR must be at most 128 KiB",
                _ => "mapper 206 CHR must be at most 64 KiB",
            }));
        }
        let mut m = Self {
            chr_wiring,
            page,
            ciram_from_chr,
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
        match (self.page, self.chr_wiring) {
            (Some(_), _) => 154,
            (None, ChrWiring::A16FromA12) => 88,
            (None, ChrWiring::Banks2k) => 76,
            (None, ChrWiring::Direct) if self.ciram_from_chr => 95,
            (None, ChrWiring::Direct) => 206,
        }
    }

    pub fn name(&self) -> &'static str {
        match (self.chr_wiring, self.unbanked_prg) {
            _ if self.page.is_some() => "Namco 108 (CHR A16 from PPU A12, one-screen)",
            _ if self.ciram_from_chr => "Namco 108 (CIRAM A10 from CHR A15)",
            (ChrWiring::A16FromA12, _) => "Namco 108 (CHR A16 from PPU A12)",
            (ChrWiring::Banks2k, _) => "Namco 108 (2 KiB CHR banks)",
            (ChrWiring::Direct, true) => "Namco 108 (unbanked PRG)",
            (ChrWiring::Direct, false) => "Namco 108",
        }
    }

    pub fn state(&self) -> &Namco108State {
        &self.s
    }

    /// Mapper 95: the CHR banks select the nametables.
    pub fn ciram_from_chr(&self) -> bool {
        self.ciram_from_chr
    }

    /// Power-on register state. Mapper 154's page is undefined too; Devil Man selects it in its
    /// reset code.
    pub fn power_on(&mut self) {
        self.s = Namco108State::power_on();
        if let Some(page) = &mut self.page {
            *page = 0;
        }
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
        let banks = match self.chr_wiring {
            ChrWiring::Banks2k => std::array::from_fn(|w| 2 * r[2 + w / 2] + (w & 1)),
            wiring => {
                let high = if wiring == ChrWiring::A16FromA12 { CHR_A16 } else { 0 };
                [r[0], r[0] | 1, r[1], r[1] | 1, r[2] | high, r[3] | high, r[4] | high, r[5] | high]
            }
        };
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
        if let Some(page) = &mut self.page
            && addr >= 0x8000
        {
            *page = u8::from(value & PAGE_BIT != 0);
        }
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

    /// See [`super::Mapper::write_reaches_ppu`]: $8001 while it selects a CHR bank (R0 and R1
    /// too on mapper 76, where they show nowhere; on mapper 95 the nametables with them), and
    /// on mapper 154 a write to $8000-$FFFF that switches the CIRAM page.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        let page_switch = self.page.is_some_and(|page| addr >= 0x8000 && u8::from(value & PAGE_BIT != 0) != page);
        page_switch || addr & 0xE001 == 0x8001 && self.s.select < 6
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

    /// On mapper 95, the CIRAM page of the nametable at PPU A10-A12 `table & 7`: CHR A15 of
    /// the bank that a pattern address with these bits selects, bit 5 of R0, R1 (2 KiB banks,
    /// two tables each) or R2-R5.
    #[inline]
    fn ciram_a10(&self, table: u16) -> u8 {
        let reg = match table & 7 {
            t @ 0..=3 => usize::from(t >> 1),
            t => usize::from(t) - 2,
        };
        self.s.regs[reg] >> CHR_A15_SHIFT & 1
    }

    /// The arrangement of the nametables; on mapper 95 the closest standard one, and
    /// FourScreen for $2000-$27FF on page 1 and $2800-$2FFF on page 0, which
    /// [`Namco108::nametable`] gives.
    pub fn mirroring(&self) -> Mirroring {
        match self.page {
            _ if self.ciram_from_chr => match (self.ciram_a10(0), self.ciram_a10(2)) {
                (0, 0) => Mirroring::SingleScreenLow,
                (1, 1) => Mirroring::SingleScreenHigh,
                (0, _) => Mirroring::Horizontal,
                _ => Mirroring::FourScreen,
            },
            None => self.mirroring,
            Some(0) => Mirroring::SingleScreenLow,
            Some(_) => Mirroring::SingleScreenHigh,
        }
    }

    /// Where nametable `table` lives (see [`super::Mapper::nametable`]). Mapper 95 decodes
    /// PPU A10-A12 (`table & 7`) as for a pattern-table address.
    #[inline]
    pub fn nametable(&self, table: u16) -> Nametable {
        if self.ciram_from_chr {
            Nametable::Ciram(self.ciram_a10(table))
        } else {
            ciram_nametable(self.mirroring(), table)
        }
    }

    /// Where each of the four nametables starts in CIRAM (see
    /// [`super::Mapper::ciram_offsets`]).
    #[inline]
    pub fn ciram_offsets(&self) -> [usize; 4] {
        std::array::from_fn(|t| match self.nametable(t as u16) {
            Nametable::Ciram(page) => usize::from(page) * 0x400,
            Nametable::Board => unreachable!("Namco 108 nametables are in CIRAM"),
        })
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        let (state, chr_ram) = (self.s, self.chr.snapshot());
        match self.page {
            None => MapperSnapshot::Namco108 { state, chr_ram },
            Some(page) => MapperSnapshot::Namco3453 { state, page, chr_ram },
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let (state, page, chr_ram) = match (snap, self.page) {
            (MapperSnapshot::Namco108 { state, chr_ram }, None) => (state, None, chr_ram),
            (MapperSnapshot::Namco3453 { state, page, chr_ram }, Some(_)) => (state, Some(*page & 1), chr_ram),
            _ => return Err(MapperError::StateMismatch),
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.s = *state;
        self.page = page;
        self.update_chr();
        Ok(())
    }
}
