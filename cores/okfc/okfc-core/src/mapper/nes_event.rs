//! Mapper 105: NES-EVENT, the board of the Nintendo World Championships 1990 cartridges.
//!
//! An MMC1 (see [`super::mmc1`]) with two 128 KiB PRG-ROM chips, 8 KiB of PRG-RAM, 8 KiB of
//! CHR-RAM, and a 30-bit counter of CPU cycles whose IRQ, at a time set by four DIP switches,
//! ended the competition's play. The CHR-RAM is not banked: the board puts the MMC1's CHR
//! outputs to other uses, so that the $A000 register (CHR bank 0) holds:
//!
//! * bit 4: the timer. Clear, the counter runs; set, it is cleared and held at 0, which also
//!   acknowledges its IRQ.
//! * bit 3: the PRG-ROM chip. Clear, the first chip shows at $8000-$FFFF the 32 KiB bank that
//!   bits 1-2 select; set, the second chip shows the MMC1's banks, through PRG A14-A16 (PRG
//!   mode 3 fixes its last 16 KiB at $C000).
//! * bit 0: not connected (it would select a half of the CHR-RAM).
//!
//! The MMC1's PRG A14 reaches both chips: in the first chip it picks the 16 KiB half of the
//! 32 KiB bank in each window, so that PRG modes 2 and 3 can show either half at both $8000 and
//! $C000. The control register sets the mirroring and the PRG mode as usual, and $E000 the
//! banks of the second chip and, with bit 4, disables the PRG-RAM, as on the MMC1B. The $C000
//! register (CHR bank 1) has no use: the real MMC1 takes the outputs from it while PPU A12 is
//! high in its 4 KiB CHR mode, which would switch chips and the timer with the pattern fetches,
//! and the games keep the 8 KiB mode. Here they always come from $A000.
//!
//! # The lock
//!
//! At power-on and reset, the first 32 KiB of the first chip show (as if $A000 held 0), until
//! $A000 bit 4 goes from 0 to 1; the documentation says to write 0, then 1, which the game's
//! reset code does ($A000 = 0, $10, 0). The MMC1 itself does not see the reset button. Its
//! registers are undefined at power-on: here $A000 starts with bit 4 set, the counter held, so
//! that the first write of 1 after one of 0 unlocks.
//!
//! # Timer
//!
//! The counter is clocked by M2, every CPU cycle, while $A000 bit 4 is clear. The IRQ asserts
//! when it reaches $20000000 plus the closed DIP switches, D-A in bits 28-25, and stays
//! asserted until $A000 bit 4 is set. The competition closed only switch C: the counter has to
//! reach $28000000, which takes about 6 minutes 15 seconds; with all switches open it is 5
//! minutes, all closed 9 minutes 41. The CPU cannot read the counter; the game's IRQ handler,
//! in PRG-RAM, ends the play. What the counter does past the IRQ is not documented; nothing can
//! read it, and here it stops there.
//!
//! Like the other CPU-cycle counters, it is clocked lazily: the console brings it up to date
//! before register writes ([`NesEvent::run_cpu`]), the write's own cycle included, and
//! schedules an event for the cycle in which the IRQ asserts ([`NesEvent::irq_cycle`]).
//!
//! The game leaves its title screen only for Start on controller 2, which the competition's
//! staff held; controller 1 plays.
//!
//! References: <https://www.nesdev.org/wiki/NES-EVENT>, and the register notes it quotes.

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::mmc1::Mmc1State;
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $A000 bit 4: the counter is cleared and held, and its IRQ acknowledged.
pub const TIMER_RESET: u8 = 0x10;
/// $A000 bit 3: the second PRG-ROM chip, banked by the MMC1.
pub const SECOND_CHIP: u8 = 0x08;

/// The DIP switches D-C-B-A (bits 3-0, closed = 1) as the competition set them: C closed.
pub const DIP_SWITCHES: u8 = 0b0100;

/// The count at which the IRQ asserts.
pub const IRQ_COUNT: u32 = 0x2000_0000 | (DIP_SWITCHES as u32) << 25;

/// Registers, lock and counter: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NesEventState {
    /// The MMC1's registers; `chr[0]` is the $A000 register described in the module docs.
    pub mmc1: Mmc1State,
    /// $A000 bit 4 has gone from 0 to 1 since power-on or reset: PRG-ROM follows the
    /// registers.
    pub unlocked: bool,
    /// The counter after the clocks of all CPU cycles before `irq_synced`; it stops at
    /// [`IRQ_COUNT`].
    pub counter: u32,
    /// IRQ output, held until $A000 bit 4 is set.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl NesEventState {
    fn power_on() -> Self {
        let mut mmc1 = Mmc1State::power_on();
        mmc1.chr[0] = TIMER_RESET;
        Self { mmc1, unlocked: false, counter: 0, irq_pending: false, irq_synced: 0 }
    }

    /// Does the counter run (or would it, if it had not reached the IRQ)?
    fn timer_on(&self) -> bool {
        self.mmc1.chr[0] & TIMER_RESET == 0
    }

    /// The counter after `n` more clocks while it runs.
    fn clocked(&self, n: u64) -> u32 {
        let left = IRQ_COUNT - self.counter;
        if n >= u64::from(left) { IRQ_COUNT } else { self.counter + n as u32 }
    }
}

/// NES-EVENT board.
#[derive(Debug, Clone)]
pub struct NesEvent {
    prg_ram_len: usize,
    pub(super) chr: Chr,
    s: NesEventState,
}

impl NesEvent {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if h.submapper != 0 {
            return Err(MapperError::Invalid("mapper 105 has no submappers"));
        }
        if h.prg_rom_size != 0x40000 {
            return Err(MapperError::Invalid("NES-EVENT PRG-ROM must be 256 KiB (two 128 KiB chips)"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() != 0x2000 {
            return Err(MapperError::Invalid("NES-EVENT CHR memory must be 8 KiB"));
        }
        Ok(Self { prg_ram_len: prg_ram_len(cart)?, chr, s: NesEventState::power_on() })
    }

    pub fn number(&self) -> u16 {
        105
    }

    pub fn name(&self) -> &'static str {
        "NES-EVENT"
    }

    /// Registers, lock and counter.
    pub fn state(&self) -> &NesEventState {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = NesEventState::power_on();
    }

    /// The reset button: the board locks PRG-ROM again. The MMC1 and the counter do not see it.
    pub fn reset(&mut self) {
        self.s.unlocked = false;
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (16 KiB units, 0-7 in the first chip, 8-15 in the second) shown in window
    /// `slot` (0 = $8000, 1 = $C000).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let mmc1 = self.s.mmc1.prg_bank(slot);
        let a000 = if self.s.unlocked { self.s.mmc1.chr[0] } else { 0 };
        if a000 & SECOND_CHIP == 0 { usize::from(a000 & 0x06) | (mmc1 & 1) } else { 8 | (mmc1 & 7) }
    }

    /// Is PRG-RAM enabled ($E000 bit 4 clear)?
    pub fn prg_ram_enabled(&self) -> bool {
        self.s.mmc1.prg & 0x10 == 0
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.prg_ram_enabled() { Access::ReadWrite } else { Access::None };
        map_prg_ram_with(arena, self.prg_ram_len, access)?;
        for slot in 0..2 {
            let page = PRG_ROM_PAGE + slot * PAGES_PER_16K;
            arena.map(page, PAGES_PER_16K, Region::PrgRom, self.prg_bank(slot) * 0x4000, Access::Read)?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to disabled PRG-RAM. The console has clocked the counter up
    /// to and including this cycle ([`NesEvent::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let s = &mut self.s;
        let was_on = s.timer_on();
        if !s.mmc1.serial_write(addr, value, follows_write) {
            return;
        }
        if !s.timer_on() {
            s.counter = 0;
            s.irq_pending = false;
            if was_on {
                s.unlocked = true;
            }
        }
        if let Err(e) = self.apply_mappings(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("NES-EVENT bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the fifth serial write to the control register
    /// (the mirroring); the CHR-RAM is not banked.
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        (0x8000..0xA000).contains(&addr) && self.s.mmc1.loads_register(value)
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
        self.s.mmc1.mirroring()
    }

    // ------------------------------------------------------------------ timer

    pub fn irq_line(&self) -> bool {
        self.s.irq_pending
    }

    /// Clock the counter for every CPU cycle before `cycles`.
    #[inline]
    pub fn run_cpu(&mut self, cycles: u64) {
        let s = &mut self.s;
        let Some(n) = cycles.checked_sub(s.irq_synced).filter(|&n| n > 0) else { return };
        s.irq_synced = cycles;
        if !s.timer_on() || s.irq_pending {
            return;
        }
        s.counter = s.clocked(n);
        s.irq_pending = s.counter == IRQ_COUNT;
    }

    /// CPU cycle count after the cycle in which the counter reaches [`IRQ_COUNT`] and asserts
    /// the IRQ (when the CPU sees it), if the counter runs.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.timer_on() && !s.irq_pending).then(|| s.irq_synced + u64::from(IRQ_COUNT - s.counter))
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn counter_at(&self, cycles: u64) -> u32 {
        let s = &self.s;
        if !s.timer_on() {
            return s.counter;
        }
        s.clocked(cycles.saturating_sub(s.irq_synced))
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::NesEvent { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::NesEvent { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.mmc1.shift_count > 4 || state.counter > IRQ_COUNT || state.irq_pending != (state.counter == IRQ_COUNT)
        {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
