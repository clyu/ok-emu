//! Mappers 80 and 207: Taito X1-005 (Kyonshiizu 2, Kyuukyoku Harikiri Stadium, Minelvaton
//! Saga, Mirai Shinwa Jarvas, Taito Grand Prix), and Fudou Myouou Den's board (207), which
//! takes the mirroring from the CHR banks.
//!
//! * $7F00-$7FFF: 128 bytes of RAM inside the chip, mirrored once ($7F80 is $7F00), which a
//!   battery can keep. It answers only while enabled.
//! * $8000-$9FFF, $A000-$BFFF and $C000-$DFFF: switchable 8 KiB PRG-ROM banks; $E000-$FFFF the
//!   last bank.
//! * Pattern tables: two switchable 2 KiB CHR banks at $0000 and $0800, and four 1 KiB banks at
//!   $1000-$1C00.
//!
//! Of the CPU address, the chip sees A0-A6 and A8-A14 (with /ROMSEL), not A7: its registers
//! at $7EF0-$7EFF repeat at $7E70-$7E7F, and its RAM at $7F80. The registers are write-only:
//!
//! * $7EF0, $7EF1: 2 KiB CHR banks at PPU $0000 and $0800, in 1 KiB units with bit 0 ignored.
//! * $7EF2-$7EF5: 1 KiB CHR banks at PPU $1000, $1400, $1800 and $1C00.
//! * $7EF6 bit 0: mirroring, horizontal (0) or vertical (1). Not repeated at $7EF7, which does
//!   nothing known.
//! * $7EF8, $7EF9: RAM enable: writing $A3 enables reads and writes of the RAM, any other value
//!   disables them. Reads of the disabled RAM are open bus.
//! * $7EFA/$7EFB, $7EFC/$7EFD, $7EFE/$7EFF: PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5).
//!
//! Eight CHR bank bits reach 256 KiB of CHR-ROM, six PRG bank bits 512 KiB of PRG-ROM.
//!
//! Kyonshiizu 2 and Mirai Shinwa Jarvas sign their saves through the second copy: they write
//! $55 to $7F80 and $AA to $7FFF, the first and last bytes of the RAM. The board has no PRG-RAM at
//! $6000: NES 2.0 headers give the chip's 128 bytes as PRG-RAM (PRG-NVRAM with the battery),
//! which okfc keeps with the board ([`super::Mapper::board_nvram`]) as it does the battery-backed
//! chip RAM of the Namco 163; an iNES 1.0 header's 8 KiB stand for the same RAM.
//!
//! The power-on state is undefined, and the games set the banks in their reset code, which
//! runs from the fixed last bank. The registers start as PRG banks 0-2 and a linear CHR
//! layout, the mirroring as the header says and the RAM disabled. Without a battery, the RAM
//! starts zeroed.
//!
//! # Mapper 207
//!
//! Fudou Myouou Den's board connects the chip's CHR A17 output to CIRAM A10 instead of to the
//! CHR-ROM, which ends at 128 KiB, and ignores $7EF6, as the TxSROM boards do with the MMC3:
//! bit 7 of the CHR bank that a pattern address with the same PPU A10-A12 would select gives the
//! CIRAM page of a nametable. The chip sees PPU A10-A12 and not A13, so bit 7 of $7EF0 selects
//! the page of $2000 and $2400 and bit 7 of $7EF1 that of $2800 and $2C00; $3000-$3EFF, where
//! A12 is high, takes the pages of $7EF2-$7EF5.
//!
//! References: <https://www.nesdev.org/wiki/INES_Mapper_080> (the X1-005),
//! <https://www.nesdev.org/wiki/INES_Mapper_207>, <https://www.nesdev.org/wiki/Taito_X1-005_pinout>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram};
use super::{ChrView, MapperError, MapperSnapshot, Nametable, ciram_nametable};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// Bytes of RAM inside the chip.
pub const RAM_LEN: usize = 128;
/// The value of $7EF8 that enables the RAM.
pub const RAM_KEY: u8 = 0xA3;
/// Bits of the PRG bank registers.
const PRG_BITS: u8 = 0x3F;

/// Registers and the chip's RAM: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct X1005State {
    /// $7EFA, $7EFC and $7EFE: PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5).
    pub prg_banks: [u8; 3],
    /// $7EF0-$7EF5 as written: the 2 KiB CHR banks at $0000 and $0800 (bit 0 ignored), then the
    /// 1 KiB ones at $1000-$1C00. On mapper 207, bit 7 also selects CIRAM pages.
    pub chr_banks: [u8; 6],
    /// $7EF6 bit 0: vertical mirroring (else horizontal). Always clear on mapper 207.
    pub vertical: bool,
    /// $A3 was last written to $7EF8 or $7EF9.
    pub ram_enabled: bool,
    /// The chip's RAM ([`RAM_LEN`] bytes).
    pub ram: Vec<u8>,
}

impl X1005State {
    fn power_on(vertical: bool, ram: Vec<u8>) -> Self {
        Self { prg_banks: [0, 1, 2], chr_banks: [0, 2, 4, 5, 6, 7], vertical, ram_enabled: false, ram }
    }
}

/// Taito X1-005 board.
#[derive(Debug, Clone)]
pub struct X1005 {
    /// Mapper 207: CHR A17 drives CIRAM A10, and $7EF6 does nothing.
    ciram_from_chr: bool,
    /// The battery keeps the RAM.
    battery: bool,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    pub(super) chr: Chr,
    /// $7EF6 at power-on (the header's mirroring).
    initial_vertical: bool,
    s: X1005State,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl X1005 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let ciram_from_chr = h.mapper == 207;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("X1-005 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if ciram_from_chr && chr.len() > 0x20000 {
            return Err(MapperError::Invalid("mapper 207 CHR must be at most 128 KiB (CHR A17 drives CIRAM A10)"));
        }
        if chr.len() > 0x40000 {
            return Err(MapperError::Invalid("X1-005 CHR must be at most 256 KiB"));
        }
        let initial_vertical = !ciram_from_chr && h.mirroring == Mirroring::Vertical;
        let mut m = Self {
            ciram_from_chr,
            battery: h.battery,
            prg_banks: len / 0x2000,
            chr,
            initial_vertical,
            s: X1005State::power_on(initial_vertical, vec![0; RAM_LEN]),
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.ciram_from_chr { 207 } else { 80 }
    }

    pub fn name(&self) -> &'static str {
        if self.ciram_from_chr { "Taito X1-005 (CIRAM A10 from CHR A17)" } else { "Taito X1-005" }
    }

    /// Registers and RAM.
    pub fn state(&self) -> &X1005State {
        &self.s
    }

    /// Mapper 207: the CHR banks select the nametables.
    pub fn ciram_from_chr(&self) -> bool {
        self.ciram_from_chr
    }

    /// Power-on register state; the battery keeps the RAM.
    pub fn power_on(&mut self) {
        let mut ram = std::mem::take(&mut self.s.ram);
        if !self.battery {
            ram.fill(0);
        }
        self.s = X1005State::power_on(self.initial_vertical, ram);
        self.update_chr();
    }

    /// The RAM if the battery keeps it.
    pub fn nvram(&self) -> &[u8] {
        if self.battery { &self.s.ram } else { &[] }
    }

    pub fn nvram_mut(&mut self) -> &mut [u8] {
        if self.battery { &mut self.s.ram } else { &mut [] }
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = match slot {
            0..=2 => usize::from(self.s.prg_banks[slot]),
            _ => self.prg_banks - 1,
        };
        bank & (self.prg_banks - 1)
    }

    /// 1 KiB CHR bank shown in window `window` (0 = PPU $0000 ... 7 = $1C00).
    pub fn chr_bank(&self, window: usize) -> usize {
        self.chr_map[window] / 0x400
    }

    fn update_chr(&mut self) {
        let c = self.s.chr_banks.map(usize::from);
        let banks = [c[0] & !1, c[0] | 1, c[1] & !1, c[1] | 1, c[2], c[3], c[4], c[5]];
        // CHR memory is a power of two in size; on mapper 207 at most 128 KiB, which drops
        // bit 7, the CIRAM page.
        let mask = self.chr.len() - 1;
        self.chr_map = banks.map(|b| (b * 0x400) & mask);
    }

    fn map_prg_slot(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    /// $6000-$7FFF stays unmapped: the registers and the RAM answer through
    /// [`X1005::cpu_write`] and [`X1005::cpu_read`].
    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, 0)?;
        (0..4).try_for_each(|slot| self.map_prg_slot(arena, slot))
    }

    // ------------------------------------------------------------------ CPU side

    /// The register (0-15) that a CPU write to `addr` reaches, if any.
    #[inline]
    fn register(addr: u16) -> Option<usize> {
        (addr & 0xFF70 == 0x7E70).then_some(usize::from(addr & 0x0F))
    }

    /// Offset in the RAM of `addr`, if the RAM answers there now.
    #[inline]
    fn ram_offset(&self, addr: u16) -> Option<usize> {
        (addr & 0xFF00 == 0x7F00 && self.s.ram_enabled).then_some(usize::from(addr & 0x7F))
    }

    /// Write to the registers or the RAM; writes elsewhere (PRG-ROM, the rest of
    /// $6000-$7FFF) reach nothing.
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if let Some(off) = self.ram_offset(addr) {
            self.s.ram[off] = value;
            return;
        }
        let Some(reg) = Self::register(addr) else { return };
        let s = &mut self.s;
        match reg {
            0..=5 => {
                s.chr_banks[reg] = value;
                self.update_chr();
            }
            6 if !self.ciram_from_chr => s.vertical = value & 1 != 0,
            8 | 9 => s.ram_enabled = value == RAM_KEY,
            0xA..=0xF => {
                let slot = (reg - 0xA) / 2;
                s.prg_banks[slot] = value & PRG_BITS;
                if let Err(e) = self.map_prg_slot(arena, slot) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("X1-005 bank switch failed: {e}");
                }
            }
            // $7EF7, and $7EF6 on mapper 207.
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks (on mapper 207 the nametables
    /// too) and the mirroring.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        match Self::register(addr) {
            Some(0..=5) => true,
            Some(6) => !self.ciram_from_chr,
            _ => false,
        }
    }

    /// Reads of the RAM while enabled; everything else in $6000-$7FFF is open bus.
    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    pub fn cpu_peek(&self, addr: u16, _open_bus: u8) -> Option<u8> {
        self.ram_offset(addr).map(|off| self.s.ram[off])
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

    /// On mapper 207, the CIRAM page of the nametable at PPU A10-A12 `table & 7`: bit 7 of the
    /// CHR bank register that a pattern address with these bits selects.
    #[inline]
    fn ciram_a10(&self, table: u16) -> u8 {
        let reg = match table & 7 {
            t @ 0..=3 => usize::from(t >> 1),
            t => usize::from(t) - 2,
        };
        self.s.chr_banks[reg] >> 7
    }

    /// The arrangement of the nametables; on mapper 207 the closest standard one, and
    /// FourScreen for $2000-$27FF on page 1 and $2800-$2FFF on page 0, which
    /// [`X1005::nametable`] gives.
    pub fn mirroring(&self) -> Mirroring {
        if self.ciram_from_chr {
            match (self.ciram_a10(0), self.ciram_a10(2)) {
                (0, 0) => Mirroring::SingleScreenLow,
                (1, 1) => Mirroring::SingleScreenHigh,
                (0, _) => Mirroring::Horizontal,
                _ => Mirroring::FourScreen,
            }
        } else if self.s.vertical {
            Mirroring::Vertical
        } else {
            Mirroring::Horizontal
        }
    }

    /// Where nametable `table` lives (see [`super::Mapper::nametable`]). Mapper 207 decodes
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
            Nametable::Board => unreachable!("X1-005 nametables are in CIRAM"),
        })
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::X1005 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::X1005 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent = state.prg_banks.iter().all(|&b| b & !PRG_BITS == 0)
            && state.ram.len() == RAM_LEN
            && !(self.ciram_from_chr && state.vertical);
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.update_chr();
        Ok(())
    }
}
