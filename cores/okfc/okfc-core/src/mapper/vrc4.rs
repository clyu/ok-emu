//! Mappers 21, 22, 23 and 25: Konami VRC4, and the VRC2 whose registers it extends.
//!
//! The chip decodes A12-A15 of $8000-$FFFF and two register-select inputs, A0 and A1. Each
//! board drives them from other CPU address lines (chip A0, then A1):
//!
//! | Mapper | Lower lines                   | Higher lines   |
//! |--------|-------------------------------|----------------|
//! | 21     | A1, A2 (VRC4a)                | A6, A7 (VRC4c) |
//! | 22     | A1, A0 (VRC2a)                |                |
//! | 23     | A0, A1 (VRC2b, VRC4f)         | A2, A3 (VRC4e) |
//! | 25     | A1, A0 (VRC2c, VRC4b)         | A3, A2 (VRC4d) |
//!
//! Mapper 22 is the VRC2a board alone. For the others, the NES 2.0 submapper says which: 1 a
//! VRC4 on the lower lines, 2 a VRC4 on the higher lines, 3 and 4 a VRC2 on the lower and
//! higher lines. Images without a submapper get a VRC4 whose inputs follow the lines of both
//! columns (A0 is set if either of its lines is): no game writes the registers through
//! addresses that the other wiring would read differently, so this serves every board of the
//! mapper, as the nesdev wiki recommends. It fails only where a VRC2 game relies on what the
//! VRC2 lacks: Konami Wai Wai World writes $FF to $9000, which a VRC4 takes for single-screen
//! mirroring, so its images need submapper 3.
//!
//! Registers, in the chip's numbering ($x000-$x003):
//!
//! * $8000: 8 KiB PRG-ROM bank (bits 0-4) at $8000, or at $C000 in the VRC4's swap mode.
//! * $9000: the mirroring: vertical, horizontal (bit 0), and on the VRC4 single-screen low
//!   and high (bit 1 set). The VRC2 decodes it at $9000-$9003 and ignores bit 1.
//! * $9002 (VRC4): bit 0 enables PRG-RAM, bit 1 selects swap mode, which shows the
//!   second-to-last bank at $8000 and the $8000 register's bank at $C000. $9001 does nothing;
//!   $9003 strobes an output that Konami's boards leave unconnected.
//! * $A000: 8 KiB PRG-ROM bank at $A000 (bits 0-4). $C000 shows the second-to-last bank (out of
//!   swap mode), $E000 the last.
//! * $B000-$E003: the 1 KiB CHR banks at $0000, $0400, ..., $1C00, each in two registers: the
//!   low 4 bits at $x000 or $x002, the high bits at $x001 or $x003 (4 on the VRC2, 5 on the
//!   VRC4, which reaches 512 KiB). They bank CHR-RAM too. The VRC2a board takes CHR A10 and
//!   up from the registers' bit 1 and up, which halves their bank numbers (and reaches 128
//!   KiB).
//! * $F000-$F003 (VRC4): the IRQ latch's low and high 4 bits, the IRQ control and acknowledge
//!   registers ([`VrcIrq`]).
//!
//! # $6000-$7FFF
//!
//! The VRC4 enables PRG-RAM with $9002 bit 0, and decodes it at $6000-$6FFF only, where the 2
//! KiB boards (Crisis Force, Gradius II) mirror their RAM; the 8 KiB board of Ganbare Goemon
//! Gaiden 2 adds a circuit that decodes $7000-$7FFF too.
//!
//! The VRC2 has no enable: on the one board with PRG-RAM (8 KiB, Ganbare Goemon Gaiden) it is
//! always at $6000-$7FFF. Elsewhere, the chip's serial EEPROM interface answers reads at
//! $6000-$6FFF: bit 0 comes from its data input, the other bits are open bus ([`SerialInput`]).
//! No board has an EEPROM there. Board 350926 wires the data output back to the input, which
//! makes a one-bit latch: Contra, Ganbare Goemon 2 and Konami Wai Wai World write it, and lock
//! up when it does not read back. The VRC2a board grounds the input, so bit 0 reads 0. The other
//! VRC2b boards leave it floating, and none of their games reads it, so every other VRC2
//! without PRG-RAM gets the latch.
//!
//! Images without a submapper may be either chip, so their PRG-RAM ignores $9002 bit 0 (a VRC2
//! game never sets it) and covers $6000-$7FFF; without PRG-RAM, they have the latch.
//!
//! Not emulated: the serial EEPROM interface itself, which no board uses.
//!
//! Reference: <https://www.nesdev.org/wiki/VRC2_and_VRC4>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_RAM_PAGE, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::vrc_irq::VrcIrq;
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $9002 bit 0 (VRC4): PRG-RAM enabled.
const PRG_MODE_RAM: u8 = 0x01;
/// $9002 bit 1 (VRC4): swap mode.
const PRG_MODE_SWAP: u8 = 0x02;

/// What the VRC2 drives on bit 0 of reads at $6000-$6FFF: the data input of its serial EEPROM
/// interface, which no board connects to an EEPROM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialInput {
    /// The chip does not answer there: a VRC4, or a board with PRG-RAM.
    None,
    /// Wired to the data output: the bit last written to $6000-$6FFF.
    Latch,
    /// Grounded: 0 (VRC2a).
    Ground,
}

/// Registers, latch and IRQ counter: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc4State {
    /// $8000, $A000: 8 KiB PRG-ROM banks.
    pub prg_banks: [u8; 2],
    /// $B000-$E003: the CHR registers, a 1 KiB bank number each (twice it on VRC2a).
    pub chr_registers: [u16; 8],
    /// $9000: bits 0-1.
    pub mirroring: u8,
    /// $9002 (VRC4): bits 0-1.
    pub prg_mode: u8,
    /// The VRC2's one-bit latch at $6000-$6FFF (0 or 1).
    pub latch: u8,
    /// The VRC4's IRQ counter.
    pub irq: VrcIrq,
}

impl Vrc4State {
    fn power_on() -> Self {
        Self {
            prg_banks: [0, 0],
            // The power-on contents are undefined; games set every bank before rendering.
            chr_registers: [0, 1, 2, 3, 4, 5, 6, 7],
            mirroring: 0,
            prg_mode: 0,
            latch: 0,
            irq: VrcIrq::new(),
        }
    }
}

/// The CPU address lines that drive the chip's A0 and A1 on the lower and higher wiring of
/// `mapper` (mapper 22 has the lower one only).
fn lines(mapper: u16) -> [(u16, u16); 2] {
    let pair = |a0: u16, a1: u16| (1 << a0, 1 << a1);
    match mapper {
        21 => [pair(1, 2), pair(6, 7)],
        23 => [pair(0, 1), pair(2, 3)],
        _ => [pair(1, 0), pair(3, 2)],
    }
}

/// VRC2 or VRC4 board.
#[derive(Debug, Clone)]
pub struct Vrc4 {
    mapper: u16,
    submapper: u8,
    /// A VRC2: no IRQ, swap mode or single-screen mirroring, and 8-bit CHR banks.
    vrc2: bool,
    /// CPU address lines that drive the chip's A0 (any of them) and A1.
    a0_lines: u16,
    a1_lines: u16,
    /// How far the board shifts the CHR registers (1 on VRC2a).
    chr_shift: u8,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    pub(super) chr: Chr,
    prg_ram_len: usize,
    /// PRG-RAM follows $9002 bit 0 (a known VRC4 board).
    ram_switch: bool,
    /// PRG-RAM shows at $6000-$6FFF only (a VRC4 board with up to 4 KiB, which the chip
    /// decodes itself).
    ram_low_half: bool,
    /// What reads of $6000-$6FFF see in bit 0.
    serial: SerialInput,
    s: Vrc4State,
}

impl Vrc4 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let [lower, higher] = lines(h.mapper);
        let ((a0_lines, a1_lines), vrc2) = match (h.mapper, h.submapper) {
            (22, 0) => (lower, true),
            (22, _) => return Err(MapperError::Invalid("unknown VRC2a submapper")),
            (_, 0) => ((lower.0 | higher.0, lower.1 | higher.1), false),
            (_, 1) => (lower, false),
            (_, 2) => (higher, false),
            (_, 3) => (lower, true),
            (_, 4) => (higher, true),
            _ => return Err(MapperError::Invalid("unknown VRC2/VRC4 submapper")),
        };
        let chr_shift = u8::from(h.mapper == 22);
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x40000).contains(&len)) {
            return Err(MapperError::Invalid("VRC2/VRC4 PRG-ROM must be a power of two from 16 to 256 KiB"));
        }
        let chr = Chr::new(cart)?;
        let chr_max = (if vrc2 { 0x40000 } else { 0x80000 }) >> chr_shift;
        if !(0x400..=chr_max).contains(&chr.len()) {
            return Err(MapperError::Invalid(
                "VRC2 CHR memory must be up to 256 KiB (VRC2a 128 KiB), VRC4 up to 512 KiB",
            ));
        }
        let prg_ram_len = prg_ram_len(cart)?;
        let known_vrc4 = !vrc2 && h.submapper != 0;
        let serial = if known_vrc4 || prg_ram_len != 0 {
            SerialInput::None
        } else if h.mapper == 22 {
            SerialInput::Ground
        } else {
            SerialInput::Latch
        };
        Ok(Self {
            mapper: h.mapper,
            submapper: h.submapper,
            vrc2,
            a0_lines,
            a1_lines,
            chr_shift,
            prg_banks: len / 0x2000,
            chr,
            prg_ram_len,
            ram_switch: known_vrc4,
            ram_low_half: known_vrc4 && prg_ram_len <= 0x1000,
            serial,
            s: Vrc4State::power_on(),
        })
    }

    pub fn number(&self) -> u16 {
        self.mapper
    }

    pub fn name(&self) -> &'static str {
        match (self.mapper, self.submapper) {
            (21, 1) => "VRC4a",
            (21, 2) => "VRC4c",
            (22, _) => "VRC2a",
            (23, 1) => "VRC4f",
            (23, 2) => "VRC4e",
            (23, 3) => "VRC2b",
            (25, 1) => "VRC4b",
            (25, 2) => "VRC4d",
            (25, 3) => "VRC2c",
            (_, 0) => "VRC2/VRC4",
            _ => "VRC2",
        }
    }

    /// Registers, latch and IRQ counter.
    pub fn state(&self) -> &Vrc4State {
        &self.s
    }

    /// Is the chip a VRC2 (no IRQ counter)?
    pub fn is_vrc2(&self) -> bool {
        self.vrc2
    }

    /// What reads of $6000-$6FFF see in bit 0.
    pub fn serial_input(&self) -> SerialInput {
        self.serial
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Vrc4State::power_on();
    }

    /// The register that a CPU write to `addr` reaches, in the chip's numbering ($x000-$x003).
    #[inline]
    pub fn register(&self, addr: u16) -> u16 {
        addr & 0xF000 | u16::from(addr & self.a0_lines != 0) | u16::from(addr & self.a1_lines != 0) << 1
    }

    /// Is `register` the mirroring register?
    fn is_mirroring(&self, register: u16) -> bool {
        register == 0x9000 || self.vrc2 && (0x9001..=0x9003).contains(&register)
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let swap = self.s.prg_mode & PRG_MODE_SWAP != 0;
        let selected = usize::from(self.s.prg_banks[0]);
        let bank = match slot {
            0 if swap => self.prg_banks - 2,
            0 => selected,
            1 => usize::from(self.s.prg_banks[1]),
            2 if swap => selected,
            2 => self.prg_banks - 2,
            _ => self.prg_banks - 1,
        };
        bank & (self.prg_banks - 1)
    }

    /// CPU reads and writes reach PRG-RAM (if the board has any).
    pub fn prg_ram_enabled(&self) -> bool {
        !self.ram_switch || self.s.prg_mode & PRG_MODE_RAM != 0
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.prg_ram_enabled() { Access::ReadWrite } else { Access::None };
        map_prg_ram_with(arena, self.prg_ram_len, access)?;
        if self.ram_low_half {
            // $7000-$7FFF: open bus.
            arena.unmap(PRG_RAM_PAGE + PAGES_PER_8K / 2, PAGES_PER_8K / 2)?;
        }
        Ok(())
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

    /// 1 KiB CHR bank shown in window `w` (0-7) of the pattern tables.
    #[inline]
    pub fn chr_bank(&self, w: usize) -> usize {
        usize::from(self.s.chr_registers[w] >> self.chr_shift) & (self.chr.len() / 0x400 - 1)
    }

    /// Byte offset in CHR memory of the 1 KiB window `w` (0-7) of the pattern tables.
    #[inline]
    fn chr_window(&self, w: usize) -> usize {
        self.chr_bank(w) * 0x400
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF that no PRG-RAM took. The console has clocked
    /// the IRQ counter up to this cycle ([`Vrc4::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            if self.serial == SerialInput::Latch && addr < 0x7000 {
                self.s.latch = value & 1;
            }
            return;
        }
        let register = self.register(addr);
        let (vrc2, mirroring) = (self.vrc2, self.is_mirroring(register));
        let s = &mut self.s;
        let result = match register {
            0x8000..=0x8003 | 0xA000..=0xA003 => {
                s.prg_banks[usize::from(register >= 0xA000)] = value & 0x1F;
                self.map_prg_rom(arena)
            }
            _ if mirroring => {
                s.mirroring = value & if vrc2 { 1 } else { 3 };
                Ok(())
            }
            0x9002 => {
                s.prg_mode = value & (PRG_MODE_SWAP | PRG_MODE_RAM);
                self.map_prg_rom(arena).and_then(|()| self.map_prg_ram(arena))
            }
            0xB000..=0xE003 => {
                let w = usize::from((register >> 12) - 0xB) * 2 + usize::from(register >> 1 & 1);
                let bank = &mut s.chr_registers[w];
                *bank = if register & 1 == 0 {
                    *bank & !0x0F | u16::from(value & 0x0F)
                } else {
                    *bank & 0x0F | u16::from(value & if vrc2 { 0x0F } else { 0x1F }) << 4
                };
                Ok(())
            }
            _ if vrc2 => Ok(()),
            0xF000 => {
                s.irq.write_latch(s.irq.latch & 0xF0 | value & 0x0F);
                Ok(())
            }
            0xF001 => {
                s.irq.write_latch(s.irq.latch & 0x0F | value << 4);
                Ok(())
            }
            0xF002 => {
                s.irq.write_control(value);
                Ok(())
            }
            0xF003 => {
                s.irq.acknowledge();
                Ok(())
            }
            // $9001 and $9003.
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("VRC2/VRC4 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR registers and the mirroring.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        let register = self.register(addr);
        (0xB000..=0xE003).contains(&register) || self.is_mirroring(register)
    }

    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    /// The serial interface drives bit 0 of reads at $6000-$6FFF.
    pub fn cpu_peek(&self, addr: u16, open_bus: u8) -> Option<u8> {
        if !(0x6000..0x7000).contains(&addr) {
            return None;
        }
        match self.serial {
            SerialInput::None => None,
            SerialInput::Latch => Some(open_bus & 0xFE | self.s.latch),
            SerialInput::Ground => Some(open_bus & 0xFE),
        }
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

    /// $9000.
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
        MapperSnapshot::Vrc4 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Vrc4 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if !state.irq.is_consistent() || state.latch > 1 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        Ok(())
    }
}
