//! The debugger: breakpoints on execution and on accesses, their conditions, stepping and the
//! trace, all of which leave the console as it runs without them.

mod common;

use common::{COUNTER, START, count, word};
use ok_api::Machine;
use okps_core::asm::{Asm, reg::*};
use okps_core::pad::PadInput;
use okps_emu::{BreakInfo, BreakKind, Emulator, Pads, RunOutcome, Session, SessionExt, Stop, Until};

/// Counts up in S0 and stores it: the loop is at `START` + 8, its store 4 further.
fn counting(a: &mut Asm) {
    a.li(S0, 0).lui(S1, 0x8002).label("loop").addiu(S0, S0, 1).sw(S0, 0x10, S1).b("loop").nop();
}

const LOOP: u32 = START + 8;

fn stop(out: RunOutcome) -> BreakInfo {
    match out {
        RunOutcome::Break(b) => b,
        other => panic!("no break: {other:?}"),
    }
}

#[test]
fn a_write_through_a_repetition_of_ram_stops_after_its_instruction() {
    let mut emu = common::emulator(counting);
    // A byte within the word, by way of another segment.
    let id = emu.add_breakpoint(BreakKind::Write, 0xA002_0011, 0xA002_0011, None).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.breakpoint, b.pc, b.addr, b.value), (id, LOOP + 8, Some(0x8002_0010), Some(1)));
    // The next write, with a condition on the value written.
    emu.remove_breakpoint(id);
    emu.add_breakpoint(BreakKind::Write, 0x8002_0010, 0x8002_0010, Some("[$80020010] == 5")).unwrap();
    assert_eq!(stop(emu.run_frame()).value, Some(5));
    assert_eq!(Machine::run_frame(&mut emu).unwrap_err().to_string(), "breakpoint #2 at $80010010");
    assert_eq!(word(&emu, 0x8002_0010), 0x105, "the condition held again after 256 more");
}

#[test]
fn exec_breakpoints_stop_before_the_instruction_when_their_condition_holds() {
    let mut emu = common::emulator(counting);
    emu.add_breakpoint(BreakKind::Exec, LOOP + 4, LOOP + 4, Some("S0 == 3")).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.pc, emu.ps.cpu.register(16)), (LOOP + 4, 3));
    assert_eq!(word(&emu, 0x8002_0010), 2, "the store has not run");
    assert!(emu.add_breakpoint(BreakKind::Exec, START, START, Some("Q == 1")).is_err());
}

#[test]
fn steps_run_to_and_the_trace() {
    let mut emu = common::emulator(counting);
    assert_eq!(stop(emu.run_to(START, 5)).pc, START);
    emu.set_trace(10);
    assert_eq!(emu.step(4), RunOutcome::Stepped);
    let trace = emu.debugger.trace(4);
    assert!(trace[3].starts_with("8001000C  AE300010  sw "), "{}", trace[3]);
    assert!(trace[3].contains(" s0:00000001 "), "{}", trace[3]);
    emu.set_trace(0);
    assert_eq!(stop(emu.run_to(LOOP + 8, 1)).pc, LOOP + 8);
    assert!(emu.debugger.list().is_empty(), "run_to leaves no breakpoint");
    assert_eq!(emu.run_frame(), RunOutcome::Frame);
    let frame: Result<(), Stop> = Machine::run_frame(&mut emu);
    assert!(frame.is_ok());
    emu.set_pc(START);
    emu.step(1);
    assert_eq!((emu.ps.cpu.pc, emu.ps.cpu.register(16)), (START + 4, 0));
}

/// Breakpoints, wherever they stop, and stepping leave the same console after the same frames.
#[test]
fn a_debugged_console_runs_as_another() {
    let (program, labels) = common::program(count);
    let [mut plain, mut stopped] = [0; 2].map(|_| common::emulator_with(program.clone(), Default::default()));
    let handler = labels["handler"];
    stopped.add_breakpoint(BreakKind::Exec, handler, handler, None).unwrap();
    stopped.add_breakpoint(BreakKind::Exec, 0x8000_0080, 0x8000_0080, None).unwrap();
    stopped.add_breakpoint(BreakKind::Access, COUNTER, COUNTER + 3, None).unwrap();
    // Where the program waits, so that it stops as soon as the picture ends too.
    stopped.add_breakpoint(BreakKind::Exec, labels["wait"], labels["wait"], Some("V >= 255 || V < 3")).unwrap();
    stopped.set_trace(5);
    let mut stops = 0;
    for frame in 1..=5 {
        plain.run_frame();
        while stopped.frames_run() < frame {
            if let RunOutcome::Break(b) = stopped.run_frame() {
                stops += 1;
                // Steps go on behind the end of a frame, which comes in the lines that are far from these.
                if b.pc == labels["wait"] && stops % 3 == 0 && stopped.ps.bus.gpu.video.line < 3 {
                    stopped.step(2);
                }
                assert!(stops < 100_000);
            }
        }
        assert_eq!(stopped.frames_run(), plain.frames_run());
        assert!(stopped.save_state() == plain.save_state(), "frame {frame}");
    }
    assert!(stops > 100 && word(&plain, COUNTER) >= 3, "{stops}");
}

#[test]
fn a_session_runs_until_something_happens() {
    let (program, labels) = common::program(count);
    let mut session = Session::new(okps_emu::Config::default(), None);
    session.machine = Some(common::emulator_with(program, Default::default()));
    assert_eq!(session.run_until(Until::Pc(labels["handler"]), 5).unwrap(), RunOutcome::Reached);
    assert!(session.paused);
    let emu: &Emulator = session.machine.as_ref().unwrap();
    assert!(emu.ps.cpu.pc == labels["handler"] && emu.debugger.list().is_empty());
    let frame = emu.ps.bus.gpu.frames;
    assert_eq!(session.run_until(Until::Frame(frame + 2), 5).unwrap(), RunOutcome::Reached);
    assert_eq!(session.run_until(Until::Break, 2).unwrap(), RunOutcome::Frame);
    assert_eq!(session.step(3).unwrap(), RunOutcome::Stepped);
    let start = PadInput { buttons: 8, ..PadInput::default() };
    session.hold_pad(0, start, Some(1));
    assert_eq!(session.live_input(), Pads([start, PadInput::default()]));
    session.run_frame().unwrap();
    assert_eq!(session.machine.as_ref().unwrap().ps.bus.controllers.pads[0].input, start);
    assert_eq!(session.live_input(), Pads::default());
}
