//! The JIT against the interpreter on the programs that scripts/fetch-test-roms.sh fetches; without
//! them the test prints "skipping" and passes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use okps_core::exe::Exe;
use okps_core::memcard::MemoryCard;
use okps_core::pad::{PadInput, PadKind};
use okps_core::system::{PlayStation, Setup};
use okps_jit::{Jit, JitConfig};

const FRAMES: u32 = 60;

/// The programs in `dir` and below it.
fn programs(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            programs(&path, found);
        } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe")) {
            found.push(path);
        }
    }
}

/// Runs a program on both engines, with a button pressed now and then, and compares the consoles
/// every 30 frames.
fn compare(path: &Path) -> Result<(), String> {
    let setup = Setup {
        program: Some(Arc::new(Exe::parse(&std::fs::read(path).unwrap()).unwrap())),
        pads: [PadKind::Digital, PadKind::None],
        cards: [Some(MemoryCard::formatted()), None],
        ..Setup::default()
    };
    let new = || PlayStation::new(setup.clone()).unwrap();
    let (mut interpreted, mut compiled) = (new(), new());
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    for frame in 0..FRAMES {
        // Up, X, START and right.
        let buttons = if frame % 15 >= 10 { [0x10, 0x4000, 8, 0x20][frame as usize / 15 % 4] } else { 0 };
        for console in [&mut interpreted, &mut compiled] {
            console.bus.controllers.pads[0].hold(PadInput { buttons, ..PadInput::default() });
            console.bus.spu.samples.clear();
        }
        interpreted.run_frame();
        jit.run_frame(&mut compiled);
        if frame % 30 == 29 && interpreted.save_state() != compiled.save_state() {
            return Err(format!("{}: the consoles differ by frame {frame}", path.display()));
        }
    }
    Ok(())
}

#[test]
fn programs_run_alike() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external");
    if !dir.is_dir() {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    }
    if !Jit::supported() {
        return;
    }
    let mut paths = Vec::new();
    programs(&dir, &mut paths);
    let failed: Vec<String> = ok_test::each(&paths, |path| compare(path).err()).into_iter().flatten().collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
