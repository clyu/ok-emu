//! Cartridge mappers.
//!
//! Mappers use enum dispatch: [`Mapper`] has one variant per supported board and forwards
//! every call with a `match`, which keeps calls static (and inlinable) and makes save states
//! trivial to serialize. Adding a board means adding a module, a variant, and one line per
//! forwarding method.
//!
//! Division of labour with the arena: the system maps RAM ($0000–$1FFF) and leaves the
//! register areas ($2000–$5FFF) unmapped; the mapper owns $6000–$FFFF and the PPU pattern
//! tables. CPU writes that the page protection rejects in the mapper's area (register writes
//! into ROM, writes to disabled PRG-RAM) arrive at [`Mapper::cpu_write`].
//!
//! Some boards care about the CPU write timing: the MMC1 ignores serial writes on the cycle
//! after another write, so [`Mapper::cpu_write`] says whether the previous CPU bus cycle was a
//! write.
//!
//! Boards with a scanline counter clocked by PPU address line A12 (MMC3) also see every A12
//! change ([`Mapper::ppu_a12`]) and tell the console how many counted rises it takes to raise
//! their IRQ ([`Mapper::a12_forecast`]), so the lazily run PPU can be caught up in time.

pub mod cnrom;
pub mod common;
pub mod mmc1;
pub mod mmc3;
pub mod nrom;
pub mod uxrom;

use std::io;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arena::Arena;
use crate::cart::{Cartridge, Mirroring};

pub use cnrom::Cnrom;
pub use mmc1::Mmc1;
pub use mmc3::Mmc3;
pub use nrom::Nrom;
pub use uxrom::Uxrom;

/// Mapper construction / restore errors.
#[derive(Debug, Error)]
pub enum MapperError {
    #[error("mapper {0} is not supported")]
    Unsupported(u16),
    #[error("invalid cartridge for this mapper: {0}")]
    Invalid(&'static str),
    #[error("save state does not match this mapper")]
    StateMismatch,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Serializable mapper state (everything not derivable from the ROM image).
///
/// New variants go at the end: save states store the variant index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MapperSnapshot {
    Nrom { chr_ram: Option<Vec<u8>> },
    Uxrom { bank: u32, chr_ram: Option<Vec<u8>> },
    Mmc3 { state: mmc3::Mmc3State, chr_ram: Option<Vec<u8>> },
    Mmc1 { state: mmc1::Mmc1State, chr_ram: Option<Vec<u8>> },
    Cnrom { bank: u32, chr_ram: Option<Vec<u8>> },
}

/// What the console needs to predict the IRQ of an A12-clocked scanline counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct A12Forecast {
    /// A12 level as the board last saw it.
    pub high: bool,
    /// PPU dot at which A12 last went low.
    pub fall: u64,
    /// A rise clocks the counter only if A12 was low for at least this many dots.
    pub min_low: u64,
    /// Counted rises until the IRQ asserts (at least 1).
    pub clocks: u32,
}

/// The pattern tables as the PPU currently sees them: the CHR memory and the offset of each
/// 1 KiB window of $0000-$1FFF in it. See [`Mapper::chr_view`].
#[derive(Debug, Clone, Copy)]
pub struct ChrView<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) windows: [usize; 8],
}

impl ChrView<'_> {
    /// Pattern-table read ($0000-$1FFF), the same as [`Mapper::ppu_read`].
    #[inline(always)]
    pub fn read(&self, addr: u16) -> u8 {
        self.data[self.windows[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF)]
    }
}

/// A supported cartridge board.
#[derive(Debug, Clone)]
pub enum Mapper {
    Nrom(Nrom),
    Mmc1(Mmc1),
    Uxrom(Uxrom),
    Cnrom(Cnrom),
    Mmc3(Mmc3),
}

macro_rules! dispatch {
    ($self:expr, $m:ident => $body:expr) => {
        match $self {
            Mapper::Nrom($m) => $body,
            Mapper::Mmc1($m) => $body,
            Mapper::Uxrom($m) => $body,
            Mapper::Cnrom($m) => $body,
            Mapper::Mmc3($m) => $body,
        }
    };
}

impl Mapper {
    /// Build the mapper for a cartridge.
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        match cart.header.mapper {
            0 => Ok(Mapper::Nrom(Nrom::new(cart)?)),
            1 => Ok(Mapper::Mmc1(Mmc1::new(cart)?)),
            2 => Ok(Mapper::Uxrom(Uxrom::new(cart)?)),
            3 => Ok(Mapper::Cnrom(Cnrom::new(cart)?)),
            4 => Ok(Mapper::Mmc3(Mmc3::new(cart)?)),
            n => Err(MapperError::Unsupported(n)),
        }
    }

    /// iNES mapper number.
    pub fn number(&self) -> u16 {
        dispatch!(self, m => m.number())
    }

    /// Human-readable board name.
    pub fn name(&self) -> &'static str {
        dispatch!(self, m => m.name())
    }

    /// Reset the registers to their power-on state; the caller re-applies the mappings.
    pub fn power_on(&mut self) {
        dispatch!(self, m => m.power_on())
    }

    /// (Re)apply the CPU-side memory mappings for $6000–$FFFF to the arena.
    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        dispatch!(self, m => m.apply_mappings(arena))
    }

    /// CPU write to $4020–$FFFF that the fast path rejected. `follows_write`: the CPU's
    /// previous bus cycle was also a write (the second write of a read-modify-write
    /// instruction).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, follows_write: bool) {
        dispatch!(self, m => m.cpu_write(arena, addr, value, follows_write))
    }

    /// CPU read from an unbacked address in $4020–$FFFF (expansion area). `None` = open bus.
    pub fn cpu_read(&mut self, addr: u16) -> Option<u8> {
        dispatch!(self, m => m.cpu_read(addr))
    }

    /// Side-effect-free variant of [`Mapper::cpu_read`].
    pub fn cpu_peek(&self, addr: u16) -> Option<u8> {
        dispatch!(self, m => m.cpu_peek(addr))
    }

    /// PPU pattern-table read ($0000–$1FFF).
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        dispatch!(self, m => m.ppu_read(addr))
    }

    /// The pattern tables as currently banked, for reading without a dispatch per fetch.
    ///
    /// It stays valid until the CPU next writes to the board: pattern reads of the supported
    /// boards have no side effects, and their CHR banks only change on CPU writes (A12 only
    /// clocks the MMC3's IRQ counter). The batched scanline renderer, during which the CPU
    /// does not run, relies on this. A board whose reads switch banks (MMC2's latches) would
    /// need the renderer to handle it.
    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        dispatch!(self, m => m.chr_view())
    }

    /// Side-effect-free pattern-table read.
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        dispatch!(self, m => m.ppu_peek(addr))
    }

    /// PPU pattern-table write ($0000–$1FFF; ignored for CHR-ROM).
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        dispatch!(self, m => m.ppu_write(addr, value))
    }

    /// Byte of the pattern memory (CHR-ROM or CHR-RAM) at `offset`, regardless of banking.
    pub fn chr_peek(&self, offset: usize) -> u8 {
        dispatch!(self, m => m.chr_peek(offset))
    }

    /// Debugger write to the pattern memory at `offset`, even if it is CHR-ROM.
    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        dispatch!(self, m => m.chr_poke(offset, value))
    }

    /// Size of the pattern memory (CHR-ROM or CHR-RAM) in bytes.
    pub fn chr_len(&self) -> usize {
        dispatch!(self, m => m.chr_len())
    }

    /// Current nametable mirroring.
    pub fn mirroring(&self) -> Mirroring {
        dispatch!(self, m => m.mirroring())
    }

    /// Mapper IRQ output level.
    pub fn irq_line(&self) -> bool {
        dispatch!(self, m => m.irq_line())
    }

    /// Does a CPU write to `addr` in the board's area change what the PPU sees (CHR banks,
    /// mirroring, an A12-clocked IRQ counter)? The PPU is caught up before such writes, so
    /// the pixels and A12 clocks before the write still use the old values. Writes that only
    /// switch PRG banks or protect PRG-RAM skip that.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        match self {
            Mapper::Mmc1(m) => m.write_reaches_ppu(addr, value),
            Mapper::Cnrom(m) => m.write_reaches_ppu(addr),
            Mapper::Mmc3(m) => m.write_reaches_ppu(addr, value),
            _ => false,
        }
    }

    /// Does the board watch PPU address line A12? The PPU only reports A12 changes to boards
    /// that do.
    #[inline(always)]
    pub fn watches_a12(&self) -> bool {
        matches!(self, Mapper::Mmc3(_))
    }

    /// PPU address line A12 is now `high`, at PPU dot `dot` (counted from power-on).
    #[inline]
    pub fn ppu_a12(&mut self, high: bool, dot: u64) {
        if let Mapper::Mmc3(m) = self {
            m.ppu_a12(high, dot);
        }
    }

    /// How the board's IRQ depends on future A12 rises; `None` if no rise can raise it.
    pub fn a12_forecast(&self) -> Option<A12Forecast> {
        match self {
            Mapper::Mmc3(m) => m.a12_forecast(),
            _ => None,
        }
    }

    /// Bytes of the PRG-RAM region that the cartridge battery keeps while the console is off,
    /// given the header's PRG-NVRAM size. NES 2.0 only gives the sizes; which RAM the battery
    /// backs on boards with both is a property of the board.
    pub fn battery_prg_ram(&self, nvram: usize) -> Range<usize> {
        match self {
            Mapper::Mmc1(m) => m.battery_prg_ram(nvram),
            // These boards have a single RAM chip (at most 8 KiB).
            _ => 0..nvram,
        }
    }

    /// Capture the mutable mapper state.
    pub fn snapshot(&self) -> MapperSnapshot {
        dispatch!(self, m => m.snapshot())
    }

    /// Restore a snapshot; the caller re-applies the mappings afterwards.
    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        dispatch!(self, m => m.restore(snap))
    }
}
