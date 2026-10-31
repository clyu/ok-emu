//! Differential tests: the JIT must be indistinguishable from the interpreter.
//!
//! Two consoles run the same program, one interpreted and one with the JIT; after every frame
//! their complete save states (CPU, RAM, PPU, APU, mapper, scheduler) and frame buffers must be
//! identical.

use std::path::{Path, PathBuf};

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_core::input::buttons;
use okfc_jit::{Jit, JitConfig};
use proptest::prelude::*;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// Run both engines for `frames` frames; `input(frame)` gives controller-1 buttons.
fn lockstep(cart: &Cartridge, frames: u64, input: impl Fn(u64) -> u8, what: &str) -> okfc_jit::JitStats {
    lockstep_with(JitConfig::default(), cart, frames, input, what)
}

fn lockstep_with(
    config: JitConfig,
    cart: &Cartridge,
    frames: u64,
    input: impl Fn(u64) -> u8,
    what: &str,
) -> okfc_jit::JitStats {
    let mut reference = Nes::new(cart).unwrap();
    let mut nes = Nes::new(cart).unwrap();
    let mut jit = Jit::new(config).unwrap();
    for frame in 0..frames {
        reference.set_buttons(0, input(frame));
        nes.set_buttons(0, input(frame));
        reference.run_frame();
        jit.run_frame(&mut nes);
        if reference.save_state() != nes.save_state() || reference.frame_buffer() != nes.frame_buffer() {
            let detail = find_divergence(cart, frame + 1, &input);
            panic!("{what}: diverged in frame {frame}\n{detail}");
        }
    }
    jit.stats()
}

/// Re-run without chaining and compare after every dispatcher slice to locate the first
/// diverging instruction.
fn find_divergence(cart: &Cartridge, frames: u64, input: &impl Fn(u64) -> u8) -> String {
    let mut reference = Nes::new(cart).unwrap();
    let mut nes = Nes::new(cart).unwrap();
    let mut jit = Jit::new(JitConfig { chaining: false, ..JitConfig::default() }).unwrap();
    let mut done = 0u64;
    for frame in 0..frames {
        reference.set_buttons(0, input(frame));
        nes.set_buttons(0, input(frame));
        nes.bus.frame_done = false;
        while !nes.bus.frame_done {
            let before_cpu = nes.cpu;
            let before = reference.trace_line();
            jit.step(&mut nes);
            let s = jit.stats();
            let now = s.interpreted + s.compiled_insns;
            let mut trace = vec![before.clone()];
            for _ in done..now {
                reference.step();
                trace.push(reference.trace_line());
            }
            done = now;
            let ram_diff = (0..0x800u16).find(|&a| reference.bus.peek(a) != nes.bus.peek(a));
            if reference.cpu != nes.cpu || reference.cycles() != nes.cycles() || ram_diff.is_some() {
                return format!(
                    "first divergence after a slice starting at {before_cpu:?}\ninterpreter trace:\n{}\n\
                     jit cpu: {:?} cycles={}\nRAM diff at {ram_diff:04X?}\n{:?}",
                    trace.join("\n"),
                    nes.cpu,
                    nes.cycles(),
                    jit.stats()
                );
            }
        }
        reference.bus.frame_done = false;
    }
    "no divergence found without chaining (chaining-specific bug)".to_string()
}

/// nestest.nes from the third-party test ROM set, or `None` (with a note) if it is missing.
fn nestest_cart() -> Option<Cartridge> {
    let path = format!("{ROOT}/tests/roms/external/visual/other/nestest.nes");
    if !Path::new(&path).exists() {
        eprintln!("skipping: {path} not found (run scripts/fetch-test-roms.sh)");
        return None;
    }
    Some(Cartridge::load(&path).unwrap())
}

#[test]
fn nestest_interactive() {
    if !Jit::supported() {
        return;
    }
    let Some(cart) = nestest_cart() else { return };
    // Run the official tests, switch to the unofficial page, run those too.
    let input = |f: u64| match f {
        60..=64 => buttons::START,
        200..=204 => buttons::SELECT,
        240..=244 => buttons::START,
        _ => 0,
    };
    let s = lockstep(&cart, 400, input, "nestest");
    eprintln!("{s:?}");
}

#[test]
fn tiny_code_cache_flushes_and_stays_exact() {
    if !Jit::supported() {
        return;
    }
    let Some(cart) = nestest_cart() else { return };
    let input = |f: u64| match f {
        60..=64 => buttons::START,
        200..=204 => buttons::SELECT,
        240..=244 => buttons::START,
        _ => 0,
    };
    let config = JitConfig { cache_size: 64 * 1024, ..JitConfig::default() };
    let s = lockstep_with(config, &cart, 400, input, "nestest with a 64 KiB cache");
    assert!(s.flushes > 0, "the cache should have overflowed: {s:?}");
}

fn external_roms() -> Vec<PathBuf> {
    let dir = PathBuf::from(format!("{ROOT}/tests/roms/external"));
    let mut out = Vec::new();
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("nes")) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn test_roms_match_interpreter() {
    if !Jit::supported() {
        return;
    }
    let roms = external_roms();
    if roms.is_empty() {
        eprintln!("skipping: run scripts/fetch-test-roms.sh to enable");
        return;
    }
    let mut total = okfc_jit::JitStats::default();
    for path in &roms {
        let cart = Cartridge::load(path).unwrap();
        let name = path.strip_prefix(Path::new(ROOT)).unwrap_or(path).display().to_string();
        let s = lockstep(&cart, 300, |_| 0, &name);
        total.compiled_insns += s.compiled_insns;
        total.interpreted += s.interpreted;
        total.fastmem_faults += s.fastmem_faults;
        total.self_modified += s.self_modified;
        total.blocks_compiled += s.blocks_compiled;
    }
    eprintln!("{} ROMs; {total:?}", roms.len());
}

/// A 32 KiB NROM image whose PRG is `prg` (reset vector included).
fn cart_from_prg(prg: &[u8]) -> Cartridge {
    let mut img = b"NES\x1A\x02\x01\x00\x00".to_vec();
    img.resize(16, 0);
    img.extend_from_slice(prg);
    // CHR: a simple pattern so rendering produces something.
    img.extend((0..0x2000u32).map(|i| (i * 7 + (i >> 4)) as u8));
    Cartridge::from_bytes(&img).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, .. ProptestConfig::default() })]

    /// Random programs (JAM opcodes removed so they run longer) must behave identically,
    /// including whatever I/O, interrupts, DMA and self-modifying code they stumble into.
    #[test]
    fn random_programs_match_interpreter(
        mut prg in proptest::collection::vec(any::<u8>(), 0x8000),
        reset in 0x8000u16..0xFFF0,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in prg.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x7FFC] = reset as u8;
        prg[0x7FFD] = (reset >> 8) as u8;
        let cart = cart_from_prg(&prg);
        lockstep(&cart, 4, |f| (f as u8).wrapping_mul(37), "random program");
    }

    /// Random programs copied into RAM and executed there (self-checking blocks, mirrors).
    #[test]
    fn random_ram_programs_match_interpreter(
        code in proptest::collection::vec(any::<u8>(), 0x200),
        entry in 0x0300u16..0x0480,
    ) {
        if !Jit::supported() {
            return Ok(());
        }
        // Loader: copy 512 bytes from $8100 to $0300 (and mirror-execute), then JMP entry.
        let mut prg = vec![0xEAu8; 0x8000];
        let loader: Vec<u8> = vec![
            0xA2, 0x00,             // LDX #0
            0xBD, 0x00, 0x81,       // LDA $8100,X
            0x9D, 0x00, 0x03,       // STA $0300,X
            0xBD, 0x00, 0x82,       // LDA $8200,X
            0x9D, 0x00, 0x04,       // STA $0400,X
            0xE8,                   // INX
            0xD0, 0xF1,             // BNE -15
            0x4C, entry as u8, (entry >> 8) as u8, // JMP entry
        ];
        prg[..loader.len()].copy_from_slice(&loader);
        let mut code = code;
        const JAMS: [u8; 12] = [0x02, 0x12, 0x22, 0x32, 0x42, 0x52, 0x62, 0x72, 0x92, 0xB2, 0xD2, 0xF2];
        for b in code.iter_mut() {
            if JAMS.contains(b) {
                *b = 0xEA;
            }
        }
        prg[0x100..0x300].copy_from_slice(&code);
        prg[0x7FFC] = 0x00;
        prg[0x7FFD] = 0x80;
        let cart = cart_from_prg(&prg);
        lockstep(&cart, 4, |_| 0, "random RAM program");
    }
}
