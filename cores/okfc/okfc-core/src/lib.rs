//! OK-FC emulation core.
//!
//! Cartridge parsing, mappers, the cycle-exact 6502 interpreter, PPU, APU, bus,
//! scheduler, and the host-mapped fastmem arena shared with the JIT.

pub mod apu;
pub mod arena;
pub mod bus;
pub mod cart;
pub mod clock;
pub mod counters;
pub mod cpu;
pub mod host;
pub mod input;
pub mod mapper;
pub mod palette;
pub mod ppu;
pub mod savestate;
pub mod sched;
pub mod system;

pub use system::{Nes, NesConfig, NesError};
