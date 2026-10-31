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

pub mod common;
pub mod nrom;
pub mod uxrom;

use std::io;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arena::Arena;
use crate::cart::{Cartridge, Mirroring};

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MapperSnapshot {
    Nrom { chr_ram: Option<Vec<u8>> },
    Uxrom { bank: u32, chr_ram: Option<Vec<u8>> },
}

/// A supported cartridge board.
#[derive(Debug, Clone)]
pub enum Mapper {
    Nrom(Nrom),
    Uxrom(Uxrom),
}

macro_rules! dispatch {
    ($self:expr, $m:ident => $body:expr) => {
        match $self {
            Mapper::Nrom($m) => $body,
            Mapper::Uxrom($m) => $body,
        }
    };
}

impl Mapper {
    /// Build the mapper for a cartridge.
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        match cart.header.mapper {
            0 => Ok(Mapper::Nrom(Nrom::new(cart)?)),
            2 => Ok(Mapper::Uxrom(Uxrom::new(cart)?)),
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

    /// (Re)apply the CPU-side memory mappings for $6000–$FFFF to the arena.
    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        dispatch!(self, m => m.apply_mappings(arena))
    }

    /// CPU write to $4020–$FFFF that the fast path rejected.
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8) {
        dispatch!(self, m => m.cpu_write(arena, addr, value))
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

    /// Side-effect-free pattern-table read.
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        dispatch!(self, m => m.ppu_peek(addr))
    }

    /// PPU pattern-table write ($0000–$1FFF; ignored for CHR-ROM).
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        dispatch!(self, m => m.ppu_write(addr, value))
    }

    /// Debugger write to pattern memory, even if it is CHR-ROM.
    pub fn chr_poke(&mut self, addr: u16, value: u8) {
        dispatch!(self, m => m.chr_poke(addr, value))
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

    /// Capture the mutable mapper state.
    pub fn snapshot(&self) -> MapperSnapshot {
        dispatch!(self, m => m.snapshot())
    }

    /// Restore a snapshot; the caller re-applies the mappings afterwards.
    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        dispatch!(self, m => m.restore(snap))
    }
}
