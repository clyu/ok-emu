//! The GSU as the S-CPU sees it while the chip runs ahead of it, looking for its STOP, and
//! goes back for the S-CPU's accesses before where it has got.

mod common;

use oksfc_core::Snes;
use oksfc_core::arena::Region;
use oksfc_core::cart::Cartridge;

/// The GSU's program, at $00:A000 in ROM: 1024 times, store R1 at R2 in RAM, R2 two bytes
/// further each time; then STOP.
const GSU_CODE: &[u8] = &[
    0xF1, 0x00, 0x04, // IWT R1, #$0400
    0xF2, 0x00, 0x01, // IWT R2, #$0100
    0xB1, 0x32, // loop: FROM R1, STW (R2)
    0xD2, 0xD2, // INC R2, INC R2
    0xE1, // DEC R1
    0x08, 0xF9, // BNE loop
    0x01, // NOP
    0x00, 0x01, // STOP, NOP
];

/// The S-CPU's: give ROM and RAM to the GSU, start it at $A000, and read SFR and RAM at
/// uneven intervals, its interrupts disabled.
const CPU_CODE: &[u8] = &[
    0xA9, 0x18, 0x8D, 0x3A, 0x30, // LDA #$18, STA $303A (SCMR: RON, RAN)
    0xA9, 0x00, 0x8D, 0x1E, 0x30, // LDA #$00, STA $301E
    0xA9, 0xA0, 0x8D, 0x1F, 0x30, // LDA #$A0, STA $301F (R15: GO)
    0xAD, 0x30, 0x30, // loop: LDA $3030
    0xAD, 0x30, 0x30, // LDA $3030
    0xEA, 0xEA, // NOP, NOP
    0xAF, 0x00, 0x01, 0x70, // LDA $70:0100
    0xAD, 0x30, 0x30, // LDA $3030
    0x80, 0xEF, // BRA loop
];

/// A board with a GSU-2 and 32 KiB of RAM, running `CPU_CODE` and `GSU_CODE`.
fn console() -> Snes {
    let program: Vec<u8> = common::NATIVE.iter().chain(CPU_CODE).copied().collect();
    let mut rom = common::lorom_image(&program, &[], &[]);
    rom[0x2000..0x2000 + GSU_CODE.len()].copy_from_slice(GSU_CODE);
    // ROM, GSU and RAM.
    rom[0x7FD6] = 0x14;
    Snes::new(&Cartridge::from_bytes(&rom).unwrap(), None).unwrap()
}

/// After each instruction of the S-CPU, the GSU that it sees, and the RAM, are those of a copy
/// of the chip run up to its moment, and the chip's IRQ is up from the master cycle after its
/// STOP starts.
#[test]
fn the_s_cpu_sees_the_gsu_as_run_up_to_its_moment_and_its_irq_after_the_stop() {
    let mut snes = console();
    while !snes.bus.gsu.as_deref().expect("a GSU").running() {
        snes.step();
    }
    let rom = snes.bus.arena.region(Region::Rom).to_vec();
    let (mut gsu, mut ram) = snes.bus.gsu_seen().unwrap();
    let at = gsu.clone().run_before_stop(u64::MAX, &rom, &mut ram.clone(), None).expect("a STOP");
    let steps = std::iter::from_fn(|| {
        snes.step();
        let c = snes.bus.clock;
        gsu.run_until(c, &rom, &mut ram);
        let (seen, seen_ram) = snes.bus.gsu_seen().unwrap();
        assert_eq!(seen, gsu, "the GSU at master cycle {c}");
        let differs = seen_ram.iter().zip(&ram).position(|(x, y)| x != y);
        assert_eq!(differs, None, "the first byte of RAM that differs at master cycle {c}");
        assert_eq!(snes.bus.cart_irq, c > at, "the IRQ at master cycle {c}, the STOP starting at {at}");
        Some(c)
    })
    .take_while(|&c| c <= at + 1000)
    .count();
    assert!(steps > 1000, "{steps} instructions of the S-CPU");
    assert!(!snes.bus.gsu.as_deref().unwrap().running());
}
