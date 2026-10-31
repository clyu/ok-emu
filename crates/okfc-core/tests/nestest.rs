//! Runs nestest.nes in automation mode ($C000) and compares every instruction against the
//! golden Nintendulator log, field by field and as full text.

use okfc_core::bus::SimpleBus;
use okfc_core::cart::Cartridge;
use okfc_core::cpu::disasm::nestest_line;
use okfc_core::cpu::{Cpu, CpuBus};

/// nestest.nes and its log from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other");

/// Are nestest.nes and nestest.log available? Prints a note when they are not.
fn nestest_available() -> bool {
    let ok = ["nestest.nes", "nestest.log"].iter().all(|f| std::path::Path::new(NESTEST).join(f).exists());
    if !ok {
        eprintln!("skipping: nestest.nes/nestest.log not found in {NESTEST} (run scripts/fetch-test-roms.sh)");
    }
    ok
}

fn golden() -> Vec<String> {
    let text = std::fs::read_to_string(format!("{NESTEST}/nestest.log")).expect("missing nestest.log");
    text.lines().map(|l| l.trim_end().to_string()).collect()
}

#[test]
fn nestest_interpreter_matches_golden_log() {
    if !nestest_available() {
        return;
    }
    let cart = Cartridge::load(format!("{NESTEST}/nestest.nes")).expect("missing nestest.nes");
    let mut bus = SimpleBus::new(&cart);
    let mut cpu = Cpu::new();
    cpu.reset(&mut bus);
    // Automation mode entry point.
    cpu.pc = 0xC000;

    let golden = golden();
    assert_eq!(golden.len(), 8991);
    let mut history: Vec<String> = Vec::new();
    for (i, expected) in golden.iter().enumerate() {
        let line = nestest_line(&cpu, |a| bus.peek(a), bus.ppu_position(), bus.cycles);
        if &line != expected {
            let start = history.len().saturating_sub(5);
            panic!(
                "mismatch at line {}:\ncontext:\n{}\nexpected: {expected}\n  actual: {line}",
                i + 1,
                history[start..].join("\n")
            );
        }
        history.push(line);
        cpu.step(&mut bus);
    }
    // nestest reports failures in $02 (official opcodes) and $03 (unofficial opcodes).
    assert_eq!(bus.peek(0x0002), 0x00, "official opcode test failure code");
    assert_eq!(bus.peek(0x0003), 0x00, "unofficial opcode test failure code");
}
