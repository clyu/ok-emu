//! Session run control, remote input and debug views.

use std::path::Path;

use okfc_core::input::buttons;
use okfc_emu::{EngineKind, RunOutcome, Session, Until, views};

/// A session with nestest.nes from the third-party test ROM set (see
/// scripts/fetch-test-roms.sh), or `None` (with a note) if the ROM is missing.
fn session() -> Option<Session> {
    let rom = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");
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
    assert_eq!(s.emu.as_ref().unwrap().nes.bus.ppu.frame, 10);
    assert!(s.paused);

    let target = s.emu.as_ref().unwrap().nes.cycles() + 100_000;
    assert_eq!(s.run_until(Until::Cycle(target), 600).unwrap(), RunOutcome::Reached);
    let now = s.emu.as_ref().unwrap().nes.cycles();
    assert!((target..target + 8).contains(&now), "stopped at {now}, target {target}");

    // Unreachable PC: gives up after max_frames and leaves no breakpoint behind.
    assert_eq!(s.run_until(Until::Pc(0x0123), 3).unwrap(), RunOutcome::Frame);
    assert!(s.emu.as_ref().unwrap().debugger.list().is_empty());
}

#[test]
fn held_buttons_expire() {
    let Some(mut s) = session() else { return };
    s.hold(0, buttons::START, Some(2));
    s.run_frame().unwrap();
    assert_eq!(s.held[0].buttons, buttons::START);
    s.run_frame().unwrap();
    assert_eq!(s.held[0].buttons, 0);
    s.hold(1, buttons::A, None);
    for _ in 0..5 {
        s.run_frame().unwrap();
    }
    assert_eq!(s.held[1].buttons, buttons::A);
}

#[test]
fn debug_views() {
    let Some(mut s) = session() else { return };
    s.run_until(Until::Frame(30), 600).unwrap();
    let emu = s.emu.as_ref().unwrap();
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
