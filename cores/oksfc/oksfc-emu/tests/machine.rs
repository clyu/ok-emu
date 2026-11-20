//! OK-SFC as a machine of ok-emu: a cartridge with battery-backed SRAM through power cycles,
//! save states, pictures, sound and button names.

use std::path::PathBuf;

use ok_api::{Machine, Pressed};
use oksfc_core::io::buttons;
use oksfc_emu::{Config, Emulator};

/// A LoROM cartridge with 2 KiB of SRAM and a battery, whose program writes $5A to the
/// SRAM's first byte and waits; written to a file of its own.
fn rom_file(name: &str) -> PathBuf {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..8].copy_from_slice(&[
        0xA9, 0x5A, // LDA #$5A
        0x8F, 0x00, 0x00, 0x70, // STA $70:0000
        0x80, 0xFE, // BRA *
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC MACHINE TEST   ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x02;
    rom[h + 0x17] = 0x07;
    rom[h + 0x18] = 0x01;
    rom[h + 0x19] = 0x01;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    let dir = std::env::temp_dir().join(format!("oksfc-emu-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.sfc");
    std::fs::write(&path, rom).unwrap();
    path
}

#[test]
fn the_battery_keeps_the_sram_through_a_power_cycle() {
    let path = rom_file("battery");
    let mut emu = Emulator::load(&path, &Config::default()).unwrap();
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
    Machine::run_frame(&mut emu).unwrap();
    Machine::run_frame(&mut emu).unwrap();
    assert_eq!(Machine::frames_run(&emu), 2);
    let battery = Machine::battery(&emu);
    assert_eq!((battery.len(), battery[0]), (2048, 0x5A));
    let mut changed = battery.clone();
    changed[0] = 0x11;
    Machine::load_battery(&mut emu, &changed);
    Machine::reset(&mut emu, true);
    let counts = (emu.snes.bus.frame, Machine::frames_run(&emu));
    assert_eq!(counts, (0, 2), "a power cycle starts the console's count again, not the frames run");
    assert_eq!(Machine::battery(&emu)[0], 0x11, "kept, until the program writes it again");
}

#[test]
fn states_pictures_and_sound() {
    let path = rom_file("state");
    let mut emu = Emulator::load(&path, &Config::default()).unwrap();
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
    Machine::run_frame(&mut emu).unwrap();
    let state = Machine::save_state(&emu);
    Machine::run_frame(&mut emu).unwrap();
    let after = Machine::save_state(&emu);
    Machine::load_state(&mut emu, &state).unwrap();
    Machine::run_frame(&mut emu).unwrap();
    assert!(Machine::save_state(&emu) == after, "the frame after a state runs alike");

    let picture = emu.picture();
    assert!(Emulator::video().allows(picture) && Emulator::video().is_usual(picture));
    // The S-DSP makes 32040 stereo samples a second, about 533 a frame.
    let audio = emu.take_audio();
    assert!((1000..1140).contains(&audio.len()), "{} samples", audio.len());
    assert_eq!(emu.rom_id().len(), 40);
}

#[test]
fn buttons_are_named() {
    assert_eq!(Emulator::parse_press("a+Start"), Ok(Pressed::Input([buttons::A | buttons::START, 0])));
    assert_eq!(
        Emulator::parse_press("l+r+x+y"),
        Ok(Pressed::Input([buttons::L | buttons::R | buttons::X | buttons::Y, 0]))
    );
    assert!(Emulator::parse_press("turbo").is_err());
}
