//! The debugger: breakpoints on execution and on accesses, their conditions, stepping and
//! the trace.

mod common;

use common::sa1_cart;
use ok_api::Machine;
use oksfc_core::cart::Cartridge;
use oksfc_emu::{BreakKind, Config, Emulator, EngineKind, MemSpace, RunOutcome, Stop, Traced};

/// A console whose program counts up in A and stores it at $0010 (WRAM, through the system
/// bank's mirror), in native mode with 8-bit A: the loop is at $8008.
fn emulator() -> Emulator {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..14].copy_from_slice(&[
        0x18, 0xFB, // CLC; XCE
        0xC2, 0x10, // REP #$10
        0xE2, 0x20, // SEP #$20
        0xA9, 0x00, // LDA #0
        0x1A, // $8008: INC A
        0x8D, 0x10, 0x00, // $8009: STA $0010
        0x80, 0xFA, // $800C: BRA $8008
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC DEBUGGER TEST  ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Emulator::new(Cartridge::from_bytes(&rom).unwrap(), Config::default()).unwrap()
}

fn stop(out: RunOutcome) -> oksfc_emu::BreakInfo {
    match out {
        RunOutcome::Break(b) => b,
        other => panic!("no break: {other:?}"),
    }
}

#[test]
fn a_write_through_a_mirror_stops_after_its_instruction() {
    let mut emu = emulator();
    let id = emu.add_breakpoint(BreakKind::Write, 0x7E_0010, 0x7E_0010, None).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.breakpoint, b.pc, b.addr, b.value), (id, 0x00_800C, Some(0x00_0010), Some(1)));
    // The next write, with a condition on the value written.
    emu.remove_breakpoint(id).unwrap();
    emu.add_breakpoint(BreakKind::Write, 0x00_0010, 0x00_0010, Some("[$7E0010] == 5")).unwrap();
    assert_eq!(stop(emu.run_frame()).value, Some(5));
    assert_eq!(
        Machine::run_frame(&mut emu).unwrap_err().to_string(),
        "breakpoint #2 at $00:800C",
        "the next frame stops at the next write: the condition held again after 256 more"
    );
}

#[test]
fn exec_breakpoints_stop_before_the_instruction_when_their_condition_holds() {
    let mut emu = emulator();
    emu.add_breakpoint(BreakKind::Exec, 0x00_8009, 0x00_8009, Some("A == 3")).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.pc, emu.snes.cpu.a & 0xFF), (0x00_8009, 3));
    assert_eq!(emu.snes.bus.peek(0x7E_0010), 2, "the store has not run");
    assert!(emu.add_breakpoint(BreakKind::Exec, 0x00_8000, 0x00_8000, Some("Q == 1")).is_err());
}

#[test]
fn steps_run_to_and_the_trace() {
    let mut emu = emulator();
    emu.set_trace(10, Traced::Cpu).unwrap();
    assert_eq!(emu.step(6), RunOutcome::Stepped);
    let trace = emu.debugger.trace(10);
    assert_eq!(trace.len(), 6);
    assert!(trace[5].starts_with("00:8008  1A          INC A"), "{}", trace[5]);
    emu.set_trace(0, Traced::Cpu).unwrap();
    assert_eq!(stop(emu.run_to(0x00_800C, 1)).pc, 0x00_800C);
    assert!(emu.debugger.list().is_empty(), "run_to leaves no breakpoint");
    assert_eq!(emu.run_frame(), RunOutcome::Frame);
    let frame: Result<(), Stop> = Machine::run_frame(&mut emu);
    assert!(frame.is_ok());
}

fn sa1_emulator() -> Emulator {
    Emulator::new(sa1_cart(), Config { engine: EngineKind::Interp, ..Config::default() }).unwrap()
}

/// The line and the master cycle in it that a trace line ends with.
fn position(line: &str) -> (u16, u64) {
    let (_, at) = line.rsplit_once(" V:").unwrap();
    let (v, h) = at.split_once(" H:").unwrap();
    (v.trim().parse().unwrap(), h.trim().parse().unwrap())
}

/// Traced together, the instructions of the S-CPU and of the SA-1, which runs behind it, come
/// in the order in which they started, each line with its processor's name; none is left
/// out.
#[test]
fn the_sa1_is_traced_with_the_s_cpu_in_order() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    let count = |emu: &mut Emulator| emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0];
    let before = count(&mut emu);
    emu.set_trace(1_000_000, Traced::Both).unwrap();
    assert_eq!(emu.step(1000), RunOutcome::Stepped);
    let trace = emu.debugger.trace(usize::MAX);
    let sa1: Vec<&String> = trace.iter().filter(|l| l.starts_with("sa1 ")).collect();
    assert_eq!(trace.len() - sa1.len(), 1000, "the S-CPU's");
    assert!(trace.iter().all(|l| l.starts_with("cpu ") || l.starts_with("sa1 ")));
    assert!(sa1[0].starts_with("sa1 00:C0"), "{}", sa1[0]);
    let incs = sa1.iter().filter(|l| l.contains("INC $10")).count();
    assert_eq!(incs % 256, usize::from(count(&mut emu).wrapping_sub(before)), "the SA-1's counts");
    for pair in trace.windows(2) {
        assert!(position(&pair[0]) <= position(&pair[1]), "out of order:\n{}\n{}", pair[0], pair[1]);
    }
}

/// Tracing the SA-1 alone, or with the S-CPU, leaves the game as running frames does; power
/// cycles keep tracing it, and a cartridge without one has none to trace.
#[test]
fn tracing_the_sa1_leaves_the_game_as_it_runs() {
    let mut plain = sa1_emulator();
    for traced in [Traced::Sa1, Traced::Both] {
        let mut emu = sa1_emulator();
        emu.set_trace(100, traced).unwrap();
        for _ in 0..3 {
            plain.run_frame();
            emu.run_frame();
        }
        let wram = |emu: &mut Emulator| emu.read_memory(MemSpace::Wram, 0, 3).unwrap();
        let (got, want) = (wram(&mut emu), wram(&mut plain));
        assert!(want[1] > 10, "the S-CPU took the SA-1's IRQs: {want:?}");
        assert_eq!(got, want, "{traced:?}: the counts, and the S-CPU's when the last IRQ came");
        assert_eq!(
            emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap(),
            plain.read_memory(MemSpace::Iram, 0x10, 1).unwrap()
        );
        assert_eq!((emu.snes.bus.clock, emu.snes.cpu.pc24()), (plain.snes.bus.clock, plain.snes.cpu.pc24()));
        plain = sa1_emulator();
    }
    let mut emu = sa1_emulator();
    emu.set_trace(10, Traced::Sa1).unwrap();
    emu.power_cycle().unwrap();
    emu.run_frame();
    let trace = emu.debugger.trace(10);
    assert_eq!(trace.len(), 10);
    assert!(trace.iter().all(|l| l.starts_with("sa1 ")), "{trace:?}");
    assert!(emulator().set_trace(10, Traced::Both).is_err());
}
