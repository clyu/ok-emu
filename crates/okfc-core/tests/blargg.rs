//! Extended accuracy suite: third-party test ROMs that report through the "$6000 protocol"
//! (status byte at $6000, signature DE B0 61 at $6001, message text from $6004).
//!
//! The ROMs are not part of the repository; fetch them with `scripts/fetch-test-roms.sh`.
//! Without them this test only prints a notice. Run with `--nocapture` for a full report.

use std::path::{Path, PathBuf};

use okfc_core::Nes;
use okfc_core::cart::Cartridge;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const MAX_FRAMES: u64 = 60 * 60;

/// ROMs known to fail today. Every other ROM must pass.
const KNOWN_FAILURES: &[&str] = &[
    // Exact cycle cost when OAM DMA and DMC DMA overlap (DMC DMA is a fixed 4-cycle stall).
    "sprdma_and_dmc_dma/sprdma_and_dmc_dma.nes",
    "sprdma_and_dmc_dma/sprdma_and_dmc_dma_512.nes",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Pass,
    Fail(u8, String),
    Timeout(String),
    Unsupported(String),
}

fn message(nes: &Nes) -> String {
    let mut s = String::new();
    for a in 0x6004u16..0x7000 {
        let b = nes.bus.peek(a);
        if b == 0 {
            break;
        }
        s.push(b as char);
    }
    s.trim().replace('\n', " | ")
}

fn run(path: &Path) -> Outcome {
    let cart = match Cartridge::load(path) {
        Ok(c) => c,
        Err(e) => return Outcome::Unsupported(e.to_string()),
    };
    let mut nes = match Nes::new(&cart) {
        Ok(n) => n,
        Err(e) => return Outcome::Unsupported(e.to_string()),
    };
    let mut reset_at = None;
    for frame in 0..MAX_FRAMES {
        nes.run_frame();
        if reset_at == Some(frame) {
            // Press reset mid-frame, away from the vblank NMI.
            let target = nes.cycles() + 10_000;
            while nes.cycles() < target {
                nes.step();
            }
            nes.reset();
            reset_at = None;
            continue;
        }
        let signed = (nes.bus.peek(0x6001), nes.bus.peek(0x6002), nes.bus.peek(0x6003)) == (0xDE, 0xB0, 0x61);
        if !signed {
            continue;
        }
        match nes.bus.peek(0x6000) {
            0x80 => {}
            0x81 => {
                // The ROM asks for the reset button. It must be pressed after the ROM finished
                // printing its prompt, so wait half a second.
                if reset_at.is_none() {
                    reset_at = Some(frame + 30);
                }
            }
            0 => return Outcome::Pass,
            code => return Outcome::Fail(code, message(&nes)),
        }
    }
    Outcome::Timeout(message(&nes))
}

fn roms(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                // visual/ holds ROMs without the $6000 protocol (equivalence tests only).
                if p.file_name().is_some_and(|n| n != "visual") {
                    stack.push(p);
                }
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes")) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn blargg_suite() {
    let dir = PathBuf::from(format!("{ROOT}/tests/roms/external"));
    if !dir.is_dir() {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    }
    let mut passed = 0;
    let mut failures = Vec::new();
    let filter = std::env::var("BLARGG_FILTER").unwrap_or_default();
    let all: Vec<PathBuf> = roms(&dir).into_iter().filter(|p| p.to_string_lossy().contains(&filter)).collect();
    for path in &all {
        let name = path.strip_prefix(&dir).unwrap().display().to_string();
        let outcome = run(path);
        let known = KNOWN_FAILURES.contains(&name.as_str());
        let mark = match (outcome == Outcome::Pass, known) {
            (true, false) => "PASS",
            (true, true) => "PASS (was a known failure; remove it from KNOWN_FAILURES)",
            (false, true) => "KNOWN",
            (false, false) => "FAIL",
        };
        println!("{mark} {name}: {outcome:?}");
        if outcome == Outcome::Pass {
            passed += 1;
        } else if !known {
            failures.push(format!("{name}: {outcome:?}"));
        }
    }
    println!("{passed}/{} passed", all.len());
    assert!(failures.is_empty(), "regressions:\n{}", failures.join("\n"));
}
