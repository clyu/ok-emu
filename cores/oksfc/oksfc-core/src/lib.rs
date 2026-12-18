//! OK-SFC emulation core: the SNES/Super Famicom.
//!
//! The cartridge and how it maps onto the S-CPU's bus ([`cart`]), the 65816 ([`cpu`]), the
//! bus with its timing ([`bus`], [`clock`]) and the fastmem arena that the JIT shares
//! ([`arena`]), the S-SMP ([`smp`], [`apu`]) and the S-DSP ([`dsp`]), the S-CPU's registers ([`io`]) and DMA
//! ([`dma`]), the PPU ([`ppu`]), the SA-1 on cartridges that have one ([`sa1`]), the NEC µPD77C25 of the DSP-n cartridges
//! ([`upd77c25`]), the SPC7110 and its board's clock ([`spc7110`]), the S-DD1 ([`sdd1`]), the
//! Super FX's GSU ([`gsu`]), the Cx4's HG51B169 ([`cx4`]), the S-RTC clock ([`srtc`]), the OBJ
//! controller OBC1 ([`obc1`]), the Super Scope light gun ([`scope`]), the console ([`system`]),
//! its save states ([`savestate`]), the accesses a debugger watches ([`watch`]), the bytes of
//! ROM that cheats change ([`patch`]) and the counts of the work behind emulation
//! ([`counters`]).

pub mod apu;
pub mod arena;
pub mod bus;
pub mod cart;
pub mod clock;
pub mod counters;
pub mod cpu;
pub mod cx4;
pub mod dma;
pub mod dsp;
pub mod gsu;
pub mod io;
pub mod obc1;
pub mod patch;
pub mod ppu;
pub mod sa1;
pub mod savestate;
pub mod scope;
pub mod sdd1;
pub mod smp;
pub mod spc7110;
pub mod srtc;
pub mod system;
pub mod upd77c25;
pub mod watch;

pub use system::{Snes, SnesError};
