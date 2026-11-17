//! Mapper 85: Konami VRC7 (VRC7a and VRC7b).
//!
//! The chip decodes A12-A15, plus one address line that selects the second register of a
//! pair: CPU A4 on VRC7a boards (Lagrange Point, NES 2.0 submapper 2), A3 on VRC7b boards
//! (Tiny Toon Adventures 2, submapper 1). Images without a submapper take either line, as
//! other emulators do. The addresses here are VRC7a's:
//!
//! * $8000, $8010: 8 KiB PRG-ROM banks at $8000 and $A000 (bits 0-5).
//! * $9000: 8 KiB PRG-ROM bank at $C000. $E000-$FFFF shows the last bank.
//! * $9010, $9030: the audio's register select and data ports, which A5 tells apart
//!   ([`Vrc7Audio`]).
//! * $A000, $A010, $B000, ..., $D010: the eight CHR registers, 1 KiB banks at $0000, $0400,
//!   $0800, ..., $1C00. They bank CHR-RAM too.
//! * $E000: bits 0-1 the mirroring (vertical, horizontal, single-screen low and high), bit 6
//!   holds the audio in reset, bit 7 enables PRG-RAM.
//! * $E010, $F000, $F010: the IRQ latch, control and acknowledge registers ([`VrcIrq`]).
//!
//! PRG-RAM is optional (8 KiB) and reads as open bus while $E000 bit 7 is clear.
//!
//! Reference: <https://www.nesdev.org/wiki/VRC7>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::vrc_irq::VrcIrq;
use super::{ChrView, MapperError, MapperSnapshot};
use crate::apu::vrc7::Vrc7Audio;
use crate::apu::{Apu, ExpansionAudio};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $E000 bit 6: the audio is held in reset.
pub const CONTROL_AUDIO_RESET: u8 = 0x40;
/// $E000 bit 7: PRG-RAM enabled.
const CONTROL_PRG_RAM: u8 = 0x80;

/// The second register of a pair, as VRC7a numbers it.
const SECOND: u16 = 0x10;
/// A5, which tells the audio ports apart.
const A5: u16 = 0x20;

/// Registers, IRQ counter and audio: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc7State {
    /// $8000, $8010, $9000: 8 KiB PRG-ROM banks at $8000, $A000 and $C000.
    pub prg_banks: [u8; 3],
    /// $A000-$D010: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// $E000.
    pub control: u8,
    pub irq: VrcIrq,
    pub audio: Vrc7Audio,
}

impl Vrc7State {
    fn power_on() -> Self {
        Self {
            prg_banks: [0, 0, 0],
            // The power-on contents are undefined; games set every bank before rendering.
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            control: 0,
            irq: VrcIrq::new(),
            audio: Vrc7Audio::new(),
        }
    }
}

/// VRC7 board.
#[derive(Debug, Clone)]
pub struct Vrc7 {
    /// The CPU address lines that select the second register of a pair: A4, A3 or either.
    second_lines: u16,
    submapper: u8,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    pub(super) chr: Chr,
    prg_ram_len: usize,
    s: Box<Vrc7State>,
}

impl Vrc7 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let second_lines = match h.submapper {
            0 => 0x18,
            1 => 0x08,
            2 => 0x10,
            _ => return Err(MapperError::Invalid("unknown VRC7 submapper")),
        };
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("VRC7 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("VRC7 CHR memory must be from 1 to 256 KiB"));
        }
        Ok(Self {
            second_lines,
            submapper: h.submapper,
            prg_banks: len / 0x2000,
            chr,
            prg_ram_len: prg_ram_len(cart)?,
            s: Box::new(Vrc7State::power_on()),
        })
    }

    pub fn number(&self) -> u16 {
        85
    }

    pub fn name(&self) -> &'static str {
        match self.submapper {
            1 => "VRC7b",
            2 => "VRC7a",
            _ => "VRC7",
        }
    }

    /// Registers, IRQ counter and audio.
    pub fn state(&self) -> &Vrc7State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        *self.s = Vrc7State::power_on();
    }

    /// The register that a CPU write to `addr` reaches, as VRC7a numbers them ($x000 or
    /// $x010, and $9030).
    #[inline]
    pub fn register(&self, addr: u16) -> u16 {
        let page = addr & 0xF000;
        if addr & self.second_lines == 0 {
            page
        } else if page == 0x9000 {
            page | SECOND | addr & A5
        } else {
            page | SECOND
        }
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = if slot < 3 { usize::from(self.s.prg_banks[slot]) } else { self.prg_banks - 1 };
        bank & (self.prg_banks - 1)
    }

    /// PRG-RAM reads and writes are enabled ($E000 bit 7).
    pub fn prg_ram_enabled(&self) -> bool {
        self.s.control & CONTROL_PRG_RAM != 0
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.prg_ram_enabled() { Access::ReadWrite } else { Access::None };
        map_prg_ram_with(arena, self.prg_ram_len, access)
    }

    fn map_prg_rom(&self, arena: &mut Arena) -> io::Result<()> {
        for slot in 0..4 {
            let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
            arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)?;
        }
        Ok(())
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_prg_ram(arena)?;
        self.map_prg_rom(arena)
    }

    /// Byte offset in CHR memory of the 1 KiB window `w` (0-7) of the pattern tables.
    #[inline]
    fn chr_window(&self, w: usize) -> usize {
        (usize::from(self.s.chr_banks[w]) & (self.chr.len() / 0x400 - 1)) * 0x400
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write. The console has clocked the IRQ counter up to this cycle
    /// ([`Vrc7::run_cpu`]) and has passed the audio its ports and $E000 ([`ExpansionAudio`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            // PRG-RAM while it is disabled.
            return;
        }
        let register = self.register(addr);
        let s = &mut self.s;
        let result = match register {
            0x8000 | 0x8010 | 0x9000 => {
                let slot = if register == 0x9000 { 2 } else { usize::from(register >> 4 & 1) };
                s.prg_banks[slot] = value & 0x3F;
                self.map_prg_rom(arena)
            }
            0xA000..=0xD010 => {
                s.chr_banks[usize::from((register - 0xA000) >> 11 | register >> 4 & 1)] = value;
                Ok(())
            }
            0xE000 => {
                s.control = value;
                self.map_prg_ram(arena)
            }
            0xE010 => {
                s.irq.write_latch(value);
                Ok(())
            }
            0xF000 => {
                s.irq.write_control(value);
                Ok(())
            }
            0xF010 => {
                s.irq.acknowledge();
                Ok(())
            }
            // The audio ports.
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("VRC7 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR registers and $E000 (mirroring).
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        matches!(self.register(addr), 0xA000..=0xE000)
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
        self.chr_window(usize::from(addr >> 10) & 7) + usize::from(addr & 0x3FF)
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
        self.chr.view(std::array::from_fn(|w| self.chr_window(w)))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    /// $E000 bits 0-1.
    pub fn mirroring(&self) -> Mirroring {
        match self.s.control & 3 {
            0 => Mirroring::Vertical,
            1 => Mirroring::Horizontal,
            2 => Mirroring::SingleScreenLow,
            _ => Mirroring::SingleScreenHigh,
        }
    }

    // ------------------------------------------------------------------ IRQ

    pub fn irq_line(&self) -> bool {
        self.s.irq.pending
    }

    /// Clock the IRQ counter for every CPU cycle before `cycles`.
    #[inline]
    pub fn run_cpu(&mut self, cycles: u64) {
        self.s.irq.run(cycles);
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it).
    pub fn irq_cycle(&self) -> Option<u64> {
        self.s.irq.irq_cycle()
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Vrc7 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Vrc7 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if !state.irq.is_consistent() || !state.audio.is_consistent() {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.s.audio.resync();
        Ok(())
    }
}

/// The chip's audio part: its ports, and the reset bit of $E000.
impl ExpansionAudio for Vrc7 {
    fn decodes(&self, addr: u16, write: bool) -> bool {
        write && addr >= 0x8000 && matches!(self.register(addr), 0x9010 | 0x9030 | 0xE000)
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

    fn write(&mut self, addr: u16, value: u8, _apu: &mut Apu) {
        let register = self.register(addr);
        let audio = &mut self.s.audio;
        match register {
            0x9010 => audio.select(value),
            0x9030 => audio.write(value),
            _ => audio.set_reset(value & CONTROL_AUDIO_RESET != 0),
        }
    }
}
