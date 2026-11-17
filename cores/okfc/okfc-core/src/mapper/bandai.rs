//! Mapper 16: Bandai FCG boards (FCG-1, FCG-2 and LZ93D50 ASICs); mapper 159: the LZ93D50
//! with a 128-byte X24C01 EEPROM instead of a 24C02; mapper 153: the LZ93D50 with 8 KiB of
//! battery-backed WRAM and 512 KiB of PRG-ROM (Famicom Jump II); mapper 157: the LZ93D50 of the
//! Datach Joint ROM System, with its barcode reader.
//!
//! The registers repeat every 16 bytes (address bits 0-3 select one):
//! * $x0-$x7: 1 KiB CHR bank shown at PPU $0000, $0400, ..., $1C00.
//! * $x8: 16 KiB PRG-ROM bank at $8000 (bits 0-3); $C000 shows the last bank.
//! * $x9: mirroring: 0 vertical, 1 horizontal, 2 single-screen page 0, 3 page 1.
//! * $xA: IRQ control: bit 0 enables counting. A write acknowledges the IRQ, and on the
//!   LZ93D50 also copies the latch into the counter.
//! * $xB, $xC: low and high byte of the IRQ counter (FCG-1/2), or of the latch that the
//!   LZ93D50 copies into it.
//! * $xD (LZ93D50): serial EEPROM port: bit 5 drives SCL, bit 6 SDA (see [`super::eeprom`]).
//!   Reads of $6000-$7FFF return the EEPROM's SDA in bit 4; bit 3 reads 0 and the other bits
//!   are open bus. Bit 7 of $xD sets the data direction, which is not modelled: the EEPROM
//!   sees bit 6 and reads return what the EEPROM drives, which is what games expect.
//!
//! The NES 2.0 submapper says which chip the board has. Submapper 4 (FCG-1/2) decodes the
//! registers at $6000-$7FFF; submapper 5 (LZ93D50) at $8000-$FFFF, with a 256-byte 24C02
//! EEPROM if the header gives 256 bytes of PRG-NVRAM. iNES 1.0 images (submapper 0) cannot
//! tell, so they get registers in both ranges, the latch and a 24C02, which runs the games of
//! either chip: FCG games stop the counter before changing it and start it again with a $xA
//! write, which copies the latch they have just written. The deprecated submappers 1-3 are
//! other boards (mappers 159, 157 and 153) and are refused.
//!
//! Mapper 159 is the LZ93D50 with an X24C01, whose protocol differs from the 24C02's (see
//! [`super::eeprom`]); the NES 2.0 header gives it 128 bytes of PRG-NVRAM, or none.
//!
//! Mappers 16, 157 and 159 have no PRG-RAM: games that save keep their data in the EEPROM,
//! which is the board's battery data ([`super::Mapper::board_nvram`]).
//!
//! # Mapper 153
//!
//! The LZ93D50 of Famicom Jump II's board (BA-JUMP2) drives other chips than on mapper 16
//! (NESdev wiki, "INES Mapper 153" and "Bandai LZ93D50 pinout"):
//! * Its SCL output, bit 5 of $xD, is the chip enable of 8 KiB of WRAM at $6000-$7FFF: 1
//!   enables it. Disabled, the RAM leaves reads open bus and ignores writes. The power-on state
//!   is not documented; here the RAM starts disabled, and the game enables it in its reset code
//!   before it touches the RAM. Nothing answers the chip's EEPROM read-back, so the chip drives
//!   no bit of $6000-$7FFF reads.
//! * Its CHR A10 output is PRG A18, which selects the 256 KiB half of PRG-ROM for both $8000
//!   and $C000; $C000 shows the last bank of that half. The other CHR outputs are not
//!   connected: the 8 KiB of CHR-RAM are not banked.
//!
//! The chip drives CHR A10 from bit 0 of the CHR register that PPU A10-A12 select, and the
//! board grounds PPU A12, so the bank follows $x0-$x3 by turns as the PPU fetches, and games
//! write the same value to all four (and to $x4-$x7). Here bit 0 of $x0 selects the half, which
//! is the half the four select whenever they agree. Famicom Jump II writes $x0 first, and runs
//! its switches from the last bank of each half, which holds the same code in both.
//!
//! The NES 2.0 header gives the WRAM as 8 KiB of PRG-NVRAM; an iNES 1.0 header's PRG-RAM size
//! does not matter.
//!
//! A new cartridge's WRAM, until a save file replaces it, holds $FF. SRAM powers up in no set
//! pattern, and the game keeps variables in the WRAM: with all zeros it freezes at its first
//! boot (NESdev wiki), as its first frame overruns into the NMI, whose handler then calls into
//! the zeroed WRAM.
//!
//! # Mapper 157
//!
//! The Datach is a base unit with a barcode reader, into which game cartridges plug; the
//! LZ93D50 is in the base unit (NESdev wiki, "INES Mapper 157"):
//! * The game's 256 KiB of PRG-ROM are banked as on mapper 16; its 8 KiB of CHR-RAM are not
//!   banked, as the board grounds the chip's PPU A12 and A13 inputs.
//! * A 24C02 in the base unit takes $xD as on mapper 16. Battle Rush has an X24C01 in its
//!   cartridge too, on the same SDA (bit 6 of $xD) but with its own SCL: the chip's CHR A13
//!   output, which is bit 3 of the CHR register that PPU A10-A11 select, $x0-$x3 as PPU A12
//!   is grounded. The game writes the same value to all four, so here bit 3 of the last write
//!   to any of them is SCL, which is what all four give whenever they agree. The two EEPROMs
//!   pull SDA low together: bit 4 of $6000-$7FFF reads 0 if either does.
//! * Bit 3 of $6000-$7FFF reads the barcode reader ([`super::barcode`]), whose output depends
//!   on the cycle of the read ([`Bandai::note_read_cycle`]).
//!
//! The NES 2.0 header gives the X24C01 as 128 bytes of PRG-NVRAM, and leaves out the 24C02,
//! which every base unit has. An iNES 1.0 header cannot tell: the battery flag stands for the
//! X24C01, which only Battle Rush has. The battery data holds the 24C02, then the X24C01: the
//! 24C02 of a real base unit serves every game plugged into it, but here each game keeps its
//! own.
//!
//! # IRQ counter
//!
//! While counting is enabled, every CPU cycle (M2) clocks the 16-bit counter: a clock that
//! finds it at 0 asserts the IRQ, then it decrements, wrapping from 0 to $FFFF and counting
//! on. The IRQ stays asserted until $xA is written. Enabling counting at 0 thus raises the
//! IRQ in the next cycle, and a counter or latch of N in the (N+1)th.
//!
//! Clocking the counter in every cycle would cost every cycle, so the board counts lazily:
//! the console brings it up to date before register writes ([`Bandai::run_cpu`]) and
//! schedules an event for the cycle in which the IRQ asserts ([`Bandai::irq_cycle`]).

use std::io;
use std::ops::Range;

use serde::{Deserialize, Serialize};

use super::barcode::{BarcodeError, BarcodeReader, Swipe};
use super::common::{CHR_UNBANKED, Chr, PAGES_PER_16K, PRG_ROM_PAGE, map_prg_ram_with};
use super::eeprom::{EEPROM_24C02_SIZE, EEPROM_X24C01_SIZE, Eeprom};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, HeaderFormat, Mirroring};

/// The WRAM of mapper 153.
const WRAM_LEN: usize = 0x2000;

/// Which ASIC the board has, as far as the header tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    /// FCG-1 or FCG-2 (submapper 4): registers at $6000-$7FFF, counter written directly.
    Fcg,
    /// LZ93D50 (submapper 5, mapper 159): registers at $8000-$FFFF, latched counter, EEPROM
    /// port.
    Lz93d50,
    /// Unknown (submapper 0): registers in both ranges, otherwise an LZ93D50.
    Either,
}

/// Registers and IRQ state: everything a save state needs besides CHR-RAM and the EEPROM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandaiState {
    /// $x0-$x7: 1 KiB CHR banks.
    pub chr_banks: [u8; 8],
    /// $x8: 16 KiB PRG-ROM bank at $8000.
    pub prg_bank: u8,
    /// $x9: mirroring (0-3).
    pub mirroring: u8,
    pub irq_enabled: bool,
    /// The counter after the clocks of all CPU cycles before `irq_synced`.
    pub irq_counter: u16,
    pub irq_latch: u16,
    /// IRQ output, held until $xA is written.
    pub irq_pending: bool,
    /// CPU cycle up to which the counter is clocked.
    pub irq_synced: u64,
}

impl BandaiState {
    fn power_on(mirroring: u8) -> Self {
        Self {
            // The power-on contents are undefined; games set every bank before rendering.
            chr_banks: [0, 1, 2, 3, 4, 5, 6, 7],
            prg_bank: 0,
            mirroring,
            irq_enabled: false,
            irq_counter: 0,
            irq_latch: 0,
            irq_pending: false,
            irq_synced: 0,
        }
    }
}

/// What a save state of the Datach holds besides the LZ93D50's registers and the CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatachState {
    /// The base unit's 24C02.
    pub eeprom: Eeprom,
    /// The X24C01 of Battle Rush's cartridge.
    pub cart_eeprom: Option<Eeprom>,
    /// The card swiped last.
    pub swipe: Option<Swipe>,
}

/// What the Datach (mapper 157) has besides the LZ93D50 and the 24C02.
#[derive(Debug, Clone)]
struct Datach {
    /// The X24C01 of Battle Rush's cartridge, clocked by bit 3 of $x0-$x3.
    cart_eeprom: Option<Eeprom>,
    reader: BarcodeReader,
    /// CPU cycle count after the latest read of $6000-$7FFF, at which the reader's output is
    /// read. Not saved: it is reported again before each read.
    read_cycles: u64,
}

/// Bandai FCG board.
#[derive(Debug, Clone)]
pub struct Bandai {
    /// Mapper number: 16, 153 for the WRAM, 157 for the Datach, or 159 for the X24C01.
    number: u16,
    chip: Chip,
    /// $xD bit 5 (mapper 153): the WRAM is enabled. Outside [`BandaiState`], whose encoding
    /// the save states of mappers 16 and 159 keep.
    wram_enabled: bool,
    /// Number of 16 KiB PRG-ROM banks.
    prg_banks: usize,
    /// Number of 1 KiB CHR banks.
    chr_banks: usize,
    pub(super) chr: Chr,
    /// Mirroring register at power-on (from the header).
    initial_mirroring: u8,
    s: BandaiState,
    /// The 24C02, or the X24C01 of mapper 159; on the Datach, the 24C02 of the base unit.
    eeprom: Option<Eeprom>,
    /// Boxed, as few boards have it.
    datach: Option<Box<Datach>>,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl Bandai {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let nes2 = h.format == HeaderFormat::Nes20;
        let invalid = |what| Err(MapperError::Invalid(what));
        let (chip, eeprom) = match (h.mapper, h.submapper, h.prg_nvram_size) {
            (153, _, _) if nes2 && (h.prg_ram_size, h.prg_nvram_size) != (0, WRAM_LEN) => {
                return invalid("mapper 153: the WRAM must be given as 8 KiB of PRG-NVRAM");
            }
            (153, _, _) => (Chip::Lz93d50, None),
            (157, _, _) if nes2 && (h.prg_ram_size != 0 || !matches!(h.prg_nvram_size, 0 | EEPROM_X24C01_SIZE)) => {
                return invalid("mapper 157: PRG-NVRAM must be none or the cartridge's 128-byte X24C01");
            }
            (157, _, _) => (Chip::Lz93d50, Some(Eeprom::c24c02())),
            // Every mapper 159 board has the X24C01, whether the header says so or not; with the
            // battery flag, iNES 1.0 headers imply 8 KiB of PRG-NVRAM.
            (159, _, 0 | EEPROM_X24C01_SIZE) => (Chip::Lz93d50, Some(Eeprom::x24c01())),
            (159, _, _) if nes2 => return invalid("mapper 159: PRG-NVRAM must be none or the 128-byte EEPROM"),
            (159, _, _) => (Chip::Lz93d50, Some(Eeprom::x24c01())),
            (_, 0, 0 | EEPROM_24C02_SIZE) => (Chip::Either, Some(Eeprom::c24c02())),
            // An X24C01 (mapper 159) or PRG-RAM (mapper 153) would not work as a 24C02.
            (_, 0, _) if nes2 => return invalid("Bandai FCG: PRG-NVRAM must be none or a 256-byte EEPROM"),
            // With the battery flag, iNES 1.0 headers imply 8 KiB of PRG-NVRAM: here the EEPROM.
            (_, 0, _) => (Chip::Either, Some(Eeprom::c24c02())),
            (_, 4, _) => (Chip::Fcg, None),
            (_, 5, 0) => (Chip::Lz93d50, None),
            (_, 5, EEPROM_24C02_SIZE) => (Chip::Lz93d50, Some(Eeprom::c24c02())),
            (_, 5, _) => return invalid("LZ93D50: PRG-NVRAM must be none or a 256-byte EEPROM"),
            (_, 1, _) => return invalid("mapper 16 submapper 1 is deprecated; the 24C01 board is mapper 159"),
            (_, 2, _) => return invalid("mapper 16 submapper 2 is deprecated; the Datach is mapper 157"),
            (_, 3, _) => return invalid("mapper 16 submapper 3 is deprecated; the PRG-RAM board is mapper 153"),
            _ => return invalid("unknown mapper 16 submapper"),
        };
        let wram = h.mapper == 153;
        let datach = (h.mapper == 157).then(|| {
            // iNES 1.0: the battery flag (see the module documentation).
            let x24c01 = if nes2 { h.prg_nvram_size == EEPROM_X24C01_SIZE } else { h.battery };
            Box::new(Datach {
                cart_eeprom: x24c01.then(Eeprom::x24c01),
                reader: BarcodeReader::default(),
                read_cycles: 0,
            })
        });
        let max_prg = if wram { 0x80000 } else { 0x40000 };
        if h.prg_rom_size == 0 || !h.prg_rom_size.is_multiple_of(0x4000) || h.prg_rom_size > max_prg {
            return invalid(if wram {
                "mapper 153: PRG-ROM must be 16-512 KiB in 16 KiB banks"
            } else {
                "Bandai FCG PRG-ROM must be 16-256 KiB in 16 KiB banks (512 KiB is mapper 153)"
            });
        }
        let chr = Chr::new(cart)?;
        if wram && chr.len() != 0x2000 {
            return invalid("mapper 153: CHR memory must be 8 KiB, which the board does not bank");
        }
        if datach.is_some() && chr.len() != 0x2000 {
            return invalid("mapper 157: CHR memory must be 8 KiB, which the board does not bank");
        }
        if chr.len() < 0x400 {
            return Err(MapperError::Invalid("Bandai FCG CHR memory must be at least 1 KiB"));
        }
        let initial_mirroring = u8::from(h.mirroring == Mirroring::Horizontal);
        let mut m = Self {
            number: h.mapper,
            chip,
            wram_enabled: false,
            prg_banks: h.prg_rom_size / 0x4000,
            chr_banks: chr.len() / 0x400,
            chr,
            initial_mirroring,
            s: BandaiState::power_on(initial_mirroring),
            eeprom,
            datach,
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        self.number
    }

    pub fn name(&self) -> &'static str {
        match self.chip {
            _ if self.number == 159 => "Bandai LZ93D50 (X24C01)",
            _ if self.number == 153 => "Bandai LZ93D50 (WRAM)",
            _ if self.number == 157 => "Bandai Datach",
            Chip::Fcg => "Bandai FCG-1/2",
            Chip::Lz93d50 => "Bandai LZ93D50",
            Chip::Either => "Bandai FCG",
        }
    }

    pub fn chip(&self) -> Chip {
        self.chip
    }

    /// Registers and IRQ state.
    pub fn state(&self) -> &BandaiState {
        &self.s
    }

    /// Does the board have the 8 KiB of WRAM and the outer PRG bank (mapper 153)?
    #[inline]
    pub fn has_wram(&self) -> bool {
        self.number == 153
    }

    /// Is it the Datach (mapper 157), with its barcode reader?
    #[inline]
    pub fn is_datach(&self) -> bool {
        self.datach.is_some()
    }

    /// Does the board bank CHR (not on mappers 153 and 157)?
    #[inline]
    fn banks_chr(&self) -> bool {
        !matches!(self.number, 153 | 157)
    }

    /// Size of the PRG-RAM region: the WRAM of mapper 153; none on the other boards.
    pub fn prg_ram_size(&self) -> usize {
        if self.has_wram() { WRAM_LEN } else { 0 }
    }

    /// Mapper 153: is the WRAM enabled ($xD bit 5)? `None` on the other boards.
    pub fn wram_enabled(&self) -> Option<bool> {
        self.has_wram().then_some(self.wram_enabled)
    }

    /// The serial EEPROM, if the board has one.
    pub fn eeprom(&self) -> Option<&Eeprom> {
        self.eeprom.as_ref()
    }

    pub fn eeprom_mut(&mut self) -> Option<&mut Eeprom> {
        self.eeprom.as_mut()
    }

    /// The X24C01 in the cartridge of a Datach game (Battle Rush).
    pub fn cart_eeprom(&self) -> Option<&Eeprom> {
        self.datach.as_ref().and_then(|d| d.cart_eeprom.as_ref())
    }

    /// The battery data, in the order of the save file: the EEPROM, then the cartridge's
    /// X24C01 on the Datach.
    pub fn nvram(&self) -> [&[u8]; 2] {
        [self.eeprom().map_or(&[], Eeprom::memory), self.cart_eeprom().map_or(&[], Eeprom::memory)]
    }

    pub fn nvram_mut(&mut self) -> [&mut [u8]; 2] {
        let cart = self.datach.as_mut().and_then(|d| d.cart_eeprom.as_mut());
        [self.eeprom.as_mut().map_or(&mut [], Eeprom::memory_mut), cart.map_or(&mut [], Eeprom::memory_mut)]
    }

    /// The Datach's barcode reader.
    pub fn barcode_reader(&self) -> Option<&BarcodeReader> {
        self.datach.as_ref().map(|d| &d.reader)
    }

    /// Swipe a card past the Datach's barcode reader, starting at CPU cycle count `cycles`
    /// (see [`BarcodeReader::swipe`]).
    pub fn swipe_barcode(&mut self, code: &str, cycles: u64) -> Result<&Swipe, BarcodeError> {
        self.datach.as_mut().ok_or(BarcodeError::NoReader)?.reader.swipe(code, cycles)
    }

    /// Power-on register state. The EEPROM keeps its contents.
    pub fn power_on(&mut self) {
        self.s = BandaiState::power_on(self.initial_mirroring);
        self.wram_enabled = false;
        if let Some(e) = &mut self.eeprom {
            e.power_on();
        }
        if let Some(d) = &mut self.datach {
            if let Some(e) = &mut d.cart_eeprom {
                e.power_on();
            }
            d.reader.power_on();
            d.read_cycles = 0;
        }
        self.update_chr();
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (16 KiB units) shown at $8000 (`slot` 0) or $C000 (1).
    pub fn prg_bank(&self, slot: usize) -> usize {
        if !self.has_wram() {
            return if slot == 0 { usize::from(self.s.prg_bank) % self.prg_banks } else { self.prg_banks - 1 };
        }
        // Mapper 153: PRG A18 from bit 0 of $x0 (see the module documentation).
        let outer = usize::from(self.s.chr_banks[0] & 1) << 4;
        let inner = if slot == 0 { usize::from(self.s.prg_bank) } else { 0xF };
        (outer | inner) % self.prg_banks
    }

    fn update_chr(&mut self) {
        if !self.banks_chr() {
            self.chr_map = CHR_UNBANKED;
            return;
        }
        for (w, &b) in self.chr_map.iter_mut().zip(&self.s.chr_banks) {
            *w = (usize::from(b) % self.chr_banks) * 0x400;
        }
    }

    fn map_prg_rom(&self, arena: &mut Arena, slots: Range<usize>) -> io::Result<()> {
        for slot in slots {
            let page = PRG_ROM_PAGE + slot * PAGES_PER_16K;
            arena.map(page, PAGES_PER_16K, Region::PrgRom, self.prg_bank(slot) * 0x4000, Access::Read)?;
        }
        Ok(())
    }

    fn map_wram(&self, arena: &mut Arena) -> io::Result<()> {
        // Without WRAM, $6000-$7FFF holds registers (or the EEPROM port), so accesses there
        // reach the board.
        let access = if self.wram_enabled { Access::ReadWrite } else { Access::None };
        map_prg_ram_with(arena, self.prg_ram_size(), access)
    }

    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        self.map_wram(arena)?;
        self.map_prg_rom(arena, 0..2)
    }

    // ------------------------------------------------------------------ CPU side

    /// Does the chip decode a register at `addr`?
    #[inline]
    fn decodes(&self, addr: u16) -> bool {
        match self.chip {
            Chip::Fcg => (0x6000..0x8000).contains(&addr),
            Chip::Lz93d50 => addr >= 0x8000,
            Chip::Either => addr >= 0x6000,
        }
    }

    /// Register write. The console has clocked the counter up to this cycle
    /// ([`Bandai::run_cpu`]).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if !self.decodes(addr) {
            return;
        }
        let (latched, wram) = (self.chip != Chip::Fcg, self.has_wram());
        let s = &mut self.s;
        // Remapping only fails if the host refuses to mmap; nothing sensible to recover.
        let remapped = |r: io::Result<()>| r.unwrap_or_else(|e| panic!("Bandai FCG bank switch failed: {e}"));
        match addr & 0xF {
            0 if wram => {
                s.chr_banks[0] = value;
                remapped(self.map_prg_rom(arena, 0..2));
            }
            r @ 0..=3 if self.datach.is_some() => {
                s.chr_banks[usize::from(r)] = value;
                if let Some(e) = self.datach.as_mut().and_then(|d| d.cart_eeprom.as_mut()) {
                    e.drive_scl(value & 0x08 != 0);
                }
            }
            r @ 0..=7 => {
                s.chr_banks[usize::from(r)] = value;
                self.update_chr();
            }
            8 => {
                s.prg_bank = value & 0x0F;
                remapped(self.map_prg_rom(arena, 0..1));
            }
            9 => s.mirroring = value & 3,
            0xA => {
                s.irq_enabled = value & 1 != 0;
                if latched {
                    s.irq_counter = s.irq_latch;
                }
                s.irq_pending = false;
            }
            0xB | 0xC => {
                let target = if latched { &mut s.irq_latch } else { &mut s.irq_counter };
                let shift = if addr & 0xF == 0xB { 0 } else { 8 };
                *target = *target & !(0xFF << shift) | u16::from(value) << shift;
            }
            0xD if wram => {
                self.wram_enabled = value & 0x20 != 0;
                remapped(self.map_wram(arena));
            }
            0xD if self.chip != Chip::Fcg => {
                if let Some(e) = &mut self.eeprom {
                    e.drive(value & 0x20 != 0, value & 0x40 != 0);
                }
                if let Some(e) = self.datach.as_mut().and_then(|d| d.cart_eeprom.as_mut()) {
                    e.drive_sda(value & 0x40 != 0);
                }
            }
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks and the mirroring (mappers 153
    /// and 157 bank no CHR).
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        self.decodes(addr)
            && match addr & 0xF {
                0..=7 => self.banks_chr(),
                r => r == 9,
            }
    }

    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    /// The LZ93D50 drives bits 3 and 4 of reads at $6000-$7FFF: 0, and the EEPROM's SDA
    /// (0 without an EEPROM), except on mapper 153, where these are reads of disabled WRAM. On
    /// the Datach, bit 3 is the barcode reader's output at the cycle of the read, and bit 4 is
    /// low if either EEPROM pulls SDA low.
    pub fn cpu_peek(&self, addr: u16, open_bus: u8) -> Option<u8> {
        if self.chip == Chip::Fcg || self.has_wram() || !(0x6000..0x8000).contains(&addr) {
            return None;
        }
        let mut sda = self.eeprom.as_ref().is_some_and(Eeprom::sda_out);
        let mut light = false;
        if let Some(d) = &self.datach {
            sda &= d.cart_eeprom.as_ref().is_none_or(Eeprom::sda_out);
            light = d.reader.output(d.read_cycles);
        }
        Some(open_bus & 0xE7 | u8::from(sda) << 4 | u8::from(light) << 3)
    }

    /// Does a read of `addr` see the barcode reader, which needs the cycle of the read
    /// ([`super::Mapper::read_sees_cpu_counter`])?
    #[inline]
    pub fn reads_barcode(&self, addr: u16) -> bool {
        self.datach.is_some() && (0x6000..0x8000).contains(&addr)
    }

    /// The console's report of the CPU cycle count after a read of $6000-$7FFF on the Datach,
    /// which the barcode reader's output depends on. It leaves the IRQ counter alone: clocking
    /// it at reads, which compiled code skips when they are dummy reads, would save other
    /// states than the interpreter.
    #[inline]
    pub fn note_read_cycle(&mut self, cycles: u64) {
        if let Some(d) = &mut self.datach {
            d.read_cycles = cycles;
        }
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
        if !s.irq_enabled {
            return;
        }
        // The clocks see the counter at C, C-1, ... (wrapping); one of n sees 0 if n > C.
        if n > u64::from(s.irq_counter) {
            s.irq_pending = true;
        }
        s.irq_counter = s.irq_counter.wrapping_sub(n as u16);
    }

    /// CPU cycle count after the cycle in which the IRQ asserts (when the CPU sees it), if it
    /// is not asserted already and counting is enabled.
    pub fn irq_cycle(&self) -> Option<u64> {
        let s = &self.s;
        (s.irq_enabled && !s.irq_pending).then(|| s.irq_synced + u64::from(s.irq_counter) + 1)
    }

    /// The counter as it is at CPU cycle `cycles` (for debuggers; changes nothing).
    pub fn irq_counter_at(&self, cycles: u64) -> u16 {
        let s = &self.s;
        if !s.irq_enabled {
            return s.irq_counter;
        }
        s.irq_counter.wrapping_sub(cycles.saturating_sub(s.irq_synced) as u16)
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        let (state, chr_ram) = (self.s.clone(), self.chr.snapshot());
        if let (Some(d), Some(eeprom)) = (&self.datach, &self.eeprom) {
            let datach = DatachState {
                eeprom: eeprom.clone(),
                cart_eeprom: d.cart_eeprom.clone(),
                swipe: d.reader.swipe_state().cloned(),
            };
            MapperSnapshot::Datach { state, datach, chr_ram }
        } else if self.has_wram() {
            MapperSnapshot::BandaiWram { state, wram_enabled: self.wram_enabled, chr_ram }
        } else {
            MapperSnapshot::Bandai { state, eeprom: self.eeprom.clone(), chr_ram }
        }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        if let MapperSnapshot::Datach { state, datach, chr_ram } = snap {
            return self.restore_datach(state, datach, chr_ram);
        }
        if self.datach.is_some() {
            return Err(MapperError::StateMismatch);
        }
        let (state, eeprom, wram_enabled, chr_ram) = match snap {
            MapperSnapshot::Bandai { state, eeprom, chr_ram } if !self.has_wram() => (state, eeprom, false, chr_ram),
            MapperSnapshot::BandaiWram { state, wram_enabled, chr_ram } if self.has_wram() => {
                (state, &None, *wram_enabled, chr_ram)
            }
            _ => return Err(MapperError::StateMismatch),
        };
        let chip = |e: &Option<Eeprom>| e.as_ref().map(Eeprom::chip);
        if chip(eeprom) != chip(&self.eeprom) || eeprom.as_ref().is_some_and(|e| !e.is_consistent()) {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s = state.clone();
        self.eeprom.clone_from(eeprom);
        self.wram_enabled = wram_enabled;
        self.update_chr();
        Ok(())
    }
    fn restore_datach(
        &mut self,
        state: &BandaiState,
        saved: &DatachState,
        chr_ram: &Option<Vec<u8>>,
    ) -> Result<(), MapperError> {
        let DatachState { eeprom, cart_eeprom, swipe } = saved;
        let Some(d) = &mut self.datach else { return Err(MapperError::StateMismatch) };
        let chip = |e: Option<&Eeprom>| e.map(Eeprom::chip);
        let consistent = |e: Option<&Eeprom>| e.is_none_or(Eeprom::is_consistent);
        if chip(Some(eeprom)) != chip(self.eeprom.as_ref())
            || chip(cart_eeprom.as_ref()) != chip(d.cart_eeprom.as_ref())
            || !consistent(Some(eeprom))
            || !consistent(cart_eeprom.as_ref())
        {
            return Err(MapperError::StateMismatch);
        }
        let mut reader = BarcodeReader::default();
        reader.restore(swipe.as_ref()).map_err(|_| MapperError::StateMismatch)?;
        self.chr.restore(chr_ram.as_ref())?;
        self.s = state.clone();
        self.eeprom = Some(eeprom.clone());
        d.cart_eeprom.clone_from(cart_eeprom);
        d.reader = reader;
        self.update_chr();
        Ok(())
    }
}
