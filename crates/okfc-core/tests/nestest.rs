//! Runs nestest.nes in automation mode ($C000) and compares every instruction against the
//! golden Nintendulator log as full text, both on the reference bus and on the full system
//! (fastmem arena) bus.

use okfc_core::Nes;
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
    let lines: Vec<String> = text.lines().map(|l| l.trim_end().to_string()).collect();
    assert_eq!(lines.len(), 8991);
    lines
}

fn cart() -> Cartridge {
    Cartridge::load(format!("{NESTEST}/nestest.nes")).expect("missing nestest.nes")
}

/// Compare traces produced by `next_line` + `step` against the golden log.
fn check(mut next_line: impl FnMut() -> String, mut step: impl FnMut()) {
    let mut history: Vec<String> = Vec::new();
    for (i, expected) in golden().iter().enumerate() {
        let line = next_line();
        if &line != expected {
            let start = history.len().saturating_sub(5);
            panic!(
                "mismatch at line {}:\ncontext:\n{}\nexpected: {expected}\n  actual: {line}",
                i + 1,
                history[start..].join("\n")
            );
        }
        history.push(line);
        step();
    }
}

#[test]
fn nestest_on_reference_bus() {
    if !nestest_available() {
        return;
    }
    let cart = cart();
    let bus = std::cell::RefCell::new(SimpleBus::new(&cart));
    let cpu = std::cell::RefCell::new(Cpu::new());
    cpu.borrow_mut().reset(&mut *bus.borrow_mut());
    cpu.borrow_mut().pc = 0xC000;
    check(
        || {
            let b = bus.borrow();
            nestest_line(&cpu.borrow(), |a| b.peek(a), b.ppu_position(), b.cycles)
        },
        || cpu.borrow_mut().step(&mut *bus.borrow_mut()),
    );
    // nestest reports failures in $02 (official opcodes) and $03 (unofficial opcodes).
    assert_eq!(bus.borrow().peek(0x0002), 0x00, "official opcode failure code");
    assert_eq!(bus.borrow().peek(0x0003), 0x00, "unofficial opcode failure code");
}

#[test]
fn nestest_on_system_bus() {
    if !nestest_available() {
        return;
    }
    let nes = std::cell::RefCell::new(Nes::new(&cart()).expect("console"));
    nes.borrow_mut().cpu.pc = 0xC000;
    check(|| nes.borrow_mut().trace_line(), || nes.borrow_mut().step());
    let nes = nes.borrow();
    assert_eq!(nes.bus.peek(0x0002), 0x00);
    assert_eq!(nes.bus.peek(0x0003), 0x00);
    assert_eq!(nes.cycles(), 26560);
}
