//! The debugger: breakpoints on execution and on accesses, their conditions, stepping and
//! the trace.

mod common;

use common::sa1_cart;
use ok_api::Machine;
use oksfc_core::cart::Cartridge;
use oksfc_emu::{
    BreakKind, Config, Emulator, EngineKind, MemSpace, Processor, RunOutcome, Session, SessionExt, Stop, Traced, Until,
};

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
    let id = emu.add_breakpoint(Processor::Cpu, BreakKind::Write, 0x7E_0010, 0x7E_0010, None).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.breakpoint, b.pc, b.addr, b.value), (id, 0x00_800C, Some(0x00_0010), Some(1)));
    // The next write, with a condition on the value written.
    emu.remove_breakpoint(id).unwrap();
    emu.add_breakpoint(Processor::Cpu, BreakKind::Write, 0x00_0010, 0x00_0010, Some("[$7E0010] == 5")).unwrap();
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
    emu.add_breakpoint(Processor::Cpu, BreakKind::Exec, 0x00_8009, 0x00_8009, Some("A == 3")).unwrap();
    let b = stop(emu.run_frame());
    assert_eq!((b.pc, emu.snes.cpu.a & 0xFF), (0x00_8009, 3));
    assert_eq!(emu.snes.bus.peek(0x7E_0010), 2, "the store has not run");
    assert!(emu.add_breakpoint(Processor::Cpu, BreakKind::Exec, 0x00_8000, 0x00_8000, Some("Q == 1")).is_err());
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

/// Run until `frames` more frames are done, going on after each stop; the stops. No run
/// reports a frame that ends within the instruction after which one stops, the next going on
/// to the end of the frame after: they count by [`Emulator::frames_run`].
fn run_through(emu: &mut Emulator, frames: u64) -> Vec<oksfc_emu::BreakInfo> {
    let (mut stops, end) = (Vec::new(), emu.frames_run() + frames);
    while emu.frames_run() < end {
        match emu.run_frame() {
            RunOutcome::Frame => {}
            out => stops.push(stop(out)),
        }
    }
    stops
}

/// The next stop, over the ends of frames.
fn next_stop(emu: &mut Emulator) -> oksfc_emu::BreakInfo {
    loop {
        match emu.run_frame() {
            RunOutcome::Frame => {}
            out => return stop(out),
        }
    }
}

/// The SA-1's next instruction and its master cycle.
fn sa1_at(emu: &Emulator) -> (u32, u64) {
    let sa1 = emu.snes.bus.sa1.as_deref().unwrap();
    (sa1.cpu.pc24(), sa1.r.clock)
}

/// The game is where `plain`, which ran as many frames without breakpoints, is.
fn assert_runs_as(emu: &mut Emulator, plain: &mut Emulator) {
    let wram = |emu: &mut Emulator| emu.read_memory(MemSpace::Wram, 0, 3).unwrap();
    assert_eq!(wram(emu), wram(plain), "the counts, and the S-CPU's when the SA-1's last IRQ came");
    assert_eq!((emu.snes.bus.clock, emu.snes.cpu.pc24()), (plain.snes.bus.clock, plain.snes.cpu.pc24()));
    for (processor, id) in emu.debugger.list().into_iter().map(|(p, b)| (p, b.id)).collect::<Vec<_>>() {
        assert_eq!(processor, Processor::Sa1);
        emu.remove_breakpoint(id).unwrap();
    }
    let iram = |emu: &mut Emulator| emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap();
    assert_eq!(iram(emu), iram(plain), "without breakpoints, the SA-1 catches up for reads");
}

/// An exec breakpoint of the SA-1 on the first instruction of its loop, which comes every few
/// dots, stops it there before the S-CPU's step that has it catch up, as it runs ahead up to
/// the first master cycle at which the step does so: the end of the tick of the clock in which
/// the periodic catching up comes due, or an access to the chip. It is met within the step only
/// between two such: at the S-CPU's IRQ, whose vector the chip may supply, a byte at a time.
#[test]
fn the_sa1_runs_ahead_to_where_the_s_cpu_has_it_catch_up() {
    let mut emu = sa1_emulator();
    emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C000, 0x00_C000, None).unwrap();
    let (mut ran_on, mut periods) = (0, std::collections::HashSet::new());
    for _ in 0..2000 {
        let b = next_stop(&mut emu);
        if b.ran_on {
            ran_on += 1;
            assert_eq!(emu.snes.cpu.pc24(), 0x00_9800, "met within the step to the S-CPU's IRQ handler");
        }
        periods.insert(emu.snes.bus.clock / oksfc_core::sa1::SYNC_PERIOD);
    }
    assert!(ran_on < 20 && periods.len() > 100, "{ran_on} met within a step, in {} periods", periods.len());
}

/// An exec breakpoint of the SA-1, on the instruction of its loop that comes once every 64
/// counts, stops it before the instruction, before the S-CPU's next step would have it catch
/// up, and it stays there while its memory is read. The game runs as without it.
#[test]
fn sa1_exec_breakpoints_stop_it_before_the_instruction() {
    let mut emu = sa1_emulator();
    let id = emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C008, 0x00_C008, None).unwrap();
    emu.set_trace(4, Traced::Sa1).unwrap();
    for _ in 0..200 {
        let b = next_stop(&mut emu);
        assert_eq!((b.breakpoint, b.kind, b.processor, b.pc), (id, BreakKind::Exec, Processor::Sa1, 0x00_C008));
        // The S-CPU's loop in WRAM never reaches it, and its IRQ handler and the periodic
        // catching up only at an access, before which it ran ahead.
        assert!(!b.ran_on);
        let at = sa1_at(&emu);
        let sync = emu.snes.bus.earliest_sa1_sync(&emu.snes.cpu);
        assert!(at.0 == 0x00_C008 && at.1 < sync, "{at:?}, the S-CPU's step reaching it at {sync}");
        let count = emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0];
        assert_eq!(count % 64, 0, "the loop counted 64 more: {count}");
        assert_eq!(sa1_at(&emu), at, "reading its memory leaves it where it stopped");
        let last = emu.debugger.trace(1);
        assert!(last[0].starts_with("sa1 00:C006  D0 F8       BNE"), "the last traced: {last:?}");
    }
    assert_eq!(emu.debugger.list()[0].1.hits, 200);

    let mut emu = sa1_emulator();
    emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C008, 0x00_C008, None).unwrap();
    let mut plain = sa1_emulator();
    run_through(&mut emu, 3);
    run_through(&mut plain, 3);
    assert_runs_as(&mut emu, &mut plain);
}

/// A write breakpoint of the SA-1 on I-RAM stops it after the instruction that wrote it,
/// through another of I-RAM's addresses: after each stop there, the next is at the loop's
/// next count. An access breakpoint's condition reads the SA-1's registers and its memory.
/// The game runs as without them.
#[test]
fn sa1_write_breakpoints_stop_it_after_the_instruction() {
    let mut emu = sa1_emulator();
    let id = emu.add_breakpoint(Processor::Sa1, BreakKind::Write, 0x00_3010, 0x00_3010, None).unwrap();
    let mut last = None;
    for _ in 0..300 {
        let b = next_stop(&mut emu);
        assert_eq!((b.breakpoint, b.kind, b.pc, b.addr), (id, BreakKind::Write, 0x00_C002, Some(0x00_0010)));
        let value = b.value.unwrap();
        if let Some(last) = last {
            assert_eq!(value, u8::wrapping_add(last, 1), "the next count after a stop at the last");
        }
        last = (!b.ran_on).then_some(value);
        if !b.ran_on {
            assert_eq!(sa1_at(&emu).0, 0x00_C002);
            assert_eq!(emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0], value);
        }
    }
    emu.remove_breakpoint(id).unwrap();
    // After INC $10 the loop's A has the last count's low six bits; after LDA $10, the count.
    let condition = Some("[$3010] == $80 && A == $3F");
    emu.add_breakpoint(Processor::Sa1, BreakKind::Access, 0x00_0010, 0x00_0010, condition).unwrap();
    let b = next_stop(&mut emu);
    assert_eq!((b.kind, b.pc, b.addr, b.value), (BreakKind::Access, 0x00_C002, Some(0x00_0010), Some(0x80)));

    let mut plain = sa1_emulator();
    let mut emu = sa1_emulator();
    emu.add_breakpoint(Processor::Sa1, BreakKind::Write, 0x00_0010, 0x00_0010, Some("[$10] & 7 == 0")).unwrap();
    run_through(&mut emu, 3);
    run_through(&mut plain, 3);
    assert_runs_as(&mut emu, &mut plain);
}

/// Have the S-CPU loop on `LDX $3010`, which reads two bytes of I-RAM: each has the SA-1 catch
/// up, which then runs on to the second.
fn read_iram_twice(emu: &mut Emulator) {
    emu.write_memory(MemSpace::Wram, 0x1000, &[0xAE, 0x10, 0x30, 0x80, 0xFB]).unwrap();
    (emu.snes.cpu.pb, emu.snes.cpu.pc) = (0x00, 0x1000);
}

/// Met as an instruction of the S-CPU had the SA-1 catch up, as between its two reads of
/// I-RAM, a breakpoint of the SA-1 stops execution after that instruction, the SA-1 where it
/// left it: the stop says where it met the breakpoint, and the trace has what it ran on. The
/// game runs as without it.
#[test]
fn an_sa1_breakpoint_met_within_an_s_cpu_instruction_stops_after_it() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    read_iram_twice(&mut emu);
    emu.set_trace(64, Traced::Both).unwrap();
    let id = emu.add_breakpoint(Processor::Sa1, BreakKind::Write, 0x00_3010, 0x00_3010, None).unwrap();
    let (mut exact, mut ran_on, mut last) = (0, 0, None);
    for _ in 0..300 {
        let b = next_stop(&mut emu);
        assert_eq!((b.breakpoint, b.pc, b.addr), (id, 0x00_C002, Some(0x00_0010)));
        let value = b.value.unwrap();
        if let Some(last) = last {
            assert_eq!(value, u8::wrapping_add(last, 1), "the next count after a stop at the last");
        }
        last = (!b.ran_on).then_some(value);
        if !b.ran_on {
            exact += 1;
            continue;
        }
        ran_on += 1;
        // The instruction that wrote, and those it ran on, came within the S-CPU's last.
        let trace = emu.debugger.trace(64);
        let cpu = trace.iter().rposition(|l| l.starts_with("cpu ")).unwrap();
        let ran = &trace[cpu + 1..];
        assert!(ran.iter().any(|l| l.starts_with("sa1 00:C000  E6 10       INC $10")), "{trace:?}");
    }
    assert!(exact > 100 && ran_on > 10, "{exact} stops after the SA-1's instruction, {ran_on} after the S-CPU's");

    let mut emu = sa1_emulator();
    let mut plain = sa1_emulator();
    for emu in [&mut emu, &mut plain] {
        emu.run_frame();
        read_iram_twice(emu);
    }
    emu.add_breakpoint(Processor::Sa1, BreakKind::Write, 0x00_3010, 0x00_3010, None).unwrap();
    run_through(&mut emu, 3);
    run_through(&mut plain, 3);
    assert_runs_as(&mut emu, &mut plain);
}

/// The two processors' breakpoints are numbered together; a cartridge without an SA-1 has
/// none for it.
#[test]
fn breakpoints_of_the_two_processors_are_numbered_together() {
    let mut emu = sa1_emulator();
    let cpu = emu.add_breakpoint(Processor::Cpu, BreakKind::Exec, 0x00_8000, 0x00_8000, None).unwrap();
    let sa1 = emu.add_breakpoint(Processor::Sa1, BreakKind::Read, 0x00_0000, 0x00_07FF, None).unwrap();
    let cpu2 = emu.add_breakpoint(Processor::Cpu, BreakKind::Write, 0x00_0000, 0x00_0000, None).unwrap();
    let list: Vec<_> = emu.debugger.list().into_iter().map(|(p, b)| (p, b.id, b.start, b.end)).collect();
    assert_eq!(
        list,
        [
            (Processor::Cpu, cpu, 0x00_8000, 0x00_8000),
            (Processor::Sa1, sa1, 0x00_3000, 0x00_37FF),
            (Processor::Cpu, cpu2, 0x7E_0000, 0x7E_0000)
        ]
    );
    assert_eq!((cpu, sa1, cpu2), (1, 2, 3));
    assert!(emu.snes.bus.sa1_watch.is_some());
    assert!(emu.set_breakpoint_enabled(sa1, false).unwrap());
    assert!(emu.snes.bus.sa1_watch.is_none());
    assert!(emu.remove_breakpoint(sa1).unwrap() && !emu.remove_breakpoint(sa1).unwrap());
    let err = emulator().add_breakpoint(Processor::Sa1, BreakKind::Exec, 0, 0, None).unwrap_err();
    assert_eq!(err.to_string(), "the cartridge has no SA-1");
}

/// Where the SA-1's loop goes on from the instruction at `pc`.
fn sa1_next(pc: u32) -> &'static [u32] {
    match pc {
        0x00_C000 => &[0x00_C002],
        0x00_C002 => &[0x00_C004],
        0x00_C004 => &[0x00_C006],
        0x00_C006 => &[0x00_C000, 0x00_C008],
        0x00_C008 => &[0x00_C00A],
        0x00_C00A => &[0x00_C00D],
        0x00_C00D => &[0x00_C000],
        _ => panic!("the SA-1 at {pc:06X}"),
    }
}

/// Step the SA-1 `steps` times by `n` instructions, checking each step against the trace,
/// which has every instruction it ran: the next it runs is where the step left it. How many
/// steps ended within an instruction of the S-CPU.
fn step_sa1_through(emu: &mut Emulator, steps: usize, n: u64) -> usize {
    emu.set_trace(1_000_000, Traced::Sa1).unwrap();
    let (mut ran, mut ran_on, mut after) = (0, 0, Vec::new());
    for _ in 0..steps {
        let before = sa1_at(emu);
        let RunOutcome::Sa1Stepped { instructions, ran_on: on } = emu.step_sa1(n).unwrap() else { panic!("no step") };
        let at = sa1_at(emu);
        if on {
            assert!(instructions > n);
            ran_on += 1;
        } else {
            assert_eq!(instructions, n);
            let sync = emu.snes.bus.earliest_sa1_sync(&emu.snes.cpu);
            assert!(
                at.1 < sync.max(emu.snes.bus.clock),
                "{at:?}, the S-CPU at {}, reaching it at {sync}",
                emu.snes.bus.clock
            );
            if n == 1 {
                assert!(sa1_next(before.0).contains(&at.0), "{before:?} to {at:?}");
            }
        }
        assert_eq!(emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap().len(), 1);
        assert_eq!(sa1_at(emu), at, "reading its memory leaves it where it stopped");
        ran += instructions as usize;
        after.push((ran, at.0));
    }
    let trace = emu.debugger.trace(usize::MAX);
    assert!(trace.len() >= ran, "{} traced, {ran} stepped", trace.len());
    for (ran, pc) in after {
        if let Some(next) = trace.get(ran) {
            assert!(next.starts_with(&format!("sa1 00:{:04X}", pc & 0xFFFF)), "after {ran}: {pc:06X}, then {next}");
        }
    }
    emu.set_trace(0, Traced::Sa1).unwrap();
    ran_on
}

/// Stepped, the SA-1 runs the instructions asked for, ahead of the S-CPU up to where its next
/// instruction may have it catch up, and stays where it stopped. The game runs as without it.
#[test]
fn stepping_the_sa1_runs_its_instructions() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    let ran_on = step_sa1_through(&mut emu, 3000, 1);
    assert!(ran_on < 60, "{ran_on} of 3000 steps ended within an instruction of the S-CPU");
    step_sa1_through(&mut emu, 50, 100);

    let mut plain = sa1_emulator();
    let mut emu = sa1_emulator();
    emu.run_frame();
    for n in [1, 7, 1000, 1] {
        emu.step_sa1(n).unwrap();
    }
    emu.step(5);
    emu.run_frame();
    while plain.snes.bus.frame < emu.snes.bus.frame {
        plain.run_frame();
    }
    assert_runs_as(&mut emu, &mut plain);
}

/// Steps of the SA-1 that end within an instruction of the S-CPU, between its two reads of
/// I-RAM, run on to its end: the trace has every instruction the steps count.
#[test]
fn sa1_steps_ending_within_an_s_cpu_instruction_run_on() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    read_iram_twice(&mut emu);
    let ran_on = step_sa1_through(&mut emu, 3000, 1);
    assert!(ran_on > 10, "{ran_on} of 3000 steps ended within an instruction of the S-CPU");
}

/// A breakpoint stops the steps of the SA-1, and the next step goes on from it; one whose
/// condition does not hold leaves the count as it is. Held in reset, the SA-1 runs none for a
/// whole frame and the step gives up. A cartridge without one has none to step.
#[test]
fn sa1_steps_stop_at_breakpoints_and_give_up_on_an_sa1_held_in_reset() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    let id = emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C008, 0x00_C008, None).unwrap();
    let b = stop(emu.step_sa1(1000).unwrap());
    assert_eq!((b.breakpoint, b.pc), (id, 0x00_C008));
    assert_eq!(emu.step_sa1(1).unwrap(), RunOutcome::Sa1Stepped { instructions: 1, ran_on: false });
    assert_eq!(sa1_at(&emu).0, 0x00_C00A);
    emu.remove_breakpoint(id).unwrap();
    let id = emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C000, 0x00_C00F, Some("A == $1234")).unwrap();
    step_sa1_through(&mut emu, 300, 1);
    step_sa1_through(&mut emu, 30, 10);
    assert!(emu.debugger.list()[0].1.hits == 0);
    emu.remove_breakpoint(id).unwrap();

    emu.write_memory(MemSpace::Cpu, 0x2200, &[0x20]).unwrap();
    let frame = emu.snes.bus.frame;
    assert_eq!(emu.step_sa1(1).unwrap(), RunOutcome::Sa1Stepped { instructions: 0, ran_on: false });
    assert!((frame + 1..=frame + 2).contains(&emu.snes.bus.frame), "from {frame} to {}", emu.snes.bus.frame);
    assert_eq!(emulator().step_sa1(1).unwrap_err().to_string(), "the cartridge has no SA-1");
}

/// After a state loaded or a reset, the SA-1 is no longer at the breakpoint it stopped at,
/// and stops there when it next gets there.
#[test]
fn sa1_breakpoints_stop_it_after_a_state_loaded_or_a_reset() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    let state = emu.save_state();
    emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C008, 0x00_C008, None).unwrap();
    next_stop(&mut emu);
    let first = sa1_at(&emu);
    next_stop(&mut emu);
    emu.load_state(&state).unwrap();
    next_stop(&mut emu);
    assert_eq!(sa1_at(&emu), first, "after the state loaded");

    let count = emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0];
    emu.reset();
    next_stop(&mut emu);
    let after = emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0];
    assert_eq!(after, count.wrapping_add(64), "after the reset, the loop counted 64 more");
}

/// A session of `emu`.
fn session(emu: Emulator) -> Session {
    let mut s = Session::new(Config::default(), None);
    s.machine = Some(emu);
    s
}

/// Run until the SA-1 is at the instruction of its loop that comes once every 64 counts `n`
/// times, from where the last run stopped: how many runs met it within an instruction of the
/// S-CPU, which then needed it to run on.
fn run_sa1_until_through(s: &mut Session, n: usize) -> usize {
    let (mut ran_on, mut last) = (0, None);
    for _ in 0..n {
        let out = s.run_until(Until::Pc(Processor::Sa1, 0x00_C008), 10).unwrap();
        let RunOutcome::Sa1Reached { ran_on: on } = out else { panic!("not reached: {out:?}") };
        assert!(s.paused && s.last_stop.is_none());
        let emu = s.machine().unwrap();
        let at = sa1_at(emu);
        let count = emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0];
        assert_eq!(sa1_at(emu), at, "reading its memory leaves it where it stopped");
        if on {
            ran_on += 1;
            assert_ne!(at.0, 0x00_C008, "it ran on");
        } else {
            assert_eq!((at.0, count % 64), (0x00_C008, 0));
        }
        // Running on, it has counted one more at most.
        let met = count & !63;
        if let Some(last) = last {
            assert_eq!(met, u8::wrapping_add(last, 64), "the next count after a stop at the last");
        }
        last = Some(met);
        assert!(emu.debugger.list().is_empty() && emu.snes.bus.sa1_watch.is_none());
    }
    ran_on
}

/// Run until the SA-1's next instruction is at an address, it stops there as at a breakpoint
/// and stays while its memory is read; the next run goes on to the next time it gets there.
/// Met within an instruction of the S-CPU, as between its two reads of I-RAM, it ran on. The
/// game runs as without it. A cartridge without an SA-1 has none to run to.
#[test]
fn running_until_the_sa1_is_at_an_address() {
    let mut s = session(sa1_emulator());
    s.run_frame().unwrap();
    assert_eq!(run_sa1_until_through(&mut s, 100), 0);
    s.run_frame().unwrap();
    let mut plain = sa1_emulator();
    let emu = s.machine().unwrap();
    while plain.snes.bus.frame < emu.snes.bus.frame {
        plain.run_frame();
    }
    assert_runs_as(emu, &mut plain);

    let mut s = session(sa1_emulator());
    s.run_frame().unwrap();
    read_iram_twice(s.machine().unwrap());
    let ran_on = run_sa1_until_through(&mut s, 100);
    assert!((1..50).contains(&ran_on), "{ran_on} of 100 met within an instruction of the S-CPU");

    let err = session(emulator()).run_until(Until::Pc(Processor::Sa1, 0x00_C008), 1).unwrap_err();
    assert!(err.to_string().contains("the cartridge has no SA-1"), "{err}");
}

/// The SA-1's registers change where it is: caught up with the S-CPU, or where a breakpoint
/// stopped it. Moved back to the start of its loop from the breakpoint, it stops there again
/// at the loop's next 64 counts; with only another register changed, it goes on from it. A
/// cartridge without an SA-1 has none to change.
#[test]
fn setting_the_sa1_s_registers() {
    let mut emu = sa1_emulator();
    emu.run_frame();
    // Behind the S-CPU, past the periodic catching up that may have ended the frame.
    while sa1_at(&emu).1 >= emu.snes.bus.clock {
        emu.step(1);
    }
    emu.set_sa1_registers(|c| c.x = 0x1234).unwrap();
    let sa1 = emu.snes.bus.sa1.as_deref().unwrap();
    assert!(sa1.r.clock >= emu.snes.bus.clock, "caught up first");
    assert_eq!(sa1.cpu.x, 0x34, "emulation mode: 8-bit index registers");

    let count = |emu: &mut Emulator| emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap()[0];
    emu.add_breakpoint(Processor::Sa1, BreakKind::Exec, 0x00_C008, 0x00_C008, None).unwrap();
    next_stop(&mut emu);
    let (at, first) = (sa1_at(&emu), count(&mut emu));
    emu.set_sa1_registers(|c| c.pc = 0xC000).unwrap();
    assert_eq!(sa1_at(&emu), (0x00_C000, at.1), "where it stopped");
    next_stop(&mut emu);
    assert_eq!((sa1_at(&emu).0, count(&mut emu)), (0x00_C008, first.wrapping_add(64)));
    emu.set_sa1_registers(|c| c.a = 0x1234).unwrap();
    next_stop(&mut emu);
    assert_eq!(count(&mut emu), first.wrapping_add(128), "it went on from the breakpoint");

    assert_eq!(emulator().set_sa1_registers(|_| ()).unwrap_err().to_string(), "the cartridge has no SA-1");
}
