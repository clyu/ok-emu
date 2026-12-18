//! The Super Scope in controller port 2: the bits that its receiver shifts out, the latch of
//! the PPU's counters as the beam passes where the gun aims, and what save states keep.

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;
use oksfc_core::cpu::Bus as _;
use oksfc_core::scope::{ScopeInput, buttons};

/// A LoROM image whose program waits.
fn snes() -> Snes {
    let mut rom = vec![0u8; 0x8_0000];
    rom[..3].copy_from_slice(&[0x78, 0x80, 0xFE]); // SEI / BRA *
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC SCOPE TEST     ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x09;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Snes::new(&Cartridge::from_bytes(&rom).unwrap(), None).unwrap()
}

/// The gun aimed at dot 10 of line 50.
fn aimed(buttons: u8) -> Option<ScopeInput> {
    Some(ScopeInput { aim: Some((10, 50)), buttons })
}

/// The master cycle in line 50 at which the counters latch for it: dot 50, before the DRAM
/// refresh, which stops the clock for 40 master cycles.
const LATCH_H: u64 = 50 * 4;

/// Let the master clock run to master cycle `h` of line `v`.
fn run_to(snes: &mut Snes, v: u16, h: u64) {
    while snes.bus.v != v || snes.bus.hcycle() < h {
        snes.bus.tick(2);
    }
}

/// Pulse the latch signal of the controller ports, as a game's own read does.
fn strobe(snes: &mut Snes) {
    snes.bus.write(0x4016, 1);
    snes.bus.write(0x4016, 0);
}

/// The counters as $213C and $213D give them, and whether they were latched since the last
/// read of $213F, which this read clears.
fn latched(snes: &mut Snes) -> (u16, u16, bool) {
    let flag = snes.bus.read(0x213F) & 0x40 != 0;
    let mut pair = |reg: u32| u16::from(snes.bus.read(reg)) | u16::from(snes.bus.read(reg) & 1) << 8;
    (pair(0x213C), pair(0x213D), flag)
}

#[test]
fn port_2_shifts_out_its_bits() {
    let mut snes = snes();
    snes.set_pads([0x8000, 0x8000]);
    snes.set_scope(aimed(buttons::FIRE | buttons::TURBO));
    strobe(&mut snes);
    let bits: Vec<u8> = (0..18).map(|_| snes.bus.read(0x4017) & 3).collect();
    assert_eq!(bits, [1, 0, 1, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1], "Fire, Turbo, the ID, then ones");
    assert_eq!(snes.bus.read(0x4016) & 3, 1, "controller 1's B");
    snes.set_scope(None);
    strobe(&mut snes);
    assert_eq!(snes.bus.read(0x4017) & 3, 1, "a controller again, with B held");
    assert_eq!(snes.bus.read(0x4017) & 3, 0);
}

#[test]
fn the_automatic_read_takes_them() {
    let mut snes = snes();
    snes.bus.write(0x4200, 0x01);
    snes.set_scope(Some(ScopeInput { aim: None, buttons: buttons::CURSOR }));
    run_to(&mut snes, 230, 0);
    assert_eq!((snes.bus.read(0x421A), snes.bus.read(0x421B)), (0xFF, 0x42), "Cursor, Offscreen and the ID");
}

#[test]
fn a_report_latches_the_counters_where_it_aims() {
    let mut snes = snes();
    snes.set_scope(aimed(buttons::FIRE));
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    run_to(&mut snes, 50, LATCH_H - 8);
    assert!(!latched(&mut snes).2, "not before the beam passes there");
    run_to(&mut snes, 50, LATCH_H);
    assert_eq!(latched(&mut snes), (50, 50, true));
    // Fire held in normal mode reports nothing more.
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    run_to(&mut snes, 60, 0);
    assert!(!latched(&mut snes).2);
}

#[test]
fn the_latch_comes_in_order_with_those_of_the_program() {
    let mut snes = snes();
    snes.set_scope(aimed(buttons::CURSOR));
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    // $2137 before the beam, then after it: each latches where it comes.
    run_to(&mut snes, 50, 100);
    snes.bus.read(0x2137);
    run_to(&mut snes, 50, 800);
    assert_eq!(latched(&mut snes), (50, 50, true), "the gun's after $2137's");
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    run_to(&mut snes, 50, 800);
    snes.bus.read(0x2137);
    assert_eq!(latched(&mut snes), (200, 50, true), "$2137's after the gun's");
    // Nothing reads the counters in the line: its end brings the latch all the same.
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    run_to(&mut snes, 51, 0);
    snes.set_scope(None);
    assert_eq!(latched(&mut snes), (50, 50, true));
}

#[test]
fn the_latch_needs_4201_to_hold_the_line_high() {
    let mut snes = snes();
    snes.set_scope(aimed(buttons::CURSOR));
    run_to(&mut snes, 230, 0);
    snes.bus.write(0x4201, 0x7F);
    strobe(&mut snes);
    latched(&mut snes);
    run_to(&mut snes, 60, 0);
    assert!(!latched(&mut snes).2);
    // High again from before the beam passes: it latches.
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    run_to(&mut snes, 50, 0);
    snes.bus.write(0x4201, 0xFF);
    run_to(&mut snes, 60, 0);
    assert_eq!(latched(&mut snes), (50, 50, true));
}

#[test]
fn a_gun_off_the_picture_reports_offscreen_and_latches_nothing() {
    let mut snes = snes();
    snes.set_scope(Some(ScopeInput { aim: None, buttons: buttons::FIRE }));
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    assert_eq!(snes.bus.read(0x4017) & 1, 1, "Fire");
    let offscreen = (1..7).map(|_| snes.bus.read(0x4017) & 1).last();
    assert_eq!(offscreen, Some(1));
    // It aims at the picture as the frame starts: the report went unanswered.
    snes.set_scope(Some(ScopeInput { aim: Some((10, 50)), buttons: buttons::FIRE }));
    run_to(&mut snes, 60, 0);
    assert!(!latched(&mut snes).2);
    // A line that the PPU does not draw has nothing to see.
    snes.set_scope(Some(ScopeInput { aim: Some((10, 240)), buttons: buttons::CURSOR }));
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    run_to(&mut snes, 245, 0);
    assert!(!latched(&mut snes).2);
}

#[test]
fn a_state_keeps_the_report_and_the_latch_to_come() {
    let mut snes = snes();
    snes.set_scope(aimed(buttons::FIRE));
    run_to(&mut snes, 230, 0);
    strobe(&mut snes);
    let reported = snes.save_state();
    run_to(&mut snes, 50, 8);
    let in_line = snes.save_state();
    for state in [reported, in_line] {
        let mut other = self::snes();
        other.load_state(&state).unwrap();
        assert!(other.bus.scope.is_some());
        other.set_scope(aimed(buttons::FIRE));
        run_to(&mut other, 50, LATCH_H);
        assert_eq!(latched(&mut other), (50, 50, true));
    }
    // A state of a console with a controller in port 2 has none.
    let mut other = self::snes();
    other.set_scope(aimed(0));
    other.load_state(&self::snes().save_state()).unwrap();
    assert_eq!(other.bus.scope, None);
}
