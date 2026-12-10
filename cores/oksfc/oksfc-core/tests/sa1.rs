//! Programs on a console with an SA-1: the two processors pass messages and interrupts, share
//! I-RAM and BW-RAM, and the Super MMC maps ROM for the S-CPU's fastmem.

mod common;

use common::NATIVE;
use oksfc_core::Snes;
use oksfc_core::cart::{Cartridge, MapMode};
use oksfc_core::sa1::SYNC_PERIOD;

/// The S-CPU gives the SA-1 its vectors (reset $C000, IRQ $C800, NMI $CC00) and releases it.
const SA1_BOOT: &[u8] = &[
    0xA9, 0x00, 0x8D, 0x03, 0x22, // LDA #$00 / STA $2203
    0xA9, 0xC0, 0x8D, 0x04, 0x22, // LDA #$C0 / STA $2204
    0xA9, 0x00, 0x8D, 0x07, 0x22, // LDA #$00 / STA $2207
    0xA9, 0xC8, 0x8D, 0x08, 0x22, // LDA #$C8 / STA $2208
    0xA9, 0x00, 0x8D, 0x05, 0x22, // LDA #$00 / STA $2205
    0xA9, 0xCC, 0x8D, 0x06, 0x22, // LDA #$CC / STA $2206
    0x9C, 0x00, 0x22, // STZ $2200
];

/// The SA-1's code for native mode, with 8-bit A and 16-bit X and Y, the stack at $07FF of
/// I-RAM.
const SA1_NATIVE: &[u8] = &[
    0x78, // SEI
    0x18, // CLC
    0xFB, // XCE
    0xC2, 0x30, // REP #$30
    0xA2, 0xFF, 0x07, // LDX #$07FF
    0x9A, // TXS
    0xE2, 0x20, // SEP #$20
];

/// What the cartridge holds.
#[derive(Default)]
struct Code<'a> {
    /// The S-CPU's code, after [`NATIVE`] and [`SA1_BOOT`], and its handlers.
    cpu: &'a [u8],
    nmi: &'a [u8],
    irq: &'a [u8],
    /// The SA-1's code at $C000 and its IRQ and NMI handlers at $C800 and $CC00.
    sa1: &'a [u8],
    sa1_irq: &'a [u8],
    sa1_nmi: &'a [u8],
}

/// A 2 MiB SA-1 cartridge with 32 KiB of BW-RAM and a battery: the S-CPU's code at $00:8000
/// (its reset vector), its NMI and IRQ handlers at $9000 and $9800 (its native vectors), the
/// SA-1's at $C000, $C800 and $CC00. The second 1 MiB block of ROM starts with $B1.
fn sa1_cart(code: &Code) -> Cartridge {
    let mut rom = vec![0u8; 0x20_0000];
    let cpu: Vec<u8> = [NATIVE, SA1_BOOT, code.cpu].concat();
    for (at, bytes) in [
        (0, &cpu[..]),
        (0x1000, code.nmi),
        (0x1800, code.irq),
        (0x4000, code.sa1),
        (0x4800, code.sa1_irq),
        (0x4C00, code.sa1_nmi),
    ] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    rom[0x10_0000] = 0xB1;
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC SA-1 TEST      ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x35;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x05;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2A..h + 0x2C].copy_from_slice(&0x9000u16.to_le_bytes());
    rom[h + 0x2E..h + 0x30].copy_from_slice(&0x9800u16.to_le_bytes());
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&0x8000u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

fn console(code: &Code) -> Snes {
    Snes::new(&sa1_cart(code), None).unwrap()
}

fn run(snes: &mut Snes, frames: usize) {
    for _ in 0..frames {
        snes.run_frame();
    }
}

fn iram(snes: &Snes, at: usize) -> u8 {
    snes.bus.sa1.as_ref().unwrap().iram[at]
}

#[test]
fn the_header_names_the_sa1() {
    let cart = sa1_cart(&Code::default());
    assert_eq!(cart.header.map, MapMode::Sa1);
    assert_eq!(cart.header.sram_size, 32 * 1024);
    assert!(cart.header.battery);
}

/// The SA-1 starts at CRV, writes I-RAM through both its addresses and sends the S-CPU a
/// message, for which the S-CPU waits before it reads I-RAM.
#[test]
fn the_sa1_runs_and_sends_a_message() {
    let mut snes = console(&Code {
        cpu: &[
            0xAD, 0x00, 0x23, // loop: LDA $2300
            0x29, 0x0F, // AND #$0F
            0xC9, 0x05, // CMP #$05
            0xD0, 0xF7, // BNE loop
            0xAD, 0x00, 0x30, // LDA $3000
            0x8D, 0x00, 0x00, // STA $0000
            0x80, 0xFE, // BRA *
        ],
        sa1: &[
            0xA9, 0x42, // LDA #$42
            0x8D, 0x10, 0x00, // STA $0010
            0xAD, 0x10, 0x30, // LDA $3010
            0x1A, // INC A
            0x8D, 0x00, 0x30, // STA $3000
            0xA9, 0x05, // LDA #$05
            0x8D, 0x09, 0x22, // STA $2209
            0xDB, // STP
        ],
        ..Code::default()
    });
    run(&mut snes, 2);
    assert_eq!(snes.bus.peek(0x7E_0000), 0x43);
    assert_eq!(iram(&snes, 0x10), 0x42);
    assert!(snes.bus.sa1.as_ref().unwrap().cpu.stopped);
}

/// The SA-1 interrupts the S-CPU twice, the second time with its own IRQ vector (SIV); the
/// S-CPU's handlers count in WRAM and, once they have cleared the request, tell the SA-1
/// through I-RAM.
#[test]
fn the_sa1_interrupts_the_s_cpu_through_its_vector() {
    let handler = |count: u8| {
        vec![
            0xEE, count, 0x00, // INC $00xx
            0xA9, 0x80, // LDA #$80
            0x8D, 0x02, 0x22, // STA $2202
            0xEE, 0x00, 0x32, // INC $3200
            0x40, // RTI
        ]
    };
    let (first, second) = (handler(0), handler(1));
    let mut rom_irq = first.clone();
    rom_irq.resize(0x100, 0);
    rom_irq.extend_from_slice(&second);
    let mut snes = console(&Code {
        cpu: &[
            0x9C, 0x00, 0x00, // STZ $0000
            0x9C, 0x01, 0x00, // STZ $0001
            0xA9, 0x80, // LDA #$80
            0x8D, 0x01, 0x22, // STA $2201
            0x58, // CLI
            0xCB, // loop: WAI
            0x80, 0xFD, // BRA loop
        ],
        irq: &rom_irq,
        sa1: &[
            0xA9, 0x80, // LDA #$80
            0x8D, 0x09, 0x22, // STA $2209
            0xAD, 0x00, 0x02, // wait: LDA $0200
            0xF0, 0xFB, // BEQ wait
            0xA9, 0x00, // LDA #$00
            0x8D, 0x0E, 0x22, // STA $220E
            0xA9, 0x99, // LDA #$99
            0x8D, 0x0F, 0x22, // STA $220F
            0xA9, 0xC0, // LDA #$C0
            0x8D, 0x09, 0x22, // STA $2209
            0xDB, // STP
        ],
        ..Code::default()
    });
    run(&mut snes, 3);
    assert_eq!((snes.bus.peek(0x7E_0000), snes.bus.peek(0x7E_0001)), (1, 1));
    assert_eq!(iram(&snes, 0x200), 2);
    assert!(!snes.bus.cart_irq, "the S-CPU cleared it");
}

/// The S-CPU sends the SA-1 an IRQ, an NMI, then both; the SA-1's handlers, at CIV and CNV,
/// count them in I-RAM.
#[test]
fn the_s_cpu_interrupts_the_sa1() {
    let pause: &[u8] = &[
        0xA2, 0x00, 0x10, // LDX #$1000
        0xCA, // DEX
        0xD0, 0xFD, // BNE -3
    ];
    let cpu: Vec<u8> = [
        pause,
        &[0xA9, 0x80, 0x8D, 0x00, 0x22], // LDA #$80 / STA $2200
        pause,
        &[0xA9, 0x10, 0x8D, 0x00, 0x22], // LDA #$10 / STA $2200
        pause,
        &[0xA9, 0x90, 0x8D, 0x00, 0x22], // LDA #$90 / STA $2200
        &[0x80, 0xFE],                   // BRA *
    ]
    .concat();
    let sa1: Vec<u8> = [
        SA1_NATIVE,
        &[
            0xA9, 0x90, // LDA #$90
            0x8D, 0x0A, 0x22, // STA $220A
            0x58, // CLI
            0xCB, // loop: WAI
            0x80, 0xFD, // BRA loop
        ],
    ]
    .concat();
    let mut snes = console(&Code {
        cpu: &cpu,
        sa1: &sa1,
        sa1_irq: &[
            0xEE, 0x00, 0x03, // INC $0300
            0xA9, 0x80, // LDA #$80
            0x8D, 0x0B, 0x22, // STA $220B
            0x40, // RTI
        ],
        sa1_nmi: &[
            0xEE, 0x01, 0x03, // INC $0301
            0xA9, 0x10, // LDA #$10
            0x8D, 0x0B, 0x22, // STA $220B
            0x40, // RTI
        ],
        ..Code::default()
    });
    run(&mut snes, 4);
    // Nothing it has done since the S-CPU's last write reaches the S-CPU, which may have left
    // it behind.
    snes.bus.catch_up_sa1();
    assert_eq!((iram(&snes, 0x300), iram(&snes, 0x301)), (2, 2));
}

/// The Super MMC's bank D shows block 1 at $20:8000 and $D0:0000, then block 0 once DXB says
/// so; the S-CPU reads them through fastmem, mapped anew.
#[test]
fn the_super_mmc_maps_rom_for_the_s_cpu() {
    let mut snes = console(&Code {
        cpu: &[
            0xAF, 0x00, 0x80, 0x20, // LDA $20:8000
            0x8D, 0x00, 0x00, // STA $0000
            0xAF, 0x00, 0x00, 0xD0, // LDA $D0:0000
            0x8D, 0x01, 0x00, // STA $0001
            0xA9, 0x80, // LDA #$80
            0x8D, 0x21, 0x22, // STA $2221
            0xAF, 0x00, 0x80, 0x20, // LDA $20:8000
            0x8D, 0x02, 0x00, // STA $0002
            0xAF, 0x00, 0x00, 0xD0, // LDA $D0:0000
            0x8D, 0x03, 0x00, // STA $0003
            0x80, 0xFE, // BRA *
        ],
        ..Code::default()
    });
    assert_eq!(snes.bus.map_generation, 0);
    run(&mut snes, 1);
    let wram: Vec<u8> = (0..4).map(|i| snes.bus.peek(0x7E_0000 + i)).collect();
    assert_eq!(wram, [0xB1, 0xB1, 0x78, 0x78], "block 1, then block 0 (whose first byte is SEI)");
    assert_eq!(snes.bus.map_generation, 1);
}

/// BW-RAM is at $40:0000 and, a block of 8 KiB that BMAPS chooses, at $6000 of the system
/// banks; the SA-1 sees the same through its own window (BMAP).
#[test]
fn bw_ram_shows_through_its_windows() {
    let mut snes = console(&Code {
        cpu: &[
            0xA9, 0x5A, // LDA #$5A
            0x8F, 0x10, 0x20, 0x40, // STA $40:2010
            0xA9, 0x01, // LDA #$01
            0x8D, 0x24, 0x22, // STA $2224
            0xAD, 0x10, 0x60, // LDA $6010
            0x8D, 0x00, 0x00, // STA $0000
            0x80, 0xFE, // BRA *
        ],
        sa1: &[
            0xA9, 0x01, // LDA #$01
            0x8D, 0x25, 0x22, // STA $2225
            0xAD, 0x10, 0x60, // wait: LDA $6010
            0xF0, 0xFB, // BEQ wait
            0x8D, 0x00, 0x30, // STA $3000
            0xDB, // STP
        ],
        ..Code::default()
    });
    run(&mut snes, 2);
    assert_eq!(snes.bus.peek(0x7E_0000), 0x5A);
    assert_eq!(iram(&snes, 0), 0x5A);
    assert_eq!(snes.bus.peek(0x00_6010), 0x5A, "a debugger sees the window too");
}

/// The SA-1's timer interrupts it on every line of its own H/V count; its handler counts them.
#[test]
fn the_sa1_timer_interrupts_every_line() {
    let sa1: Vec<u8> = [
        SA1_NATIVE,
        &[
            0xA9, 100, // LDA #100
            0x8D, 0x12, 0x22, // STA $2212
            0xA9, 0x01, // LDA #$01
            0x8D, 0x10, 0x22, // STA $2210
            0xA9, 0x40, // LDA #$40
            0x8D, 0x0A, 0x22, // STA $220A
            0x58, // CLI
            0xCB, // loop: WAI
            0x80, 0xFD, // BRA loop
        ],
    ]
    .concat();
    let mut snes = console(&Code {
        cpu: &[0x80, 0xFE],
        sa1: &sa1,
        sa1_irq: &[
            0xC2, 0x20, // REP #$20
            0xEE, 0x00, 0x03, // INC $0300
            0xE2, 0x20, // SEP #$20
            0xA9, 0x40, // LDA #$40
            0x8D, 0x0B, 0x22, // STA $220B
            0x40, // RTI
        ],
        ..Code::default()
    });
    let count = |snes: &Snes| u16::from_le_bytes([iram(snes, 0x300), iram(snes, 0x301)]);
    run(&mut snes, 1);
    let (lines, at) = (count(&snes), snes.bus.sa1.as_ref().unwrap().r.clock);
    run(&mut snes, 10);
    let (more, now) = (count(&snes) - lines, snes.bus.sa1.as_ref().unwrap().r.clock);
    let lines = (now - at) / 1364;
    assert!(u64::from(more).abs_diff(lines) <= 1, "{more} interrupts in {lines} lines");
}

/// While the SA-1 waits for a byte of I-RAM, the S-CPU's reads of the chip and the periodic
/// events leave it behind, as it would do nothing else until then; the S-CPU's write of that
/// byte has it catch up, and the S-CPU reads its answer.
#[test]
fn a_waiting_sa1_stays_behind_until_the_s_cpu_writes_what_it_waits_for() {
    let sa1: Vec<u8> = [
        SA1_NATIVE,
        &[
            0xAD, 0x00, 0x30, // wait: LDA $3000
            0xF0, 0xFB, // BEQ wait
            0x1A, // INC A
            0x8D, 0x01, 0x30, // STA $3001
            0xDB, // STP
        ],
    ]
    .concat();
    let mut snes = console(&Code {
        cpu: &[
            0xA2, 0x00, 0x00, // LDX #$0000
            0xAD, 0x02, 0x30, // read: LDA $3002
            0xCA, // DEX
            0xD0, 0xFA, // BNE read (65536 reads, some 12 frames)
            0xA9, 0x01, // LDA #$01
            0x8D, 0x00, 0x30, // STA $3000
            0xAD, 0x01, 0x30, // answer: LDA $3001
            0xF0, 0xFB, // BEQ answer
            0x8D, 0x00, 0x00, // STA $0000
            0x80, 0xFE, // BRA *
        ],
        sa1: &sa1,
        ..Code::default()
    });
    run(&mut snes, 4);
    let behind = snes.bus.clock - snes.bus.sa1.as_ref().unwrap().r.clock;
    assert!(behind > 1_000_000, "the SA-1 left {behind} master cycles behind");
    assert_eq!(iram(&snes, 1), 0);
    run(&mut snes, 14);
    assert_eq!(snes.bus.peek(0x7E_0000), 2, "the S-CPU read the answer");
    assert!(snes.bus.sa1.as_ref().unwrap().cpu.stopped);
}

/// While the SA-1 waits for a byte of I-RAM, its timer matches on every line, and its handler
/// requests an IRQ of the S-CPU on every fourth; the S-CPU wakes it now and then by writing
/// that byte, and it requests another. Caught up at once across a match, it takes the timer's
/// IRQ where it would have running an instruction at a time, as a traced SA-1 does: its IRQs
/// reach the S-CPU, which never reads the chip, at the same moments. Waiting, it has the bus
/// go past its periodic events up to the timer's next match, where a traced one has each come;
/// after the write that wakes it, they come again where they would have.
#[test]
fn a_waiting_sa1_takes_its_timer_s_irqs_as_a_traced_one_does() {
    let sa1: Vec<u8> = [
        SA1_NATIVE,
        &[
            0xA9, 100, // LDA #100
            0x8D, 0x12, 0x22, // STA $2212
            0xA9, 0x01, // LDA #$01
            0x8D, 0x10, 0x22, // STA $2210: the H timer
            0xA9, 0x40, // LDA #$40
            0x8D, 0x0A, 0x22, // STA $220A: its IRQ
            0x58, // CLI
            0xAD, 0x00, 0x30, // wait: LDA $3000
            0xF0, 0xFB, // BEQ wait
            0x9C, 0x00, 0x30, // STZ $3000
            0xA9, 0x80, // LDA #$80
            0x8D, 0x09, 0x22, // STA $2209: IRQ to the S-CPU
            0x80, 0xF1, // BRA wait
        ],
    ]
    .concat();
    let code = Code {
        cpu: &[
            0x64, 0x04, 0x64, 0x06, 0x64, 0x07, // STZ $04; STZ $06; STZ $07
            0xA9, 0x80, // LDA #$80
            0x8D, 0x01, 0x22, // STA $2201: the SA-1's IRQs reach the S-CPU
            0x58, // CLI
            0xE6, 0x00, // loop: INC $00
            0xD0, 0xFC, // BNE loop
            0xA9, 0x01, // LDA #$01
            0x8D, 0x00, 0x30, // STA $3000: wake the SA-1
            0x80, 0xF5, // BRA loop
        ],
        irq: &[
            0x48, // PHA
            0xA5, 0x00, // LDA $00
            0x18, // CLC
            0x65, 0x04, // ADC $04
            0x85, 0x04, // STA $04: the sum of the counts at which the IRQs came
            0xC2, 0x20, // REP #$20
            0xE6, 0x06, // INC $06: the IRQs
            0xE2, 0x20, // SEP #$20
            0xA9, 0x80, // LDA #$80
            0x8D, 0x02, 0x22, // STA $2202: clear the request
            0x68, // PLA
            0x40, // RTI
        ],
        sa1: &sa1,
        sa1_irq: &[
            0x48, // PHA
            0xEE, 0x00, 0x03, // INC $0300
            0xAD, 0x00, 0x03, // LDA $0300
            0x29, 0x03, // AND #$03
            0xD0, 0x05, // BNE clear
            0xA9, 0x80, // LDA #$80
            0x8D, 0x09, 0x22, // STA $2209: IRQ to the S-CPU, every fourth line
            0xA9, 0x40, // clear: LDA #$40
            0x8D, 0x0B, 0x22, // STA $220B
            0x68, // PLA
            0x40, // RTI
        ],
        ..Code::default()
    };
    let (mut plain, mut traced) = (console(&code), console(&code));
    traced.bus.sa1_trace = Some(Vec::new());
    let seen = |snes: &Snes| (snes.bus.clock, [0, 4, 6, 7].map(|a| snes.bus.peek(0x7E_0000 + a)));
    for frame in 0..8 {
        plain.run_frame();
        traced.run_frame();
        traced.bus.sa1_trace.as_mut().unwrap().clear();
        assert_eq!(seen(&plain), seen(&traced), "frame {frame}: the clock, and the S-CPU's count, sum and IRQs");
    }
    let irqs = u16::from_le_bytes([plain.bus.peek(0x7E_0006), plain.bus.peek(0x7E_0007)]);
    assert!(irqs > 8 * 60, "{irqs} IRQs");
}

/// A busy SA-1, which the S-CPU leaves alone, catches up at the bus's periodic events only
/// while it may raise the S-CPU's IRQ line: not before the S-CPU enables its request in SIE,
/// nor once it has made one, until the S-CPU clears it. Left behind, it runs the same
/// instructions as a traced one, which the events have catch up all along.
#[test]
fn a_busy_sa1_catches_up_periodically_only_while_it_may_interrupt_the_s_cpu() {
    let sa1: Vec<u8> = [
        SA1_NATIVE,
        &[
            0xEE, 0x10, 0x00, // wait: INC $0010
            0xAD, 0x00, 0x01, // LDA $0100
            0xF0, 0xF8, // BEQ wait
            0xA9, 0x80, // LDA #$80
            0x8D, 0x09, 0x22, // STA $2209: IRQ to the S-CPU
            0xEE, 0x10, 0x00, // busy: INC $0010
            0x80, 0xFB, // BRA busy
        ],
    ]
    .concat();
    // Each stretch of 65536 iterations takes some 6 frames, without the IRQ, which SEI masks.
    let code = Code {
        cpu: &[
            0x64, 0x00, // STZ $00: stage 0
            0xA2, 0x00, 0x00, // LDX #$0000
            0xCA, // s0: DEX
            0xD0, 0xFD, // BNE s0
            0xA9, 0x80, // LDA #$80
            0x8D, 0x01, 0x22, // STA $2201: the SA-1's request reaches the S-CPU
            0xA9, 0x01, // LDA #$01
            0x85, 0x00, // STA $00: stage 1
            0xCA, // s1: DEX
            0xD0, 0xFD, // BNE s1
            0x8D, 0x00, 0x31, // STA $3100: have the SA-1 request it
            0xA9, 0x02, // LDA #$02
            0x85, 0x00, // STA $00: stage 2
            0xCA, // s2: DEX
            0xD0, 0xFD, // BNE s2
            0xA9, 0x80, // LDA #$80
            0x8D, 0x02, 0x22, // STA $2202: clear it
            0xA9, 0x03, // LDA #$03
            0x85, 0x00, // STA $00: stage 3
            0x80, 0xFE, // BRA *
        ],
        sa1: &sa1,
        ..Code::default()
    };
    let (mut plain, mut traced) = (console(&code), console(&code));
    traced.bus.sa1_trace = Some(Vec::new());
    let behind = |snes: &Snes| snes.bus.clock.saturating_sub(snes.bus.sa1.as_ref().unwrap().r.clock);
    let mut frame = 0;
    let mut run_frame = |plain: &mut Snes, traced: &mut Snes| {
        assert!(frame < 40, "the stages took over 40 frames");
        plain.run_frame();
        traced.run_frame();
        traced.bus.sa1_trace.as_mut().unwrap().clear();
        frame += 1;
    };
    // Into each stage, then two frames on.
    for (stage, irq, near) in [(0, false, false), (1, false, true), (2, true, false), (3, false, true)] {
        while plain.bus.peek(0x7E_0000) != stage {
            run_frame(&mut plain, &mut traced);
        }
        run_frame(&mut plain, &mut traced);
        run_frame(&mut plain, &mut traced);
        assert_eq!(plain.bus.peek(0x7E_0000), stage, "stage {stage}: still in it");
        assert_eq!(plain.bus.cart_irq, irq, "stage {stage}: the IRQ line");
        let (left, kept) = (behind(&plain), behind(&traced));
        assert!(kept <= SYNC_PERIOD, "stage {stage}: the traced SA-1 {kept} master cycles behind");
        if near {
            assert!(left <= SYNC_PERIOD, "stage {stage}: the SA-1 {left} master cycles behind");
        } else {
            assert!(left > 500_000, "stage {stage}: the SA-1 only {left} master cycles behind");
        }
        // As a debugger that reads its memories has it.
        plain.bus.catch_up_sa1();
        traced.bus.catch_up_sa1();
        let seen = |snes: &Snes| {
            let sa1 = snes.bus.sa1.as_ref().unwrap();
            (sa1.r.clock, sa1.iram[0x10], sa1.cpu.pc24(), snes.bus.cart_irq)
        };
        assert_eq!(seen(&plain), seen(&traced), "stage {stage}: caught up, the plain and traced SA-1");
    }
}

/// A save state keeps the SA-1 in the middle of its work: going back to it and running on
/// does as running on did.
#[test]
fn a_save_state_keeps_the_sa1() {
    let sa1: Vec<u8> = [
        SA1_NATIVE,
        &[
            0xEE, 0x00, 0x03, // loop: INC $0300
            0xD0, 0xFB, // BNE loop
            0xEE, 0x01, 0x03, // INC $0301
            0x80, 0xF6, // BRA loop
        ],
    ]
    .concat();
    let code = Code {
        cpu: &[
            0xA9, 0x80, // LDA #$80
            0x8D, 0x01, 0x22, // STA $2201: the SA-1's request would reach the S-CPU, so it catches up
            0x80, 0xFE, // BRA *
        ],
        sa1: &sa1,
        ..Code::default()
    };
    let mut snes = console(&code);
    run(&mut snes, 3);
    let state = snes.save_state();
    run(&mut snes, 2);
    let after = snes.bus.sa1.clone();
    let mut other = console(&code);
    other.load_state(&state).unwrap();
    run(&mut other, 2);
    assert_eq!(other.bus.sa1, after);
    assert_ne!(iram(&other, 0x301), 0, "the SA-1 ran");
}

/// Character conversion 1: the SA-1 enables it; the S-CPU points it at a bitmap in BW-RAM (2
/// bits a dot, 2 characters wide) and its buffer in I-RAM, and its DMA reads the bitmap's
/// address range into VRAM as two characters, which the chip converts as they are read.
#[test]
fn character_conversion_1_feeds_the_s_cpu_s_dma_with_characters() {
    let mut snes = console(&Code {
        cpu: &[
            0xAD, 0x00, 0x23, // wait: LDA $2300
            0x29, 0x0F, // AND #$0F
            0xF0, 0xF9, // BEQ wait
            0xA9, 0x06, 0x8D, 0x31, 0x22, // LDA #$06; STA $2231 (2 bits, 2 wide)
            0x9C, 0x32, 0x22, 0x9C, 0x33, 0x22, 0x9C, 0x34, 0x22, // STZ $2232-$2234
            0x9C, 0x35, 0x22, // STZ $2235
            0xA9, 0x01, 0x8D, 0x36, 0x22, // LDA #$01; STA $2236 (buffer at I-RAM $100)
            0xA9, 0x80, 0x8D, 0x15, 0x21, // LDA #$80; STA $2115
            0x9C, 0x16, 0x21, 0x9C, 0x17, 0x21, // STZ $2116; STZ $2117
            0xA9, 0x01, 0x8D, 0x00, 0x43, // LDA #$01; STA $4300
            0xA9, 0x18, 0x8D, 0x01, 0x43, // LDA #$18; STA $4301
            0x9C, 0x02, 0x43, 0x9C, 0x03, 0x43, // STZ $4302; STZ $4303
            0xA9, 0x40, 0x8D, 0x04, 0x43, // LDA #$40; STA $4304
            0xA9, 0x20, 0x8D, 0x05, 0x43, 0x9C, 0x06, 0x43, // 32 bytes
            0xA9, 0x01, 0x8D, 0x0B, 0x42, // LDA #$01; STA $420B
            0xA9, 0x80, 0x8D, 0x31, 0x22, // LDA #$80; STA $2231
            0x80, 0xFE, // BRA *
        ],
        sa1: &[
            0xA9, 0xB0, 0x8D, 0x30, 0x22, // LDA #$B0; STA $2230
            0xA9, 0x01, 0x8D, 0x09, 0x22, // LDA #$01; STA $2209
            0xDB, // STP
        ],
        ..Code::default()
    });
    // The bitmap's lines are 4 bytes: character 0's first line is dots 1, 2, 3, 0, 0, 0, 0, 1,
    // character 1's last line all 3.
    let bwram = snes.bus.arena.region_mut(oksfc_core::arena::Region::Sram);
    bwram[0] = 0b00_11_10_01;
    bwram[1] = 0b01_00_00_00;
    bwram[7 * 4 + 2] = 0xFF;
    bwram[7 * 4 + 3] = 0xFF;
    run(&mut snes, 2);
    let vram = &snes.bus.ppu.vram;
    assert_eq!(vram[0], u16::from_le_bytes([0b1010_0001, 0b0110_0000]), "character 0, line 0");
    assert_eq!(vram[15], 0xFFFF, "character 1, line 7");
    assert!(vram[1..15].iter().all(|&w| w == 0), "{:04X?}", &vram[..16]);
    assert!(!snes.bus.sa1.as_ref().unwrap().r.cc1, "ended");
}
