//! Mapper 69: Sunsoft FME-7, and the Sunsoft 5A and 5B, which share its registers.
//!
//! The registers are reached in two steps: a write to $8000-$9FFF selects a command (bits
//! 0-3), and a write to $A000-$BFFF runs it with the value written:
//!
//! * $0-$7: the 1 KiB CHR bank at PPU $0000, $0400, ..., $1C00 (8 bits, 256 KiB). They bank
//!   CHR-RAM too.
//! * $8: what $6000-$7FFF shows: bits 0-5 an 8 KiB PRG-ROM bank; with bit 6 set, PRG-RAM
//!   instead, which bit 7 enables. Selected but disabled RAM is open bus, and so is RAM that
//!   the board does not have.
//! * $9, $A, $B: the 8 KiB PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5). $E000 shows the
//!   last bank.
//! * $C: the mirroring: vertical, horizontal, single-screen low and high (bits 0-1).
//! * $D: IRQ control: bit 7 runs the counter, bit 0 lets it raise the IRQ. Every write
//!   acknowledges the IRQ.
//! * $E, $F: the low and high byte of the IRQ counter, written directly (there is no reload
//!   value).
//!
//! The 5B adds audio channels at $C000-$FFFF ([`Sunsoft5bAudio`]), where the FME-7 and the 5A
//! decode nothing.
//!
//! The FME-7 has six PRG bank bits (512 KiB); the 5A and 5B have five (256 KiB), whose
//! images are too small for bit 5 to matter, so the bank numbers keep as many bits as the
//! image needs. The header cannot tell the chips apart: NES 2.0 defines no submappers here.
//! So every image gets the 5B's audio, which games for the other chips do not write to: Batman
//! and Honoo no Toukyuuji - Dodge Danpei 2 write nothing to $C000-$FFFF as they play.
//!
//! The FME-7 also puts the bank number on the PRG address lines during PRG-RAM accesses,
//! which a board could use to bank more than 8 KiB of RAM. Sunsoft's boards have at most 8
//! KiB, so larger RAM is rejected.
//!
//! # IRQ counter
//!
//! While bit 7 of $D is set, every CPU cycle (M2) decrements the 16-bit counter. A decrement
//! from 0 to $FFFF asserts the IRQ if bit 0 is set, and the counter counts on from $FFFF
//! (nothing reloads it; games write it again or stop it in their handler). The IRQ stays
//! asserted until $D is written. A counter of N thus raises the IRQ in the (N+1)th cycle after
//! counting starts, which is why the wiki tells games to write the cycles they want minus
//! one.
//!
//! As on the Bandai FCG, the console clocks the counter lazily: it brings it up to date
//! before register writes ([`Fme7::run_cpu`]) and schedules an event for the cycle in which
//! the IRQ asserts ([`Fme7::irq_cycle`]).
//!
//! Reference: <https://www.nesdev.org/wiki/Sunsoft_FME-7>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_RAM_PAGE, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::apu::sunsoft5b::Sunsoft5bAudio;
use crate::apu::{Apu, ExpansionAudio};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// Command 8 bit 6: $6000-$7FFF shows PRG-RAM.
pub const LOW_RAM: u8 = 0x40;
/// Command 8 bit 7: the PRG-RAM is enabled.
pub const LOW_RAM_ENABLE: u8 = 0x80;
/// Command $D bit 0: a wrap of the counter raises the IRQ.
pub const IRQ_ENABLE: u8 = 0x01;
/// Command $D bit 7: the counter runs.
pub const IRQ_COUNT: u8 = 0x80;
/// Bits of a PRG bank number.
const PRG_BANK_BITS: u8 = 0x3F;

/// What $6000-$7FFF shows (command 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowWindow {
    /// An 8 KiB PRG-ROM bank.
    Rom(usize),
    /// PRG-RAM, if the board has any (otherwise open bus).
    Ram,
    /// PRG-RAM selected but disabled: open bus.
    Disabled,
}

/// Registers, IRQ counter and audio channels: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fme7State {
    /// $8000: the command that writes to $A000-$BFFF run (0-15).
    pub command: u8,
    /// Commands $0-$7: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// Command $8: $6000-$7FFF (bits 0-5 the ROM bank, bit 6 RAM, bit 7 RAM enabled).
    pub prg_low: u8,
    /// Commands $9-$B: 8 KiB PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5).
    pub prg_banks: [u8; 3],
    /// Command $C (0-3).
    pub mirroring: u8,
    /// Command $D: bit 7 runs the counter, bit 0 enables the IRQ.
    pub irq_control: u8,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    /// IRQ output, held until $D is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
    /// The 5B's audio channels.
    pub audio: Sunsoft5bAudio,
}

impl Fme7State {
    fn power_on(mirroring: u8) -> Self {
        Self {
            command: 0,
            // The power-on contents are undefined; games set every bank before using it.
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            prg_low: 0,
            prg_banks: [0, 1, 2],
            mirroring,
            irq_control: 0,
            irq_counter: 0,
            irq_pending: false,
            irq_synced: 0,
            audio: Sunsoft5bAudio::new(),
        }
    }
}

/// Sunsoft FME-7, 5A or 5B board.
#[derive(Debug, Clone)]
pub struct Fme7 {
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    pub(super) chr: Chr,
    prg_ram_len: usize,
    /// Mirroring register at power-on (from the header).
    initial_mirroring: u8,
    s: Fme7State,
}

impl Fme7 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("FME-7 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("FME-7 CHR memory must be from 1 to 256 KiB"));
        }
        let initial_mirroring = u8::from(h.mirroring == Mirroring::Horizontal);
        Ok(Self {
            prg_banks: len / 0x2000,
            chr,
            prg_ram_len: prg_ram_len(cart)?,
            initial_mirroring,
            s: Fme7State::power_on(initial_mirroring),
        })
    }

    pub fn number(&self) -> u16 {
        69
    }

    pub fn name(&self) -> &'static str {
        "Sunsoft FME-7/5A/5B"
    }

    /// Registers, IRQ counter and audio channels.
    pub fn state(&self) -> &Fme7State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Fme7State::power_on(self.initial_mirroring);
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        match slot {
            0..=2 => self.rom_bank(self.s.prg_banks[slot]),
            _ => self.prg_banks - 1,
        }
    }

    fn rom_bank(&self, register: u8) -> usize {
        usize::from(register & PRG_BANK_BITS) & (self.prg_banks - 1)
    }

    /// What $6000-$7FFF shows.
    pub fn low_window(&self) -> LowWindow {
        let r = self.s.prg_low;
        if r & LOW_RAM == 0 {
            LowWindow::Rom(self.rom_bank(r))
        } else if r & LOW_RAM_ENABLE != 0 {
            LowWindow::Ram
        } else {
            LowWindow::Disabled
        }
    }

    fn map_low(&self, arena: &mut Arena) -> io::Result<()> {
        match self.low_window() {
            LowWindow::Rom(bank) => arena.map(PRG_RAM_PAGE, PAGES_PER_8K, Region::PrgRom, bank * 0x2000, Access::Read),
            LowWindow::Ram => map_prg_ram_with(arena, self.prg_ram_len, Access::ReadWrite),
            // Still mapped, so that debugger peeks see the contents.
            LowWindow::Disabled => map_prg_ram_with(arena, self.prg_ram_len, Access::None),
        }
    }

    fn map_prg_rom(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_low(arena)?;
        (0..4).try_for_each(|slot| self.map_prg_rom(arena, slot))
    }

    /// 1 KiB CHR bank shown in window `w` (0-7) of the pattern tables.
    #[inline]
    pub fn chr_bank(&self, w: usize) -> usize {
        usize::from(self.s.chr_banks[w]) & (self.chr.len() / 0x400 - 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF that ROM or disabled RAM rejected. The console
    /// has clocked the IRQ counter up to this cycle ([`Fme7::run_cpu`]), and has passed the
    /// audio its registers ([`ExpansionAudio`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        match addr {
            0x8000..=0x9FFF => self.s.command = value & 0x0F,
            0xA000..=0xBFFF => self.run_command(arena, value),
            // $6000-$7FFF, and the 5B's audio registers at $C000-$FFFF.
            _ => {}
        }
    }

    fn run_command(&mut self, arena: &mut Arena, value: u8) {
        let s = &mut self.s;
        let result = match s.command {
            c @ 0..=7 => {
                s.chr_banks[usize::from(c)] = value;
                Ok(())
            }
            8 => {
                s.prg_low = value;
                self.map_low(arena)
            }
            c @ 9..=0xB => {
                let slot = usize::from(c - 9);
                s.prg_banks[slot] = value & PRG_BANK_BITS;
                self.map_prg_rom(arena, slot)
            }
            0xC => {
                s.mirroring = value & 3;
                Ok(())
            }
            0xD => {
                s.irq_control = value & (IRQ_COUNT | IRQ_ENABLE);
                s.irq_pending = false;
                Ok(())
            }
            0xE => {
                s.irq_counter = s.irq_counter & 0xFF00 | u16::from(value);
                Ok(())
            }
            _ => {
                s.irq_counter = s.irq_counter & 0x00FF | u16::from(value) << 8;
                Ok(())
            }
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("FME-7 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring, which the
    /// command selected by the last $8000 write decides.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        (0xA000..0xC000).contains(&addr) && matches!(self.s.command, 0..=7 | 0xC)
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
        if s.irq_control & IRQ_COUNT == 0 {
            return;
        }
        // The clocks see the counter at C, C-1, ... (wrapping); one of n sees 0 if n > C.
        if n > u64::from(s.irq_counter) && s.irq_control & IRQ_ENABLE != 0 {
            s.irq_pending = true;
        }
        s.irq_counter = s.irq_counter.wrapping_sub(n as u16);
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if it
    /// is not asserted already and the counter runs with the IRQ enabled.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        let armed = s.irq_control & (IRQ_COUNT | IRQ_ENABLE) == IRQ_COUNT | IRQ_ENABLE;
        (armed && !s.irq_pending).then(|| s.irq_synced + u64::from(s.irq_counter) + 1)
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if s.irq_control & IRQ_COUNT == 0 {
            return s.irq_counter;
        }
        s.irq_counter.wrapping_sub(cycles.saturating_sub(s.irq_synced) as u16)
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Fme7 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Fme7 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent = state.audio.is_consistent()
            && state.command <= 0x0F
            && state.mirroring <= 3
            && state.irq_control & !(IRQ_COUNT | IRQ_ENABLE) == 0
            && state.prg_banks.iter().all(|&b| b <= PRG_BANK_BITS);
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.s.audio.resync();
        Ok(())
    }
}

/// The 5B's audio part.
impl ExpansionAudio for Fme7 {
    fn decodes(&self, addr: u16, write: bool) -> bool {
        write && addr >= 0xC000
    }

    fn run_until(&mut self, target: u64, apu: &mut Apu) {
        self.s.audio.run_until(target, apu);
    }

    fn read(&mut self, _addr: u16) -> Option<u8> {
        None
    }

    fn peek(&self, _addr: u16) -> Option<u8> {
        None
    }

    fn write(&mut self, addr: u16, value: u8, apu: &mut Apu) {
        self.s.audio.write(addr, value, apu);
    }
}
