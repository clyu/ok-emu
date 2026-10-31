//! System-level tests: frames, save states, fastmem behaviour seen through the CPU.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::savestate::SaveStateError;

/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");

/// nestest in automation mode, or `None` (with a note) if the ROM is not available.
fn nestest() -> Option<Nes> {
    if !std::path::Path::new(NESTEST).exists() {
        eprintln!("skipping: {NESTEST} not found (run scripts/fetch-test-roms.sh)");
        return None;
    }
    let cart = Cartridge::load(NESTEST).unwrap();
    let mut nes = Nes::new(&cart).unwrap();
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
    for _ in 0..10 {
        nes.run_frame();
    }
    let per_frame = (nes.cycles() - start) as f64 / 10.0;
    // 341 × 262 dots / 3 (the odd-frame dot skip arrives with the PPU).
    assert!((per_frame - 29780.67).abs() < 1.0, "cycles per frame: {per_frame}");
    assert_eq!(nes.bus.frame, 11);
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
