//! OK-SFC emulation core: the SNES/Super Famicom.
//!
//! The cartridge and how it maps onto the S-CPU's bus ([`cart`]), the 65816 ([`cpu`]).

pub mod cart;
pub mod cpu;
