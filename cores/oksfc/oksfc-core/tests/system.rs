//! Programs on the whole console: interrupts reach their handlers.

mod common;

use common::native;
use oksfc_core::system::RESET_TO_CODE;

/// The NMI handler counts frames in $00:0000.
#[test]
fn the_nmi_handler_runs_once_a_frame() {
    let mut snes = native(
        &[
            0x9C, 0x00, 0x00, // STZ $0000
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

/// The code before [`irq_after`]'s: an IRQ wakes the processor from WAI with I set, and
/// stays up until the handler turns the timer off.
const WOKEN: &[u8] = &[
    0x9C, 0x00, 0x00, // STZ $0000
    0xA9, 0xFF, // LDA #$FF
    0x8D, 0x01, 0x00, // STA $0001
    0xA9, 200, // LDA #200
    0x8D, 0x07, 0x42, // STA $4207
    0xA9, 0x10, // LDA #$10
    0x8D, 0x00, 0x42, // STA $4200
    0xCB, // WAI
];

/// Runs `code` after [`WOKEN`], then two INC $0000 from 0. Gives $0000 as the IRQ handler
/// found it ($FF if it never ran), and as the INCs left it.
fn irq_after(code: &[u8]) -> (u8, u8) {
    let tail: &[u8] = &[
        0xEE, 0x00, 0x00, // INC $0000
        0xEE, 0x00, 0x00, // INC $0000
        0x80, 0xFE, // BRA *
    ];
    let mut snes = native(
        &[WOKEN, code, tail].concat(),
        &[],
        &[
            0xAD, 0x00, 0x00, // LDA $0000
            0x8D, 0x01, 0x00, // STA $0001
            0x9C, 0x00, 0x42, // STZ $4200
            0x40, // RTI
        ],
    );
    snes.run_frame();
    (snes.bus.peek(0x7E_0001), snes.bus.peek(0x7E_0000))
}

/// The instructions that change I in their last cycle (CLI, SEI, REP, SEP and PLP) change it
/// after that cycle polls the interrupts: an IRQ that is up when one clears I waits for the
/// instruction after it, and one that is up when one sets I comes after it all the same.
/// RTI pulls P earlier: an IRQ that it unmasks comes right after it.
#[test]
fn an_irq_sees_i_as_it_was_before_the_last_cycle() {
    // PHP; PLA; AND #$FB; PHA: P with I clear on the stack.
    let unmasked: &[u8] = &[0x08, 0x68, 0x29, 0xFB, 0x48];
    for (name, code) in [("CLI", &[0x58][..]), ("REP #$04", &[0xC2, 0x04]), ("PLP", &[unmasked, &[0x28]].concat())] {
        assert_eq!(irq_after(code), (1, 2), "{name}: taken after the INC that follows it");
    }
    for (name, code) in [("SEI", &[0x78][..]), ("SEP #$04", &[0xE2, 0x04])] {
        assert_eq!(irq_after(&[&[0x58], code].concat()), (0, 2), "CLI; {name}: taken after {name}");
    }
    // PHK; PEA: an RTI's frame that returns to the first INC, after the 10 bytes from PHK
    // to RTI.
    let ret = 0x8000 + (common::NATIVE.len() + WOKEN.len() + 10) as u16;
    let [lo, hi] = ret.to_le_bytes();
    let rti = [&[0x4B, 0xF4, lo, hi], unmasked, &[0x40]].concat();
    assert_eq!(irq_after(&rti), (0, 2), "RTI: taken after it");
}

/// A processor that waits (WAI) or has stopped (STP) idles up to the next event at once, and
/// the console goes on as it would a cycle at a time: with the NMI and the H timer's IRQ
/// waking it (I is set, so the IRQ is not taken), a multiplication running as it waits, and
/// the automatic controller read; it stops after 1200 wakes, in its fifth frame. Each wake
/// adds the H counter's low byte, latched as it wakes, to $0002.
#[test]
fn waiting_and_stopped_processors_skip_to_the_next_event() {
    let code = [
        0x9C, 0x00, 0x00, // STZ $0000
        0xA9, 200, // LDA #200
        0x8D, 0x07, 0x42, // STA $4207
        0xA9, 0x91, // LDA #$91
        0x8D, 0x00, 0x42, // STA $4200
        0xA2, 0xB0, 0x04, // LDX #1200
        // loop:
        0xA9, 0x12, // LDA #$12
        0x8D, 0x02, 0x42, // STA $4202
        0x8D, 0x03, 0x42, // STA $4203
        0xCB, // WAI
        0xAD, 0x37, 0x21, // LDA $2137
        0xAD, 0x3C, 0x21, // LDA $213C
        0x18, // CLC
        0x6D, 0x02, 0x00, // ADC $0002
        0x8D, 0x02, 0x00, // STA $0002
        0xAD, 0x3C, 0x21, // LDA $213C
        0xAD, 0x11, 0x42, // LDA $4211
        0xCA, // DEX
        0xD0, 0xE1, // BNE loop
        0xDB, // STP
    ];
    let (nmi, irq) = ([0xEE, 0x00, 0x00, 0xAD, 0x10, 0x42, 0x40], [0x40]);
    let mut skipping = native(&code, &nmi, &irq);
    let mut stepping = native(&code, &nmi, &irq);
    for frame in 0..6 {
        skipping.run_frame();
        stepping.bus.frame_done = false;
        while !stepping.bus.frame_done {
            stepping.cpu.step(&mut stepping.bus);
        }
        stepping.bus.sync_apu();
        assert!(skipping.save_state() == stepping.save_state(), "frame {frame}: {:?}", skipping.cpu);
        assert_eq!(skipping.cpu.stopped, frame >= 4, "frame {frame}");
    }
    assert_eq!(skipping.bus.peek(0x7E_0000), 4, "NMIs taken");
}

/// After power-on and after the reset button, the first opcode fetch starts 186 master cycles
/// from the release of /RESET.
#[test]
fn code_starts_186_master_cycles_after_reset() {
    let mut snes = native(&[0x80, 0xFE], &[], &[]);
    assert_eq!((snes.bus.v, snes.bus.hcycle()), (0, RESET_TO_CODE));
    // Past line 1's refresh, which would stop the processor in the wait.
    while snes.bus.v != 1 || snes.bus.hcycle() < 600 {
        snes.step();
    }
    let pressed = snes.bus.clock;
    snes.reset();
    assert_eq!(snes.bus.clock - pressed, RESET_TO_CODE);
    assert_eq!(snes.cpu.pc, 0x8000);
}

/// The position in the picture of a master cycle near the S-CPU's, in lines before or after
/// its own, of this frame or the one before.
#[test]
fn positions_of_master_cycles_near_the_s_cpus() {
    let mut snes = native(&[0x80, 0xFE], &[], &[]);
    while snes.bus.v != 3 {
        snes.step();
    }
    let b = &snes.bus;
    assert_eq!(b.position(b.clock), (3, b.hcycle()));
    assert_eq!(b.position(b.line_start - 1), (2, 1363));
    assert_eq!(b.position(b.line_start - 1364 - 10), (1, 1354));
    assert_eq!(b.position(b.line_start + 1364 + 5), (4, 5));
    while snes.bus.v != 0 {
        snes.step();
    }
    let b = &snes.bus;
    assert_eq!(b.position(b.line_start - 1), (261, 1363), "the last line of the frame before");
    assert_eq!(b.position(b.line_start - 22 * 1364), (240, 0));
    // The next frame: line 240 of this one, whose field bit is set, is 4 master cycles short.
    while snes.bus.v == 0 {
        snes.step();
    }
    while snes.bus.v != 0 {
        snes.step();
    }
    let b = &snes.bus;
    assert_eq!(b.position(b.line_start - 22 * 1364), (239, 1360));
}

/// A trace line names the instruction about to run and the registers.
#[test]
fn trace_lines_show_the_next_instruction() {
    let mut snes = native(&[0xA9, 0x12, 0x80, 0xFE], &[], &[]);
    // SEI, CLC, XCE, REP #$30, LDX #$1FFF, TXS, SEP #$20: native mode, 8-bit A.
    for _ in 0..7 {
        snes.step();
    }
    let line = snes.trace_line();
    assert!(line.starts_with("00:800B  A9 12       LDA #$12        A:0000 X:1FFF Y:0000 S:1FFF"), "{line}");
    // XCE left the carry set: emulation mode was.
    assert!(line.contains(" P:nvMxdIzC N "), "{line}");
}
