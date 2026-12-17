//! The battery file of an S-RTC board: its SRAM, then what the clock keeps (its time's 13
//! digits in the order in which they are read, its three dates' 8 in the order in which they
//! are set, and what its reads give) and the host's time when it was written.

use oksfc_core::cart::Cartridge;
use oksfc_core::cpu::Bus as _;
use oksfc_emu::{Config, Emulator};

/// An emulator of a 5 MiB ExHiROM cartridge with the S-RTC and 2 KiB of SRAM, whose program
/// waits.
fn emulator() -> Emulator {
    let mut rom = vec![0u8; 0x50_0000];
    rom[0x40_8000..0x40_8003].copy_from_slice(&[0x78, 0x80, 0xFE]); // SEI / BRA *
    let h = 0x40_FFC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC S-RTC BATTERY  ");
    rom[h + 0x15] = 0x35;
    rom[h + 0x16] = 0x55;
    rom[h + 0x17] = 0x0D;
    rom[h + 0x18] = 0x01;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Emulator::new(Cartridge::from_bytes(&rom).unwrap(), Config::default()).unwrap()
}

/// What the file keeps of the clock: the time, 2026-12-17 (a Thursday) at 12:34:56; the dates,
/// 10h on 2046-09-17, 7h on 1664-02-29 and 1h on 1282-06-30; and reads giving the time.
const CLOCK: [u8; 38] = [
    6, 5, 4, 3, 2, 1, 7, 1, 12, 6, 2, 0xA, 4, // the time
    0, 1, 7, 1, 9, 6, 4, 0xA, // date 1
    7, 0, 9, 2, 2, 4, 6, 6, // date 2
    1, 0, 0, 3, 6, 2, 8, 2, // date 3
    0,
];
/// When the files of these tests were written, by the host's clock.
const WRITTEN: u64 = 1_700_000_000;

/// A battery file: 2 KiB of `fill`, `clock`, then `WRITTEN`.
fn file(fill: u8, clock: &[u8]) -> Vec<u8> {
    let mut file = vec![fill; 0x800];
    file.extend_from_slice(clock);
    file.extend_from_slice(&WRITTEN.to_le_bytes());
    file
}

/// What reads give, as the game reads the time: the digits between two marks.
fn read_time(emu: &mut Emulator) -> Vec<u8> {
    assert_eq!(emu.snes.bus.read(0x2800) & 0xF, 0xF);
    let digits = (0..13).map(|_| emu.snes.bus.read(0x2800) & 0xF).collect();
    assert_eq!(emu.snes.bus.read(0x2800) & 0xF, 0xF);
    digits
}

#[test]
fn the_file_holds_the_sram_and_then_the_clock() {
    let file = emulator().battery_at(WRITTEN);
    assert_eq!(file.len(), 0x800 + 38 + 8);
    assert_eq!(file[0x800..0x826], [0; 38], "no file yet: all 0");
    assert_eq!(file[0x826..], WRITTEN.to_le_bytes());
}

#[test]
fn a_file_comes_back_with_its_clock() {
    let file = file(0x5A, &CLOCK);
    let mut emu = emulator();
    emu.load_battery_at(&file, WRITTEN);
    assert_eq!(emu.battery_at(WRITTEN), file);
    assert_eq!(emu.snes.bus.read(0x20_6000), 0x5A);
    assert_eq!(read_time(&mut emu), CLOCK[..13]);
    for v in [0xE, 6, 0xD] {
        emu.snes.bus.write(0x2801, v);
    }
    assert_eq!(read_time(&mut emu), [0, 0, 0, 0, 7, 0, 9, 2, 2, 4, 6, 6, 5], "date 2, a Friday");
}

#[test]
fn a_file_keeps_what_the_reads_give() {
    let mut clock = CLOCK;
    clock[37] = 3;
    let mut emu = emulator();
    emu.load_battery_at(&file(0, &clock), WRITTEN + 3600);
    assert_eq!(read_time(&mut emu), [0, 0, 0, 0, 1, 0, 0, 3, 6, 2, 8, 2, 2], "date 3, which does not count");
    assert_eq!(emu.battery_at(WRITTEN + 3600)[0x800 + 4], 3, "the time counts");
}

#[test]
fn the_clock_counts_the_time_since_the_file_was_written() {
    let mut emu = emulator();
    emu.load_battery_at(&file(0, &CLOCK), WRITTEN + 15 * 86_400 + 3600);
    assert_eq!(read_time(&mut emu), [6, 5, 4, 3, 3, 1, 1, 0, 1, 7, 2, 0xA, 5], "2027-01-01, a Friday, 13:34:56");
}

#[test]
fn a_file_with_only_the_sram_leaves_the_clock_alone() {
    let mut emu = emulator();
    emu.load_battery_at(&file(0x11, &CLOCK[..37])[..0x800 + 37], WRITTEN);
    let kept = emu.battery_at(WRITTEN);
    assert_eq!(kept[0], 0x11);
    assert_eq!(kept[0x800..0x826], [0; 38], "as with no file");
}

#[test]
fn the_power_switch_keeps_the_file_s_contents() {
    let file = file(0x22, &CLOCK);
    let mut emu = emulator();
    emu.load_battery_at(&file, WRITTEN);
    emu.power_cycle().unwrap();
    assert_eq!(emu.battery_at(WRITTEN), file, "less than a second has gone by");
}
