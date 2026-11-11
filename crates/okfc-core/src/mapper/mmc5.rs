//! Mapper 5: MMC5 (ExROM boards: EKROM, ELROM, ETROM, EWROM).
//!
//! # CPU side
//!
//! * $5100: PRG mode. $8000-$FFFF is one 32 KiB bank (mode 0), two 16 KiB banks (1), a 16 KiB
//!   and two 8 KiB banks (2) or four 8 KiB banks (3, the power-on mode).
//! * $5113-$5117: PRG banks in 8 KiB units. $6000-$7FFF always shows PRG-RAM ($5113),
//!   $E000-$FFFF always ROM ($5117); the windows in between show ROM when bit 7 of their
//!   register is set and PRG-RAM otherwise. Bigger banks ignore the low bank bits.
//! * $5102/$5103: PRG-RAM writes are enabled only while they hold 2 and 1.
//! * $5101: CHR mode (8, 4, 2 or 1 KiB pages); $5120-$512B: CHR banks; $5130: upper CHR bank
//!   bits, latched into a bank register when that register is written.
//! * $5104: ExRAM mode; $5105: nametable mapping; $5106/$5107: fill-mode tile and colour.
//! * $5200-$5202: vertical split; $5203/$5204: scanline IRQ; $5205/$5206: 8x8 multiplier.
//! * $5C00-$5FFF: 1 KiB ExRAM. $5000-$5015: audio ([`Mmc5Audio`]).
//!
//! PRG-RAM: the boards have 0, 8, 16 (two chips), 32 or 64 KiB, selected by bits 0-2 of a
//! bank number (bit 2 selects the chip). NES 2.0 headers give the size; iNES 1.0 headers
//! cannot, so those get the 64 KiB superset, which every game works with: none writes RAM
//! with one bank number and reads it back with another that a smaller board mirrors.
//!
//! # PPU side
//!
//! The MMC5 sits on the PPU bus and substitutes what the PPU reads:
//!
//! * Each nametable comes from CIRAM page 0 or 1, from ExRAM, or from "fill mode" (one tile
//!   and palette everywhere).
//! * With 8x16 sprites, background pattern fetches use the banks of $5128-$512B and sprite
//!   fetches those of $5120-$5127. With 8x8 sprites everything uses $5120-$5127.
//! * Extended attributes (ExRAM mode 1): the ExRAM byte at a tile's nametable offset gives
//!   the tile's palette (bits 6-7) and a 4 KiB CHR bank (bits 0-5, with $5130 above them).
//! * Vertical split: background tiles on one side of a tile threshold come from ExRAM used as
//!   a nametable, with their own vertical scroll ($5201) and 4 KiB CHR bank ($5202).
//! * Scanline detection: the two dummy nametable fetches at the end of a rendered line and
//!   the first fetch of the next line read the same address; the read after three equal
//!   nametable reads (the attribute fetch at dot 3) starts a line. The first one sets the
//!   "in frame" flag; later ones count lines and raise the IRQ when the count reaches $5203.
//!   The flag clears when the PPU stops reading for three CPU cycles (the post-render line,
//!   rendering turned off), when the CPU fetches the NMI vector, and when $2001 is written
//!   with rendering off.
//!
//! The chip tells sprite fetches from background fetches, and which tile a fetch belongs to,
//! by counting fetches since the start of the line. Here the PPU says what each rendering
//! read is for instead ([`Mmc5::fetch_nt`] and friends): the result is the same, and the
//! emulated PPU need not perform the garbage fetches that the count includes. The board
//! hears CPU writes to $2000 (sprite size) and $2001 (rendering off) on the bus.
//!
//! Every read of dot-by-dot rendering carries its PPU dot ([`crate::ppu::Ppu::dot_clock`]),
//! which is how the board notices that the PPU went idle. The batched renderer draws whole
//! lines, and the parts of lines between two CPU accesses, in which only the reads at either
//! end of a line can change what the board sees: it reports those ([`Mmc5::watch_line_start`],
//! [`Mmc5::watch_span_end`]) and leaves the board in the same state. On whole lines where the
//! board substitutes nothing, or only extended attributes, it reads CHR, CIRAM and ExRAM
//! directly ([`Mmc5::plain_line`], [`Mmc5::ext_attr_line`]).
//!
//! The scanline IRQ is predictable from the PPU position, like the MMC3's: the console asks
//! [`Mmc5::scanline_forecast`] and lets the PPU compute the dot ([`crate::ppu::Ppu::scanline_irq_time`]).
//!
//! Not emulated: the PCM read mode (see [`Mmc5Audio`]), the MMC5A additions ($5207-$520A,
//! $5800-$5BFF), the SL split wiring (the split uses the PPU's fine Y, as on Nintendo's
//! boards), and the effects of $2002 reads, $4014 writes and user code reads of $FFFA.
//!
//! Reference: <https://www.nesdev.org/wiki/MMC5>

use std::io;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_RAM_PAGE};
use super::{ChrView, MapperError, MapperSnapshot, Nametable, ScanlineForecast};
use crate::apu::mmc5::Mmc5Audio;
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, HeaderFormat, Mirroring};

/// A gap of this many PPU dots between two reads means the PPU stopped rendering: three CPU
/// cycles (M2 rises) without a read. Rendering never leaves gaps longer than 6 dots.
pub const IDLE_DOTS: u64 = 9;

/// See [`Mmc5::plain_line`].
#[derive(Debug, Clone, Copy)]
pub struct PlainLine<'a> {
    /// Background pattern tables (with 8x16 sprites, the banks of $5128-$512B).
    pub background: ChrView<'a>,
    /// Sprite pattern tables.
    pub sprites: ChrView<'a>,
    /// CIRAM page of each nametable.
    pub pages: [u8; 4],
}

/// See [`Mmc5::ext_attr_line`].
#[derive(Debug, Clone, Copy)]
pub struct ExtAttrLine<'a> {
    /// ExRAM: the byte at a tile's nametable offset gives its palette (bits 6-7) and 4 KiB
    /// CHR bank (bits 0-5).
    pub exram: &'a [u8],
    /// All of CHR memory (a power of two in size), which those banks index.
    pub chr: &'a [u8],
    /// $5130 as the bank bits above the six from ExRAM (bits 6-7 of a 4 KiB bank number).
    pub upper: usize,
    /// Sprite pattern tables.
    pub sprites: ChrView<'a>,
    /// CIRAM page of each nametable.
    pub pages: [u8; 4],
}

/// What the background fetches of the current tile read, decided at its nametable fetch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TileSource {
    /// The nametable and CHR banks as mapped.
    #[default]
    Normal,
    /// Vertical split: ExRAM entry `index` (row * 32 + column) is the tile.
    Split { index: u16 },
    /// Extended attributes: palette and 4 KiB CHR bank from this ExRAM byte.
    ExtAttr { byte: u8 },
}

/// Registers and PPU-bus tracking: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mmc5State {
    /// $5100 (0-3).
    pub prg_mode: u8,
    /// $5101 (0-3).
    pub chr_mode: u8,
    /// $5102, $5103 (low two bits).
    pub prg_ram_protect: [u8; 2],
    /// $5104 (0-3).
    pub exram_mode: u8,
    /// $5105: two bits per nametable ($2000 in bits 0-1).
    pub nametables: u8,
    /// $5106.
    pub fill_tile: u8,
    /// $5107 (0-3).
    pub fill_color: u8,
    /// $5113-$5117.
    pub prg_banks: [u8; 5],
    /// $5120-$512B, each with the $5130 bits it was written with in bits 8-9.
    pub chr_banks: [u16; 12],
    /// $5130 (0-3).
    pub chr_upper: u8,
    /// The last CHR bank register written was one of $5128-$512B (selects the banks that
    /// $2007 sees with 8x16 sprites).
    pub chr_last_b: bool,
    /// $5200: enable (bit 7), right side (bit 6), threshold in tiles (bits 0-4).
    pub split_control: u8,
    /// $5201.
    pub split_scroll: u8,
    /// $5202.
    pub split_bank: u8,
    /// $5203.
    pub irq_target: u8,
    /// $5204 bit 7.
    pub irq_enabled: bool,
    /// Set when the line count reaches $5203, whether or not the IRQ is enabled.
    pub irq_pending: bool,
    pub in_frame: bool,
    /// Lines counted since the frame started.
    pub scanline: u8,
    /// $5205, $5206.
    pub multiplicand: u8,
    pub multiplier: u8,
    /// Bit 5 of the last $2000 write: 8x16 sprites.
    pub sprite16: bool,
    pub exram: Vec<u8>,
    /// Address of the last PPU read (0 after the PPU went idle) and how many reads before it
    /// had the same nametable address.
    pub last_addr: u16,
    pub matches: u8,
    /// PPU dot of the last read.
    pub last_read: u64,
    /// Vertical scroll of the split region for the tiles being fetched.
    pub split_y: u8,
    pub tile: TileSource,
    pub audio: Mmc5Audio,
}

impl Mmc5State {
    fn power_on(nametables: u8) -> Self {
        Self {
            prg_mode: 3,
            // Undefined; 1 KiB pages and linear banks give an unbanked-looking layout.
            chr_mode: 3,
            prg_ram_protect: [1, 2],
            exram_mode: 3,
            nametables,
            fill_tile: 0,
            fill_color: 0,
            // Only $5117 has a power-on value; ROM banks elsewhere keep $8000-$DFFF readable.
            prg_banks: [0, 0xFF, 0xFF, 0xFF, 0xFF],
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7, 0, 1, 2, 3],
            chr_upper: 0,
            chr_last_b: false,
            split_control: 0,
            split_scroll: 0,
            split_bank: 0,
            irq_target: 0,
            irq_enabled: false,
            irq_pending: false,
            in_frame: false,
            scanline: 0,
            multiplicand: 0,
            multiplier: 0,
            sprite16: false,
            exram: vec![0; 0x400],
            last_addr: 0,
            matches: 0,
            last_read: 0,
            split_y: 0,
            tile: TileSource::Normal,
            audio: Mmc5Audio::new(),
        }
    }
}

/// What one 8 KiB CPU window shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrgWindow {
    /// PRG-ROM bank (8 KiB units).
    Rom(usize),
    /// PRG-RAM at this byte offset, or nothing (open bus) if no chip answers.
    Ram(Option<usize>),
}

/// MMC5 board.
#[derive(Debug, Clone)]
pub struct Mmc5 {
    /// Number of 8 KiB PRG-ROM banks.
    prg_banks: usize,
    prg_ram_len: usize,
    battery: Range<usize>,
    pub(super) chr: Chr,
    /// $5105 at power-on (from the header's mirroring; undefined on hardware).
    initial_nametables: u8,
    s: Mmc5State,
    /// Offsets into CHR memory of the 1 KiB windows of $0000-$1FFF as set by $5120-$5127
    /// (sprites, and everything with 8x8 sprites) and $5128-$512B (background with 8x16
    /// sprites); derived from `s`.
    chr_a: [usize; 8],
    chr_b: [usize; 8],
}

impl Mmc5 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        if h.prg_rom_size == 0 || !h.prg_rom_size.is_multiple_of(0x2000) {
            return Err(MapperError::Invalid("MMC5 PRG-ROM must be a multiple of 8 KiB"));
        }
        let chr = Chr::new(cart)?;
        let (prg_ram_len, battery) = if h.format == HeaderFormat::Nes20 {
            let len = h.total_prg_ram();
            if !matches!(len, 0 | 0x2000 | 0x4000 | 0x8000 | 0x10000 | 0x20000) {
                return Err(MapperError::Invalid("unsupported MMC5 PRG-RAM size"));
            }
            // The battery-backed RAM comes first: on two-chip boards it is the first chip.
            (len, 0..h.prg_nvram_size)
        } else {
            (0x10000, if h.battery { 0..0x10000 } else { 0..0 })
        };
        let initial_nametables = match h.mirroring {
            Mirroring::Horizontal => 0x50,
            _ => 0x44,
        };
        let mut m = Self {
            prg_banks: h.prg_rom_size / 0x2000,
            prg_ram_len,
            battery,
            chr,
            initial_nametables,
            s: Mmc5State::power_on(initial_nametables),
            chr_a: [0; 8],
            chr_b: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        5
    }

    pub fn name(&self) -> &'static str {
        "MMC5"
    }

    /// Registers and PPU-bus state.
    pub fn state(&self) -> &Mmc5State {
        &self.s
    }

    /// Power-on register state.
    pub fn power_on(&mut self) {
        self.s = Mmc5State::power_on(self.initial_nametables);
        self.update_chr();
    }

    /// The console's reset button: the MMC5 notices it and resets the registers that have a
    /// defined reset value. The caller re-applies the mappings.
    pub fn reset(&mut self) {
        let s = &mut self.s;
        s.prg_mode = 3;
        s.prg_ram_protect = [1, 2];
        s.exram_mode = 3;
        s.prg_banks[4] = 0xFF;
        s.chr_upper = 0;
        s.split_control = 0;
        s.split_scroll = 0;
        s.irq_enabled = false;
        s.audio.reset();
    }

    /// PRG-RAM size in bytes (see the module documentation).
    pub fn prg_ram_size(&self) -> usize {
        self.prg_ram_len
    }

    /// The bytes of PRG-RAM that the battery keeps.
    pub fn battery_prg_ram(&self) -> Range<usize> {
        self.battery.clone()
    }

    // ------------------------------------------------------------------ PRG banking

    /// What 8 KiB window `slot` shows (0 = $6000, 1 = $8000, ... 4 = $E000).
    pub fn prg_window(&self, slot: usize) -> PrgWindow {
        let s = &self.s;
        if slot == 0 {
            return PrgWindow::Ram(self.ram_offset(s.prg_banks[0]));
        }
        // Register ($5113 + reg), the bank bits it ignores, and the window's 8 KiB part of a
        // bigger bank.
        let (reg, ignored, part) = match (slot, s.prg_mode) {
            (_, 0) => (4, 3, slot - 1),
            (1 | 2, 1 | 2) => (2, 1, slot - 1),
            (3 | 4, 1) => (4, 1, slot - 3),
            _ => (slot, 0, 0),
        };
        let value = s.prg_banks[reg];
        let bank = (value & 0x7F & !ignored) | part as u8;
        if reg == 4 || value & 0x80 != 0 {
            PrgWindow::Rom(usize::from(bank) % self.prg_banks)
        } else {
            PrgWindow::Ram(self.ram_offset(bank))
        }
    }

    /// Byte offset of PRG-RAM bank `bank`, or `None` where the board has no chip.
    fn ram_offset(&self, bank: u8) -> Option<usize> {
        let bank = usize::from(bank);
        match self.prg_ram_len {
            0 => None,
            // Two 8 KiB chips (ETROM): bit 2 selects the chip.
            0x4000 => Some((bank >> 2 & 1) * 0x2000),
            // One chip, enabled while bit 2 is clear (EKROM, EWROM).
            len @ (0x2000 | 0x8000) => (bank & 4 == 0).then(|| bank * 0x2000 % len),
            len => Some(bank * 0x2000 % len),
        }
    }

    fn prg_ram_writable(&self) -> bool {
        self.s.prg_ram_protect == [2, 1]
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        let ram = if self.prg_ram_writable() { Access::ReadWrite } else { Access::Read };
        for slot in 0..5 {
            let page = PRG_RAM_PAGE + slot * PAGES_PER_8K;
            match self.prg_window(slot) {
                PrgWindow::Rom(bank) => arena.map(page, PAGES_PER_8K, Region::PrgRom, bank * 0x2000, Access::Read)?,
                PrgWindow::Ram(Some(off)) => arena.map(page, PAGES_PER_8K, Region::PrgRam, off, ram)?,
                PrgWindow::Ram(None) => arena.unmap(page, PAGES_PER_8K)?,
            }
        }
        Ok(())
    }

    fn remap(&self, arena: &mut Arena) {
        if let Err(e) = self.apply_mappings(arena) {
            // Only fails if the host refuses to mmap; nothing sensible to recover.
            panic!("MMC5 bank switch failed: {e}");
        }
    }

    // ------------------------------------------------------------------ CHR banking

    fn update_chr(&mut self) {
        let r = &self.s.chr_banks;
        let len = self.chr.len();
        // Banks count in units of the page size; they wrap at the CHR size.
        let at = |bank: u16, unit: usize, sub: usize| (usize::from(bank) * unit + sub * 0x400) % len;
        for i in 0..8 {
            (self.chr_a[i], self.chr_b[i]) = match self.s.chr_mode {
                0 => (at(r[7], 0x2000, i), at(r[11], 0x2000, i)),
                1 => (at(r[3 + (i & 4)], 0x1000, i & 3), at(r[11], 0x1000, i & 3)),
                2 => (at(r[1 + (i & 6)], 0x800, i & 1), at(r[9 + (i & 2)], 0x800, i & 1)),
                _ => (at(r[i], 0x400, 0), at(r[8 + (i & 3)], 0x400, 0)),
            };
        }
    }

    /// The windows that $2007 accesses see: with 8x16 sprites, the set written last.
    fn io_windows(&self) -> &[usize; 8] {
        if self.s.sprite16 && self.s.chr_last_b { &self.chr_b } else { &self.chr_a }
    }

    // ------------------------------------------------------------------ CPU side

    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        let s = &mut self.s;
        match addr {
            0x5100 => {
                s.prg_mode = value & 3;
                self.remap(arena);
            }
            0x5101 => {
                s.chr_mode = value & 3;
                self.update_chr();
            }
            0x5102 | 0x5103 => {
                s.prg_ram_protect[usize::from(addr & 1)] = value & 3;
                self.remap(arena);
            }
            0x5104 => s.exram_mode = value & 3,
            0x5105 => s.nametables = value,
            0x5106 => s.fill_tile = value,
            0x5107 => s.fill_color = value & 3,
            0x5113..=0x5117 => {
                s.prg_banks[usize::from(addr - 0x5113)] = value;
                self.remap(arena);
            }
            0x5120..=0x512B => {
                let i = usize::from(addr - 0x5120);
                s.chr_banks[i] = u16::from(value) | u16::from(s.chr_upper) << 8;
                s.chr_last_b = i >= 8;
                self.update_chr();
            }
            0x5130 => s.chr_upper = value & 3,
            0x5200 => s.split_control = value,
            0x5201 => s.split_scroll = value,
            0x5202 => s.split_bank = value,
            0x5203 => s.irq_target = value,
            0x5204 => s.irq_enabled = value & 0x80 != 0,
            0x5205 => s.multiplicand = value,
            0x5206 => s.multiplier = value,
            0x5C00..=0x5FFF => {
                let i = usize::from(addr & 0x3FF);
                match s.exram_mode {
                    // While the MMC5 uses ExRAM for rendering, the CPU can only write it during
                    // rendering; at other times the write stores 0.
                    0 | 1 => s.exram[i] = if s.in_frame { value } else { 0 },
                    2 => s.exram[i] = value,
                    _ => {}
                }
            }
            // Audio registers (handled by the console with the APU), unused registers, and
            // writes to ROM or protected PRG-RAM that the page protection rejected.
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]. PRG banking, RAM protection, the multiplier
    /// and audio do not show on the PPU side; everything else does or feeds the IRQ.
    ///
    /// ExRAM is PPU-side only in modes 0 and 1, where the PPU may read it and a write stores
    /// 0 outside a frame. In modes 2 and 3 the PPU never sees it (nametables mapped to it read
    /// as zeros, no split or extended attributes), and a later switch back to 0 or 1 is itself
    /// a synchronised write. Games that keep data there in mode 2 (Metal Slader Glory) write
    /// it often during rendering, and catching the PPU up for each would cost a scanline of
    /// dot-by-dot rendering each time.
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        match addr {
            0x5101 | 0x5104..=0x5107 | 0x5120..=0x5130 | 0x5200..=0x5204 => true,
            0x5C00..=0x5FFF => self.s.exram_mode <= 1,
            _ => false,
        }
    }

    /// See [`super::Mapper::read_reaches_ppu`]: the IRQ status depends on the PPU's reads.
    pub fn read_reaches_ppu(&self, addr: u16) -> bool {
        addr == 0x5204
    }

    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        let v = self.cpu_peek(addr, open_bus);
        if addr == 0x5204 {
            self.s.irq_pending = false;
        }
        v
    }

    pub fn cpu_peek(&self, addr: u16, _open_bus: u8) -> Option<u8> {
        let s = &self.s;
        let product = u16::from(s.multiplicand) * u16::from(s.multiplier);
        match addr {
            0x5204 => Some(u8::from(s.irq_pending) << 7 | u8::from(s.in_frame) << 6),
            0x5205 => Some(product as u8),
            0x5206 => Some((product >> 8) as u8),
            // Modes 0 and 1 leave ExRAM to the PPU side: open bus.
            0x5C00..=0x5FFF if s.exram_mode >= 2 => Some(s.exram[usize::from(addr & 0x3FF)]),
            _ => None,
        }
    }

    /// The audio channels.
    pub fn audio(&mut self) -> &mut Mmc5Audio {
        &mut self.s.audio
    }

    /// The audio channels, read-only.
    pub fn audio_ref(&self) -> &Mmc5Audio {
        &self.s.audio
    }

    /// A CPU write to a PPU register as the board hears it on the bus (the PPU has been
    /// caught up to it).
    pub fn ppu_register_write(&mut self, addr: u16, value: u8) {
        match addr {
            0x2000 => self.s.sprite16 = value & 0x20 != 0,
            0x2001 if value & 0x18 == 0 => self.leave_frame(),
            _ => {}
        }
    }

    /// The CPU fetches the NMI vector ($FFFA/$FFFB): the frame is over. Resets the line count
    /// and acknowledges the IRQ.
    pub fn nmi_vector_read(&mut self) {
        self.leave_frame();
        self.s.scanline = 0;
        self.s.irq_pending = false;
    }

    /// The PPU has been caught up to dot `dot` (for a CPU access that depends on whether it is
    /// still rendering).
    pub fn sync_ppu_bus(&mut self, dot: u64) {
        if dot.saturating_sub(self.s.last_read) >= IDLE_DOTS {
            self.leave_frame();
        }
    }

    fn leave_frame(&mut self) {
        self.s.in_frame = false;
        self.s.last_addr = 0;
        self.s.matches = 0;
    }

    // ------------------------------------------------------------------ PPU side

    /// A PPU read at dot `dot`: scanline detection and idle tracking.
    #[inline]
    fn observe(&mut self, addr: u16, dot: u64) {
        self.sync_ppu_bus(dot);
        let s = &mut self.s;
        s.last_read = dot;
        if s.matches >= 2 {
            // The three reads before this one had the same nametable address: a line starts.
            s.matches = 0;
            if s.in_frame {
                s.scanline = s.scanline.wrapping_add(1);
                if s.scanline == s.irq_target {
                    s.irq_pending = true;
                }
            } else {
                s.in_frame = true;
                s.scanline = 0;
                s.irq_pending = false;
            }
        } else if addr & 0xF000 == 0x2000 && addr == s.last_addr {
            s.matches += 1;
        } else {
            s.matches = 0;
        }
        s.last_addr = addr;
    }

    /// Where nametable `table` (0-3) is.
    pub fn nametable(&self, table: u16) -> Nametable {
        match self.s.nametables >> (2 * (table & 3)) & 3 {
            page @ (0 | 1) => Nametable::Ciram(page),
            _ => Nametable::Board,
        }
    }

    /// Nametable or attribute byte at `addr` ($2000-$2FFF) as mapped by $5105, without the
    /// rendering substitutions. `ciram` is the PPU's nametable RAM.
    #[inline]
    fn nt_byte(&self, addr: u16, ciram: &[u8]) -> u8 {
        let off = usize::from(addr & 0x3FF);
        match self.nametable(addr >> 10) {
            Nametable::Ciram(page) => ciram[usize::from(page) * 0x400 + off],
            Nametable::Board => self.nt_read(addr),
        }
    }

    /// Read of a nametable mapped to the board (ExRAM or fill mode).
    pub fn nt_read(&self, addr: u16) -> u8 {
        let s = &self.s;
        let off = usize::from(addr & 0x3FF);
        if s.nametables >> ((addr >> 9) & 6) & 3 == 2 {
            // ExRAM reads as zeros while the CPU owns it (modes 2 and 3).
            if s.exram_mode <= 1 { s.exram[off] } else { 0 }
        } else if off < 0x3C0 {
            s.fill_tile
        } else {
            s.fill_color * 0x55
        }
    }

    /// PPU write to a nametable mapped to the board: ExRAM takes it in modes 0 and 1.
    pub fn nt_write(&mut self, addr: u16, value: u8) {
        let s = &mut self.s;
        if s.nametables >> ((addr >> 9) & 6) & 3 == 2 && s.exram_mode <= 1 {
            s.exram[usize::from(addr & 0x3FF)] = value;
        }
    }

    fn split_active(&self) -> bool {
        self.s.split_control & 0x80 != 0 && self.s.exram_mode <= 1
    }

    // Each rendering read comes in two forms: `fetch_*` for dot-by-dot rendering, which also
    // watches the read, and `read_*` for the batched renderer, which has the board watch a
    // whole line at once instead (`watch_line_start`, `watch_line_end`).

    /// Background nametable fetch of `tile`: tiles 0-1 are fetched at dots 321-336 of the line
    /// before, tiles 2-33 at dots 1-256.
    #[inline]
    pub fn fetch_nt(&mut self, addr: u16, tile: u8, dot: u64, ciram: &[u8]) -> u8 {
        self.observe(addr, dot);
        self.read_nt(addr, tile, ciram)
    }

    /// [`Mmc5::fetch_nt`] without watching the read.
    #[inline]
    pub fn read_nt(&mut self, addr: u16, tile: u8, ciram: &[u8]) -> u8 {
        if tile == 0 {
            self.advance_split_y();
        }
        let split = self.split_active();
        let s = &mut self.s;
        let threshold = s.split_control & 0x1F;
        let right = s.split_control & 0x40 != 0;
        if split && (tile >= threshold) == right {
            let index = u16::from(s.split_y >> 3) << 5 | u16::from(tile & 0x1F);
            s.tile = TileSource::Split { index };
            return s.exram[usize::from(index)];
        }
        s.tile = if s.exram_mode == 1 {
            TileSource::ExtAttr { byte: s.exram[usize::from(addr & 0x3FF)] }
        } else {
            TileSource::Normal
        };
        self.nt_byte(addr, ciram)
    }

    /// The split region scrolls like the PPU, one line per line from $5201 at the top of the
    /// frame, wrapping at 240 (and from 255, past the attribute rows). It moves on at the
    /// fetch of the first tile for the next line.
    fn advance_split_y(&mut self) {
        let s = &mut self.s;
        s.split_y = match (s.in_frame, s.split_y) {
            (false, _) => s.split_scroll,
            (true, 239) => 0,
            (true, y) => y.wrapping_add(1),
        };
    }

    /// Background attribute fetch. Substituted palettes come back in all four fields of the
    /// byte, so the PPU picks the right one whatever quadrant it selects.
    #[inline]
    pub fn fetch_at(&mut self, addr: u16, dot: u64, ciram: &[u8]) -> u8 {
        self.observe(addr, dot);
        self.read_at(addr, ciram)
    }

    /// [`Mmc5::fetch_at`] without watching the read.
    #[inline]
    pub fn read_at(&self, addr: u16, ciram: &[u8]) -> u8 {
        match self.s.tile {
            TileSource::Split { index } => {
                let (row, col) = (index >> 5, index & 0x1F);
                let at = self.s.exram[usize::from(0x3C0 | (row >> 2) << 3 | col >> 2)];
                let shift = (row & 2) << 1 | (col & 2);
                (at >> shift & 3) * 0x55
            }
            TileSource::ExtAttr { byte } => (byte >> 6) * 0x55,
            TileSource::Normal => self.nt_byte(addr, ciram),
        }
    }

    /// Background pattern fetch.
    #[inline]
    pub fn fetch_bg(&mut self, addr: u16, dot: u64) -> u8 {
        self.observe(addr, dot);
        self.read_bg(addr)
    }

    /// [`Mmc5::fetch_bg`] without watching the read.
    #[inline]
    pub fn read_bg(&self, addr: u16) -> u8 {
        let s = &self.s;
        let in_4k = usize::from(addr & 0xFFF);
        let off = match s.tile {
            TileSource::Split { .. } => usize::from(s.split_bank) * 0x1000 + in_4k,
            TileSource::ExtAttr { byte } => (usize::from(s.chr_upper) << 6 | usize::from(byte & 0x3F)) * 0x1000 + in_4k,
            TileSource::Normal => {
                let windows = if s.sprite16 { &self.chr_b } else { &self.chr_a };
                windows[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF)
            }
        };
        self.chr.peek(off)
    }

    /// Sprite pattern fetch.
    #[inline]
    pub fn fetch_sprite(&mut self, addr: u16, dot: u64) -> u8 {
        self.observe(addr, dot);
        self.read_sprite(addr)
    }

    /// [`Mmc5::fetch_sprite`] without watching the read.
    #[inline]
    pub fn read_sprite(&self, addr: u16) -> u8 {
        self.chr.peek(self.chr_a[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF))
    }

    /// The dummy nametable fetches at dots 338 and 340.
    #[inline]
    pub fn fetch_dummy_nt(&mut self, addr: u16, dot: u64, ciram: &[u8]) -> u8 {
        self.observe(addr, dot);
        self.read_dummy_nt(addr, ciram)
    }

    /// [`Mmc5::fetch_dummy_nt`] without watching the read.
    #[inline]
    pub fn read_dummy_nt(&self, addr: u16, ciram: &[u8]) -> u8 {
        self.nt_byte(addr, ciram)
    }

    /// Watch the start of a line that the batched renderer draws whole, or in parts from its
    /// start: a pre-render or visible line with rendering on, which starts at dot counter
    /// `start` and whose first reads are the nametable byte at `nt` and the attribute byte at
    /// `at`. Call it before the line's `read_*` calls and [`Mmc5::watch_line_end`] (or
    /// [`Mmc5::watch_span_end`] for a part) after them.
    ///
    /// Only the reads at the two ends of such a line can change the board's state. The first
    /// ones may find the PPU back from an idle gap (leaving the frame) or start a line: the
    /// read after three equal nametable reads, normally the attribute fetch at dot 3, after
    /// the previous line's two dummy fetches and this line's first nametable fetch. From the
    /// pattern fetch at dot 5 on, each nametable or attribute read comes right after a
    /// pattern read, so no three equal ones come in a row until the dummy fetches, and no
    /// two reads are more than six dots apart. Watching every read of the line, as stepping
    /// it dot by dot does, gives the same result at a few times the cost.
    pub fn watch_line_start(&mut self, start: u64, nt: u16, at: u16) {
        self.observe(nt, start + 1);
        self.observe(at, start + 3);
        // The pattern fetch: any address outside the nametables has the same effect.
        self.observe(0, start + 5);
    }

    /// Watch the end of a batched line (see [`Mmc5::watch_line_start`]): the reads in between
    /// ended with a pattern fetch at dot 335, then come the dummy fetches of `nt` at dot 338
    /// and at dot counter `last` (dot 340, or 339 on a short pre-render line).
    pub fn watch_line_end(&mut self, start: u64, nt: u16, last: u64) {
        let s = &mut self.s;
        s.last_read = start + 335;
        s.last_addr = 0;
        s.matches = 0;
        self.observe(nt, start + 338);
        self.observe(nt, last);
    }

    /// Watch the end of a batched part of a line, which the renderer runs between two CPU
    /// accesses: its last read, a pattern fetch, was of `addr` at dot counter `dot`. The
    /// reads of a line from the pattern fetch at dot 5 to the one at dot 335 change nothing
    /// but where the bus was last seen (see [`Mmc5::watch_line_start`]), so the board can
    /// skip them and still be in the state that watching each one would leave it in. A part
    /// that starts the line also watches its first reads with [`Mmc5::watch_line_start`].
    pub fn watch_span_end(&mut self, dot: u64, addr: u16) {
        let s = &mut self.s;
        s.last_read = dot;
        s.last_addr = addr;
        s.matches = 0;
    }

    /// CIRAM page of each nametable, if all four are in CIRAM.
    fn ciram_pages(&self) -> Option<[u8; 4]> {
        let mut pages = [0; 4];
        for (table, page) in (0..).zip(&mut pages) {
            match self.nametable(table) {
                Nametable::Ciram(p) => *page = p,
                Nametable::Board => return None,
            }
        }
        Some(pages)
    }

    /// The pattern tables and nametables of a batched line in which the board substitutes no
    /// read: no split region, no extended attributes and every nametable in CIRAM, as in
    /// most games most of the time. The renderer can then read like it does on other boards,
    /// which is much faster than asking the board about each read, and calls
    /// [`Mmc5::plain_line_done`] instead.
    pub fn plain_line(&self) -> Option<PlainLine<'_>> {
        if self.split_active() || self.s.exram_mode == 1 {
            return None;
        }
        let pages = self.ciram_pages()?;
        let background = if self.s.sprite16 { self.chr_b } else { self.chr_a };
        Some(PlainLine { background: self.chr.view(background), sprites: self.chr.view(self.chr_a), pages })
    }

    /// What the `read_*` calls of a line read through [`Mmc5::plain_line`] would have done:
    /// move the split scroll on at the first tile fetch for the next line, and leave no
    /// substitution behind.
    pub fn plain_line_done(&mut self) {
        self.advance_split_y();
        self.s.tile = TileSource::Normal;
    }

    /// What a batched line in which extended attributes are the only substitution reads:
    /// ExRAM mode 1, no split region and every nametable in CIRAM (Just Breed throughout).
    /// Like [`Mmc5::plain_line`], the renderer reads that memory itself, and calls
    /// [`Mmc5::ext_attr_line_done`] instead of the `read_*` functions.
    pub fn ext_attr_line(&self) -> Option<ExtAttrLine<'_>> {
        if self.split_active() || self.s.exram_mode != 1 {
            return None;
        }
        Some(ExtAttrLine {
            exram: &self.s.exram,
            chr: self.chr.bytes(),
            upper: usize::from(self.s.chr_upper) << 6,
            sprites: self.chr.view(self.chr_a),
            pages: self.ciram_pages()?,
        })
    }

    /// What the `read_*` calls of a line read through [`Mmc5::ext_attr_line`] would have done:
    /// move the split scroll on, and leave the attributes of the last tile fetched (ExRAM byte
    /// `last`) behind.
    pub fn ext_attr_line_done(&mut self, last: u8) {
        self.advance_split_y();
        self.s.tile = TileSource::ExtAttr { byte: last };
    }

    #[inline]
    fn io_offset(&self, addr: u16) -> usize {
        self.io_windows()[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF)
    }

    /// Pattern-table read through $2007.
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        self.ppu_peek(addr)
    }

    pub fn ppu_peek(&self, addr: u16) -> u8 {
        self.chr.peek(self.io_offset(addr))
    }

    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        let off = self.io_offset(addr);
        self.chr.write_at(off, value);
    }

    pub fn chr_peek(&self, offset: usize) -> u8 {
        self.chr.peek(offset)
    }

    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        self.chr.poke(offset, value);
    }

    /// The pattern tables as $2007 sees them. The renderer does not use this view: it fetches
    /// through [`Mmc5::fetch_bg`] and [`Mmc5::fetch_sprite`].
    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        self.chr.view(*self.io_windows())
    }

    pub fn chr_len(&self) -> usize {
        self.chr.len()
    }

    /// The nametable mapping as a standard arrangement, for display. Mappings that none
    /// describes (ExRAM, fill mode, three sources) report `FourScreen`; [`Mmc5::nametable`]
    /// tells the sources.
    pub fn mirroring(&self) -> Mirroring {
        match self.s.nametables {
            0x50 => Mirroring::Horizontal,
            0x44 => Mirroring::Vertical,
            0x00 => Mirroring::SingleScreenLow,
            0x55 => Mirroring::SingleScreenHigh,
            _ => Mirroring::FourScreen,
        }
    }

    // ------------------------------------------------------------------ IRQ

    pub fn irq_line(&self) -> bool {
        (self.s.irq_pending && self.s.irq_enabled) || self.s.audio.irq()
    }

    /// What the PPU needs to predict the scanline IRQ; `None` if no line can raise it (IRQ
    /// disabled or already asserted, or a compare value of 0, which never matches).
    pub fn scanline_forecast(&self) -> Option<ScanlineForecast> {
        let s = &self.s;
        if !s.irq_enabled || s.irq_pending || s.irq_target == 0 {
            return None;
        }
        Some(ScanlineForecast {
            in_frame: s.in_frame,
            last_read: s.last_read,
            idle_dots: IDLE_DOTS,
            count: s.scanline,
            target: s.irq_target,
        })
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::Mmc5 { state: Box::new(self.s.clone()), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::Mmc5 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.exram.len() != 0x400 {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s = (**state).clone();
        self.s.audio.resync();
        self.update_chr();
        Ok(())
    }
}
