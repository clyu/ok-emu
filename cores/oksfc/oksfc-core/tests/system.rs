//! Programs on the whole console: interrupts reach their handlers.

mod common;

use common::native;

/// The NMI handler counts frames in $00:0000.
#[test]
fn the_nmi_handler_runs_once_a_frame() {
    let mut snes = native(
        &[
            0xA9, 0x80, // LDA #$80
            0x8D, 0x00, 0x42, // STA $4200
            0x80, 0xFE, // BRA *
        ],
        &[
            0xEE, 0x00, 0x00, // INC $0000
            0xAD, 0x10, 0x42, // LDA $4210
            0x40, // RTI
        ],
        &[],
    );
    for _ in 0..10 {
        snes.run_frame();
    }
    // The NMI of the frame's end runs in the next.
    assert_eq!(snes.bus.peek(0x7E_0000), 9);
}

/// The IRQ handler counts the lines of a frame, with the timer at HTIME 200 on every line.
#[test]
fn the_h_timer_interrupts_every_line() {
    let mut snes = native(
        &[
            0xA9, 200, // LDA #200
            0x8D, 0x07, 0x42, // STA $4207
            0xA9, 0x10, // LDA #$10
            0x8D, 0x00, 0x42, // STA $4200
            0x58, // CLI
            0x80, 0xFE, // BRA *
        ],
        &[0x40],
        &[
            0xC2, 0x20, // REP #$20
            0xEE, 0x00, 0x00, // INC $0000
            0xE2, 0x20, // SEP #$20
            0xAD, 0x11, 0x42, // LDA $4211
            0x40, // RTI
        ],
    );
    snes.run_frame();
    let before = u16::from_le_bytes([snes.bus.peek(0x7E_0000), snes.bus.peek(0x7E_0001)]);
    snes.run_frame();
    let after = u16::from_le_bytes([snes.bus.peek(0x7E_0000), snes.bus.peek(0x7E_0001)]);
    assert_eq!(after - before, 262);
}
