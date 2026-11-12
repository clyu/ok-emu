//! Mapper 16: Bandai FCG boards (FCG-1, FCG-2 and LZ93D50 ASICs), and mapper 159: the LZ93D50
//! with a 128-byte X24C01 EEPROM instead of a 24C02.
//!
//! The registers repeat every 16 bytes (address bits 0-3 select one):
//! * $x0-$x7: 1 KiB CHR bank shown at PPU $0000, $0400, ..., $1C00.
//! * $x8: 16 KiB PRG-ROM bank at $8000 (bits 0-3); $C000 shows the last bank.
//! * $x9: mirroring: 0 vertical, 1 horizontal, 2 single-screen page 0, 3 page 1.
//! * $xA: IRQ control: bit 0 enables counting. A write acknowledges the IRQ, and on the
//!   LZ93D50 also copies the latch into the counter.
//! * $xB, $xC: low and high byte of the IRQ counter (FCG-1/2), or of the latch that the
//!   LZ93D50 copies into it.
//! * $xD (LZ93D50): serial EEPROM port: bit 5 drives SCL, bit 6 SDA (see [`super::eeprom`]).
//!   Reads of $6000-$7FFF return the EEPROM's SDA in bit 4; bit 3 reads 0 and the other bits
//!   are open bus. Bit 7 of $xD sets the data direction, which is not modelled: the EEPROM
//!   sees bit 6 and reads return what the EEPROM drives, which is what games expect.
//!
//! The NES 2.0 submapper says which chip the board has. Submapper 4 (FCG-1/2) decodes the
//! registers at $6000-$7FFF; submapper 5 (LZ93D50) at $8000-$FFFF, with a 256-byte 24C02
//! EEPROM if the header gives 256 bytes of PRG-NVRAM. iNES 1.0 images (submapper 0) cannot
//! tell, so they get registers in both ranges, the latch and a 24C02, which runs the games of
//! either chip: FCG games stop the counter before changing it and start it again with a $xA
//! write, which copies the latch they have just written. The deprecated submappers 1-3 are
//! other boards (mappers 159, 157 and 153) and are refused.
//!
//! Mapper 159 is the LZ93D50 with an X24C01, whose protocol differs from the 24C02's (see
//! [`super::eeprom`]); the NES 2.0 header gives it 128 bytes of PRG-NVRAM, or none.
//!
//! There is no PRG-RAM: games that save keep their data in the EEPROM, which is the board's
//! battery data ([`super::Mapper::eeprom`]).
//!
//! # IRQ counter
//!
//! While counting is enabled, every CPU cycle (M2) clocks the 16-bit counter: a clock that
//! finds it at 0 asserts the IRQ, then it decrements, wrapping from 0 to $FFFF and counting
//! on. The IRQ stays asserted until $xA is written. Enabling counting at 0 thus raises the
//! IRQ in the next cycle, and a counter or latch of N in the (N+1)th.
//!
//! Clocking the counter in every cycle would cost every cycle, so the board counts lazily:
//! the console brings it up to date before register writes ([`Bandai::run_cpu`]) and
//! schedules an event for the cycle in which the IRQ asserts ([`Bandai::irq_cycle`]).

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram};
use super::eeprom::{EEPROM_24C02_SIZE, EEPROM_X24C01_SIZE, Eeprom};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, HeaderFormat, Mirroring};

/// Which ASIC the board has, as far as the header tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    /// FCG-1 or FCG-2 (submapper 4): registers at $6000-$7FFF, counter written directly.
    Fcg,
    /// LZ93D50 (submapper 5, mapper 159): registers at $8000-$FFFF, latched counter, EEPROM
    /// port.
    Lz93d50,
    /// Unknown (submapper 0): registers in both ranges, otherwise an LZ93D50.
    Either,
}

/// Registers and IRQ state: everything a save state needs besides CHR-RAM and the EEPROM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandaiState {
    /// $x0-$x7: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// $x8: 16 KiB PRG-ROM bank at $8000.
    pub prg_bank: u8,
    /// $x9: mirroring (0-3).
    pub mirroring: u8,
    pub irq_enabled: bool,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    pub irq_latch: u16,
    /// IRQ output, held until $xA is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl BandaiState {
    fn power_on(mirroring: u8) -> Self {
        Self {
            // The power-on contents are undefined; games set every bank before rendering.
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            prg_bank: 0,
            mirroring,
            irq_enabled: false,
            irq_counter: 0,
            irq_latch: 0,
            irq_pending: false,
            irq_synced: 0,
        }
    }
}

/// Bandai FCG board.
#[derive(Debug, Clone)]
pub struct Bandai {
    /// Mapper number: 16, or 159 for the X24C01.
    number: u16,
    chip: Chip,
    /// Number of 16 KiB PRG-ROM banks.
    prg_banks: usize,
    /// Number of 1 KiB CHR banks.
    chr_banks: usize,
    pub(super) chr: Chr,
    /// Mirroring register at power-on (from the header).
    initial_mirroring: u8,
    s: BandaiState,
    eeprom: Option<Eeprom>,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl Bandai {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let nes2 = h.format == HeaderFormat::Nes20;
        let invalid = |what| Err(MapperError::Invalid(what));
        let (chip, eeprom) = match (h.mapper, h.submapper, h.prg_nvram_size) {
            // Every mapper 159 board has the X24C01, whether the header says so or not; with the
            // battery flag, iNES 1.0 headers imply 8 KiB of PRG-NVRAM.
            (159, _, 0 | EEPROM_X24C01_SIZE) => (Chip::Lz93d50, Some(Eeprom::x24c01())),
            (159, _, _) if nes2 => return invalid("mapper 159: PRG-NVRAM must be none or the 128-byte EEPROM"),
            (159, _, _) => (Chip::Lz93d50, Some(Eeprom::x24c01())),
            (_, 0, 0 | EEPROM_24C02_SIZE) => (Chip::Either, Some(Eeprom::c24c02())),
            // An X24C01 (mapper 159) or PRG-RAM (mapper 153) would not work as a 24C02.
            (_, 0, _) if nes2 => return invalid("Bandai FCG: PRG-NVRAM must be none or a 256-byte EEPROM"),
            // With the battery flag, iNES 1.0 headers imply 8 KiB of PRG-NVRAM: here the EEPROM.
            (_, 0, _) => (Chip::Either, Some(Eeprom::c24c02())),
            (_, 4, _) => (Chip::Fcg, None),
            (_, 5, 0) => (Chip::Lz93d50, None),
            (_, 5, EEPROM_24C02_SIZE) => (Chip::Lz93d50, Some(Eeprom::c24c02())),
            (_, 5, _) => return invalid("LZ93D50: PRG-NVRAM must be none or a 256-byte EEPROM"),
            (_, 1, _) => return invalid("mapper 16 submapper 1 is deprecated; the 24C01 board is mapper 159"),
            (_, 2, _) => return invalid("mapper 16 submapper 2 is deprecated; the Datach is mapper 157"),
            (_, 3, _) => return invalid("mapper 16 submapper 3 is deprecated; the PRG-RAM board is mapper 153"),
            _ => return invalid("unknown mapper 16 submapper"),
        };
        if h.prg_rom_size == 0 || !h.prg_rom_size.is_multiple_of(0x4000) || h.prg_rom_size > 0x40000 {
            return Err(MapperError::Invalid("Bandai FCG PRG-ROM must be 16-256 KiB in 16 KiB banks"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() < 0x400 {
            return Err(MapperError::Invalid("Bandai FCG CHR memory must be at least 1 KiB"));
        }
        let initial_mirroring = u8::from(h.mirroring == Mirroring::Horizontal);
        let mut m = Self {
            number: h.mapper,
            chip,
            prg_banks: h.prg_rom_size / 0x4000,
            chr_banks: chr.len() / 0x400,
            chr,
            initial_mirroring,
            s: BandaiState::power_on(initial_mirroring),
            eeprom,
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    pub fn name(&self) -> &'static str {
        match self.chip {
            _ if self.number == 159 => "Bandai LZ93D50 (X24C01)",
            Chip::Fcg => "Bandai FCG-1/2",
            Chip::Lz93d50 => "Bandai LZ93D50",
            Chip::Either => "Bandai FCG",
        }
    }

    pub fn chip(&self) -> Chip {
        self.chip
    }

    /// Registers and IRQ state.
    pub fn state(&self) -> &BandaiState {
        &self.s
    }

    /// The serial EEPROM, if the board has one.
    pub fn eeprom(&self) -> Option<&Eeprom> {
        self.eeprom.as_ref()
    }

    pub fn eeprom_mut(&mut self) -> Option<&mut Eeprom> {
        self.eeprom.as_mut()
    }

    /// Power-on register state. The EEPROM keeps its contents.
    pub fn power_on(&mut self) {
        self.s = BandaiState::power_on(self.initial_mirroring);
        if let Some(e) = &mut self.eeprom {
            e.power_on();
        }
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (16 KiB units) shown at $8000 (`slot` 0) or $C000 (1).
    pub fn prg_bank(&self, slot: usize) -> usize {
        if slot == 0 { usize::from(self.s.prg_bank) % self.prg_banks } else { self.prg_banks - 1 }
    }

    fn update_chr(&mut self) {
        for (w, &b) in self.chr_map.iter_mut().zip(&self.s.chr_banks) {
            *w = (usize::from(b) % self.chr_banks) * 0x400;
        }
    }

    fn map_switchable(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, self.prg_bank(0) * 0x4000, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        // No PRG-RAM: $6000-$7FFF holds registers, so accesses there reach the board.
        map_prg_ram(arena, 0)?;
        self.map_switchable(arena)?;
        let last = self.prg_bank(1) * 0x4000;
        arena.map(PRG_ROM_PAGE + PAGES_PER_16K, PAGES_PER_16K, Region::PrgRom, last, Access::Read)
    }

    // ------------------------------------------------------------------ CPU side

    /// Does the chip decode a register at `addr`?
    #[inline]
    fn decodes(&self, addr: u16) -> bool {
        match self.chip {
            Chip::Fcg => (0x6000..0x8000).contains(&addr),
            Chip::Lz93d50 => addr >= 0x8000,
            Chip::Either => addr >= 0x6000,
        }
    }

    /// Register write. The console has clocked the counter up to this cycle
    /// ([`Bandai::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if !self.decodes(addr) {
            return;
        }
        let latched = self.chip != Chip::Fcg;
        let s = &mut self.s;
        match addr & 0xF {
            r @ 0..=7 => {
                s.chr_banks[usize::from(r)] = value;
                self.update_chr();
            }
            8 => {
                s.prg_bank = value & 0x0F;
                if let Err(e) = self.map_switchable(arena) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("Bandai FCG bank switch failed: {e}");
                }
            }
            9 => s.mirroring = value & 3,
            0xA => {
                s.irq_enabled = value & 1 != 0;
                if latched {
                    s.irq_counter = s.irq_latch;
                }
                s.irq_pending = false;
            }
            0xB | 0xC => {
                let target = if latched { &mut s.irq_latch } else { &mut s.irq_counter };
                let shift = if addr & 0xF == 0xB { 0 } else { 8 };
                *target = *target & !(0xFF << shift) | u16::from(value) << shift;
            }
            0xD if self.chip != Chip::Fcg => {
                if let Some(e) = &mut self.eeprom {
                    e.drive(value & 0x20 != 0, value & 0x40 != 0);
                }
            }
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        self.decodes(addr) && matches!(addr & 0xF, 0..=7 | 9)
    }

    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    /// The LZ93D50 drives bits 3 and 4 of reads at $6000-$7FFF: 0, and the EEPROM's SDA
    /// (0 without an EEPROM).
    pub fn cpu_peek(&self, addr: u16, open_bus: u8) -> Option<u8> {
        if self.chip == Chip::Fcg || !(0x6000..0x8000).contains(&addr) {
            return None;
        }
        let sda = self.eeprom.as_ref().is_some_and(Eeprom::sda_out);
        Some(open_bus & 0xE7 | u8::from(sda) << 4)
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
        match self.s.mirroring {
            0 => Mirroring::Vertical,
            1 => Mirroring::Horizontal,
            2 => Mirroring::SingleScreenLow,
            _ => Mirroring::SingleScreenHigh,
        }
    }

    // ------------------------------------------------------------------ IRQ

    pub fn irq_line(&self) -> bool {
        self.s.irq_pending
    }

    /// Clock the counter for every CPU cycle before `cycles`.
    #[inline]
    pub fn run_cpu(&mut self, cycles: u64) {
        let s = &mut self.s;
        let Some(n) = cycles.checked_sub(s.irq_synced).filter(|&n| n > 0) else { return };
        s.irq_synced = cycles;
        if !s.irq_enabled {
            return;
        }
        // The clocks see the counter at C, C-1, ... (wrapping); one of n sees 0 if n > C.
        if n > u64::from(s.irq_counter) {
            s.irq_pending = true;
        }
        s.irq_counter = s.irq_counter.wrapping_sub(n as u16);
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if it
    /// is not asserted already and counting is enabled.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.irq_enabled && !s.irq_pending).then(|| s.irq_synced + u64::from(s.irq_counter) + 1)
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if !s.irq_enabled {
            return s.irq_counter;
        }
        s.irq_counter.wrapping_sub(cycles.saturating_sub(s.irq_synced) as u16)
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Bandai { state: self.s.clone(), eeprom: self.eeprom.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Bandai { state, eeprom, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let chip = |e: &Option<Eeprom>| e.as_ref().map(Eeprom::chip);
        if chip(eeprom) != chip(&self.eeprom) || eeprom.as_ref().is_some_and(|e| !e.is_consistent()) {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s = state.clone();
        self.eeprom.clone_from(eeprom);
        self.update_chr();
        Ok(())
    }
}
