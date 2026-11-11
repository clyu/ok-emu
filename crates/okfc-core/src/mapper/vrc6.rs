//! Mappers 24 and 26: Konami VRC6 (VRC6a and VRC6b).
//!
//! The chip decodes A12-A15 and A0-A1 of $8000-$FFFF, so each register repeats every 4 bytes
//! of its 4 KiB. Mapper 26 boards swap A0 and A1: its $x001 is mapper 24's $x002 and the other
//! way round. The addresses here are mapper 24's.
//!
//! * $8000: 16 KiB PRG-ROM bank at $8000 (bits 0-3).
//! * $9000-$9003, $A000-$A002, $B000-$B002: the audio channels ([`Vrc6Audio`]).
//! * $B003: PPU banking style: bits 0-1 the banking mode, bits 2-3 the mirroring, bit 4 puts
//!   CHR in the nametables instead of CIRAM, bit 5 how CHR / CIRAM A10 is driven (below), bit
//!   7 enables PRG-RAM.
//! * $C000: 8 KiB PRG-ROM bank at $C000 (bits 0-4). $E000-$FFFF shows the last bank.
//! * $D000-$D003, $E000-$E003: the eight CHR registers R0-R7 (1 KiB bank numbers).
//! * $F000, $F001, $F002: the IRQ latch, control and acknowledge registers ([`VrcIrq`]).
//!
//! PRG-RAM is optional (8 KiB) and reads as open bus while $B003 bit 7 is clear.
//!
//! # PPU banking
//!
//! The banking mode says which registers map the pattern tables: R0-R7 in 1 KiB windows
//! (mode 0), R0-R3 in 2 KiB windows (mode 1), or R0-R3 in 1 KiB windows at $0000-$0FFF and
//! R4-R5 in 2 KiB windows at $1000-$1FFF (modes 2 and 3). With $B003 bit 5 set, the 2 KiB
//! windows take A10 from the PPU; with it clear, from the register, so that both halves show
//! the same 1 KiB bank.
//!
//! Each nametable takes a register ([`NAMETABLE_REGISTERS`], by $B003 bits 0-2) and an A10:
//! with bit 5 clear the register's bit 0; with it set, in modes 0 and 3, the mirroring that
//! bits 2-3 select ([`nametable_a10`]), and in modes 1 and 2 the register's bit 0 again. The
//! A10 picks the CIRAM page, or with bit 4 set, the 1 KiB half of the register's 2 KiB of CHR.
//! The three games only ever write $20, $24, $28 or $2C, with bit 7 for PRG-RAM: 1 KiB pattern
//! windows, and vertical, horizontal or single-screen mirroring in CIRAM.
//!
//! While CHR shows in the nametables, the PPU renders lines through [`Vrc6::paged_view`], and
//! reads the nametables through [`Vrc6::nt_read`].
//!
//! Not emulated: the larger nametable RAM that the chip supports in place of CIRAM, which no
//! board has.
//!
//! Reference: <https://www.nesdev.org/wiki/VRC6>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::vrc_irq::VrcIrq;
use super::{ChrView, MapperError, MapperSnapshot, Nametable, PagedView, PpuPage};
use crate::apu::vrc6::Vrc6Audio;
use crate::apu::{Apu, ExpansionAudio};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $B003 bit 4: the nametables show CHR.
const MODE_CHR_NAMETABLES: u8 = 0x10;
/// $B003 bit 5: 2 KiB windows take A10 from the PPU, and modes 0 and 3 mirror the nametables.
const MODE_PPU_A10: u8 = 0x20;
/// $B003 bit 7: PRG-RAM enabled.
const MODE_PRG_RAM: u8 = 0x80;

/// The register (R0-R7) that maps each nametable, by $B003 bits 0-2.
pub const NAMETABLE_REGISTERS: [[usize; 4]; 8] =
    [[6, 6, 7, 7], [4, 5, 6, 7], [6, 7, 6, 7], [6, 7, 6, 7], [6, 7, 6, 7], [4, 5, 6, 7], [6, 6, 7, 7], [6, 6, 7, 7]];

/// What drives CHR / CIRAM A10 for the nametables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NametableA10 {
    /// Bit 0 of the nametable's register.
    Register,
    /// PPU A10: vertical mirroring in CIRAM.
    PpuA10,
    /// PPU A11: horizontal mirroring in CIRAM.
    PpuA11,
    /// 0 or 1: single-screen mirroring in CIRAM.
    Fixed(u8),
}

/// The nametables' A10 for the $B003 value `mode`.
pub fn nametable_a10(mode: u8) -> NametableA10 {
    use NametableA10::*;
    if mode & MODE_PPU_A10 == 0 {
        return Register;
    }
    let mirroring = usize::from(mode >> 2 & 3);
    match mode & 3 {
        0 => [PpuA10, PpuA11, Fixed(0), Fixed(1)][mirroring],
        // The same layouts as mode 0, in another order.
        3 => [PpuA11, PpuA10, Fixed(1), Fixed(0)][mirroring],
        _ => Register,
    }
}

/// Registers, IRQ counter and audio channels: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc6State {
    /// $8000: 16 KiB PRG-ROM bank at $8000.
    pub prg_16k: u8,
    /// $C000: 8 KiB PRG-ROM bank at $C000.
    pub prg_8k: u8,
    /// $D000-$E003: R0-R7.
    pub chr_banks: [u8; 8],
    /// $B003.
    pub ppu_mode: u8,
    pub irq: VrcIrq,
    pub audio: Vrc6Audio,
}

impl Vrc6State {
    fn power_on() -> Self {
        Self {
            prg_16k: 0,
            prg_8k: 0,
            // The power-on contents are undefined; games set every bank before rendering.
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            ppu_mode: 0,
            irq: VrcIrq::new(),
            audio: Vrc6Audio::new(),
        }
    }
}

/// VRC6 board.
#[derive(Debug, Clone)]
pub struct Vrc6 {
    /// Mapper 26: A0 and A1 swapped.
    swapped: bool,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    pub(super) chr: Chr,
    prg_ram_len: usize,
    s: Box<Vrc6State>,
    /// Where each 1 KiB page of PPU $0000-$2FFF lives (derived from `s`).
    pages: [PpuPage; 12],
    /// The nametables are all CIRAM (derived from `s`).
    plain: bool,
}

impl Vrc6 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if h.submapper != 0 {
            return Err(MapperError::Invalid("unknown VRC6 submapper"));
        }
        let len = h.prg_rom_size;
        if !(len.is_power_of_two() && (0x4000..=0x40000).contains(&len)) {
            return Err(MapperError::Invalid("VRC6 PRG-ROM must be a power of two from 16 to 256 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x400..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("VRC6 CHR memory must be from 1 to 256 KiB"));
        }
        let mut m = Self {
            swapped: h.mapper == 26,
            prg_banks: len / 0x2000,
            chr,
            prg_ram_len: prg_ram_len(cart)?,
            s: Box::new(Vrc6State::power_on()),
            pages: [PpuPage::Ciram(0); 12],
            plain: true,
        };
        m.update_pages();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.swapped { 26 } else { 24 }
    }

    pub fn name(&self) -> &'static str {
        if self.swapped { "VRC6b" } else { "VRC6a" }
    }

    /// Registers, IRQ counter and audio channels.
    pub fn state(&self) -> &Vrc6State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        *self.s = Vrc6State::power_on();
        self.update_pages();
    }

    /// The register that a CPU write to `addr` reaches, as mapper 24 numbers them ($x000-$x003).
    #[inline]
    pub fn register(&self, addr: u16) -> u16 {
        let r = addr & 0xF003;
        if self.swapped { r & 0xF000 | (r & 1) << 1 | (r >> 1 & 1) } else { r }
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = match slot {
            0 | 1 => usize::from(self.s.prg_16k) * 2 + slot,
            2 => usize::from(self.s.prg_8k),
            _ => self.prg_banks - 1,
        };
        bank & (self.prg_banks - 1)
    }

    /// PRG-RAM reads and writes are enabled ($B003 bit 7).
    pub fn prg_ram_enabled(&self) -> bool {
        self.s.ppu_mode & MODE_PRG_RAM != 0
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.prg_ram_enabled() { Access::ReadWrite } else { Access::None };
        map_prg_ram_with(arena, self.prg_ram_len, access)
    }

    fn map_prg_rom(&self, arena: &mut Arena) -> io::Result<()> {
        // The 16 KiB bank is two 8 KiB banks in a row.
        arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, self.prg_bank(0) * 0x2000, Access::Read)?;
        for slot in 2..4 {
            let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
            arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)?;
        }
        Ok(())
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_prg_ram(arena)?;
        self.map_prg_rom(arena)
    }

    /// The 1 KiB CHR page of bank `bank`, wrapped to the memory.
    fn chr_page(&self, bank: usize) -> PpuPage {
        PpuPage::Chr((bank & (self.chr.len() / 0x400 - 1)) as u32 * 0x400)
    }

    fn update_pages(&mut self) {
        let mode = self.s.ppu_mode;
        let r = self.s.chr_banks.map(usize::from);
        let ppu_a10 = mode & MODE_PPU_A10 != 0;
        for w in 0..8 {
            // The register of window `w`, and whether it maps 2 KiB.
            let (reg, wide) = match mode & 3 {
                0 => (w, false),
                1 => (w / 2, true),
                _ if w < 4 => (w, false),
                _ => (4 + (w - 4) / 2, true),
            };
            let bank = if wide && ppu_a10 { r[reg] & !1 | w & 1 } else { r[reg] };
            self.pages[w] = self.chr_page(bank);
        }
        let regs = NAMETABLE_REGISTERS[usize::from(mode & 7)];
        let a10 = nametable_a10(mode);
        for (n, &reg) in regs.iter().enumerate() {
            let page = match a10 {
                NametableA10::Register => r[reg] & 1,
                NametableA10::PpuA10 => n & 1,
                NametableA10::PpuA11 => n >> 1,
                NametableA10::Fixed(page) => usize::from(page),
            };
            self.pages[8 + n] = if mode & MODE_CHR_NAMETABLES != 0 {
                self.chr_page(r[reg] & !1 | page)
            } else {
                PpuPage::Ciram(page as u8)
            };
        }
        self.plain = mode & MODE_CHR_NAMETABLES == 0;
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write. The console has clocked the IRQ counter up to this cycle
    /// ([`Vrc6::run_cpu`]) and has passed the audio its registers ([`ExpansionAudio`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if addr < 0x8000 {
            // PRG-RAM while it is disabled.
            return;
        }
        let register = self.register(addr);
        let s = &mut self.s;
        let result = match register {
            0x8000..=0x8003 => {
                s.prg_16k = value & 0x0F;
                self.map_prg_rom(arena)
            }
            0xB003 => {
                s.ppu_mode = value;
                self.update_pages();
                self.map_prg_ram(arena)
            }
            0xC000..=0xC003 => {
                s.prg_8k = value & 0x1F;
                self.map_prg_rom(arena)
            }
            r @ (0xD000..=0xD003 | 0xE000..=0xE003) => {
                s.chr_banks[usize::from((r >> 12) - 0xD) * 4 + usize::from(r & 3)] = value;
                self.update_pages();
                Ok(())
            }
            0xF000 => {
                s.irq.write_latch(value);
                Ok(())
            }
            0xF001 => {
                s.irq.write_control(value);
                Ok(())
            }
            0xF002 => {
                s.irq.acknowledge();
                Ok(())
            }
            // The audio channels, and $F003.
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("VRC6 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR registers and $B003.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        matches!(self.register(addr), 0xB003 | 0xD000..=0xD003 | 0xE000..=0xE003)
    }

    pub fn cpu_read(&mut self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    // ------------------------------------------------------------------ PPU side

    /// The nametables are all CIRAM.
    #[inline]
    pub fn is_plain(&self) -> bool {
        self.plain
    }

    /// PPU $0000-$2FFF as currently mapped.
    #[inline]
    pub fn paged_view(&self) -> PagedView<'_> {
        self.chr.paged_view(&self.pages)
    }

    /// Where 1 KiB page `page` of PPU $0000-$2FFF lives (0-7: pattern tables, 8-11:
    /// nametables).
    pub fn ppu_page(&self, page: usize) -> PpuPage {
        self.pages[page]
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        match self.pages[usize::from(addr >> 10) & 7] {
            PpuPage::Chr(base) => base as usize + usize::from(addr & 0x3FF),
            PpuPage::Ciram(_) => unreachable!("VRC6 pattern tables are CHR"),
        }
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
        self.chr.view(std::array::from_fn(|w| match self.pages[w] {
            PpuPage::Chr(base) => base as usize,
            PpuPage::Ciram(_) => unreachable!("VRC6 pattern tables are CHR"),
        }))
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    /// Where nametable `table` (0-3) lives: a CIRAM page, or a CHR page ([`Nametable::Board`]).
    #[inline]
    pub fn nametable(&self, table: u16) -> Nametable {
        match self.pages[8 + usize::from(table & 3)] {
            PpuPage::Ciram(page) => Nametable::Ciram(page),
            PpuPage::Chr(_) => Nametable::Board,
        }
    }

    /// Read of a nametable that shows CHR.
    pub fn nt_read(&self, addr: u16) -> u8 {
        match self.pages[8 + usize::from(addr >> 10 & 3)] {
            PpuPage::Chr(base) => self.chr.peek(base as usize + usize::from(addr & 0x3FF)),
            PpuPage::Ciram(_) => 0,
        }
    }

    /// Write to a nametable that shows CHR (stored if it is CHR-RAM).
    pub fn nt_write(&mut self, addr: u16, value: u8) {
        if let PpuPage::Chr(base) = self.pages[8 + usize::from(addr >> 10 & 3)] {
            self.chr.write_at(base as usize + usize::from(addr & 0x3FF), value);
        }
    }

    /// The closest standard arrangement of the nametables; FourScreen for nametables in CHR.
    pub fn mirroring(&self) -> Mirroring {
        let page = |n: usize| match self.pages[8 + n] {
            PpuPage::Ciram(page) => Some(page),
            PpuPage::Chr(_) => None,
        };
        match [page(0), page(1), page(2), page(3)] {
            [Some(0), Some(0), Some(1), Some(1)] => Mirroring::Horizontal,
            [Some(0), Some(1), Some(0), Some(1)] => Mirroring::Vertical,
            [Some(0), Some(0), Some(0), Some(0)] => Mirroring::SingleScreenLow,
            [Some(1), Some(1), Some(1), Some(1)] => Mirroring::SingleScreenHigh,
            _ => Mirroring::FourScreen,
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
        MapperSnapshot::Vrc6 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Vrc6 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if !state.irq.is_consistent() || !state.audio.is_consistent() {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.s.audio.resync();
        self.update_pages();
        Ok(())
    }
}

/// The chip's audio part, at mapper 24's register addresses.
impl ExpansionAudio for Vrc6 {
    fn decodes(&self, addr: u16, write: bool) -> bool {
        write && addr >= 0x8000 && Vrc6Audio::is_register(self.register(addr))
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
        let reg = self.register(addr);
        self.s.audio.write(reg, value, apu);
    }
}
