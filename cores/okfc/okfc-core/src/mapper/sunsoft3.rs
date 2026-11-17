//! Mapper 67: Sunsoft-3 (Fantasy Zone II, Mito Koumon II).
//!
//! * $6000-$7FFF: 8 KiB of PRG-RAM, if the header gives any. The chip has RAM enables, but
//!   no game's board connects them; here the RAM is always on.
//! * $8000-$BFFF: the 16 KiB PRG-ROM bank of register $F800; $C000-$FFFF the last bank.
//! * Pattern tables: four 2 KiB CHR banks.
//!
//! Registers, decoded by A15, A11 and, where A11 is set, A14-A12 (mask $F800); every one of
//! them fills the 2 KiB it decodes:
//!
//! * $8000 (A11 clear, mask $8800): a write acknowledges the IRQ. All of $8000-$FFFF with A11
//!   clear is this register, $C000-$C7FF and $F000-$F7FF too.
//! * $8800, $9800, $A800, $B800: the 2 KiB CHR banks at PPU $0000, $0800, $1000 and $1800.
//!   The chip has six CHR bank outputs (128 KiB); bits 6-7 are ignored.
//! * $C800: the IRQ counter itself, written twice: the high byte, then the low byte.
//! * $D800: bit 4 enables the IRQ counter. A write also makes the next write to $C800 the
//!   first one; it does not acknowledge the IRQ.
//! * $E800: the mirroring, bits 0-1: vertical, horizontal, one screen on CIRAM page 0 or 1.
//! * $F800: the 16 KiB PRG-ROM bank at $8000, bits 0-3 (256 KiB). Bit 4 is latched, but no
//!   board connects it; it is not kept.
//!
//! Mito Koumon writes the registers at $xF00 (A11 set) and Fantasy Zone II at $x800 and
//! $xFFF; both acknowledge at $8000.
//!
//! The power-on contents of the registers are not documented. Both games set the banks and
//! the mirroring before they use them, from reset code in the fixed bank; here everything
//! starts at 0 (vertical mirroring), with the counter stopped and the $C800 toggle on the
//! first write.
//!
//! # IRQ counter
//!
//! While $D800 bit 4 is set, every CPU cycle (M2) decrements the 16-bit counter. The decrement
//! from $0000 to $FFFF asserts the IRQ and clears the enable, so the counter stops at $FFFF:
//! a counter of N started in some cycle raises the IRQ in the (N+1)th cycle after it. The IRQ
//! stays asserted until a write to $8000; re-enabling the counter does not acknowledge it.
//!
//! $C800 writes the live counter, not a reload value: the first write replaces its high byte
//! and the second its low byte, and a running counter goes on counting between them.
//! Fantasy Zone II's IRQ handler acknowledges at $8000, writes the counter twice and
//! enables it again; Mito Koumon does not use the IRQ (its handler is an RTI).
//!
//! Like the other CPU-cycle counters, it is clocked lazily: the console brings it up to date
//! before register writes ([`Sunsoft3::run_cpu`]), the write's own cycle included, and
//! schedules an event for the cycle in which the IRQ asserts ([`Sunsoft3::irq_cycle`]).
//!
//! Reference: <https://www.nesdev.org/wiki/INES_Mapper_067>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $D800 bit 4: the counter runs.
pub const IRQ_ENABLE: u8 = 0x10;

/// Registers and IRQ counter: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sunsoft3State {
    /// $8800-$B800: 2 KiB CHR banks, as written.
    pub chr_banks: [u8; 4],
    /// $E800 bits 0-1.
    pub mirroring: u8,
    /// $F800 bits 0-3: the 16 KiB PRG-ROM bank at $8000.
    pub prg_bank: u8,
    /// $D800 bit 4, cleared when the counter wraps.
    pub irq_enabled: bool,
    /// The next write to $C800 is the second (the low byte).
    pub irq_low_next: bool,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    /// IRQ output, held until $8000 is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl Sunsoft3State {
    fn power_on() -> Self {
        Self {
            chr_banks: [0; 4],
            mirroring: 0,
            prg_bank: 0,
            irq_enabled: false,
            irq_low_next: false,
            irq_counter: 0,
            irq_pending: false,
            irq_synced: 0,
        }
    }

    /// The counter after `n` more clocks while enabled, and whether one of them wrapped it
    /// (which also stops it at $FFFF).
    fn clocked(&self, n: u64) -> (u16, bool) {
        match u16::try_from(n) {
            Ok(n) if n <= self.irq_counter => (self.irq_counter - n, false),
            _ => (0xFFFF, true),
        }
    }
}

/// Sunsoft-3 board.
#[derive(Debug, Clone)]
pub struct Sunsoft3 {
    /// Number of 16 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    s: Sunsoft3State,
}

impl Sunsoft3 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let len = cart.header.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x40000).contains(&len)) {
            return Err(MapperError::Invalid("Sunsoft-3 PRG-ROM must be a power of two from 16 to 256 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x800..=0x20000).contains(&chr.len()) {
            return Err(MapperError::Invalid("Sunsoft-3 CHR memory must be from 2 to 128 KiB"));
        }
        Ok(Self { prg_banks: len / 0x4000, prg_ram_len: prg_ram_len(cart)?, chr, s: Sunsoft3State::power_on() })
    }

    pub fn number(&self) -> u16 {
        67
    }

    pub fn name(&self) -> &'static str {
        "Sunsoft-3"
    }

    /// Registers and IRQ counter.
    pub fn state(&self) -> &Sunsoft3State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Sunsoft3State::power_on();
    }

    // ------------------------------------------------------------------ banking

    /// 16 KiB PRG-ROM bank shown at $8000 or $C000 (`slot` 0-1).
    pub fn prg_bank(&self, slot: usize) -> usize {
        if slot == 0 { usize::from(self.s.prg_bank) & (self.prg_banks - 1) } else { self.prg_banks - 1 }
    }

    fn map_prg_rom(&self, arena: &mut Arena) -> io::Result<()> {
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, self.prg_bank(0) * 0x4000, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_prg_rom(arena)?;
        let last = (self.prg_banks - 1) * 0x4000;
        arena.map(PRG_ROM_PAGE + PAGES_PER_16K, PAGES_PER_16K, Region::PrgRom, last, Access::Read)
    }

    /// 2 KiB CHR bank shown in window `w` (0-3) of the pattern tables.
    #[inline]
    pub fn chr_bank(&self, w: usize) -> usize {
        usize::from(self.s.chr_banks[w] & 0x3F) & (self.chr.len() / 0x800 - 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF without RAM. The console has clocked the IRQ
    /// counter up to and including this cycle ([`Sunsoft3::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        if addr < 0x8000 {
            return;
        }
        if addr & 0x0800 == 0 {
            s.irq_pending = false;
            return;
        }
        match addr & 0xF000 {
            0x8000..=0xB000 => s.chr_banks[usize::from(addr >> 12) - 8] = value,
            0xC000 => {
                s.irq_counter = if s.irq_low_next {
                    s.irq_counter & 0xFF00 | u16::from(value)
                } else {
                    s.irq_counter & 0x00FF | u16::from(value) << 8
                };
                s.irq_low_next = !s.irq_low_next;
            }
            0xD000 => {
                s.irq_enabled = value & IRQ_ENABLE != 0;
                s.irq_low_next = false;
            }
            0xE000 => s.mirroring = value & 3,
            _ => {
                s.prg_bank = value & 0x0F;
                if let Err(e) = self.map_prg_rom(arena) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("Sunsoft-3 bank switch failed: {e}");
                }
            }
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        addr & 0x0800 != 0 && matches!(addr & 0xF000, 0x8000..=0xB000 | 0xE000)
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
        self.chr_bank(usize::from(addr >> 11) & 3) * 0x800 + usize::from(addr & 0x7FF)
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
        self.chr.view(std::array::from_fn(|w| self.chr_bank(w / 2) * 0x800 + (w & 1) * 0x400))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    pub fn mirroring(&self) -> Mirroring {
        match self.s.mirroring & 3 {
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
        let (counter, wrapped) = s.clocked(n);
        s.irq_counter = counter;
        if wrapped {
            s.irq_enabled = false;
            s.irq_pending = true;
        }
    }

    /// CPU cycle count after the cycle in which the counter wraps and asserts the IRQ (when
    /// the CPU sees it), if the counter runs.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        s.irq_enabled.then(|| s.irq_synced + u64::from(s.irq_counter) + 1)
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
        MapperSnapshot::Sunsoft3 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Sunsoft3 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.mirroring > 3 || state.prg_bank > 0x0F {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
