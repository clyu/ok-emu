//! Mapper 19: Namco 129 and Namco 163.
//!
//! Each register spans $800 bytes:
//!
//! * $4800: data port of the chip RAM, which holds the audio channels ([`Namco163Audio`]).
//! * $5000, $5800: IRQ counter: bits 0-7, and bits 8-14 with the enable in bit 7. They read
//!   back the running counter; writes acknowledge the IRQ.
//! * $8000-$BFFF: 1 KiB pattern-table banks at PPU $0000, $0400, ..., $1C00. Values $E0-$FF
//!   select a CIRAM page (bit 0) instead of CHR, unless bit 6 ($0000-$0FFF) or bit 7
//!   ($1000-$1FFF) of $E800 is set.
//! * $C000-$DFFF: the four nametables: values $E0-$FF select a CIRAM page (bit 0), others a
//!   1 KiB CHR page.
//! * $E000, $E800, $F000: 8 KiB PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5). $E000
//!   bit 6 stops the sound; $E800 bits 6-7 are the CIRAM enables above. $E000-$FFFF shows the
//!   last bank.
//! * $F800: PRG-RAM write protection: writes are enabled while bits 4-7 hold %0100, except in
//!   the 2 KiB windows of $6000-$7FFF whose bit (0-3) is set. The same write sets the chip
//!   RAM address.
//!
//! PRG-RAM is optional (8 KiB). With the battery flag, the battery keeps the chip RAM as well
//! as any PRG-RAM: NES 2.0 images give no PRG-NVRAM when the game saves in the chip RAM, 8 KiB
//! when it has both. The chip RAM follows the PRG-RAM in the battery data
//! ([`super::Mapper::board_nvram`]). The NES 2.0 submapper gives the mixing resistor
//! ([`Mixing`]). The deprecated submapper 1 is refused: it meant no sound and a battery for the
//! chip RAM, which submapper 2 with the battery flag and no PRG-NVRAM says.
//!
//! # PPU side
//!
//! The board can show CIRAM in the pattern tables and CHR in the nametables. Its nametables are
//! [`Nametable::Ciram`] pages, or [`Nametable::Board`] for CHR pages (read through
//! [`Namco163::nt_read`]). The PPU reads the pattern tables through [`Namco163::pattern_read`],
//! which needs CIRAM; the board's own [`Namco163::ppu_read`] only reads CHR. While the pattern
//! tables are all CHR and the nametables all CIRAM, as in most games, the PPU renders lines like
//! any other board's ([`Namco163::is_plain`]); otherwise it reads each 1 KiB page through
//! [`Namco163::paged_view`].
//!
//! # IRQ counter
//!
//! While enabled, every CPU cycle (M2) increments the 15-bit counter; the clock that brings it
//! to $7FFF asserts the IRQ, and the counter stops there. Like the Bandai boards' counter, it
//! is clocked lazily: the console brings it up to date before register accesses
//! ([`Namco163::run_cpu`]) and schedules an event for the IRQ ([`Namco163::irq_cycle`]).
//!
//! Not emulated: pin 22 ($E000 bit 7) and pin 44 ($F000 bits 6-7), the audio debug output that
//! writing $3F to $F000 selects, and the Namco 129's audio differences (its only game, Star
//! Wars, has no expansion audio).
//!
//! Reference: <https://www.nesdev.org/wiki/INES_Mapper_019>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_RAM_PAGE, PRG_ROM_PAGE, prg_ram_len};
use super::{ChrView, MapperError, MapperSnapshot, Nametable, PagedView, PpuPage};
use crate::apu::namco163::{Mixing, Namco163Audio};
use crate::apu::{Apu, ExpansionAudio};
use crate::arena::{Access, Arena, GUEST_PAGE_SIZE, Region};
use crate::cart::{Cartridge, Mirroring};

/// The IRQ counter's last value; it stops there.
const IRQ_END: u16 = 0x7FFF;

/// Registers, IRQ counter and chip RAM: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Namco163State {
    /// $8000-$BFFF: pattern-table banks.
    pub chr_banks: [u8; 8],
    /// $C000-$DFFF: nametable pages.
    pub nametables: [u8; 4],
    /// $E000, $E800, $F000 as written.
    pub prg_registers: [u8; 3],
    /// $F800 as written.
    pub protect: u8,
    /// The counter after the clocks of all CPU cycles before `irq_synced` (0-$7FFF).
    pub irq_counter: u16,
    pub irq_enabled: bool,
    /// IRQ output, held until $5000 or $5800 is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
    pub audio: Namco163Audio,
}

impl Namco163State {
    fn power_on(nametables: [u8; 4]) -> Self {
        Self {
            // The power-on contents are undefined; games set every bank before rendering.
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            nametables,
            prg_registers: [0, 1, 2],
            // Read-only until the game enables writes.
            protect: 0,
            irq_counter: 0,
            irq_enabled: false,
            irq_pending: false,
            irq_synced: 0,
            audio: Namco163Audio::new(),
        }
    }
}

/// Namco 129/163 board.
#[derive(Debug, Clone)]
pub struct Namco163 {
    /// Number of 8 KiB PRG-ROM banks.
    prg_banks: usize,
    pub(super) chr: Chr,
    prg_ram_len: usize,
    /// The battery keeps the chip RAM.
    battery: bool,
    mixing: Mixing,
    /// `mixing.gain()`.
    gain: f32,
    /// Nametable registers at power-on (from the header's mirroring).
    initial_nametables: [u8; 4],
    s: Box<Namco163State>,
    /// Where each 1 KiB page of PPU $0000-$2FFF lives (derived from `s`).
    pages: [PpuPage; 12],
    /// The pattern tables are all CHR and the nametables all CIRAM (derived from `s`).
    plain: bool,
}

impl Namco163 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        match h.submapper {
            1 => return Err(MapperError::Invalid("mapper 19 submapper 1 is deprecated; it is 2 with a battery")),
            6.. => return Err(MapperError::Invalid("unknown mapper 19 submapper")),
            _ => {}
        }
        if h.prg_rom_size == 0 || !h.prg_rom_size.is_multiple_of(0x2000) || h.prg_rom_size > 0x80000 {
            return Err(MapperError::Invalid("Namco 163 PRG-ROM must be 8-512 KiB in 8 KiB banks"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() < 0x400 {
            return Err(MapperError::Invalid("Namco 163 CHR memory must be at least 1 KiB"));
        }
        let prg_ram_len = prg_ram_len(cart)?;
        let initial_nametables = match h.mirroring {
            Mirroring::Horizontal => [0xE0, 0xE0, 0xE1, 0xE1],
            _ => [0xE0, 0xE1, 0xE0, 0xE1],
        };
        let mixing = Mixing::from_submapper(h.submapper);
        let mut m = Self {
            prg_banks: h.prg_rom_size / 0x2000,
            chr,
            prg_ram_len,
            battery: h.battery,
            mixing,
            gain: mixing.gain(),
            initial_nametables,
            s: Box::new(Namco163State::power_on(initial_nametables)),
            pages: [PpuPage::Ciram(0); 12],
            plain: true,
        };
        m.update_pages();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        19
    }

    pub fn name(&self) -> &'static str {
        "Namco 163"
    }

    /// Registers, IRQ counter and chip RAM.
    pub fn state(&self) -> &Namco163State {
        &self.s
    }

    /// How loud the board mixes the audio.
    pub fn mixing(&self) -> Mixing {
        self.mixing
    }

    /// Power-on register state. A battery-backed chip RAM keeps its contents.
    pub fn power_on(&mut self) {
        let mut audio = std::mem::take(&mut self.s.audio);
        if self.battery {
            audio.power_on_keeping_ram();
        } else {
            audio = Namco163Audio::new();
        }
        *self.s = Namco163State { audio, ..Namco163State::power_on(self.initial_nametables) };
        self.update_pages();
    }

    /// The chip RAM if the battery keeps it.
    pub fn nvram(&self) -> &[u8] {
        if self.battery { &self.s.audio.ram } else { &[] }
    }

    pub fn nvram_mut(&mut self) -> &mut [u8] {
        if self.battery { &mut self.s.audio.ram } else { &mut [] }
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) shown at $8000, $A000, $C000 or $E000 (`slot` 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        match slot {
            0..=2 => usize::from(self.s.prg_registers[slot] & 0x3F) % self.prg_banks,
            _ => self.prg_banks - 1,
        }
    }

    /// Can the CPU write the 2 KiB PRG-RAM window `window` (0-3, from $6000)?
    pub fn prg_ram_writable(&self, window: usize) -> bool {
        self.s.protect >> 4 == 0b0100 && self.s.protect >> window & 1 == 0
    }

    fn map_prg_ram(&self, arena: &mut Arena) -> io::Result<()> {
        if self.prg_ram_len == 0 {
            return arena.unmap(PRG_RAM_PAGE, 4);
        }
        for i in 0..4 {
            let access = if self.prg_ram_writable(i) { Access::ReadWrite } else { Access::Read };
            arena.map(PRG_RAM_PAGE + i, 1, Region::PrgRam, (i * GUEST_PAGE_SIZE) % self.prg_ram_len, access)?;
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

    /// Where pattern-table register `value` puts its window: `high` for $1000-$1FFF.
    fn pattern_page(&self, value: u8, high: bool) -> PpuPage {
        let ciram_disabled = self.s.prg_registers[1] & if high { 0x80 } else { 0x40 } != 0;
        if value >= 0xE0 && !ciram_disabled { PpuPage::Ciram(value & 1) } else { self.chr_page(value) }
    }

    fn chr_page(&self, value: u8) -> PpuPage {
        PpuPage::Chr((usize::from(value) % (self.chr.len() / 0x400) * 0x400) as u32)
    }

    fn update_pages(&mut self) {
        for w in 0..8 {
            self.pages[w] = self.pattern_page(self.s.chr_banks[w], w >= 4);
        }
        for n in 0..4 {
            let v = self.s.nametables[n];
            self.pages[8 + n] = if v >= 0xE0 { PpuPage::Ciram(v & 1) } else { self.chr_page(v) };
        }
        self.plain = self.pages[..8].iter().all(|p| matches!(p, PpuPage::Chr(_)))
            && self.pages[8..].iter().all(|p| matches!(p, PpuPage::Ciram(_)));
    }

    // ------------------------------------------------------------------ CPU side

    /// Register write. The console has clocked the counter up to this cycle
    /// ([`Namco163::run_cpu`]) and has passed the audio its registers ([`ExpansionAudio`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        let result = match addr {
            0x5000..=0x57FF => {
                s.irq_counter = s.irq_counter & 0x7F00 | u16::from(value);
                s.irq_pending = false;
                Ok(())
            }
            0x5800..=0x5FFF => {
                s.irq_counter = s.irq_counter & 0x00FF | u16::from(value & 0x7F) << 8;
                s.irq_enabled = value & 0x80 != 0;
                s.irq_pending = false;
                Ok(())
            }
            0x8000..=0xBFFF => {
                s.chr_banks[usize::from((addr - 0x8000) >> 11)] = value;
                self.update_pages();
                Ok(())
            }
            0xC000..=0xDFFF => {
                s.nametables[usize::from((addr - 0xC000) >> 11)] = value;
                self.update_pages();
                Ok(())
            }
            0xE000..=0xF7FF => {
                s.prg_registers[usize::from((addr - 0xE000) >> 11)] = value;
                self.update_pages();
                self.map_prg_rom(arena)
            }
            0xF800..=0xFFFF => {
                s.protect = value;
                self.map_prg_ram(arena)
            }
            // The audio's data port, and writes to protected PRG-RAM.
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("Namco 163 bank switch failed: {e}");
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR and nametable banks, and the CIRAM
    /// enables in $E800.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        matches!(addr, 0x8000..=0xDFFF | 0xE800..=0xEFFF)
    }

    /// Is `addr` one of the IRQ counter registers (see [`super::Mapper::read_sees_cpu_counter`])?
    #[inline]
    pub fn reads_counter(addr: u16) -> bool {
        matches!(addr, 0x5000..=0x5FFF)
    }

    /// Reads of the IRQ counter. The console has clocked it up to this cycle.
    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    pub fn cpu_peek(&self, addr: u16, _open_bus: u8) -> Option<u8> {
        let s = &self.s;
        match addr {
            0x5000..=0x57FF => Some(s.irq_counter as u8),
            0x5800..=0x5FFF => Some((s.irq_counter >> 8) as u8 | u8::from(s.irq_enabled) << 7),
            _ => None,
        }
    }

    // ------------------------------------------------------------------ PPU side

    /// The pattern tables and nametables are all as on other boards: CHR and CIRAM.
    #[inline]
    pub fn is_plain(&self) -> bool {
        self.plain
    }

    /// PPU $0000-$2FFF as currently mapped.
    #[inline]
    pub fn paged_view(&self) -> PagedView<'_> {
        self.chr.paged_view(&self.pages)
    }

    /// Pattern-table read ($0000-$1FFF); `ciram` is the PPU's nametable RAM.
    #[inline]
    pub fn pattern_read(&self, addr: u16, ciram: &[u8]) -> u8 {
        self.paged_view().read(ciram, addr & 0x1FFF)
    }

    /// Pattern-table write: CHR-RAM, or CIRAM where the window shows it.
    pub fn pattern_write(&mut self, addr: u16, value: u8, ciram: &mut [u8]) {
        let off = usize::from(addr & 0x3FF);
        match self.pages[usize::from(addr >> 10) & 7] {
            PpuPage::Chr(base) => self.chr.write_at(base as usize + off, value),
            PpuPage::Ciram(page) => ciram[usize::from(page) * 0x400 + off] = value,
        }
    }

    /// CHR read of a pattern window; windows that show CIRAM read 0 (the PPU reads those
    /// through [`Namco163::pattern_read`]).
    #[inline]
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.ppu_peek(addr)
    }

    #[inline]
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        match self.pages[usize::from(addr >> 10) & 7] {
            PpuPage::Chr(base) => self.chr.peek(base as usize + usize::from(addr & 0x3FF)),
            PpuPage::Ciram(_) => 0,
        }
    }

    /// CHR write of a pattern window; windows that show CIRAM ignore it (see
    /// [`Namco163::pattern_write`]).
    #[inline]
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        if let PpuPage::Chr(base) = self.pages[usize::from(addr >> 10) & 7] {
            self.chr.write_at(base as usize + usize::from(addr & 0x3FF), value);
        }
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    /// The CHR windows of the pattern tables; windows that show CIRAM read CHR page 0 here.
    /// The PPU uses this view only while [`Namco163::is_plain`].
    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        self.chr.view(std::array::from_fn(|w| match self.pages[w] {
            PpuPage::Chr(base) => base as usize,
            PpuPage::Ciram(_) => 0,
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

    /// Where 1 KiB page `page` of PPU $0000-$2FFF lives (0-7: pattern tables, 8-11:
    /// nametables).
    pub fn ppu_page(&self, page: usize) -> PpuPage {
        self.pages[page]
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

    /// The closest standard arrangement of the nametables; FourScreen for any other, and for
    /// nametables in CHR.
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
        self.s.irq_pending
    }

    /// Clock the counter for every CPU cycle before `cycles`.
    #[inline]
    pub fn run_cpu(&mut self, cycles: u64) {
        let s = &mut self.s;
        let Some(n) = cycles.checked_sub(s.irq_synced).filter(|&n| n > 0) else { return };
        s.irq_synced = cycles;
        if !s.irq_enabled || s.irq_counter == IRQ_END {
            return;
        }
        if n >= u64::from(IRQ_END - s.irq_counter) {
            s.irq_counter = IRQ_END;
            s.irq_pending = true;
        } else {
            s.irq_counter += n as u16;
        }
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if the
    /// counter is running.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.irq_enabled && s.irq_counter != IRQ_END).then(|| s.irq_synced + u64::from(IRQ_END - s.irq_counter))
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if !s.irq_enabled {
            return s.irq_counter;
        }
        let n = cycles.saturating_sub(s.irq_synced);
        (u64::from(s.irq_counter) + n).min(u64::from(IRQ_END)) as u16
    }

    /// The first CPU cycle after `read` in which a read of counter register `addr` sees
    /// another value than a read in cycle `read`, if no write reaches the counter in between;
    /// the counter must not have been clocked past that read ([`Namco163::run_cpu`]). $5000
    /// shows bits 0-7, which change with every clock, and $5800 bits 8-14 and the enable,
    /// which change once in 256 clocks, until the counter stops at $7FFF.
    pub fn counter_steady_until(&self, addr: u16, read: u64) -> u64 {
        // A read in cycle q sees the counter after the clocks of the cycles before q + 1.
        let seen = self.irq_counter_at(read + 1);
        if !self.s.irq_enabled || seen == IRQ_END {
            return u64::MAX;
        }
        // In $7F00-$7FFE the high bits stay: the bound is early, which only costs time.
        let clocks = if addr < 0x5800 { 1 } else { 0x100 - u64::from(seen & 0xFF) };
        read + clocks
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Namco163 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Namco163 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if !state.audio.is_consistent() || state.irq_counter > IRQ_END {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.s.audio.resync();
        self.update_pages();
        Ok(())
    }
}

/// The chip's audio part, with the board's mixing.
impl ExpansionAudio for Namco163 {
    fn decodes(&self, addr: u16, write: bool) -> bool {
        Namco163Audio::decodes(addr, write)
    }

    fn run_until(&mut self, target: u64, apu: &mut Apu) {
        self.s.audio.run_until(target, apu, self.gain);
    }

    fn read(&mut self, addr: u16) -> Option<u8> {
        self.s.audio.read(addr)
    }

    fn peek(&self, addr: u16) -> Option<u8> {
        self.s.audio.peek(addr)
    }

    /// The channels store their phases in the RAM as they run.
    fn peek_at(&self, addr: u16, target: u64, apu: &mut Apu) -> Option<u8> {
        let mut audio = self.s.audio.clone();
        audio.run_until(target, apu, self.gain);
        audio.peek(addr)
    }

    fn write(&mut self, addr: u16, value: u8, apu: &mut Apu) {
        self.s.audio.write(addr, value, apu, self.gain);
    }
}
