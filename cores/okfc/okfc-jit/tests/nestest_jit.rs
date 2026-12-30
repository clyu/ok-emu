//! nestest under the JIT.
//!
//! Without chaining every block returns to the dispatcher, and the number of instructions it
//! completed is exact, so the machine state at each block boundary can be compared with the
//! matching line of the golden log.

use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_jit::{Jit, JitConfig};

/// nestest.nes and its log from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/roms/external/visual/other");

/// Are nestest.nes and nestest.log available? Prints a note when they are not.
fn nestest_available() -> bool {
    let ok = ["nestest.nes", "nestest.log"].iter().all(|f| std::path::Path::new(NESTEST).join(f).exists());
    if !ok {
        eprintln!("skipping: nestest.nes/nestest.log not found in {NESTEST} (run scripts/fetch-test-roms.sh)");
    }
    ok
}

fn golden() -> Vec<String> {
    let text = std::fs::read_to_string(format!("{NESTEST}/nestest.log")).unwrap();
    text.lines().map(|l| l.trim_end().to_string()).collect()
}

fn nestest() -> Nes {
    let cart = Cartridge::load(format!("{NESTEST}/nestest.nes")).unwrap();
    let mut nes = Nes::new(&cart).unwrap();
    nes.cpu.pc = 0xC000;
    nes
}

#[test]
fn nestest_block_boundaries_match_golden_log() {
    if !Jit::supported() || !nestest_available() {
        return;
    }
    let golden = golden();
    for eager in [true, false] {
        block_boundaries_match(&golden, JitConfig { chaining: false, eager, ..JitConfig::default() });
    }
}

fn block_boundaries_match(golden: &[String], config: JitConfig) {
    let mut nes = nestest();
    let mut jit = Jit::new(config).unwrap();
    let mut index = 0usize;
    let mut checked = 0usize;
    while index < golden.len() {
        let line = nes.trace_line();
        assert_eq!(line, golden[index], "state mismatch at log line {}", index + 1);
        checked += 1;
        jit.step(&mut nes);
        let s = jit.stats();
        let next = (s.interpreted + s.compiled_insns) as usize;
        assert!(next > index, "no progress at line {}", index + 1);
        index = next;
    }
    assert_eq!(index, golden.len(), "overshot the end of the log");
    assert_eq!(nes.bus.peek(0x0002), 0, "official opcode failure code");
    assert_eq!(nes.bus.peek(0x0003), 0, "unofficial opcode failure code");
    let s = jit.stats();
    // Much of the program runs once.
    assert!(!config.eager || s.compiled_insns > s.interpreted, "most instructions should run compiled: {s:?}");
    eprintln!("checked {checked} block boundaries; {s:?}");
}

#[test]
fn nestest_chained_final_state_matches_interpreter() {
    if !Jit::supported() || !nestest_available() {
        return;
    }
    let mut reference = nestest();
    while reference.cycles() < 26_554 {
        reference.step();
    }
    let mut nes = nestest();
    let mut jit = Jit::new(JitConfig { eager: true, ..JitConfig::default() }).unwrap();
    jit.run_until_cycle(&mut nes, 26_554);
    assert_eq!(nes.cpu, reference.cpu);
    assert_eq!(nes.cycles(), reference.cycles());
    for a in 0..0x800u16 {
        assert_eq!(nes.bus.peek(a), reference.bus.peek(a), "RAM ${a:04X}");
    }
    eprintln!("{:?}", jit.stats());
}
