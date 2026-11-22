//! The battery file of an SPC7110 board: its SRAM and then, on the board with an RTC-4513, the
//! clock's 16 registers in index order.

use oksfc_core::cart::Cartridge;
use oksfc_core::cpu::Bus as _;
use oksfc_emu::{Config, Emulator};

/// An emulator of a 2 MiB SPC7110 cartridge with chipset `chipset`, whose program waits.
fn emulator(chipset: u8) -> Emulator {
    let mut rom = vec![0u8; 0x20_0000];
    rom[0x8000..0x8002].copy_from_slice(&[0x80, 0xFE]); // BRA *
    let h = 0xFFC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC SPC7110 BATTERY");
    rom[h + 0x15] = 0x3A;
    rom[h + 0x16] = chipset;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Emulator::new(Cartridge::from_bytes(&rom).unwrap(), Config::default()).unwrap()
}

#[test]
fn the_file_holds_the_sram_and_then_the_clock() {
    let emu = emulator(0xF9);
    let file = emu.battery();
    assert_eq!(file.len(), 0x2000 + 16);
    let mut clock = [0; 16];
    clock[1] = 8;
    assert_eq!(file[0x2000..], clock, "no file yet: LOST and the rest 0");
    assert_eq!(emulator(0xF5).battery().len(), 0x2000, "no clock on this board");
}

#[test]
fn a_file_comes_back_with_its_clock() {
    let mut file = vec![0x5A; 0x2000];
    file.extend_from_slice(&[9, 5, 9, 5, 3, 2, 1, 3, 2, 1, 9, 9, 6, 2, 0xF, 4]);
    let mut emu = emulator(0xF9);
    emu.load_battery(&file);
    assert_eq!(emu.battery(), file);
    emu.snes.bus.write(0x4830, 0x80);
    assert_eq!(emu.snes.bus.read(0x00_6000), 0x5A);
    emu.snes.bus.write(0x4840, 1);
    for v in [0xC, 0xA] {
        emu.snes.bus.write(0x4841, v);
    }
    assert_eq!([emu.snes.bus.read(0x4841), emu.snes.bus.read(0x4841)], [9, 9], "the year");
}

#[test]
fn a_file_with_only_the_sram_leaves_the_clock_alone() {
    let mut emu = emulator(0xF9);
    emu.load_battery(&vec![0x11; 0x2000]);
    let file = emu.battery();
    assert_eq!(file[0], 0x11);
    assert_eq!(file[0x2001], 8, "LOST, as with no file");
}

#[test]
fn the_power_switch_keeps_the_file_s_contents() {
    let mut file = vec![0x22; 0x2000];
    file.extend_from_slice(&[1, 2, 3, 4, 5, 1, 7, 1, 9, 0, 1, 2, 3, 2, 0xF, 6]);
    let mut emu = emulator(0xF9);
    emu.load_battery(&file);
    emu.power_cycle().unwrap();
    assert_eq!(emu.battery(), file, "F=6 has the clock stopped");
}
