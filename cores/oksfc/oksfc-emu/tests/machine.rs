//! OK-SFC as a machine of ok-emu: a cartridge with battery-backed SRAM through power cycles,
//! save states, pictures, sound, button names and the Super Scope.

use std::path::PathBuf;
use std::sync::atomic::Ordering;

use ok_api::{Input, Machine, Pressed};
use oksfc_core::io::buttons;
use oksfc_core::scope::{self, ScopeInput};
use oksfc_emu::{Config, Emulator, SCOPE_SLOTS, Session, SessionExt, SnesInput, SnesShared};

/// A LoROM cartridge with 2 KiB of SRAM and a battery, whose program writes $5A to the
/// SRAM's first byte and waits; written to a file of its own.
fn rom_file(name: &str) -> PathBuf {
    titled_rom_file(name, b"OKSFC MACHINE TEST   ")
}

/// The cartridge of [`rom_file`] with header title `title`.
fn titled_rom_file(name: &str, title: &[u8; 21]) -> PathBuf {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..8].copy_from_slice(&[
        0xA9, 0x5A, // LDA #$5A
        0x8F, 0x00, 0x00, 0x70, // STA $70:0000
        0x80, 0xFE, // BRA *
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(title);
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
    let pressed = |pad| Ok(Pressed::Input(SnesInput::pads([pad, 0])));
    assert_eq!(Emulator::parse_press("a+Start"), pressed(buttons::A | buttons::START));
    assert_eq!(Emulator::parse_press("l+r+x+y"), pressed(buttons::L | buttons::R | buttons::X | buttons::Y));
    assert!(Emulator::parse_press("turbo").is_err());
}

#[test]
fn the_window_learns_which_games_are_played_with_the_super_scope() {
    let shared = SnesShared::default();
    for (title, scope) in [(b"METAL COMBAT         ", true), (b"OKSFC MACHINE TEST   ", false)] {
        let path = titled_rom_file(if scope { "scope-game" } else { "pad-game" }, title);
        let emu = Emulator::load(&path, &Config::default()).unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        Emulator::publish(Some(&emu), &shared);
        assert_eq!(shared.scope.load(Ordering::Relaxed), scope, "{}", emu.cartridge().header.title);
    }
    Emulator::publish(None, &shared);
    assert!(!shared.scope.load(Ordering::Relaxed), "no game, no Super Scope");
}

#[test]
fn the_input_says_what_port_2_has() {
    let path = rom_file("scope");
    let mut emu = Emulator::load(&path, &Config::default()).unwrap();
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
    let aimed = ScopeInput { aim: Some((10, 20)), buttons: scope::buttons::FIRE };
    emu.set_input(SnesInput { pads: [buttons::A, 0], scope: Some(aimed) });
    assert_eq!(emu.snes.bus.scope.as_ref().map(|s| s.input), Some(aimed));
    assert_eq!(emu.snes.bus.pads[0], buttons::A);
    emu.set_input(SnesInput::pads([0, buttons::B]));
    assert!(emu.snes.bus.scope.is_none(), "controller 2 in its place");
}

#[test]
fn held_input_aims_the_super_scope_and_adds_its_buttons() {
    let mouse = SnesInput { pads: [buttons::A, 0], scope: Some(ScopeInput { aim: Some((1, 2)), buttons: 1 }) };
    let held = SnesInput { pads: [0, buttons::B], scope: Some(ScopeInput { aim: Some((3, 4)), buttons: 2 }) };
    let both = mouse.merge(held);
    assert_eq!(both.pads, [buttons::A, buttons::B]);
    assert_eq!(both.scope, Some(ScopeInput { aim: Some((3, 4)), buttons: 3 }));
    let off = SnesInput { scope: Some(ScopeInput { aim: None, buttons: 4 }), ..held };
    assert_eq!(mouse.merge(off).scope, Some(ScopeInput { aim: Some((1, 2)), buttons: 5 }), "the mouse's aim");
    assert_eq!(SnesInput::pads([0, 0]).merge(held).scope, held.scope, "plugged in by remote control");
}

#[test]
fn the_super_scope_stays_in_once_its_buttons_are_let_go() {
    let path = rom_file("held-scope");
    let mut s = Session::new(Config::default(), None);
    s.machine = Some(Emulator::load(&path, &Config::default()).unwrap());
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
    let fire = scope::buttons::FIRE | scope::buttons::TURBO;
    s.hold_scope(Some(ScopeInput { aim: Some((30, 40)), buttons: fire }), Some(2));
    assert_eq!(s.live_input().scope, Some(ScopeInput { aim: Some((30, 40)), buttons: fire }));
    s.run_frame().unwrap();
    s.run_frame().unwrap();
    let left = ScopeInput { aim: Some((30, 40)), buttons: scope::buttons::TURBO };
    assert_eq!(s.live_input().scope, Some(left), "aimed and switched to turbo still");
    s.run_frame().unwrap();
    assert_eq!(s.machine.as_ref().unwrap().snes.bus.scope.as_ref().map(|s| s.input), Some(left));
    s.hold_scope(None, None);
    assert_eq!(s.held(SCOPE_SLOTS[0]).input, SnesInput::default());
    assert_eq!(s.live_input().scope, None);
}
