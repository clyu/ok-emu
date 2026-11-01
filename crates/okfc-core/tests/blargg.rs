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
    // Expects the MMC3A/NEC IRQ behaviour, which an iNES 1.0 header cannot select (NES 2.0
    // submapper 4 does; see `mmc3_alt_revision_via_submapper_4`).
    "mmc3_test_2/rom_singles/6-MMC3_alt.nes",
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
    match Cartridge::load(path) {
        Ok(cart) => run_cart(&cart),
        Err(e) => Outcome::Unsupported(e.to_string()),
    }
}

fn run_cart(cart: &Cartridge) -> Outcome {
    let mut nes = match Nes::new(cart) {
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

/// The MMC3 test ROMs with their iNES 1.0 header rewritten as NES 2.0 mapper 4, submapper 4
/// (MMC3A/NEC IRQ behaviour), or `None` if they are not installed.
fn mmc3_alt(name: &str) -> Option<Cartridge> {
    let path = format!("{ROOT}/tests/roms/external/mmc3_test_2/rom_singles/{name}");
    let Ok(mut img) = std::fs::read(&path) else {
        eprintln!("skipping: {path} not found (run scripts/fetch-test-roms.sh)");
        return None;
    };
    assert_eq!(img[6] >> 4 | (img[7] & 0xF0), 4, "{name} is not an MMC3 image");
    // NES 2.0: mapper 4 / submapper 4, 8 KiB PRG-RAM, no CHR-RAM, NTSC.
    img[7] = (img[7] & 0xF0) | 0x08;
    img[8..16].copy_from_slice(&[0x40, 0, 0x07, 0, 0, 0, 0, 0]);
    Some(Cartridge::from_bytes(&img).unwrap())
}

#[test]
fn mmc3_alt_revision_via_submapper_4() {
    let (Some(alt), Some(normal)) = (mmc3_alt("6-MMC3_alt.nes"), mmc3_alt("5-MMC3.nes")) else { return };
    assert_eq!(run_cart(&alt), Outcome::Pass);
    // The normal-revision test must notice the other behaviour.
    assert!(matches!(run_cart(&normal), Outcome::Fail(..)));
}
