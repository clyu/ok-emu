//! Mappers 82 and 552: Taito X1-017 (SD Keiji Blader, and a few other Taito games).
//!
//! * $6000-$73FF: 5 KiB of RAM inside the chip, which a battery can keep, in three parts with
//!   an enable each: 2 KiB at $6000-$67FF, 2 KiB at $6800-$6FFF and 1 KiB at $7000-$73FF.
//! * $8000-$9FFF, $A000-$BFFF and $C000-$DFFF: switchable 8 KiB PRG-ROM banks; $E000-$FFFF the
//!   last bank.
//! * Pattern tables: two switchable 2 KiB CHR banks and four 1 KiB banks, the 2 KiB ones in
//!   either half.
//!
//! The chip sees CPU A0-A14 and /ROMSEL, so its registers answer at $7EF0-$7EFF only. They are
//! write-only:
//!
//! * $7EF0, $7EF1: 2 KiB CHR banks at PPU $0000 and $0800, in 1 KiB units with bit 0 ignored.
//! * $7EF2-$7EF5: 1 KiB CHR banks at PPU $1000, $1400, $1800 and $1C00.
//! * $7EF6 bit 0: mirroring, horizontal (0) or vertical (1). Bit 1: CHR A12 inversion, which
//!   puts the 2 KiB banks at $1000-$1FFF and the 1 KiB ones at $0000-$0FFF.
//! * $7EF7, $7EF8, $7EF9: RAM enables. Writing $CA to $7EF7 enables reads and writes of
//!   $6000-$67FF, $69 to $7EF8 those of $6800-$6FFF, $84 to $7EF9 those of $7000-$73FF; any
//!   other value disables the part.
//! * $7EFA, $7EFB, $7EFC: PRG-ROM banks at $8000, $A000 and $C000 (bits 0-5, see below).
//! * $7EFD-$7EFF: the IRQ counter (see below).
//!
//! Eight CHR bank bits reach 256 KiB of CHR-ROM, six PRG bank bits 512 KiB of PRG-ROM.
//!
//! The chip pulls the CPU data bus down strongly: reads that nothing drives, the disabled RAM
//! and the registers included, return 0 rather than the value left on the bus. The board
//! answers so in $4020-$7FFF. The bits of $4015-$4017 that the 2A03 leaves undriven, and its
//! write-only registers, still read as the console's open bus: SD Keiji Blader masks those
//! bits of $4016 and $4017.
//!
//! # PRG bank order
//!
//! The mask ROMs take PRG A13-A18 from bits 5-0 of the bank registers, in that reverse order:
//! bit 5 drives A13, bit 0 A18; the games' boards leave bits 1 and 0 unconnected, which keeps
//! them at 128 KiB. Mapper 552 says so. Mapper 82 is the number the board had before this was
//! found in 2020: it reads bits 2-5 as A13-A16, and its images hold their 8 KiB banks in that
//! order, so that bank `b` of a mapper 82 image is the ROM's bank with the four bits of `b`
//! reversed. Mapper 82 thus reaches 128 KiB.
//!
//! # RAM
//!
//! NES 2.0 headers cannot give 5 KiB: they give 8 KiB of PRG-NVRAM (PRG-RAM without the
//! battery), as an iNES 1.0 header's battery flag does, and both stand for the chip's RAM.
//! The board has no PRG-RAM; okfc keeps the chip's with the board
//! ([`super::Mapper::board_nvram`]), as it does that of the Taito X1-005. Its parts enable
//! independently, and the third is half a guest page, so the CPU reaches it through
//! [`X1017::cpu_read`] and [`X1017::cpu_write`]. SD Keiji Blader enables it only for short
//! stretches (its saves, a page of flags, a copy of its sprites): over 15300 frames of play,
//! the interpreter ran 91 instructions a frame on average, those that access registers, which
//! compiled code does now, included.
//!
//! # IRQ
//!
//! The chip also counts CPU cycles in sixteens and can raise an IRQ ($7EFD the reload value,
//! $7EFE the control, writes to $7EFF the acknowledge), which was found in 2020 and which no
//! game uses: SD Keiji Blader writes $7EFE only with bit 2 set, under which the counter does
//! not count. Its reload values are not fully known yet. okfc leaves it out: writes to
//! $7EFD-$7EFF change nothing, and the IRQ never asserts.
//!
//! The power-on state is undefined, and the games set the banks in their reset code, which
//! runs from the fixed last bank. The PRG bank registers start at 0, the CHR banks as a linear
//! layout without the inversion, the mirroring as the header says and the RAM disabled.
//! Without a battery, the RAM starts zeroed.
//!
//! References: <https://www.nesdev.org/wiki/Taito_X1-017> (mappers 82 and 552),
//! <https://www.nesdev.org/wiki/Taito_X1-017_pinout>

use std::io;

use serde::{Deserialize, Serialize};

use super::common::{Chr, PAGES_PER_8K, PRG_ROM_PAGE, map_prg_ram};
use super::{ChrView, MapperError, MapperSnapshot};
use crate::arena::{Access, Arena, Region};
use crate::cart::{Cartridge, Mirroring};

/// Bytes of RAM inside the chip.
pub const RAM_LEN: usize = 0x1400;
/// The values of $7EF7, $7EF8 and $7EF9 that enable the RAM at $6000-$67FF, $6800-$6FFF and
/// $7000-$73FF.
pub const RAM_KEYS: [u8; 3] = [0xCA, 0x69, 0x84];
/// Bits of the PRG bank registers.
const PRG_BITS: u8 = 0x3F;

/// Registers and the chip's RAM: everything a save state needs besides CHR-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct X1017State {
    /// $7EFA, $7EFB and $7EFC as written (bits 0-5): the PRG-ROM banks at $8000, $A000 and
    /// $C000, in the bit order of the mapper number ([`X1017::prg_bank`]).
    pub prg_banks: [u8; 3],
    /// $7EF0-$7EF5 as written: the 2 KiB CHR banks (bit 0 ignored), then the 1 KiB ones.
    pub chr_banks: [u8; 6],
    /// $7EF6 bit 0: vertical mirroring (else horizontal).
    pub vertical: bool,
    /// $7EF6 bit 1: the 2 KiB CHR banks at PPU $1000-$1FFF and the 1 KiB ones at $0000-$0FFF.
    pub chr_inverted: bool,
    /// $7EF7, $7EF8 and $7EF9 hold their keys ([`RAM_KEYS`]): the RAM at $6000-$67FF,
    /// $6800-$6FFF and $7000-$73FF answers.
    pub ram_enabled: [bool; 3],
    /// The chip's RAM ([`RAM_LEN`] bytes), as $6000-$73FF shows it.
    pub ram: Vec<u8>,
}

impl X1017State {
    fn power_on(vertical: bool, ram: Vec<u8>) -> Self {
        Self {
            prg_banks: [0; 3],
            chr_banks: [0, 2, 4, 5, 6, 7],
            vertical,
            chr_inverted: false,
            ram_enabled: [false; 3],
            ram,
        }
    }
}

/// Taito X1-017 board.
#[derive(Debug, Clone)]
pub struct X1017 {
    /// Mapper 82: bits 2-5 of the PRG bank registers select the image's bank.
    m82: bool,
    /// The battery keeps the RAM.
    battery: bool,
    /// Number of 8 KiB PRG-ROM banks (a power of two).
    prg_banks: usize,
    pub(super) chr: Chr,
    /// $7EF6 bit 0 at power-on (the header's mirroring).
    initial_vertical: bool,
    s: X1017State,
    /// Offset into CHR memory of each 1 KiB window of $0000-$1FFF (derived from `s`).
    chr_map: [usize; 8],
}

impl X1017 {
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        let h = &cart.header;
        let m82 = h.mapper == 82;
        let len = h.prg_rom_size;
        if m82 && !(len.is_power_of_two() && (0x4000..=0x20000).contains(&len)) {
            return Err(MapperError::Invalid(
                "mapper 82 PRG-ROM must be a power of two from 16 to 128 KiB (larger images are mapper 552)",
            ));
        }
        if !(len.is_power_of_two() && (0x4000..=0x80000).contains(&len)) {
            return Err(MapperError::Invalid("X1-017 PRG-ROM must be a power of two from 16 to 512 KiB"));
        }
        let chr = Chr::new(cart)?;
        if chr.len() > 0x40000 {
            return Err(MapperError::Invalid("X1-017 CHR must be at most 256 KiB"));
        }
        let initial_vertical = h.mirroring == Mirroring::Vertical;
        let mut m = Self {
            m82,
            battery: h.battery,
            prg_banks: len / 0x2000,
            chr,
            initial_vertical,
            s: X1017State::power_on(initial_vertical, vec![0; RAM_LEN]),
            chr_map: [0; 8],
        };
        m.update_chr();
        Ok(m)
    }

    pub fn number(&self) -> u16 {
        if self.m82 { 82 } else { 552 }
    }

    pub fn name(&self) -> &'static str {
        if self.m82 { "Taito X1-017 (mapper 82 bank order)" } else { "Taito X1-017" }
    }

    /// Registers and RAM.
    pub fn state(&self) -> &X1017State {
        &self.s
    }

    /// Power-on register state; the battery keeps the RAM.
    pub fn power_on(&mut self) {
        let mut ram = std::mem::take(&mut self.s.ram);
        if !self.battery {
            ram.fill(0);
        }
        self.s = X1017State::power_on(self.initial_vertical, ram);
        self.update_chr();
    }

    /// The RAM if the battery keeps it.
    pub fn nvram(&self) -> &[u8] {
        if self.battery { &self.s.ram } else { &[] }
    }

    pub fn nvram_mut(&mut self) -> &mut [u8] {
        if self.battery { &mut self.s.ram } else { &mut [] }
    }

    // ------------------------------------------------------------------ banking

    /// PRG-ROM bank (8 KiB units) of the image shown at $8000, $A000, $C000 or $E000 (`slot`
    /// 0-3).
    pub fn prg_bank(&self, slot: usize) -> usize {
        let bank = match slot {
            0..=2 => {
                let v = self.s.prg_banks[slot];
                // Mapper 552: bits 5-0 are A13-A18; mapper 82: bits 2-5 are A13-A16.
                usize::from(if self.m82 { v >> 2 & 0x0F } else { v.reverse_bits() >> 2 })
            }
            _ => self.prg_banks - 1,
        };
        bank & (self.prg_banks - 1)
    }

    /// 1 KiB CHR bank shown in window `window` (0 = PPU $0000 ... 7 = $1C00).
    pub fn chr_bank(&self, window: usize) -> usize {
        self.chr_map[window] / 0x400
    }

    fn update_chr(&mut self) {
        let c = self.s.chr_banks.map(usize::from);
        let banks = [c[0] & !1, c[0] | 1, c[1] & !1, c[1] | 1, c[2], c[3], c[4], c[5]];
        // The inversion flips PPU A12 on the way to the chip.
        let flip = if self.s.chr_inverted { 4 } else { 0 };
        // CHR memory is a power of two in size.
        let mask = self.chr.len() - 1;
        self.chr_map = std::array::from_fn(|w| (banks[w ^ flip] * 0x400) & mask);
    }

    fn map_prg_slot(&self, arena: &mut Arena, slot: usize) -> io::Result<()> {
        let page = PRG_ROM_PAGE + slot * PAGES_PER_8K;
        arena.map(page, PAGES_PER_8K, Region::PrgRom, self.prg_bank(slot) * 0x2000, Access::Read)
    }

    /// $6000-$7FFF stays unmapped: the registers and the RAM answer through
    /// [`X1017::cpu_write`] and [`X1017::cpu_read`].
    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        map_prg_ram(arena, 0)?;
        (0..4).try_for_each(|slot| self.map_prg_slot(arena, slot))
    }

    // ------------------------------------------------------------------ CPU side

    /// The register (0-15) that a CPU write to `addr` reaches, if any.
    #[inline]
    fn register(addr: u16) -> Option<usize> {
        (addr & 0xFFF0 == 0x7EF0).then_some(usize::from(addr & 0x0F))
    }

    /// Offset in the RAM of `addr`, if the RAM answers there now.
    #[inline]
    fn ram_offset(&self, addr: u16) -> Option<usize> {
        let off = usize::from(addr.wrapping_sub(0x6000));
        // $6000-$67FF, $6800-$6FFF and $7000-$73FF are parts 0, 1 and 2.
        (off < RAM_LEN && self.s.ram_enabled[off >> 11]).then_some(off)
    }

    /// Write to the registers or the RAM; writes elsewhere (PRG-ROM, the rest of
    /// $6000-$7FFF) reach nothing.
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, _follows_write: bool) {
        if let Some(off) = self.ram_offset(addr) {
            self.s.ram[off] = value;
            return;
        }
        let Some(reg) = Self::register(addr) else { return };
        let s = &mut self.s;
        match reg {
            0..=5 => {
                s.chr_banks[reg] = value;
                self.update_chr();
            }
            6 => {
                s.vertical = value & 1 != 0;
                s.chr_inverted = value & 2 != 0;
                self.update_chr();
            }
            7..=9 => s.ram_enabled[reg - 7] = value == RAM_KEYS[reg - 7],
            0xA..=0xC => {
                let slot = reg - 0xA;
                s.prg_banks[slot] = value & PRG_BITS;
                if let Err(e) = self.map_prg_slot(arena, slot) {
                    // Only fails if the host refuses to mmap; nothing sensible to recover.
                    panic!("X1-017 bank switch failed: {e}");
                }
            }
            // $7EFD-$7EFF: the IRQ counter, left out (see the module documentation).
            _ => {}
        }
    }

    /// See [`super::Mapper::write_reaches_ppu`]: the CHR banks, the inversion and the
    /// mirroring.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16) -> bool {
        matches!(Self::register(addr), Some(0..=6))
    }

    /// Reads of the RAM while enabled, and 0 for everything else in $4020-$7FFF, which the
    /// chip's pull-downs give.
    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        self.cpu_peek(addr, open_bus)
    }

    pub fn cpu_peek(&self, addr: u16, _open_bus: u8) -> Option<u8> {
        (addr < 0x8000).then(|| self.ram_offset(addr).map_or(0, |off| self.s.ram[off]))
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
        if self.s.vertical { Mirroring::Vertical } else { Mirroring::Horizontal }
    }

    pub fn irq_line(&self) -> bool {
        false
    }

    // ------------------------------------------------------------------ save states

    pub fn snapshot(&self) -> MapperSnapshot {
        MapperSnapshot::X1017 { state: self.s.clone(), chr_ram: self.chr.snapshot() }
    }

    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        let MapperSnapshot::X1017 { state, chr_ram } = snap else { return Err(MapperError::StateMismatch) };
        if state.prg_banks.iter().any(|&b| b & !PRG_BITS != 0) || state.ram.len() != RAM_LEN {
            return Err(MapperError::StateMismatch);
        }
        self.chr.restore(chr_ram.as_ref())?;
        self.s.clone_from(state);
        self.update_chr();
        Ok(())
    }
}
