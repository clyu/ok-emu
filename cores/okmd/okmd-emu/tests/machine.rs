//! OK-MD as a machine of ok-emu: a cartridge with battery-backed SRAM through power cycles, save
//! states, pictures, sound and button names.

mod common;

use std::path::PathBuf;

use ok_api::{Machine, Pressed};
use okmd_core::cart::Region;
use okmd_core::io::buttons;
use okmd_core::sound::SAMPLE_RATE;
use okmd_emu::{Config, Emulator, EngineKind};

/// Writes $5A to the SRAM's first byte, sets the width of the picture that `h40` says, and waits.
fn program(h40: bool) -> [u16; 13] {
    let mode = if h40 { 0x8C81 } else { 0x8C00 };
    [
        0x13FC, 0x005A, 0x0020, 0x0001, // move.b #$5A,$200001
        0x33FC, 0x8144, 0x00C0, 0x0004, // move.w #$8144,$C00004
        0x33FC, mode, 0x00C0, 0x0004, // move.w #mode,$C00004
        0x60FE, // bra.s *
    ]
}

/// The image of [`program`] in a file of its own.
fn rom_file(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("okmd-emu-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.md");
    std::fs::write(&path, common::image(&program(true), &[])).unwrap();
    path
}

fn load(name: &str) -> Emulator {
    let path = rom_file(name);
    let emu = Emulator::load(&path, &Config::default()).unwrap();
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
    emu
}

#[test]
fn the_battery_keeps_the_sram_through_a_power_cycle() {
    let mut emu = load("battery");
    Machine::run_frame(&mut emu).unwrap();
    Machine::run_frame(&mut emu).unwrap();
    assert_eq!(Machine::frames_run(&emu), 2);
    let battery = Machine::battery(&emu);
    assert_eq!((battery.len(), &battery[..4]), (0x4000, &[0xFF, 0x5A, 0xFF, 0xFF][..]));
    let mut changed = battery.clone();
    changed[1] = 0x11;
    changed[3] = 0x22;
    Machine::load_battery(&mut emu, &changed);
    Machine::reset(&mut emu, true);
    let counts = (emu.md.bus.vdp.frames, Machine::frames_run(&emu));
    assert_eq!(counts, (0, 2), "a power cycle starts the console's count again, not the frames run");
    assert_eq!(Machine::battery(&emu)[1], 0x11, "kept, until the program writes it again");
    Machine::run_frame(&mut emu).unwrap();
    assert_eq!(Machine::battery(&emu)[..4], [0xFF, 0x5A, 0xFF, 0x22]);
}

#[test]
fn states_pictures_and_sound() {
    let mut emu = load("state");
    Machine::run_frame(&mut emu).unwrap();
    let state = Machine::save_state(&emu);
    Machine::run_frame(&mut emu).unwrap();
    let after = Machine::save_state(&emu);
    Machine::load_state(&mut emu, &state).unwrap();
    Machine::run_frame(&mut emu).unwrap();
    assert!(Machine::save_state(&emu) == after, "the frame after a state runs alike");
    assert!(Machine::load_state(&mut emu, &state[..100]).is_err());

    let picture = emu.picture();
    assert!(Emulator::video().allows(picture) && Emulator::video().is_usual(picture));
    emu.take_audio();
    for _ in 0..30 {
        Machine::run_frame(&mut emu).unwrap();
    }
    let samples = emu.take_audio().len() as f64 / 2.0;
    let expected = 30.0 / emu.frame_rate() * f64::from(SAMPLE_RATE);
    assert!((samples - expected).abs() < 10.0, "{samples} samples, not {expected}");
    assert_eq!(emu.rom_id().len(), 40);
}

#[test]
fn a_line_of_32_cells_is_a_narrower_picture() {
    let mut emu = common::emulator(&program(false), &[]);
    for _ in 0..2 {
        Machine::run_frame(&mut emu).unwrap();
    }
    let picture = emu.picture();
    assert_eq!((picture.width, picture.height), (256, 240));
    assert!(Emulator::video().allows(picture) && !Emulator::video().is_usual(picture));
}

#[test]
fn the_region_sets_the_frame_rate_and_the_length_of_the_sound() {
    let config = Config { region: Some(Region::Europe), ..Config::default() };
    let mut emu = common::emulator_with(&program(true), &[], config);
    assert!((emu.frame_rate() - 49.70).abs() < 0.01, "{}", emu.frame_rate());
    for _ in 0..50 {
        Machine::run_frame(&mut emu).unwrap();
    }
    let samples = emu.take_audio().len() as f64 / 2.0;
    let expected = 50.0 / emu.frame_rate() * f64::from(SAMPLE_RATE);
    // The first frame ends with its picture.
    assert!((samples - expected).abs() < 400.0, "{samples} samples, not {expected}");
}

#[test]
fn both_engines_run_alike() {
    let [mut interp, mut jit] = [EngineKind::Interp, EngineKind::Jit]
        .map(|engine| common::emulator_with(&common::COUNT, &common::COUNT_UP, Config { engine, ..Config::default() }));
    assert_eq!(Machine::engine(&interp), "interpreter");
    for _ in 0..5 {
        interp.run_frame();
        jit.run_frame();
        assert!(interp.save_state() == jit.save_state());
    }
}

#[test]
fn buttons_are_named() {
    let pressed = |pad| Ok(Pressed::Input([pad, 0]));
    assert_eq!(Emulator::parse_press("a+Start"), pressed(buttons::A | buttons::START));
    assert_eq!(Emulator::parse_press("x+y+z+mode"), pressed(buttons::X | buttons::Y | buttons::Z | buttons::MODE));
    assert!(Emulator::parse_press("turbo").is_err());
}
