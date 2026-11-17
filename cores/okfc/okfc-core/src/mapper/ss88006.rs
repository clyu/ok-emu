//! Mapper 18: Jaleco SS88006 (Magic John, Pizza Pop!, Plasma Ball, Goal!!, Jajamaru Gekimaden
//! and some ten other games).
//!
//! * $6000-$7FFF: 8 KiB of PRG-RAM, if the header gives any, enabled and write-protected by
//!   $9002.
//! * $8000-$FFFF: four 8 KiB PRG-ROM windows; the first three are switched, $E000 shows the
//!   last bank.
//! * Pattern tables: eight 1 KiB CHR banks.
//!
//! The chip sees only A12-A14, A1-A0 and D3-D0 of the CPU bus: registers are decoded with
//! the mask $F003 in $8000-$FFFF, and each takes four bits. A bank number takes two
//! registers, its low four bits at the even address of a pair and its high bits at the odd
//! one:
//!
//! * $8000/$8001, $8002/$8003, $9000/$9001: the 8 KiB PRG-ROM banks at $8000, $A000 and
//!   $C000 (6 bits: the odd register gives bits 4-5 from its bits 0-1, up to 512 KiB).
//! * $9002: bit 0 enables the PRG-RAM; disabled, it reads as open bus and ignores writes. Bit
//!   1 lets it take writes (the opposite of the MMC3's protect bit).
//! * $A000/$A001, $A002/$A003, $B000/$B001, ..., $D002/$D003: the 1 KiB CHR banks at PPU
//!   $0000, $0400, ..., $1C00 (8 bits: up to 256 KiB).
//! * $E000-$E003: the IRQ reload value, four bits each, from the lowest ($E000) to the highest
//!   ($E003).
//! * $F000: copies the reload value into the counter (all 16 bits, whatever its width), and
//!   acknowledges the IRQ.
//! * $F001: bit 0 lets the counter count, bits 1-3 its width (see below). A write
//!   acknowledges the IRQ.
//! * $F002: the mirroring, bits 0-1: horizontal, vertical, one screen CIRAM page 0, page 1.
//! * $F003: the µPD7755C/µPD7756C ADPCM speech chip that some boards carry, whose samples are
//!   in the chip, not in the image: writes are ignored. Goal!! resets the chip at power-on,
//!   which needs nothing either.
//!
//! $9003 decodes nothing.
//!
//! The NESdev wiki gives no power-on state. Here the PRG banks are 0-2, the CHR banks 0-7,
//! the mirroring the header's, the PRG-RAM disabled and the counter stopped at 0 with the
//! reload value 0 and a 16-bit width. The games set the banks they use from the fixed bank
//! before they jump into them; Jajamaru Gekimaden, whose battery-backed RAM keeps its saves,
//! enables it at reset ($9002 = 3).
//!
//! # IRQ counter
//!
//! While bit 0 of $F001 is set, every CPU cycle (M2) decrements the counter. Its width is 4
//! bits if bit 3 of $F001 is set, else 8 if bit 2 is, else 12 if bit 1 is, else 16: the
//! borrow out of that many low bits does not reach the bits above, which keep their value,
//! and asserts the IRQ instead. The count goes on (0 decrements to all ones in the low bits),
//! so a counter whose low bits hold N raises the IRQ in the (N+1)th cycle after counting
//! starts, and again every 2^width cycles after that. The IRQ stays asserted until $F000 or
//! $F001 is written. The wiki's description of the counter and the example in its older notes
//! ($1232 in the 4-bit width counts $1231, $1230, $123F and raises the IRQ there) both put
//! the IRQ at the borrow, one cycle after the low bits reach 0. Magic John, Pizza Pop!, Plasma
//! Ball, Goal!! and Jajamaru Gekimaden use only the 16-bit width, and write $F000 after the
//! reload value to start a count.
//!
//! Like the other CPU-cycle counters, it is clocked lazily: the console brings it up to date
//! before register writes ([`Ss88006::run_cpu`]) and schedules an event for the cycle in which
//! the IRQ asserts ([`Ss88006::irq_cycle`]).
//!
//! Reference: <https://www.nesdev.org/wiki/INES_Mapper_018>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $9002 bit 0: the PRG-RAM answers.
pub const RAM_ENABLE: u8 = 0x01;
/// $9002 bit 1: the PRG-RAM takes writes (if enabled).
pub const RAM_WRITE: u8 = 0x02;
/// $F001 bit 0: the counter counts.
pub const IRQ_ENABLE: u8 = 0x01;
/// $F001 bit 1: a 12-bit counter (unless bit 2 or 3 is set).
pub const IRQ_12_BITS: u8 = 0x02;
/// $F001 bit 2: an 8-bit counter (unless bit 3 is set).
pub const IRQ_8_BITS: u8 = 0x04;
/// $F001 bit 3: a 4-bit counter.
pub const IRQ_4_BITS: u8 = 0x08;

/// Registers and IRQ counter: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ss88006State {
    /// $8000/$8001, $8002/$8003, $9000/$9001: the 8 KiB PRG-ROM banks at $8000, $A000 and
    /// $C000 (6 bits).
    pub prg_banks: [u8; 3],
    /// $9002 bits 0-1 ([`RAM_ENABLE`], [`RAM_WRITE`]).
    pub prg_ram: u8,
    /// $A000-$D003 in pairs: the 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// $F002 bits 0-1: horizontal, vertical, one screen page 0, one screen page 1.
    pub mirroring: u8,
    /// $E000-$E003: what $F000 copies into the counter.
    pub irq_reload: u16,
    /// $F001 bits 0-3 ([`IRQ_ENABLE`] and the width).
    pub irq_control: u8,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    /// IRQ output, held until $F000 or $F001 is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl Ss88006State {
    fn power_on(mirroring: u8) -> Self {
        Self {
            prg_banks: [0, 1, 2],
            prg_ram: 0,
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            mirroring,
            irq_reload: 0,
            irq_control: 0,
            irq_counter: 0,
            irq_pending: false,
            irq_synced: 0,
        }
    }

    fn irq_enabled(&self) -> bool {
        self.irq_control & IRQ_ENABLE != 0
    }

    /// The bits of the counter that count, as $F001 sets its width.
    pub fn irq_mask(&self) -> u16 {
        let c = self.irq_control;
        if c & IRQ_4_BITS != 0 {
            0x000F
        } else if c & IRQ_8_BITS != 0 {
            0x00FF
        } else if c & IRQ_12_BITS != 0 {
            0x0FFF
        } else {
            0xFFFF
        }
    }

    /// The counter after `n` more clocks while enabled, and whether one of them borrowed out
    /// of the counting bits.
    fn clocked(&self, n: u64) -> (u16, bool) {
        let mask = self.irq_mask();
        let low = self.irq_counter & mask;
        // Wrapping in u64 and masking gives the low bits modulo 2^width.
        let counted = (u64::from(low).wrapping_sub(n) & u64::from(mask)) as u16;
        (self.irq_counter & !mask | counted, n > u64::from(low))
    }
}

/// Jaleco SS88006 board.
#[derive(Debug, Clone)]
pub struct Ss88006 {
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    /// Mirroring register at power-on (from the header).
    initial_mirroring: u8,
    s: Ss88006State,
}

impl Ss88006 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("SS88006 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("SS88006 CHR memory must be from 1 to 256 KiB"));
        }
        let initial_mirroring = match h.mirroring {
            Mirroring::Vertical => 1,
            _ => 0,
        };
        Ok(Self {
            prg_banks: len / 0x2000,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            initial_mirroring,
            s: Ss88006State::power_on(initial_mirroring),
        })
    }

    pub fn number(&self) -> u16 {
        18
    }

    pub fn name(&self) -> &'static str {
        "Jaleco SS88006"
    }

    /// Registers and IRQ counter.
    pub fn state(&self) -> &Ss88006State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Ss88006State::power_on(self.initial_mirroring);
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

    fn map_prg_rom(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    /// How the CPU reaches the PRG-RAM, as $9002 says.
    pub fn prg_ram_access(&self) -> Access {
        match self.s.prg_ram & (RAM_ENABLE | RAM_WRITE) {
            0x03 => Access::ReadWrite,
            RAM_ENABLE => Access::Read,
            _ => Access::None,
        }
    }

    /// Size of the PRG-RAM at $6000-$7FFF in bytes.
    pub fn prg_ram_size(&self) -> usize {
        self.prg_ram_len
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram_with(arena, self.prg_ram_len, self.prg_ram_access())
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_prg_ram(arena)?;
        (0..4).try_for_each(|slot| self.map_prg_rom(arena, slot))
    }

    /// 1 KiB CHR bank shown in window `w` (0-7) of the pattern tables.
    #[inline]
    pub fn chr_bank(&self, w: usize) -> usize {
        usize::from(self.s.chr_banks[w]) & (self.chr.len() / 0x400 - 1)
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF that the RAM did not take. The console has
    /// clocked the IRQ counter up to this cycle ([`Ss88006::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            return;
        }
        let s = &mut self.s;
        let nibble = value & 0x0F;
        // The odd register of a pair holds the high bits of a bank number.
        let high = addr & 1 != 0;
        // Which pair of its 4 KiB the register belongs to (0: $x000/$x001, 1: $x002/$x003).
        let pair = usize::from(addr >> 1 & 1);
        let result = match addr & 0xF003 {
            0x8000..=0x8003 | 0x9000 | 0x9001 => {
                let slot = usize::from(addr >> 11 & 2) + pair;
                let bank = &mut s.prg_banks[slot];
                *bank = if high { *bank & 0x0F | (nibble & 0x03) << 4 } else { *bank & 0x30 | nibble };
                self.map_prg_rom(arena, slot)
            }
            0x9002 => {
                s.prg_ram = value & (RAM_ENABLE | RAM_WRITE);
                self.map_prg_ram(arena)
            }
            0xA000..=0xD003 => {
                let w = usize::from((addr >> 12) - 0xA) * 2 + pair;
                let bank = &mut s.chr_banks[w];
                *bank = if high { *bank & 0x0F | nibble << 4 } else { *bank & 0xF0 | nibble };
                Ok(())
            }
            0xE000..=0xE003 => {
                let shift = (addr & 3) * 4;
                s.irq_reload = s.irq_reload & !(0x000F << shift) | u16::from(nibble) << shift;
                Ok(())
            }
            0xF000 => {
                s.irq_counter = s.irq_reload;
                s.irq_pending = false;
                Ok(())
            }
            0xF001 => {
                s.irq_control = nibble;
                s.irq_pending = false;
                Ok(())
            }
            0xF002 => {
                s.mirroring = value & 3;
                Ok(())
            }
            // $9003, and $F003 (the ADPCM speech chip).
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("SS88006 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        (0xA000..0xE000).contains(&addr) || addr & 0xF003 == 0xF002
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
        match self.s.mirroring & 3 {
            0 => Mirroring::Horizontal,
            1 => Mirroring::Vertical,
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
        if !s.irq_enabled() {
            return;
        }
        let (counter, borrowed) = s.clocked(n);
        s.irq_counter = counter;
        s.irq_pending |= borrowed;
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if
    /// the counter counts and the IRQ is not asserted already.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.irq_enabled() && !s.irq_pending).then(|| s.irq_synced + u64::from(s.irq_counter & s.irq_mask()) + 1)
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if !s.irq_enabled() {
            return s.irq_counter;
        }
        s.clocked(cycles.saturating_sub(s.irq_synced)).0
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Ss88006 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Ss88006 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent = state.prg_banks.iter().all(|&b| b < 0x40)
            && state.prg_ram & !(RAM_ENABLE | RAM_WRITE) == 0
            && state.mirroring < 4
            && state.irq_control < 0x10;
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
