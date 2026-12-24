//! The debugger: breakpoints on execution and on accesses, their conditions, stepping and the
//! trace, all of which leave the console as it runs without them.

mod common;

use common::{COUNT, COUNT_UP, HANDLER};
use ok_api::Machine;
use okmd_emu::{BreakInfo, BreakKind, Emulator, RunOutcome, Session, SessionExt, Stop, Until};

/// Counts up in D0 and stores it at $FF0010: the loop is at $202.
const LOOP: [u16; 6] = [
    0x7000, // $200: moveq #0,d0
    0x5240, // $202: addq.w #1,d0
    0x33C0, 0x00FF, 0x0010, // $204: move.w d0,$FF0010
    0x60F6, // $20A: bra.s $202
];

fn emulator() -> Emulator {
    common::emulator(&LOOP, &[])
}

fn stop(out: RunOutcome) -> BreakInfo {
    match out {
        RunOutcome::Break(b) => b,
        other => panic!("no break: {other:?}"),
    }
}

#[test]
fn a_write_through_a_repetition_of_ram_stops_after_its_instruction() {
    let mut emu = emulator();
    // The low byte of the word, where RAM appears before its last place.
    let id = emu.add_breakpoint(BreakKind::Write, 0xE0_0011, 0xE0_0011, None).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.breakpoint, b.pc, b.addr, b.value), (id, 0x20A, Some(0xFF_0010), Some(1)));
    // The next write, with a condition on the value written.
    emu.remove_breakpoint(id).unwrap();
    emu.add_breakpoint(BreakKind::Write, 0xFF_0010, 0xFF_0010, Some("[$FF0011] == 5")).unwrap();
    assert_eq!(stop(emu.run_frame()).value, Some(5));
    assert_eq!(Machine::run_frame(&mut emu).unwrap_err().to_string(), "breakpoint #2 at $00020A");
    let value = emu.md.bus.peek16(0xFF_0010);
    assert_eq!(value, 0x105, "the condition held again after 256 more");
}

#[test]
fn exec_breakpoints_stop_before_the_instruction_when_their_condition_holds() {
    let mut emu = emulator();
    emu.add_breakpoint(BreakKind::Exec, 0x204, 0x204, Some("D0 == 3")).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.pc, emu.md.cpu.regs.d[0]), (0x204, 3));
    assert_eq!(emu.md.bus.peek16(0xFF_0010), 2, "the store has not run");
    assert!(emu.add_breakpoint(BreakKind::Exec, 0x200, 0x200, Some("Q == 1")).is_err());
}

#[test]
fn steps_run_to_and_the_trace() {
    let mut emu = emulator();
    emu.set_trace(10);
    assert_eq!(emu.step(6), RunOutcome::Stepped);
    let trace = emu.debugger.trace(10);
    assert_eq!(trace.len(), 6);
    assert!(trace[5].starts_with("000204  move.w"), "{}", trace[5]);
    assert!(trace[5].contains("D:00000002 "), "{}", trace[5]);
    emu.set_trace(0);
    assert_eq!(stop(emu.run_to(0x20A, 1)).pc, 0x20A);
    assert!(emu.debugger.list().is_empty(), "run_to leaves no breakpoint");
    assert_eq!(emu.run_frame(), RunOutcome::Frame);
    let frame: Result<(), Stop> = Machine::run_frame(&mut emu);
    assert!(frame.is_ok());
}

#[test]
fn a_step_of_a_processor_that_waits_ends_with_the_frame() {
    // stop #$2700: no interrupt wakes it.
    let mut emu = common::emulator(&[0x4E72, 0x2700], &[]);
    assert_eq!(emu.step(1000), RunOutcome::Stepped);
    assert_eq!(emu.frames_run(), 1);
}

/// Breakpoints, wherever they stop, and stepping leave the same console after the same frames.
#[test]
fn a_debugged_console_runs_as_another() {
    let mut plain = common::emulator(&COUNT, &COUNT_UP);
    let mut stopped = common::emulator(&COUNT, &COUNT_UP);
    let handler = HANDLER as u32;
    stopped.add_breakpoint(BreakKind::Exec, handler, handler, None).unwrap();
    stopped.add_breakpoint(BreakKind::Access, 0xFF_0020, 0xFF_0021, None).unwrap();
    // Where the program waits, so that it stops as soon as the picture ends too.
    stopped.add_breakpoint(BreakKind::Exec, 0x212, 0x212, Some("V >= 224")).unwrap();
    stopped.set_trace(5);
    let mut stops = 0;
    for frame in 1..=4 {
        plain.run_frame();
        while stopped.frames_run() < frame {
            if let RunOutcome::Break(b) = stopped.run_frame() {
                stops += 1;
                if b.pc == 0x212 && b.kind == BreakKind::Exec && stops % 3 == 0 {
                    stopped.step(2);
                }
                assert!(stops < 100_000);
            }
        }
        assert_eq!(stopped.frames_run(), plain.frames_run());
        assert!(stopped.save_state() == plain.save_state(), "frame {frame}");
    }
    assert!(stops > 10);
}

#[test]
fn a_session_runs_until_something_happens() {
    let mut session = Session::new(okmd_emu::Config::default(), None);
    session.machine = Some(common::emulator(&COUNT, &COUNT_UP));
    assert_eq!(session.run_until(Until::Pc(HANDLER as u32), 5).unwrap(), RunOutcome::Reached);
    assert!(session.paused);
    let emu = session.machine.as_ref().unwrap();
    assert!(emu.md.cpu.regs.pc == HANDLER as u32 && emu.debugger.list().is_empty());
    let frame = emu.md.bus.vdp.frames;
    assert_eq!(session.run_until(Until::Frame(frame + 2), 5).unwrap(), RunOutcome::Reached);
    assert_eq!(session.run_until(Until::Break, 2).unwrap(), RunOutcome::Frame);
    assert_eq!(session.step(3).unwrap(), RunOutcome::Stepped);
    session.hold_buttons(1, 0x80, Some(1));
    assert_eq!(session.live_input(), [0, 0x80]);
    session.run_frame().unwrap();
    assert_eq!(session.machine.as_ref().unwrap().md.bus.io.held, [0, 0x80]);
    assert_eq!(session.live_input(), [0, 0]);
}
