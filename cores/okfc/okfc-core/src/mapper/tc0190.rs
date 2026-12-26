//! Mappers 33 and 48: Taito TC0190 (Akira; the TC0350 of Don Doko Don, which the game uses as
//! one) and TC0690 (Bubble Bobble 2, Don Doko Don 2), which adds a scanline IRQ.
//!
//! * $8000-$9FFF and $A000-$BFFF: switchable 8 KiB PRG-ROM banks.
//! * $C000-$FFFF: fixed to the last two 8 KiB banks.
//! * Pattern tables: two switchable 2 KiB CHR banks at $0000 and $0800, and four 1 KiB banks
//!   at $1000-$1C00.
//! * Mirroring switched between horizontal and vertical.
//!
//! The TC0190 sees CPU A13, A14, A1 and A0, so its eight registers repeat every four bytes in
//! $8000-$9FFF and $A000-$BFFF; writes to $C000-$FFFF reach none:
//!
//! * $8000 `.MPP PPPP`: PRG bank at $8000; M = mirroring (0 = vertical, 1 = horizontal).
//! * $8001 `..PP PPPP`: PRG bank at $A000.
//! * $8002, $8003: 2 KiB CHR banks at PPU $0000 and $0800, in 2 KiB units: all eight bits
//!   count (no low bit is dropped), so they reach 512 KiB of CHR.
//! * $A000-$A003: 1 KiB CHR banks at PPU $1000, $1400, $1800 and $1C00, which reach the first
//!   256 KiB.
//!
//! The TC0690 has the same banking registers, but moves the mirroring bit to $E000 (bit 6,
//! the same values; $8000 bit 6 does nothing) and adds the IRQ registers, repeating every four
//! bytes in each 8 KiB area:
//!
//! * $C000: IRQ latch, written inverted: writing N gives an MMC3's latch $FF - N.
//! * $C001: reload the counter from the latch at its next clock (the MMC3's $C001).
//! * $C002: enable the IRQ (the MMC3's $E001).
//! * $C003: disable and acknowledge the IRQ (the MMC3's $E000).
//!
//! The counter works like a Sharp MMC3's (see [`super::mmc3`]): clocked by rises of PPU A12
//! after a long enough low period, reloaded when 0, and raising the IRQ when it is 0 after a
//! clock. But the IRQ asserts about 4 CPU cycles after an MMC3's would ([`IRQ_DELAY_DOTS`]).
//! Bubble Bobble 2 shows it: in stages with scroll splits, its IRQ handler writes the
//! horizontal scroll a fixed number of cycles after the IRQ. With the delay, the write lands
//! after dot 257 of the line, where the PPU copies the horizontal scroll, in every frame;
//! without it, before that dot in about half of the frames, so that each split would jump
//! between two lines.
//!
//! Some boards add a PAL16R4 to a TC0190 to move its mirroring bit to $E000; they are mapper
//! 48 without an IRQ, which the TC0690 covers.
//!
//! Six PRG bank bits make up to 512 KiB of PRG-ROM; smaller images keep as many bank bits as
//! they need. The boards have no PRG-RAM. (The NESdev wiki, "INES Mapper 033" and "INES Mapper
//! 048", and the chips' pinouts there.)

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram, prg_ram_len};
use super::mmc3::MIN_LOW_DOTS;
use super::{A12Forecast, ChrView, IrqForecast, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};
use crate::ppu::A12Line;

const PRG_BANK: usize = 0x2000;
/// Bits of the PRG bank registers.
const PRG_BITS: u8 = 0x3F;
/// Bit of $8000 (TC0190) or $E000 (TC0690) that selects horizontal mirroring.
pub const HORIZONTAL_BIT: u8 = 0x40;
/// PPU dots from the end of the dot of the A12 rise that raises the TC0690's IRQ to the
/// end of the dot in which it asserts: 4 CPU cycles on NTSC, the only console the games were
/// sold for.
pub const IRQ_DELAY_DOTS: u64 = 12;

/// Banking registers and mirroring: everything a save state needs besides CHR-RAM, and on the
/// TC0690 besides its IRQ ([`Tc0690Irq`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tc0190State {
    /// PRG banks at $8000 and $A000 ($8000 and $8001, bits 0-5).
    pub prg_banks: [u8; 2],
    /// CHR banks: 2 KiB ones at $0000 and $0800 ($8002, $8003), then 1 KiB ones at $1000-$1C00
    /// ($A000-$A003).
    pub chr_banks: [u8; 6],
    /// $8000 bit 6 (TC0190) or $E000 bit 6 (TC0690).
    pub horizontal: bool,
}

impl Tc0190State {
    /// The power-on contents are undefined; these give PRG banks 0 and 1 at $8000 and $A000 and
    /// a linear CHR layout. The games' reset code runs from the fixed banks and selects all
    /// banks itself.
    fn power_on() -> Self {
        Self { prg_banks: [0, 1], chr_banks: [0, 1, 4, 5, 6, 7], horizontal: false }
    }
}

/// The TC0690's IRQ counter and A12 filter; disabled at power-on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tc0690Irq {
    /// The latch as an MMC3 would hold it (the value written to $C000, inverted).
    pub latch: u8,
    pub counter: u8,
    /// Set by a $C001 write: the next clock reloads the counter from the latch.
    pub reload: bool,
    pub enabled: bool,
    /// IRQ output, held until $C003 is written.
    pub pending: bool,
    /// A clock raised the IRQ, which asserts once the PPU has finished this dot (counted from
    /// power-on, so an earlier dot has passed).
    pub due: Option<u64>,
    /// A12 level last reported by the PPU, and the PPU dot at which it last went low.
    pub a12_high: bool,
    pub a12_fall: u64,
}

/// Taito TC0190 or TC0690 board.
#[derive(Debug, Clone)]
pub struct Tc0190 {
    /// Mapper 48: a TC0690.
    tc0690: bool,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    prg_ram_len: usize,
    pub(super) chr: Chr,
    s: Tc0190State,
    /// Stays disabled on the TC0190.
    irq: Tc0690Irq,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl Tc0190 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let tc0690 = cart.header.mapper == 48;
        let len = cart.header.prg_rom_size;
        if !(len.is_power_of_two() && (2 * PRG_BANK..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid(if tc0690 {
                "mapper 48 PRG-ROM must be a power of two from 16 to 512 KiB"
            } else {
                "mapper 33 PRG-ROM must be a power of two from 16 to 512 KiB"
            }));
        }
        let chr = Chr::new(cart)?;
        if chr.len() > 0x80000 {
            return Err(MapperError::Invalid(if tc0690 {
                "mapper 48 CHR must be at most 512 KiB"
            } else {
                "mapper 33 CHR must be at most 512 KiB"
            }));
        }
        let mut m = Self {
            tc0690,
            prg_banks: len / PRG_BANK,
            prg_ram_len: prg_ram_len(cart)?,
            chr,
            s: Tc0190State::power_on(),
            irq: Tc0690Irq::default(),
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.tc0690 { 48 } else { 33 }
    }

    pub fn name(&self) -> &'static str {
        if self.tc0690 { "Taito TC0690" } else { "Taito TC0190" }
    }

    /// Mapper 48: the TC0690, with its IRQ and the mirroring bit at $E000.
    pub fn is_tc0690(&self) -> bool {
        self.tc0690
    }

    pub fn state(&self) -> &Tc0190State {
        &self.s
    }

    /// The TC0690's IRQ state.
    pub fn irq(&self) -> &Tc0690Irq {
        &self.irq
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Tc0190State::power_on();
        self.irq = Tc0690Irq::default();
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG bank (8 KiB units) shown in window `slot` (0 = $8000 ... 3 = $E000).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = match slot {
            0 | 1 => usize::from(self.s.prg_banks[slot]),
            _ => self.prg_banks - 4 + slot,
        };
        bank & (self.prg_banks - 1)
    }

    /// 1 KiB CHR bank shown in window `window` (0 = PPU $0000 ... 7 = $1C00).
    pub fn chr_bank(&self, window: usize) -> usize {
        self.chr_map[window] / 0x400
    }

    fn update_chr(&mut self) {
        let c = self.s.chr_banks.map(usize::from);
        let banks = [2 * c[0], 2 * c[0] + 1, 2 * c[1], 2 * c[1] + 1, c[2], c[3], c[4], c[5]];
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
        if addr < 0x8000 || (addr >= 0xC000 && !self.tc0690) {
            return;
        }
        let s = &mut self.s;
        match addr & 0xE003 {
            reg @ (0x8000 | 0x8001) => {
                let slot = usize::from(reg & 1);
                s.prg_banks[slot] = value & PRG_BITS;
                if slot == 0 && !self.tc0690 {
                    s.horizontal = value & HORIZONTAL_BIT != 0;
                }
                if let Err(e) = self.map_prg_slot(arena, slot) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("mapper {} bank switch failed: {e}", self.number());
                }
            }
            reg @ (0x8002 | 0x8003 | 0xA000..=0xA003) => {
                let i = match reg {
                    0x8002 => 0,
                    0x8003 => 1,
                    _ => 2 + usize::from(reg & 3),
                };
                s.chr_banks[i] = value;
                self.update_chr();
            }
            0xC000 => self.irq.latch = !value,
            0xC001 => {
                self.irq.counter = 0;
                self.irq.reload = true;
            }
            0xC002 => self.irq.enabled = true,
            0xC003 => {
                self.irq.enabled = false;
                self.irq.pending = false;
                self.irq.due = None;
            }
            0xE000 => s.horizontal = value & HORIZONTAL_BIT != 0,
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the mirroring bit, the CHR banks and the IRQ
    /// registers.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        let mirroring = (value & HORIZONTAL_BIT != 0) != self.s.horizontal;
        match addr & 0xE003 {
            0x8000 => mirroring && !self.tc0690,
            0x8001 => false,
            0x8002 | 0x8003 | 0xA000..=0xA003 => true,
            0xC000..=0xC003 => self.tc0690,
            0xE000 => mirroring && self.tc0690,
            _ => false,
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
        if self.s.horizontal { Mirroring::Horizontal } else { Mirroring::Vertical }
    }

    // ------------------------------------------------------------------ IRQ

    pub fn irq_line(&self) -> bool {
        self.irq.pending
    }

    /// The level of A12 that the PPU last reported.
    #[inline]
    pub fn a12_high(&self) -> bool {
        self.irq.a12_high
    }

    /// PPU address line A12 is now `high` (PPU dot `dot` since power-on).
    #[inline]
    pub fn ppu_a12(&mut self, high: bool, dot: u64) {
        if high == self.irq.a12_high {
            return;
        }
        self.irq.a12_high = high;
        if !high {
            self.irq.a12_fall = dot;
        } else if dot.saturating_sub(self.irq.a12_fall) >= MIN_LOW_DOTS {
            self.clock_counter(dot);
        }
    }

    /// A fully rendered scanline that starts at PPU dot `start` drives A12 as `line` says:
    /// the same as reporting each of its changes to [`Tc0190::ppu_a12`].
    #[inline]
    pub fn ppu_a12_line(&mut self, line: A12Line, start: u64) {
        let effect = line.effect(self.irq.a12_high, start.saturating_sub(self.irq.a12_fall), MIN_LOW_DOTS);
        for n in 0..effect.counted {
            self.clock_counter(start + u64::from(effect.counted_rise(n)));
        }
        self.irq.a12_high = false;
        if let Some(dot) = effect.fall {
            self.irq.a12_fall = start + u64::from(dot);
        }
    }

    /// Clock the counter on the rise of A12 at PPU dot `rise`.
    fn clock_counter(&mut self, rise: u64) {
        let irq = &mut self.irq;
        if irq.counter == 0 || irq.reload {
            irq.counter = irq.latch;
        } else {
            irq.counter -= 1;
        }
        irq.reload = false;
        // An IRQ raised before may have asserted by now: the console only says how far the
        // PPU has run at its PPU events ([`Tc0190::ppu_caught_up`]).
        if let Some(due) = irq.due
            && due <= rise
        {
            irq.due = None;
            irq.pending = true;
        }
        if irq.counter == 0 && irq.enabled && !irq.pending && irq.due.is_none() {
            irq.due = Some(rise + 1 + IRQ_DELAY_DOTS);
        }
    }

    /// The PPU has run up to the start of dot `dot`: an IRQ due by then asserts.
    #[inline]
    pub fn ppu_caught_up(&mut self, dot: u64) {
        if let Some(due) = self.irq.due
            && due <= dot
        {
            self.irq.due = None;
            self.irq.pending = true;
        }
    }

    /// Counted A12 rises until a clock raises the IRQ, if nothing else changes; `None` if no
    /// number of rises can raise it (IRQ disabled, already raised or asserted).
    fn clocks_until_irq(&self) -> Option<u32> {
        let irq = &self.irq;
        if !self.tc0690 || !irq.enabled || irq.pending || irq.due.is_some() {
            return None;
        }
        if irq.counter != 0 && !irq.reload {
            return Some(u32::from(irq.counter));
        }
        // The next clock reloads the counter from the latch.
        Some(1 + u32::from(irq.latch))
    }

    pub fn a12_forecast(&self) -> Option<A12Forecast> {
        let clocks = self.clocks_until_irq()?;
        Some(A12Forecast {
            high: self.irq.a12_high,
            fall: self.irq.a12_fall,
            min_low: MIN_LOW_DOTS,
            falls: false,
            clocks,
        })
    }

    /// When the IRQ asserts: at a dot already known, or some dots after a number of A12 rises.
    /// The console catches the PPU up at the rise that raises it and asks again, which then
    /// gives the dot.
    pub fn irq_forecast(&self) -> Option<IrqForecast> {
        match self.irq.due {
            Some(dot) => Some(IrqForecast::Due(dot)),
            None => self.a12_forecast().map(IrqForecast::A12),
        }
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        let (state, chr_ram) = (self.s, self.chr.snapshot());
        if self.tc0690 {
            MapperSnapshot::Tc0690 { state, irq: self.irq, chr_ram }
        } else {
            MapperSnapshot::Tc0190 { state, chr_ram }
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let (state, irq, chr_ram) = match (snap, self.tc0690) {
            (MapperSnapshot::Tc0190 { state, chr_ram }, false) => (state, Tc0690Irq::default(), chr_ram),
            (MapperSnapshot::Tc0690 { state, irq, chr_ram }, true) => (state, *irq, chr_ram),
            _ => return Err(MapperError::StateMismatch),
        };
        self.chr.restore(chr_ram.as_ref())?;
        self.s = *state;
        self.irq = irq;
        self.update_chr();
        Ok(())
    }
}
