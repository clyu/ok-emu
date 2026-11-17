//! Mapper 68: Sunsoft-4.
//!
//! The chip decodes A12-A15 of $8000-$FFFF, so each register fills its 4 KiB:
//!
//! * $8000, $9000, $A000, $B000: the 2 KiB CHR banks at PPU $0000, $0800, $1000 and $1800.
//! * $C000, $D000: the 1 KiB CHR-ROM banks that take the place of CIRAM pages 0 and 1 while
//!   the nametables show CHR. Bit 7 is ignored and taken as set, so they come from the last
//!   128 KiB of a 256 KiB CHR-ROM.
//! * $E000: bits 0-1 the mirroring (vertical, horizontal, single-screen page 0 and 1), bit 4
//!   puts CHR-ROM in the nametables instead of CIRAM. The mirroring arranges the two pages
//!   either way: in CHR mode, $C000 maps page 0 and $D000 page 1.
//! * $F000: bits 0-3 the 16 KiB PRG-ROM bank at $8000, bit 4 enables the PRG-RAM at $6000
//!   (8 KiB, optional; open bus while disabled). $C000 shows the last bank.
//!
//! The power-on contents of the registers are not documented; the games set every bank
//! before using it, and their reset code is in the fixed bank.
//!
//! While CHR shows in the nametables, the PPU renders lines through [`Sunsoft4::paged_view`]
//! and reads the nametables through [`Sunsoft4::nt_read`].
//!
//! # Nantettatte!! Baseball (submapper 1)
//!
//! Its cartridge takes a second, smaller one on top (the Ko-Game Cassettes), which holds an
//! option ROM and a licensing chip. $F000 then has three bank bits; bit 3 set shows the
//! internal ROM (at most 128 KiB) at $8000, bit 3 clear the option ROM. The fixed bank at
//! $C000 is the last bank of the internal ROM. NES 2.0 images put the option ROM after the
//! internal ROM's 128 KiB; an image without it is the cartridge alone, where the option ROM
//! reads as open bus. Both known option ROMs hold 16 KiB, mirrored across the 128 KiB.
//!
//! The licensing chip watches PRG-RAM's chip enables: a write to $6000-$7FFF while $F000
//! bit 4 disables the RAM restarts its timer, and the option ROM answers reads only until
//! the timer runs out, [`LICENSE_CYCLES`] CPU cycles later; afterwards it is open bus until
//! the next such write. The game checks both: it restarts the timer, waits, and reads the
//! "SUNSOFT" signature at the end of the option ROM over and over, in rounds of 61 cycles,
//! until it disappears, which has to happen in the 255th round. At power-on the timer has run
//! out.
//!
//! The console tells the board the CPU cycle of each access that the timer matters to
//! ([`Sunsoft4::run_cpu`]): writes to the board (the registers, and $6000-$7FFF while the RAM
//! is disabled), and reads of the option ROM, which is mapped without access so that they
//! take the slow path ([`Sunsoft4::reads_option_rom`]).
//!
//! Reference: <https://www.nesdev.org/wiki/Sunsoft_4>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram_with, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot, Nametable, PagedView, PpuPage};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// $E000 bit 4: the nametables show CHR-ROM.
pub const CHR_NAMETABLES: u8 = 0x10;
/// $F000 bit 4: PRG-RAM enabled (on submapper 1, also: the licensing chip ignores $6000).
pub const PRG_RAM_ENABLE: u8 = 0x10;
/// $F000 bit 3 on submapper 1: $8000 shows the internal ROM, not the option ROM.
pub const INTERNAL_ROM: u8 = 0x08;
/// CPU cycles from the one of a write to $6000-$7FFF (PRG-RAM disabled) to the first in which
/// the option ROM of submapper 1 no longer answers: 1024 x 105, the wiki's most likely value.
/// The game accepts 107507 to 107567, counted this way: a timer that runs out after the last
/// read of the 254th round of its signature reads, and by the last read of the 255th. The wiki
/// gives the same 60-cycle window as 107516 to 107575, counted from elsewhere.
pub const LICENSE_CYCLES: u64 = 107_520;

/// Size of the internal ROM on submapper 1 when the image holds an option ROM too.
const INTERNAL_MAX: usize = 0x20000;

/// Registers and the licensing timer: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sunsoft4State {
    /// $8000-$B000: 2 KiB CHR banks.
    pub chr_banks: [u8; 4],
    /// $C000, $D000: 1 KiB CHR-ROM banks of nametable pages 0 and 1 (bits 0-6).
    pub nt_banks: [u8; 2],
    /// $E000: bits 0-1 the mirroring, bit 4 CHR-ROM nametables.
    pub control: u8,
    /// $F000: the PRG bank (bits 0-3; on submapper 1, bits 0-2 and the internal ROM in bit 3)
    /// and PRG-RAM enable (bit 4).
    pub prg: u8,
    /// Submapper 1: the CPU cycle count at which the licensing timer runs out; the option
    /// ROM answers reads in the cycles before it.
    pub license_until: u64,
}

impl Sunsoft4State {
    fn power_on() -> Self {
        Self { chr_banks: [0; 4], nt_banks: [0; 2], control: 0, prg: 0, license_until: 0 }
    }
}

/// What $8000-$BFFF shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrgWindow {
    /// A 16 KiB bank of the internal ROM (submapper 0: of all of PRG-ROM).
    Internal(usize),
    /// The 16 KiB of the option ROM (submapper 1) from this offset, if the image has one.
    Option(Option<usize>),
}

/// Sunsoft-4 board.
#[derive(Debug, Clone)]
pub struct Sunsoft4 {
    /// Submapper 1: Nantettatte!! Baseball's licensing chip and option ROM slot.
    dual: bool,
    /// Number of 16 KiB banks of the internal ROM (a power of two).
    prg_banks: usize,
    /// The option ROM, also mapped (without access) after the internal ROM's 128 KiB in the
    /// PRG-ROM region, where debugger peeks see it.
    option_rom: Option<Box<[u8]>>,
    pub(super) chr: Chr,
    prg_ram_len: usize,
    s: Sunsoft4State,
    /// Where each 1 KiB page of PPU $0000-$2FFF lives (derived from `s`).
    pages: [PpuPage; 12],
    /// The CPU cycle count after the access in progress, as the console last reported it
    /// ([`Sunsoft4::run_cpu`]). Not saved: the console reports it before every access that
    /// uses it, and compiled code skips dummy reads of the option ROM that the interpreter
    /// reports, so a saved value would differ between the engines.
    cycles: u64,
}

impl Sunsoft4 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let dual = match h.submapper {
            0 => false,
            1 => true,
            _ => return Err(MapperError::Invalid("unknown Sunsoft-4 submapper")),
        };
        let len = h.prg_rom_size;
        let (internal, option) = if dual && len > INTERNAL_MAX { (INTERNAL_MAX, len - INTERNAL_MAX) } else { (len, 0) };
        let max = if dual { INTERNAL_MAX } else { 0x40000 };
        if !(internal.is_power_of_two() && (0x4000..=max).contains(&internal)) {
            return Err(MapperError::Invalid(if dual {
                "Sunsoft-4 NTB-ROM PRG-ROM must be a power of two from 16 to 128 KiB, or 128 KiB and an option ROM"
            } else {
                "Sunsoft-4 PRG-ROM must be a power of two from 16 to 256 KiB"
            }));
        }
        if option != 0 && !(option.is_power_of_two() && (0x4000..=0x20000).contains(&option)) {
            return Err(MapperError::Invalid("Sunsoft-4 option ROM must be a power of two from 16 to 128 KiB"));
        }
        let chr = Chr::new(cart)?;
        if !(0x800..=0x40000).contains(&chr.len()) {
            return Err(MapperError::Invalid("Sunsoft-4 CHR memory must be from 2 to 256 KiB"));
        }
        let mut m = Self {
            dual,
            prg_banks: internal / 0x4000,
            option_rom: (option != 0).then(|| cart.prg_rom[internal..].into()),
            chr,
            prg_ram_len: prg_ram_len(cart)?,
            s: Sunsoft4State::power_on(),
            pages: [PpuPage::Ciram(0); 12],
            cycles: 0,
        };
        m.update_pages();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        68
    }

    pub fn name(&self) -> &'static str {
        if self.dual { "Sunsoft-4 (NTB-ROM)" } else { "Sunsoft-4" }
    }

    /// Registers and the licensing timer.
    pub fn state(&self) -> &Sunsoft4State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Sunsoft4State::power_on();
        self.update_pages();
    }

    /// Submapper 1, with an option ROM in the image: the board has a licensing timer.
    #[inline]
    pub fn has_option_rom(&self) -> bool {
        self.option_rom.is_some()
    }

    // ------------------------------------------------------------------ banking

    /// What $8000-$BFFF shows.
    pub fn prg_window(&self) -> PrgWindow {
        let r = usize::from(self.s.prg);
        if !self.dual {
            return PrgWindow::Internal(r & 0x0F & (self.prg_banks - 1));
        }
        if self.s.prg & INTERNAL_ROM != 0 {
            return PrgWindow::Internal(r & 7 & (self.prg_banks - 1));
        }
        PrgWindow::Option(self.option_rom.as_ref().map(|rom| ((r & 7) * 0x4000) & (rom.len() - 1)))
    }

    /// 16 KiB PRG-ROM bank shown at $8000 or $C000 (`slot` 0-1), counted from the start of
    /// the image; `None` for the option ROM's open bus.
    pub fn prg_bank(&self, slot: usize) -> Option<usize> {
        match (slot, self.prg_window()) {
            (0, PrgWindow::Internal(bank)) => Some(bank),
            (0, PrgWindow::Option(offset)) => offset.map(|off| (INTERNAL_MAX + off) / 0x4000),
            _ => Some(self.prg_banks - 1),
        }
    }

    /// PRG-RAM reads and writes are enabled ($F000 bit 4).
    pub fn prg_ram_enabled(&self) -> bool {
        self.s.prg & PRG_RAM_ENABLE != 0
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        let access = if self.prg_ram_enabled() { Access::ReadWrite } else { Access::None };
        map_prg_ram_with(arena, self.prg_ram_len, access)
    }

    fn map_prg_rom(&self, arena: &mut Arena) -> io::Result<()> {
        match self.prg_window() {
            PrgWindow::Internal(bank) => {
                arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, bank * 0x4000, Access::Read)?
            }
            // Without access: reads take the slow path, where the licensing timer decides.
            PrgWindow::Option(Some(off)) => {
                arena.map(PRG_ROM_PAGE, PAGES_PER_16K, Region::PrgRom, INTERNAL_MAX + off, Access::None)?
            }
            PrgWindow::Option(None) => arena.unmap(PRG_ROM_PAGE, PAGES_PER_16K)?,
        }
        let last = (self.prg_banks - 1) * 0x4000;
        arena.map(PRG_ROM_PAGE + PAGES_PER_16K, PAGES_PER_16K, Region::PrgRom, last, Access::Read)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_prg_ram(arena)?;
        self.map_prg_rom(arena)
    }

    /// The 1 KiB CHR page of bank `bank`, wrapped to the memory.
    fn chr_page(&self, bank: usize) -> PpuPage {
        PpuPage::Chr((bank & (self.chr.len() / 0x400 - 1)) as u32 * 0x400)
    }

    /// The nametable page (0 or 1) that each of the four nametables shows.
    pub fn nametable_pages(&self) -> [u8; 4] {
        match self.s.control & 3 {
            0 => [0, 1, 0, 1],
            1 => [0, 0, 1, 1],
            2 => [0; 4],
            _ => [1; 4],
        }
    }

    /// The nametables show CHR-ROM ($E000 bit 4).
    pub fn chr_nametables(&self) -> bool {
        self.s.control & CHR_NAMETABLES != 0
    }

    fn update_pages(&mut self) {
        for w in 0..8 {
            self.pages[w] = self.chr_page(usize::from(self.s.chr_banks[w / 2]) * 2 + (w & 1));
        }
        let chr = self.chr_nametables();
        for (n, page) in self.nametable_pages().into_iter().enumerate() {
            self.pages[8 + n] = if chr {
                self.chr_page(usize::from(0x80 | self.s.nt_banks[usize::from(page)]))
            } else {
                PpuPage::Ciram(page)
            };
        }
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write, or a write to $6000-$7FFF that disabled or missing PRG-RAM rejected. On
    /// boards with the licensing timer, the console has reported the cycle
    /// ([`Sunsoft4::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        let result = match addr {
            0x6000..=0x7FFF => {
                if self.option_rom.is_some() && s.prg & PRG_RAM_ENABLE == 0 {
                    s.license_until = self.cycles + LICENSE_CYCLES;
                }
                Ok(())
            }
            0x8000..=0xBFFF => {
                s.chr_banks[usize::from(addr >> 12) - 8] = value;
                self.update_pages();
                Ok(())
            }
            0xC000..=0xDFFF => {
                s.nt_banks[usize::from(addr >> 12) - 0xC] = value & 0x7F;
                self.update_pages();
                Ok(())
            }
            0xE000..=0xEFFF => {
                s.control = value & (CHR_NAMETABLES | 3);
                self.update_pages();
                Ok(())
            }
            0xF000..=0xFFFF => {
                s.prg = value & 0x1F;
                self.map_prg_ram(arena).and_then(|()| self.map_prg_rom(arena))
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("Sunsoft-4 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR and nametable registers.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        (0x8000..0xF000).contains(&addr)
    }

    /// Does a CPU read of `addr` reach the option ROM, which the licensing timer gates (see
    /// [`super::Mapper::read_sees_cpu_counter`])?
    #[inline]
    pub fn reads_option_rom(&self, addr: u16) -> bool {
        (0x8000..0xC000).contains(&addr) && matches!(self.prg_window(), PrgWindow::Option(Some(_)))
    }

    /// Reads of the option ROM, which answers until the licensing timer runs out. The console
    /// has reported the cycle ([`Sunsoft4::run_cpu`]).
    pub fn cpu_read(&mut self, addr: u16, _open_bus: u8) -> Option<u8> {
        if !self.reads_option_rom(addr) || self.cycles >= self.s.license_until {
            return None;
        }
        let PrgWindow::Option(Some(off)) = self.prg_window() else { return None };
        self.option_rom.as_ref().map(|rom| rom[off + usize::from(addr & 0x3FFF)])
    }

    /// Debugger peeks see the option ROM through the arena, timer or not.
    pub fn cpu_peek(&self, _addr: u16, _open_bus: u8) -> Option<u8> {
        None
    }

    /// The console's report of the CPU cycle count after the access in progress.
    #[inline]
    pub fn run_cpu(&mut self, cycles: u64) {
        self.cycles = cycles;
    }

    /// Does the option ROM answer reads at CPU cycle count `cycles` (for debuggers)?
    pub fn option_rom_answers(&self, cycles: u64) -> bool {
        self.has_option_rom() && cycles < self.s.license_until
    }

    // ------------------------------------------------------------------ PPU side

    /// The nametables are all CIRAM.
    #[inline]
    pub fn is_plain(&self) -> bool {
        !self.chr_nametables()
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

    /// 2 KiB CHR bank shown in window `w` (0-3) of the pattern tables.
    pub fn chr_bank(&self, w: usize) -> usize {
        usize::from(self.s.chr_banks[w]) & (self.chr.len() / 0x800 - 1)
    }

    #[inline]
    fn chr_offset(&self, addr: u16) -> usize {
        match self.pages[usize::from(addr >> 10) & 7] {
            PpuPage::Chr(base) => base as usize + usize::from(addr & 0x3FF),
            PpuPage::Ciram(_) => unreachable!("Sunsoft-4 pattern tables are CHR"),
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
            PpuPage::Ciram(_) => unreachable!("Sunsoft-4 pattern tables are CHR"),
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

    /// The arrangement of the two nametable pages, in CIRAM or in CHR-ROM.
    pub fn mirroring(&self) -> Mirroring {
        match self.s.control & 3 {
            0 => Mirroring::Vertical,
            1 => Mirroring::Horizontal,
            2 => Mirroring::SingleScreenLow,
            _ => Mirroring::SingleScreenHigh,
        }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Sunsoft4 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Sunsoft4 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        let consistent = state.nt_banks.iter().all(|&b| b <= 0x7F)
            && state.control & !(CHR_NAMETABLES | 3) == 0
            && state.prg <= 0x1F;
        if !consistent {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.update_pages();
        Ok(())
    }
}
