//! OK-FC emulation core.
//!
//! Cartridge parsing, mappers, the cycle-exact 6502 interpreter, PPU, APU, bus,
//! scheduler, and the host-mapped fastmem arena shared with the JIT.

pub mod bus;
pub mod cart;
pub mod cpu;
