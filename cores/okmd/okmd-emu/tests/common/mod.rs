//! What the tests share: consoles with small programs.

use okmd_core::cart::Cartridge;
use okmd_emu::{Config, Emulator};

/// Where the program starts, and the handler of the vertical interrupt.
pub const START: usize = 0x200;
pub const HANDLER: usize = 0x300;

/// Switches the picture, the vertical interrupt and DMA on, clears the word at $FF0020, and waits.
pub const COUNT: [u16; 10] = [
    0x33FC, 0x8174, 0x00C0, 0x0004, // move.w #$8174,$C00004
    0x4279, 0x00FF, 0x0020, // clr.w $FF0020
    0x46FC, 0x2000, // move #$2000,sr
    0x60FE, // bra.s *
];

/// Counts the word at $FF0020 up.
pub const COUNT_UP: [u16; 7] = [
    0x5279, 0x00FF, 0x0020, // addq.w #1,$FF0020
    0x4A79, 0x00C0, 0x0004, // tst.w $C00004
    0x4E73, // rte
];

/// An image of 128 KiB with `program`, `handler`, a header, and 8 KiB of SRAM with a battery on the
/// low half of the bus from $200000 on.
pub fn image(program: &[u16], handler: &[u16]) -> Vec<u8> {
    let mut rom = vec![0; 0x2_0000];
    let mut put = |at: usize, words: &[u16]| {
        for (i, word) in words.iter().enumerate() {
            rom[at + 2 * i..][..2].copy_from_slice(&word.to_be_bytes());
        }
    };
    put(0, &[0x00FF, 0xFF00, 0, START as u16]);
    put(0x78, &[0, HANDLER as u16]);
    put(START, program);
    put(HANDLER, handler);
    put(0x1B0, &[u16::from_be_bytes(*b"RA"), 0xF820, 0x0020, 0x0001, 0x0020, 0x3FFF]);
    rom[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
    rom[0x1F0] = b'U';
    rom
}

pub fn emulator(program: &[u16], handler: &[u16]) -> Emulator {
    emulator_with(program, handler, Config::default())
}

pub fn emulator_with(program: &[u16], handler: &[u16], config: Config) -> Emulator {
    Emulator::new(Cartridge::parse(&image(program, handler)).unwrap(), config).unwrap()
}
