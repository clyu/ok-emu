//! Cartridges for tests: a LoROM image with code at $8000 and the interrupt handlers where
//! the test puts them.

#![allow(dead_code)]

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;

/// The native NMI handler's address.
pub const NMI: u16 = 0x9000;
/// The native IRQ handler's address.
pub const IRQ: u16 = 0x9800;

/// Switch to native mode with 8-bit A and 16-bit X and Y, the stack at $1FFF.
pub const NATIVE: &[u8] = &[
    0x78, // SEI
    0x18, // CLC
    0xFB, // XCE
    0xC2, 0x30, // REP #$30
    0xA2, 0xFF, 0x1F, // LDX #$1FFF
    0x9A, // TXS
    0xE2, 0x20, // SEP #$20
];

/// A 128 KiB LoROM image: `code` at $00:8000 (the reset vector), `nmi` at $9000 and `irq` at
/// $9800 (the native vectors).
pub fn lorom(code: &[u8], nmi: &[u8], irq: &[u8]) -> Cartridge {
    Cartridge::from_bytes(&lorom_image(code, nmi, irq)).unwrap()
}

/// The bytes of [`lorom`]'s image, whose header names no chip (chipset at $7FD6).
pub fn lorom_image(code: &[u8], nmi: &[u8], irq: &[u8]) -> Vec<u8> {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..code.len()].copy_from_slice(code);
    rom[0x1000..0x1000 + nmi.len()].copy_from_slice(nmi);
    rom[0x1800..0x1800 + irq.len()].copy_from_slice(irq);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC TEST           ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&NMI.to_le_bytes());
    rom[h + 0x2E..h + 0x30].copy_from_slice(&IRQ.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    rom
}

/// `code` after [`NATIVE`].
pub fn native(code: &[u8], nmi: &[u8], irq: &[u8]) -> Snes {
    let program: Vec<u8> = NATIVE.iter().chain(code).copied().collect();
    Snes::new(&lorom(&program, nmi, irq), None).unwrap()
}
