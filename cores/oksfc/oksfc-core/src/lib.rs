//! OK-SFC emulation core: the SNES/Super Famicom.
//!
//! The cartridge and how it maps onto the S-CPU's bus ([`cart`]), the 65816 ([`cpu`]), the
//! bus with its timing ([`bus`], [`clock`]) and the fastmem arena that the JIT shares
//! ([`arena`]), the S-SMP ([`smp`], [`apu`]), the S-CPU's registers ([`io`]) and DMA
//! ([`dma`]), the PPU ([`ppu`]), the console ([`system`]), its save states ([`savestate`])
//! and the accesses a debugger watches ([`watch`]).

pub mod apu;
pub mod arena;
pub mod bus;
pub mod cart;
pub mod clock;
pub mod cpu;
pub mod dma;
pub mod io;
pub mod ppu;
pub mod savestate;
pub mod smp;
pub mod system;
pub mod watch;

pub use system::{Snes, SnesError};
