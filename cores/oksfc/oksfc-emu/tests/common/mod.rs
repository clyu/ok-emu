//! What the tests share: a cartridge with an SA-1.

use oksfc_core::cart::Cartridge;

/// A 128 KiB SA-1 cartridge. The S-CPU releases the SA-1 and counts at $7E:0000 while the
/// SA-1 counts at $10 of I-RAM and requests an IRQ of the S-CPU every 64 counts; the S-CPU's
/// IRQ handler counts the IRQs at $7E:0001 and keeps its own count at $7E:0002.
pub fn sa1_cart() -> Cartridge {
    let mut rom = vec![0u8; 0x2_0000];
    let cpu: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xC2, 0x30, 0xA2, 0xFF, 0x1F, 0x9A, // REP #$30 / LDX #$1FFF / TXS
        0xE2, 0x20, // SEP #$20
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV = $C000
        0x9C, 0x00, 0x22, // STZ $2200: release the SA-1
        0xA9, 0x80, 0x8D, 0x01, 0x22, // LDA #$80 / STA $2201: its IRQs reach the S-CPU
        0x58, // CLI
        0xE6, 0x00, // loop: INC $00
        0x80, 0xFC, // BRA loop
    ];
    let irq: &[u8] = &[
        0xA5, 0x00, // LDA $00
        0x85, 0x02, // STA $02
        0xE6, 0x01, // INC $01
        0xA9, 0x80, 0x8D, 0x02, 0x22, // LDA #$80 / STA $2202: clear the request
        0x40, // RTI
    ];
    let sa1: &[u8] = &[
        0xE6, 0x10, // loop: INC $10
        0xA5, 0x10, // LDA $10
        0x29, 0x3F, // AND #$3F
        0xD0, 0xF8, // BNE loop
        0xA9, 0x80, 0x8D, 0x09, 0x22, // LDA #$80 / STA $2209: IRQ to the S-CPU
        0x80, 0xF1, // BRA loop
    ];
    for (at, bytes) in [(0, cpu), (0x1800, irq), (0x4000, sa1)] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC SA-1 MEMORY    ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x07;
    rom[h + 0x18] = 0x05;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&[0x00, 0x98]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}
