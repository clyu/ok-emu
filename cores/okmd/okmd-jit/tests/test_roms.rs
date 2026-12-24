//! The JIT against the interpreter on the programs that scripts/fetch-test-roms.sh fetches; without
//! them the test prints "skipping" and passes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use okmd_core::cart::Cartridge;
use okmd_core::io::{Pad, buttons};
use okmd_core::system::MegaDrive;
use okmd_jit::{Jit, JitConfig};

const FRAMES: u32 = 600;

/// Runs a program on both engines, with a button pressed now and then, and compares the consoles
/// every 20 frames.
fn compare(path: &Path) -> Result<(), String> {
    let name = path.file_name().unwrap().to_string_lossy();
    let cart = Cartridge::parse(&std::fs::read(path).unwrap()).unwrap();
    let new = || MegaDrive::new(&cart, None, [Pad::SixButtons; 2]).unwrap();
    let (mut interpreted, mut compiled) = (new(), new());
    let mut jit = Jit::new(JitConfig::default()).unwrap();
    for frame in 0..FRAMES {
        let held = match frame % 90 {
            60..64 => [buttons::START, buttons::A, buttons::RIGHT, buttons::B][frame as usize / 90 % 4],
            _ => 0,
        };
        interpreted.bus.io.held[0] = held;
        compiled.bus.io.held[0] = held;
        interpreted.run_frame();
        jit.run_frame(&mut compiled);
        if frame % 20 == 19 && interpreted.save_state() != compiled.save_state() {
            return Err(format!("{name}: the consoles differ by frame {frame}"));
        }
    }
    Ok(())
}

#[test]
fn programs_run_alike() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external/programs");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    };
    if !Jit::supported() {
        return;
    }
    let paths: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    let failed: Vec<String> = std::thread::scope(|scope| {
        let work = || {
            let mut failed = Vec::new();
            while let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) {
                failed.extend(compare(path).err());
            }
            failed
        };
        let workers: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        workers.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
