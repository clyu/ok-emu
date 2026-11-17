//! The debugger: breakpoints on execution and on accesses, their conditions, stepping and
//! the trace.

use ok_api::Machine;
use oksfc_core::cart::Cartridge;
use oksfc_emu::{BreakKind, Config, Emulator, RunOutcome, Stop};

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
    emu.debugger.set_trace(10);
    assert_eq!(emu.step(6), RunOutcome::Stepped);
    let trace = emu.debugger.trace(10);
    assert_eq!(trace.len(), 6);
    assert!(trace[5].starts_with("00:8008  1A          INC A"), "{}", trace[5]);
    emu.debugger.set_trace(0);
    assert_eq!(stop(emu.run_to(0x00_800C, 1)).pc, 0x00_800C);
    assert!(emu.debugger.list().is_empty(), "run_to leaves no breakpoint");
    assert_eq!(emu.run_frame(), RunOutcome::Frame);
    let frame: Result<(), Stop> = Machine::run_frame(&mut emu);
    assert!(frame.is_ok());
}
