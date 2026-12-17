//! A console with an S-RTC board: its ports on the bus, the time it counts, and what save
//! states, the reset button and the power switch keep of it.

use oksfc_core::Snes;
use oksfc_core::cart::Cartridge;
use oksfc_core::cpu::Bus as _;

/// A 5 MiB ExHiROM image with chipset `chipset` and 2 KiB of SRAM, as Dai Kaiju Monogatari 2's,
/// whose program waits.
fn cart(chipset: u8) -> Cartridge {
    let mut rom = vec![0u8; 0x50_0000];
    rom[0x40_8000..0x40_8003].copy_from_slice(&[0x78, 0x80, 0xFE]); // SEI / BRA *
    let h = 0x40_FFC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC S-RTC TEST     ");
    rom[h + 0x15] = 0x35;
    rom[h + 0x16] = chipset;
    rom[h + 0x17] = 0x0D;
    rom[h + 0x18] = 0x01;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

/// 1996-12-31 23:59:58, as the game writes it.
const TIME: [u8; 12] = [8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9];

/// Set the time to `digits` as the game does, through $2801 of bank `bank`.
fn set(snes: &mut Snes, bank: u32, digits: [u8; 12]) {
    for v in [0xE, 4, 0xD, 0xE, 0].into_iter().chain(digits).chain([0xD]) {
        snes.bus.write(bank << 16 | 0x2801, v);
    }
}

/// What reads give, as the game reads the time through $2800: the mark, 13 digits and the
/// mark, their low bits.
fn read_time(snes: &mut Snes) -> [u8; 13] {
    assert_eq!(snes.bus.read(0x2800) & 0xF, 0xF, "the mark before the digits");
    let digits = std::array::from_fn(|_| snes.bus.read(0x2800) & 0xF);
    assert_eq!(snes.bus.read(0x2800) & 0xF, 0xF, "the mark after them");
    digits
}

/// A frame's seconds, near enough.
const FRAME: f64 = 1.0 / 60.0;

/// Let `seconds` of the master clock go by.
fn run_seconds(snes: &mut Snes, seconds: f64) {
    let end = snes.bus.clock + (snes.bus.timing.master_hz() * seconds).ceil() as u64;
    while snes.bus.clock < end {
        snes.bus.tick(1000);
    }
}

#[test]
fn the_ports_are_in_the_system_banks_under_open_bus() {
    let mut snes = Snes::new(&cart(0x55), None).unwrap();
    set(&mut snes, 0xBF, TIME);
    snes.bus.mdr = 0xA0;
    assert_eq!(snes.bus.read(0x80_2800), 0xAF, "the mark, under open bus");
    assert_eq!(snes.bus.read(0x3F_2800), 0xA8, "the seconds' low digit, under the last byte read");
    let rest: Vec<u8> = (0..12).map(|_| snes.bus.read(0x00_2800) & 0xF).collect();
    assert_eq!(rest, [5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2]);
    assert_eq!(snes.bus.read(0x00_2800) & 0xF, 0xF, "the mark after the digits");
    assert_eq!(read_time(&mut snes), [8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2], "the next reading");
    // ROM in banks $40-$7D: no port.
    assert_eq!(snes.bus.read(0x40_2800), 0);
}

#[test]
fn only_2800_reads_and_only_2801_writes() {
    let mut snes = Snes::new(&cart(0x55), None).unwrap();
    set(&mut snes, 0, TIME);
    snes.bus.write(0x2800, 0xE);
    snes.bus.mdr = 0x5A;
    assert_eq!(snes.bus.read(0x2801), 0x5A, "open bus");
    assert_eq!(read_time(&mut snes)[0], 8, "no command started");
}

#[test]
fn the_time_counts_the_master_clock() {
    let mut snes = Snes::new(&cart(0x55), None).unwrap();
    set(&mut snes, 0, TIME);
    run_seconds(&mut snes, 1.0);
    assert_eq!(read_time(&mut snes)[..2], [9, 5]);
    run_seconds(&mut snes, 1.0);
    assert_eq!(read_time(&mut snes), [0, 0, 0, 0, 0, 0, 1, 0, 1, 7, 9, 9, 3], "1997-01-01, a Wednesday");
}

/// `count` reads of $2800 a frame apart, as the game makes them, the first after `wait` frames.
fn read_frames(snes: &mut Snes, wait: u32, count: usize) -> Vec<u8> {
    run_seconds(snes, f64::from(wait) * FRAME);
    (0..count)
        .map(|i| {
            if i > 0 {
                run_seconds(snes, FRAME);
            }
            snes.bus.read(0x2800) & 0xF
        })
        .collect()
}

#[test]
fn the_game_s_readings_keep_in_step() {
    let mut snes = Snes::new(&cart(0x55), None).unwrap();
    set(&mut snes, 0, TIME);
    let digits = [8, 5, 9, 5, 3, 2, 1, 3, 12, 6, 9, 9, 2];
    // A reading: the mark, 5 frames, the digits and the mark a frame apart, and then the
    // next reading's mark a frame later.
    for _ in 0..2 {
        assert_eq!(read_frames(&mut snes, 1, 1), [0xF]);
        assert_eq!(read_frames(&mut snes, 5, 13), digits);
        assert_eq!(read_frames(&mut snes, 1, 1), [0xF]);
    }
    // A reading started anew in the middle of one, 2 frames after its second digit: the first
    // read gives the third, and the next try, 13 frames later, the mark.
    assert_eq!(read_frames(&mut snes, 1, 1), [0xF]);
    assert_eq!(read_frames(&mut snes, 5, 2), [8, 5]);
    assert_eq!(read_frames(&mut snes, 2, 1), [9]);
    assert_eq!(read_frames(&mut snes, 13, 1), [0xF]);
    assert_eq!(read_frames(&mut snes, 5, 13)[2..], digits[2..], "the second may have gone by");
    assert_eq!(read_frames(&mut snes, 1, 1), [0xF]);
}

#[test]
fn a_state_keeps_the_time_the_dates_and_the_read_under_way() {
    let mut snes = Snes::new(&cart(0x55), None).unwrap();
    set(&mut snes, 0, TIME);
    // Date 2: 7h on 1664-02-29.
    for v in [0xE, 2, 7, 0, 9, 2, 2, 4, 6, 6, 0xD] {
        snes.bus.write(0x2801, v);
    }
    for _ in 0..3 {
        snes.bus.read(0x2800);
    }
    let state = snes.save_state();
    let chip = snes.bus.srtc.clone();
    set(&mut snes, 0, [0; 12]);
    run_seconds(&mut snes, 2.0);
    snes.load_state(&state).unwrap();
    assert_eq!(snes.bus.srtc, chip);
    assert!(snes.save_state() == state, "saving again gives the same state");
    assert_eq!(snes.bus.read(0x2800) & 0xF, 9, "the minutes' low digit comes next");
    for v in [0xE, 6, 0xD] {
        snes.bus.write(0x2801, v);
    }
    assert_eq!(read_time(&mut snes), [0, 0, 0, 0, 7, 0, 9, 2, 2, 4, 6, 6, 5], "date 2, a Friday");
}

#[test]
fn the_reset_button_leaves_the_clock() {
    let mut snes = Snes::new(&cart(0x55), None).unwrap();
    set(&mut snes, 0, TIME);
    snes.bus.read(0x2800);
    run_seconds(&mut snes, FRAME);
    snes.reset();
    assert_eq!(snes.bus.read(0x2800) & 0xF, 8, "the read goes on");
    for _ in 0..12 {
        snes.bus.read(0x2800);
    }
    assert_eq!(snes.bus.read(0x2800) & 0xF, 0xF, "the mark after the digits");
    run_seconds(&mut snes, 1.0);
    assert_eq!(read_time(&mut snes)[..2], [9, 5], "a second later");
}

#[test]
fn the_power_switch_keeps_the_time_and_the_sram() {
    let cart = cart(0x55);
    let mut snes = Snes::new(&cart, None).unwrap();
    assert_eq!(read_time(&mut snes), [0; 13], "no battery file: all 0");
    set(&mut snes, 0, TIME);
    snes.bus.write(0x20_6000, 0x77);
    snes.bus.write(0x2801, 0xE);
    run_seconds(&mut snes, 1.0);
    snes.power_cycle(&cart).unwrap();
    assert!(snes.bus.clock < 1000, "the master clock started over");
    assert_eq!(read_time(&mut snes)[..2], [9, 5], "no command under way: the mark comes");
    run_seconds(&mut snes, 1.0);
    assert_eq!(read_time(&mut snes)[..2], [0, 0], "it goes on counting");
    assert_eq!(snes.bus.read(0x20_6000), 0x77);
}

#[test]
fn a_board_without_it_leaves_2800_open() {
    let mut snes = Snes::new(&cart(0x02), None).unwrap();
    assert!(snes.bus.srtc.is_none());
    assert_eq!(snes.bus.rtc_battery(), None);
    snes.bus.mdr = 0x5A;
    assert_eq!(snes.bus.read(0x2800), 0x5A);
}
