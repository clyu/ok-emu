//! A console with a Cx4 board: the chip's space on the bus, its program running behind the
//! S-CPU and the IRQ that it requests as it stops, and what save states and the reset button
//! keep of it.

use oksfc_core::Snes;
use oksfc_core::cart::{Cartridge, MapMode};
use oksfc_core::cpu::Bus as _;
use oksfc_core::cx4::status;

/// Where the program lies in ROM: LoROM's $02:8000.
const PROGRAM: usize = 0x1_0000;
/// The program's no-operations before its stop.
const NOPS: u64 = 200;

/// A 128 KiB image with Mega Man X2's header (map mode $20, chipset $F3, sub-type $10 in the
/// extended header), the program of page 0 at [`PROGRAM`]: [`NOPS`] no-operations, then a stop.
fn cart() -> Cartridge {
    let mut rom = vec![0u8; 0x2_0000];
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC CX4 TEST       ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0xF3;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1A] = 0x33;
    rom[h - 1] = 0x10;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    rom[0] = 0x78;
    let stop = PROGRAM + 2 * NOPS as usize;
    rom[stop..stop + 2].copy_from_slice(&0xFC00u16.to_le_bytes());
    Cartridge::from_bytes(&rom).unwrap()
}

/// Run the program of page 0 from its start: the base address at $02:8000, the IRQ on. The
/// master cycles before and after the write that starts it.
fn start(snes: &mut Snes) -> (u64, u64) {
    for (reg, v) in [(0x7F49, 0x00), (0x7F4A, 0x80), (0x7F4B, 0x02), (0x7F4D, 0), (0x7F4E, 0), (0x7F51, 0)] {
        snes.bus.write(reg, v);
    }
    let before = snes.bus.clock;
    snes.bus.write(0x7F4F, 0);
    (before, snes.bus.clock)
}

#[test]
fn the_board_has_the_chip() {
    let snes = Snes::new(&cart(), None).unwrap();
    assert_eq!(snes.bus.board.map, MapMode::Cx4);
    assert!(snes.bus.cx4.is_some());
}

#[test]
fn the_ram_and_the_registers_are_in_every_system_bank() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x00_6010, 0x11);
    assert_eq!(snes.bus.read(0xBF_7010), 0x11, "the RAM again at $7000");
    snes.bus.write(0x80_7F80, 0x22);
    assert_eq!(snes.bus.read(0x3F_7FC0), 0x22, "R0 again at $7FC0");
    assert_eq!(snes.bus.read(0x70_1234), 0, "the RAM that no board has");
    snes.bus.read(0x00_8000);
    assert_eq!(snes.bus.read(0x00_6C00), 0x78, "past the RAM: open bus");
}

#[test]
fn the_irq_comes_as_the_program_stops() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    // The page loaded at a cycle a byte, the no-operations and the stop at a cycle each, from
    // the write's moment.
    let t = snes.bus.timing;
    let stops = |master| t.master_of_cx4(t.cx4_cycles(master) + 512 + NOPS + 1);
    let (before, after) = start(&mut snes);
    assert_eq!(snes.bus.read(0x7F5E) & status::BUSY, status::BUSY);
    // Idle cycles, which leave the chip alone: its event has it catch up.
    while !snes.bus.irq_line() {
        assert!(snes.bus.clock < stops(after), "no IRQ by master cycle {}", snes.bus.clock);
        snes.bus.idle();
    }
    assert!(snes.bus.clock >= stops(before), "the IRQ at master cycle {}, too early", snes.bus.clock);
    assert_eq!(snes.bus.read(0x7F5E), status::IRQ);
    snes.bus.write(0x7F51, 1);
    assert!(!snes.bus.irq_line(), "off, the line goes back");
    snes.bus.write(0x7F5E, 0);
    assert_eq!(snes.bus.read(0x7F5E), 0, "a write clears the flag");
    // With the IRQ off, the program runs without an event to come.
    snes.bus.write(0x7F4F, 0);
    assert_eq!(snes.bus.cx4_sync, u64::MAX);
    for _ in 0..1000 {
        snes.bus.idle();
    }
    assert_eq!(snes.bus.read(0x7F5E), 0);
    assert!(!snes.bus.irq_line());
}

#[test]
fn a_state_keeps_the_running_chip_and_the_reset_button_stops_it() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    snes.bus.write(0x6000, 0x5A);
    start(&mut snes);
    for _ in 0..100 {
        snes.bus.idle();
    }
    let state = snes.save_state();
    let (chip, sync) = (snes.bus.cx4.clone(), snes.bus.cx4_sync);
    snes.bus.write(0x7F53, 0);
    snes.bus.write(0x6000, 0);
    snes.load_state(&state).unwrap();
    assert_eq!((&snes.bus.cx4, snes.bus.cx4_sync), (&chip, sync), "its event comes as before");
    assert!(snes.save_state() == state, "saving again gives the same state");
    let mut fresh = Snes::new(&cart(), None).unwrap();
    fresh.load_state(&state).unwrap();
    assert_eq!(fresh.bus.cx4, chip, "the cache pages as the chip has loaded them, decoded");
    snes.reset();
    assert_eq!(snes.bus.read(0x7F5E), 0, "stopped");
    assert_eq!(snes.bus.cx4_sync, u64::MAX);
    assert_eq!(snes.bus.read(0x6000), 0x5A, "the RAM stays");
}
