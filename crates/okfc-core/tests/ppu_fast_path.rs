//! The batched scanline renderer must be indistinguishable from dot-by-dot stepping.

use std::path::PathBuf;

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::input::buttons;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
/// nestest.nes from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other/nestest.nes");

fn compare(cart: &Cartridge, frames: u64, input: impl Fn(u64) -> u8, what: &str) {
    let mut fast = Nes::new(cart).unwrap();
    let mut slow = Nes::new(cart).unwrap();
    slow.bus.ppu.fast_path = false;
    for frame in 0..frames {
        fast.set_buttons(0, input(frame));
        slow.set_buttons(0, input(frame));
        fast.run_frame();
        slow.run_frame();
        // $2002 reads may leave the batched PPU behind (it catches up when that matters).
        fast.bus.sync_ppu();
        slow.bus.sync_ppu();
        assert!(fast.frame_buffer() == slow.frame_buffer(), "{what}: frame {frame} pixels differ");
        assert!(fast.save_state() == slow.save_state(), "{what}: frame {frame} state differs");
    }
}

#[test]
fn nestest_screens() {
    if !std::path::Path::new(NESTEST).exists() {
        eprintln!("skipping: {NESTEST} not found (run scripts/fetch-test-roms.sh)");
        return;
    }
    let cart = Cartridge::load(NESTEST).unwrap();
    let input = |f: u64| match f {
        60..=64 => buttons::START,
        200..=204 => buttons::SELECT,
        240..=244 => buttons::START,
        _ => 0,
    };
    compare(&cart, 400, input, "nestest");
}

#[test]
fn test_roms() {
    let dir = PathBuf::from(format!("{ROOT}/tests/roms/external"));
    let mut roms = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes")) {
                roms.push(p);
            }
        }
    }
    if roms.is_empty() {
        eprintln!("skipping: run scripts/fetch-test-roms.sh to enable");
        return;
    }
    roms.sort();
    for p in &roms {
        let cart = Cartridge::load(p).unwrap();
        compare(&cart, 200, |_| 0, &p.display().to_string());
    }
}
