//! Mapper 73: Konami VRC3 (Salamander).
//!
//! * $6000-$7FFF: 8 KiB of PRG-RAM, if the header gives any (the board has no enable).
//! * $8000-$BFFF: a switchable 16 KiB PRG-ROM bank; $C000-$FFFF shows the last one.
//! * Pattern tables: 8 KiB of CHR-RAM, not banked. The mirroring is soldered (header).
//!
//! Registers, decoded by A12-A15:
//!
//! * $8000, $9000, $A000, $B000: bits 0-3, 4-7, 8-11 and 12-15 of the IRQ latch (bits 0-3).
//! * $C000: IRQ control: bit 0 (A) the enable that an acknowledgement restores, bit 1 (E)
//!   counting, bit 2 (M) the 8-bit mode. A write acknowledges the IRQ; with E set it also
//!   reloads the whole counter from the latch, in either mode.
//! * $D000: acknowledges the IRQ and copies A into E, which leaves the counter alone.
//! * $E000 decodes nothing.
//! * $F000: the PRG-ROM bank at $8000 (bits 0-2, 128 KiB).
//!
//! # IRQ counter
//!
//! While E is set, every CPU cycle (M2) increments the 16-bit counter. A clock that finds it
//! at $FFFF reloads it from the latch instead and asserts the IRQ, which stays asserted until
//! $C000 or $D000 is written. A latch of L thus gives an IRQ every $10000 - L cycles. In 8-bit
//! mode only the low byte counts and wraps: a clock that finds it at $FF reloads it from the
//! low byte of the latch, and the high byte keeps whatever it held.
//!
//! Like the other CPU-cycle counters, it is clocked lazily: the console brings it up to date
//! before register writes ([`Vrc3::run_cpu`]) and schedules an event for the cycle in which
//! the IRQ asserts ([`Vrc3::irq_cycle`]).
//!
//! Reference: <https://www.nesdev.org/wiki/VRC3>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $C000 bit 0 (A): E after an acknowledgement.
pub const IRQ_ENABLE_AFTER_ACK: u8 = 0x01;
/// $C000 bit 1 (E): the counter runs and can raise the IRQ.
pub const IRQ_ENABLE: u8 = 0x02;
/// $C000 bit 2 (M): only the low byte of the counter counts.
pub const IRQ_8BIT: u8 = 0x04;
/// Bits of the PRG bank number.
const PRG_BANK_BITS: u8 = 0x07;

/// Registers and IRQ counter: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc3State {
    /// $F000: the 16 KiB PRG-ROM bank at $8000 (bits 0-2).
    pub prg_bank: u8,
    /// $8000-$BFFF: the reload value.
    pub irq_latch: u16,
    /// $C000: bit 0 A, bit 1 E, bit 2 M.
    pub irq_control: u8,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    /// IRQ output, held until $C000 or $D000 is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl Vrc3State {
    fn power_on() -> Self {
        // The power-on contents are undefined; Salamander sets what it uses.
        Self { prg_bank: 0, irq_latch: 0, irq_control: 0, irq_counter: 0, irq_pending: false, irq_synced: 0 }
    }

    /// The bits of the counter that count: all 16, or the low byte in 8-bit mode.
    fn counting_bits(&self) -> u16 {
        if self.irq_control & IRQ_8BIT != 0 { 0x00FF } else { 0xFFFF }
    }

    /// The counter after `n` more clocks, and whether one of them wrapped it.
    fn clocked(&self, n: u64) -> (u16, bool) {
        let bits = self.counting_bits();
        let range = u64::from(bits) + 1;
        let count = u64::from(self.irq_counter & bits);
        let reload = u64::from(self.irq_latch & bits);
        // The clock that finds the counter at its top value is the (range - count)th.
        let to_wrap = range - count;
        let (low, wrapped) = match n.checked_sub(to_wrap) {
            None => (count + n, false),
            // From the reload, the counter wraps every range - reload clocks.
            Some(after) => (reload + after % (range - reload), true),
        };
        (self.irq_counter & !bits | low as u16, wrapped)
    }
}

/// Konami VRC3 board.
#[derive(Debug, Clone)]
pub struct Vrc3 {
    /// Number of 16 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    mirroring: Mirroring,
    s: Vrc3State,
}

impl Vrc3 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x20000).contains(&len)) {
            return Err(MapperError::Invalid("VRC3 PRG-ROM must be a power of two from 16 to 128 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() != 0x2000 {
            return Err(MapperError::Invalid("VRC3 CHR memory must be 8 KiB"));
        }
        Ok(Self {
            prg_banks: len / 0x4000,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            mirroring: h.mirroring,
            s: Vrc3State::power_on(),
        })
    }

    pub fn number(&self) -> u16 {
        73
    }

    pub fn name(&self) -> &'static str {
        "Konami VRC3"
    }

    /// Registers and IRQ counter.
    pub fn state(&self) -> &Vrc3State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Vrc3State::power_on();
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (16 KiB units) shown at $8000 or $C000 (`slot` 0 or 1).
    pub fn prg_bank(&self, slot: usize) -> usize {
        match slot {
            0 => usize::from(self.s.prg_bank) & (self.prg_banks - 1),
            _ => self.prg_banks - 1,
        }
    }

    fn map_prg_rom(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_16K;
        arena.map(page, PAGES_PER_16K, Region::PrgRom, self.prg_bank(slot) * 0x4000, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, self.prg_ram_len)?;
        self.map_prg_rom(arena, 0)?;
        self.map_prg_rom(arena, 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF without RAM. The console has clocked the IRQ
    /// counter up to this cycle ([`Vrc3::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        match addr & 0xF000 {
            0x8000..=0xB000 => {
                let shift = (addr >> 10) & 0x0C;
                s.irq_latch = s.irq_latch & !(0x000F << shift) | u16::from(value & 0x0F) << shift;
            }
            0xC000 => {
                s.irq_control = value & (IRQ_8BIT | IRQ_ENABLE | IRQ_ENABLE_AFTER_ACK);
                s.irq_pending = false;
                if value & IRQ_ENABLE != 0 {
                    s.irq_counter = s.irq_latch;
                }
            }
            0xD000 => {
                s.irq_pending = false;
                let enable = (s.irq_control & IRQ_ENABLE_AFTER_ACK) << 1;
                s.irq_control = s.irq_control & !IRQ_ENABLE | enable;
            }
            0xF000 => {
                s.prg_bank = value & PRG_BANK_BITS;
                if let Err(e) = self.map_prg_rom(arena, 0) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("VRC3 bank switch failed: {e}");
                }
            }
            // $E000, and $6000-$7FFF without RAM.
            _ => {}
        }
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    // ------------------------------------------------------------------ PPU side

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
        self.mirroring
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
        if s.irq_control & IRQ_ENABLE == 0 {
            return;
        }
        let (counter, wrapped) = s.clocked(n);
        s.irq_counter = counter;
        s.irq_pending |= wrapped;
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if it
    /// is not asserted already and the counter runs.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.irq_control & IRQ_ENABLE != 0 && !s.irq_pending).then(|| {
            let bits = s.counting_bits();
            s.irq_synced + u64::from(bits) + 1 - u64::from(s.irq_counter & bits)
        })
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if s.irq_control & IRQ_ENABLE == 0 {
            return s.irq_counter;
        }
        s.clocked(cycles.saturating_sub(s.irq_synced)).0
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Vrc3 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Vrc3 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent =
            state.prg_bank <= PRG_BANK_BITS && state.irq_control & !(IRQ_8BIT | IRQ_ENABLE | IRQ_ENABLE_AFTER_ACK) == 0;
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
