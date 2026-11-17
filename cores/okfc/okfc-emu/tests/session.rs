//! Session run control, remote input and debug views.

use std::path::{Path, PathBuf};

use okfc_core::input::buttons;
use okfc_emu::{EngineKind, MemSpace, RunOutcome, Session, SessionExt, Until, views};

/// A session with nestest.nes from the third-party test ROM set (see
/// scripts/fetch-test-roms.sh), or `None` (with a note) if the ROM is missing.
fn session() -> Option<Session> {
    let rom = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/roms/external/visual/other/nestest.nes");
    if !Path::new(rom).exists() {
        eprintln!("skipping: {rom} not found (run scripts/fetch-test-roms.sh)");
        return None;
    }
    let mut s = Session::new(EngineKind::Jit, None);
    s.load_rom(Path::new(rom)).unwrap();
    Some(s)
}

#[test]
fn run_until_frame_and_cycle() {
    let Some(mut s) = session() else { return };
    assert_eq!(s.run_until(Until::Frame(10), 600).unwrap(), RunOutcome::Reached);
    assert_eq!(s.machine.as_ref().unwrap().nes.bus.ppu.frame, 10);
    assert!(s.paused);

    let target = s.machine.as_ref().unwrap().nes.cycles() + 100_000;
    assert_eq!(s.run_until(Until::Cycle(target), 600).unwrap(), RunOutcome::Reached);
    let now = s.machine.as_ref().unwrap().nes.cycles();
    assert!((target..target + 8).contains(&now), "stopped at {now}, target {target}");

    // Unreachable PC: gives up after max_frames and leaves no breakpoint behind.
    assert_eq!(s.run_until(Until::Pc(0x0123), 3).unwrap(), RunOutcome::Frame);
    assert!(s.machine.as_ref().unwrap().debugger.list().is_empty());
}

#[test]
fn held_buttons_expire() {
    let Some(mut s) = session() else { return };
    s.hold_buttons(0, buttons::START, Some(2));
    s.run_frame().unwrap();
    assert_eq!(s.held(0).input[0], buttons::START);
    s.run_frame().unwrap();
    assert_eq!(s.held(0).input[0], 0);
    s.hold_buttons(1, buttons::A, None);
    for _ in 0..5 {
        s.run_frame().unwrap();
    }
    assert_eq!(s.held(1).input[1], buttons::A);
}

#[test]
fn debug_views() {
    let Some(mut s) = session() else { return };
    s.run_until(Until::Frame(30), 600).unwrap();
    let emu = s.machine.as_ref().unwrap();
    let pt = views::pattern_tables(&emu.nes, emu.palette(), 0);
    assert_eq!((pt.width, pt.height, pt.rgba.len()), (256, 128, 256 * 128 * 4));
    let first = &pt.rgba[..4];
    assert!(pt.rgba.chunks(4).any(|px| px != first), "pattern tables should not be blank");
    let nt = views::nametables(&emu.nes, emu.palette());
    assert_eq!((nt.width, nt.height), (512, 480));
    let big = pt.scaled(2);
    assert_eq!((big.width, big.height), (512, 256));
    assert!(big.to_png().unwrap().starts_with(b"\x89PNG"));
}

/// An empty directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("okfc-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes an MMC1 ROM with 8 KiB of battery-backed PRG-RAM (NES 2.0) to `dir`. Its program
/// stores $5A at $6000 and then idles.
fn battery_rom(dir: &Path) -> PathBuf {
    let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 0, 0x12, 0x08, 0, 0, 0x70, 0x07, 0, 0, 0, 0];
    let mut prg = vec![0xEA; 0x8000];
    // $C000: LDA #$5A; STA $6000; idle: JMP idle; $C008: RTI
    prg[0x4000..0x4009].copy_from_slice(&[0xA9, 0x5A, 0x8D, 0x00, 0x60, 0x4C, 0x05, 0xC0, 0x40]);
    prg[0x7FFA..].copy_from_slice(&[0x08, 0xC0, 0x00, 0xC0, 0x08, 0xC0]);
    img.extend(prg);
    let path = dir.join("battery.nes");
    std::fs::write(&path, img).unwrap();
    path
}

#[test]
fn battery_ram_persists() {
    let dir = scratch("battery");
    let rom = battery_rom(&dir);
    let data = dir.join("data");
    let mut s = Session::new(EngineKind::Jit, Some(data.clone()));
    s.load_rom(&rom).unwrap();
    let sav = s.battery_path().unwrap();
    assert_eq!(sav, dir.join("battery.sav"), "next to the ROM, with its name");
    assert!(!s.save_battery().unwrap(), "nothing to write until the game changes the RAM");
    assert!(!sav.exists());

    s.run_frame().unwrap();
    assert!(s.save_battery().unwrap());
    let file = std::fs::read(&sav).unwrap();
    assert_eq!((file.len(), file[0]), (0x2000, 0x5A));
    assert!(!s.save_battery().unwrap(), "unchanged since the last write");

    // Loading a ROM writes the outgoing one's save first (here: the same ROM again).
    s.machine().unwrap().write_memory(MemSpace::Cpu, 0x7FFF, &[0x77]).unwrap();
    s.load_rom(&rom).unwrap();
    assert_eq!(std::fs::read(&sav).unwrap()[0x1FFF], 0x77);

    // The next start finds the save before the game runs.
    let mut next = Session::new(EngineKind::Interp, Some(data.clone()));
    let nes = &next.load_rom(&rom).unwrap().nes;
    assert_eq!((nes.bus.peek(0x6000), nes.bus.peek(0x7FFF)), (0x5A, 0x77));

    // Without a data directory nothing is saved.
    let mut bare = Session::new(EngineKind::Jit, None);
    bare.load_rom(&rom).unwrap();
    bare.run_frame().unwrap();
    assert_eq!(bare.battery_path(), None);
    assert!(!bare.save_battery().unwrap());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn unsaved_battery_ram_keeps_its_rom_loaded() {
    let dir = scratch("battery-fail");
    let rom = battery_rom(&dir);
    // A directory where the temporary save file goes: saving fails.
    std::fs::create_dir_all(dir.join("battery.sav.tmp")).unwrap();
    let mut s = Session::new(EngineKind::Jit, Some(dir.join("data")));
    s.load_rom(&rom).unwrap();
    s.run_frame().unwrap();
    assert!(s.save_battery().is_err());
    let err = s.load_rom(&rom).unwrap_err().to_string();
    assert!(err.contains("save file"), "{err}");
    assert_eq!(s.machine.as_ref().unwrap().nes.bus.ppu.frame, 1, "the running game was not replaced");
    std::fs::remove_dir_all(&dir).ok();
}
