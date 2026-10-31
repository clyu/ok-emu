//! System-level tests: frames, save states, fastmem behaviour seen through the CPU.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::savestate::SaveStateError;

/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");

/// The nestest cartridge, or `None` (with a note) if the ROM is not available.
fn nestest_cart() -> Option<Cartridge> {
    if !std::path::Path::new(NESTEST).exists() {
        eprintln!("skipping: {NESTEST} not found (run scripts/fetch-test-roms.sh)");
        return None;
    }
    Some(Cartridge::load(NESTEST).unwrap())
}

/// nestest in automation mode, or `None` if the ROM is not available.
fn nestest() -> Option<Nes> {
    let mut nes = Nes::new(&nestest_cart()?).unwrap();
    nes.cpu.pc = 0xC000;
    Some(nes)
}

fn trace(nes: &mut Nes, n: usize) -> Vec<String> {
    (0..n)
        .map(|_| {
            let l = nes.trace_line();
            nes.step();
            l
        })
        .collect()
}

#[test]
fn save_state_round_trip_is_deterministic() {
    let Some(mut nes) = nestest() else { return };
    trace(&mut nes, 3000);
    let state = nes.save_state();
    let expected = trace(&mut nes, 3000);

    // Restore into the same console after it moved on, and into a fresh console.
    nes.load_state(&state).unwrap();
    assert_eq!(trace(&mut nes, 3000), expected);

    let Some(mut fresh) = nestest() else { return };
    fresh.load_state(&state).unwrap();
    assert_eq!(trace(&mut fresh, 3000), expected);
}

#[test]
fn save_state_rejects_garbage() {
    let Some(mut nes) = nestest() else { return };
    assert!(matches!(nes.load_state(b"nope"), Err(SaveStateError::BadMagic)));
    let mut state = nes.save_state();
    state[8] = 99;
    assert!(matches!(nes.load_state(&state), Err(SaveStateError::Version { found: 99, .. })));
}

#[test]
fn frames_have_ntsc_length() {
    let Some(mut nes) = nestest() else { return };
    // nestest in automation mode runs off the end of its code; reset into the normal menu.
    nes.reset();
    // Align to a frame boundary first.
    nes.run_frame();
    let start = nes.cycles();
    // run_frame stops at an instruction boundary (up to ~7 cycles late), so average over
    // many frames.
    for _ in 0..100 {
        nes.run_frame();
    }
    let per_frame = (nes.cycles() - start) as f64 / 100.0;
    // 341 × 262 dots / 3, minus half a dot on average when rendering skips odd-frame dots.
    assert!((29780.3..29780.9).contains(&per_frame), "cycles per frame: {per_frame}");
    assert_eq!(nes.frame_count(), 101);
}

#[test]
fn rom_is_write_protected_and_ram_is_mirrored() {
    use okfc_core::cpu::CpuBus;
    let Some(mut nes) = nestest() else { return };
    let before = nes.bus.peek(0xC000);
    nes.bus.write(0xC000, !before);
    assert_eq!(nes.bus.peek(0xC000), before, "write to PRG-ROM must not stick");
    nes.bus.write(0x1ABC, 0x5A);
    assert_eq!(nes.bus.read(0x02BC), 0x5A);
    // 16 KiB PRG-ROM is mirrored at $8000 and $C000.
    assert_eq!(nes.bus.peek(0x8123), nes.bus.peek(0xC123));
}

/// Run nestest's interactive menu, press Start to run all tests, and hash the final screen
/// (which shows "OK" next to every test group).
fn nestest_screen_hash() -> Option<String> {
    use okfc_core::input::buttons;
    let mut nes = Nes::new(&nestest_cart()?).unwrap();
    for frame in 0..300u64 {
        nes.set_buttons(0, if (60..=64).contains(&frame) { buttons::START } else { 0 });
        nes.run_frame();
    }
    let bytes: Vec<u8> = nes.frame_buffer().iter().flat_map(|p| p.to_le_bytes()).collect();
    Some(sha1_smol::Sha1::from(&bytes).digest().to_string())
}

#[test]
fn nestest_screen_golden() {
    let Some(hash) = nestest_screen_hash() else { return };
    assert_eq!(hash, GOLDEN_NESTEST_SCREEN);
}

/// Hash of the "all tests OK" screen (verified visually against a PNG dump).
const GOLDEN_NESTEST_SCREEN: &str = "b48815548a4aaa2e6c872c84948b9962c6c09a3a";
