//! Mapper 65: Irem H3001 (Spartan X 2, Daiku no Gen San 2, Kaiketsu Yanchamaru 3).
//!
//! * $6000-$7FFF: 8 KiB of PRG-RAM, if the header gives any (the board has no enable).
//! * $8000-$FFFF: four 8 KiB PRG-ROM windows. $A000 shows the bank of register $A000 and $E000
//!   the last bank. Of $8000 and $C000, one shows the bank of register $8000 and the other
//!   the second-to-last bank, as $9000 says.
//! * Pattern tables: eight 1 KiB CHR banks.
//!
//! Registers, decoded by A15-A12 and, at $9000 and $B000, by A2-A0 (mask $F007):
//!
//! * $8000: the switchable 8 KiB PRG-ROM bank at $8000 or $C000.
//! * $9000: bit 7 the PRG layout: clear, register $8000 switches $8000 and $C000 shows the
//!   second-to-last bank; set, the other way round.
//! * $9001: the mirroring, bits 6-7: vertical (%00), horizontal (%10), or one screen, CIRAM
//!   page 0 (bit 6 set).
//! * $9003: bit 7 enables the IRQ counter. A write acknowledges the IRQ.
//! * $9004: copies the reload value into the counter. A write acknowledges the IRQ.
//! * $9005, $9006: the high and the low byte of the reload value, which leave the counter
//!   alone.
//! * $A000: the 8 KiB PRG-ROM bank at $A000.
//! * $B000-$B007: the 1 KiB CHR banks at PPU $0000, $0400, ..., $1C00.
//!
//! $9002, $9007 and $C000-$FFFF decode nothing. Older documents describe a PRG register at
//! $C000, which the chip does not have.
//!
//! At power-on, the registers at $8000 and $A000 hold 0 and 1, and games rely on that. The
//! wiki says nothing of the others, which Spartan X 2 sets before it uses them; the PRG layout
//! starts as written by 0, the CHR banks as 0-7 and the mirroring as the header says.
//!
//! # IRQ counter
//!
//! While enabled, every CPU cycle (M2) decrements the 16-bit counter until it reaches 0, where
//! it stops: the decrement from 1 to 0 asserts the IRQ, which stays asserted until $9003 or
//! $9004 is written. The counter does not reload itself; a counter of N thus raises the IRQ in
//! the Nth cycle after counting starts. The wiki leaves open whether a counter loaded with 0
//! raises it; here it does not, as it never counts down to 0. Spartan X 2's IRQ handler
//! disables the counter, writes the reload value, copies it into the counter and enables it
//! again.
//!
//! Like the other CPU-cycle counters, it is clocked lazily: the console brings it up to date
//! before register writes ([`H3001::run_cpu`]) and schedules an event for the cycle in which
//! the IRQ asserts ([`H3001::irq_cycle`]).
//!
//! Reference: <https://www.nesdev.org/wiki/INES_Mapper_065>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $9000 bit 7: register $8000 switches $C000, and $8000 shows the second-to-last bank.
pub const PRG_SWAP: u8 = 0x80;
/// $9001 bit 6: one screen (CIRAM page 0), whatever bit 7 says.
pub const ONE_SCREEN: u8 = 0x40;
/// $9001 bit 7: horizontal mirroring (unless bit 6 is set).
pub const HORIZONTAL: u8 = 0x80;
/// $9003 bit 7: the counter runs.
pub const IRQ_ENABLE: u8 = 0x80;

/// Registers and IRQ counter: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct H3001State {
    /// $8000 and $A000: the switchable 8 KiB PRG-ROM banks.
    pub prg_banks: [u8; 2],
    /// $9000 bit 7 ([`PRG_SWAP`]); the other bits are not kept.
    pub prg_layout: u8,
    /// $9001 bits 6-7 ([`ONE_SCREEN`], [`HORIZONTAL`]).
    pub mirroring: u8,
    /// $B000-$B007: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// $9003 bit 7: the counter runs.
    pub irq_enabled: bool,
    /// $9005 (high byte) and $9006 (low byte): what $9004 copies into the counter.
    pub irq_reload: u16,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    /// IRQ output, held until $9003 or $9004 is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl H3001State {
    fn power_on(mirroring: u8) -> Self {
        Self {
            prg_banks: [0, 1],
            prg_layout: 0,
            mirroring,
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            irq_enabled: false,
            irq_reload: 0,
            irq_counter: 0,
            irq_pending: false,
            irq_synced: 0,
        }
    }

    /// The counter after `n` more clocks while enabled, and whether one of them reached 0.
    fn clocked(&self, n: u64) -> (u16, bool) {
        match u16::try_from(n) {
            Ok(n) if n < self.irq_counter => (self.irq_counter - n, false),
            // A counter already at 0 stays there without raising the IRQ again.
            _ => (0, self.irq_counter != 0),
        }
    }
}

/// Irem H3001 board.
#[derive(Debug, Clone)]
pub struct H3001 {
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    /// Mirroring register at power-on (from the header).
    initial_mirroring: u8,
    s: H3001State,
}

impl H3001 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("H3001 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("H3001 CHR memory must be from 1 to 256 KiB"));
        }
        let initial_mirroring = if h.mirroring == Mirroring::Horizontal { HORIZONTAL } else { 0 };
        Ok(Self {
            prg_banks: len / 0x2000,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            initial_mirroring,
            s: H3001State::power_on(initial_mirroring),
        })
    }

    pub fn number(&self) -> u16 {
        65
    }

    pub fn name(&self) -> &'static str {
        "Irem H3001"
    }

    /// Registers and IRQ counter.
    pub fn state(&self) -> &H3001State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = H3001State::power_on(self.initial_mirroring);
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let swapped = self.s.prg_layout & PRG_SWAP != 0;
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

    /// Register write, or a write to $6000-$7FFF without RAM. The console has clocked the IRQ
    /// counter up to this cycle ([`H3001::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        let remap: &[usize] = match addr & 0xF000 {
            0x8000 => {
                s.prg_banks[0] = value;
                if s.prg_layout & PRG_SWAP != 0 { &[2] } else { &[0] }
            }
            0xA000 => {
                s.prg_banks[1] = value;
                &[1]
            }
            0xB000 => {
                s.chr_banks[usize::from(addr & 7)] = value;
                &[]
            }
            0x9000 => match addr & 7 {
                0 if (value ^ s.prg_layout) & PRG_SWAP != 0 => {
                    s.prg_layout = value & PRG_SWAP;
                    &[0, 2]
                }
                1 => {
                    s.mirroring = value & (HORIZONTAL | ONE_SCREEN);
                    &[]
                }
                3 => {
                    s.irq_enabled = value & IRQ_ENABLE != 0;
                    s.irq_pending = false;
                    &[]
                }
                4 => {
                    s.irq_counter = s.irq_reload;
                    s.irq_pending = false;
                    &[]
                }
                5 => {
                    s.irq_reload = s.irq_reload & 0x00FF | u16::from(value) << 8;
                    &[]
                }
                6 => {
                    s.irq_reload = s.irq_reload & 0xFF00 | u16::from(value);
                    &[]
                }
                // $9000 without a change of layout, $9002 and $9007.
                _ => &[],
            },
            // $C000-$FFFF, and $6000-$7FFF without RAM.
            _ => &[],
        };
        for &slot in remap {
            if let Err(e) = self.map_prg_rom(arena, slot) {
                // Only fails if the host refuses to mmap; nothing sensible to recover.
                panic!("H3001 bank switch failed: {e}");
            }
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr & 0xF000 == 0xB000 || addr & 0xF007 == 0x9001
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
        if self.s.mirroring & ONE_SCREEN != 0 {
            Mirroring::SingleScreenLow
        } else if self.s.mirroring & HORIZONTAL != 0 {
            Mirroring::Horizontal
        } else {
            Mirroring::Vertical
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
        let (counter, reached_zero) = s.clocked(n);
        s.irq_counter = counter;
        s.irq_pending |= reached_zero;
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if the
    /// counter runs and has not reached 0. (An asserted IRQ leaves the counter at 0 until
    /// $9004 is written, which acknowledges it.)
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.irq_enabled && s.irq_counter != 0).then(|| s.irq_synced + u64::from(s.irq_counter))
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if !s.irq_enabled {
            return s.irq_counter;
        }
        s.clocked(cycles.saturating_sub(s.irq_synced)).0
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::H3001 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::H3001 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        // The counter stops at 0, so an asserted IRQ leaves it there.
        let consistent = state.prg_layout & !PRG_SWAP == 0
            && state.mirroring & !(HORIZONTAL | ONE_SCREEN) == 0
            && !(state.irq_pending && state.irq_counter != 0);
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
