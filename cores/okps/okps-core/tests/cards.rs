//! What the replacement BIOS does with memory cards, against what a console's own did when a program
//! made the same calls.

use std::sync::Arc;

use okps_core::asm::{Asm, reg::*};
use okps_core::exe::{Exe, Header};
use okps_core::memcard::MemoryCard;
use okps_core::system::{PlayStation, Setup};

const START: u32 = 0x8001_0000;
const LOG: u32 = 0x8002_0000;
const BUFFER: u32 = 0x8003_0000;
/// Counts lines.
const TIMER: u32 = 0x1F80_1110;
/// Lines of a field.
const FIELD: u32 = 263;

/// What a program does.
#[derive(Debug, Clone)]
enum Step {
    /// Calls a function of the table at an address, with these arguments, and logs what it returns.
    Call(u32, u32, Vec<u32>),
    /// Lets so many fields go by.
    Wait(u32),
}

/// Stands among arguments for the file that was opened last.
const FILE: u32 = 0xFFFF_0000;
/// The names of files, for arguments.
const NAMES: [&str; 1] = ["bu00:TEST"];
const TEST: u32 = START + 0xF000;

const OPEN: u32 = 0x32;
const READ: u32 = 0x34;
const WRITE: u32 = 0x35;

fn b(n: u32, arguments: &[u32]) -> Step {
    Step::Call(0xB0, n, arguments.to_vec())
}

fn call(a: &mut Asm, table: u32, n: u32, arguments: &[u32]) {
    for (register, &v) in (A0..).zip(arguments) {
        if v == FILE {
            a.mov(register, S7)
        } else {
            a.li(register, v)
        };
    }
    a.li(T2, table).jalr(RA, T2).li(T1, n);
}

/// A program that does `steps`, with cards ready to be used.
fn program(steps: &[Step]) -> Exe {
    let mut a = Asm::new(START);
    a.addiu(SP, SP, -0x20).li(S0, LOG).li(S1, TIMER).li(T0, 0x100).sw(T0, 4, S1);
    // InitCARD2, StartCARD2, and interrupts are let through.
    call(&mut a, 0xB0, 0x4A, &[1]);
    call(&mut a, 0xB0, 0x4B, &[]);
    a.li(A0, 2).syscall();
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Call(table, n, arguments) => {
                call(&mut a, *table, *n, arguments);
                if *n == OPEN {
                    a.mov(S7, V0);
                }
                a.sw(V0, 0, S0).addiu(S0, S0, 4);
            }
            Step::Wait(fields) => {
                let again = format!("wait {i}");
                a.lw(S2, 0, S1).label(&again).lw(T0, 0, S1).li(T1, fields * FIELD).subu(T0, T0, S2);
                a.andi(T0, T0, 0xFFFF).sltu(T0, T0, T1).bne(T0, ZERO, &again).nop();
            }
        }
    }
    a.label("end").b("end").nop().pad_to(TEST);
    for name in NAMES {
        let mut bytes = name.as_bytes().to_vec();
        bytes.resize(32, 0);
        bytes.as_chunks().0.iter().for_each(|&w| _ = a.word(u32::from_le_bytes(w)));
    }
    let code: Vec<u8> = a.finish().0.into_iter().flat_map(u32::to_le_bytes).collect();
    Exe { header: Header { pc: START, address: START, size: code.len() as u32, ..Header::default() }, code }
}

/// What the calls of `steps` returned after `frames` frames, with a formatted card in the first slot.
fn returned(steps: &[Step], frames: u32) -> Vec<u32> {
    let mut console = PlayStation::new(Setup {
        program: Some(Arc::new(program(steps))),
        cards: [Some(MemoryCard::formatted()), None],
        ..Setup::default()
    })
    .unwrap();
    (0..frames).for_each(|_| console.run_frame());
    let calls = steps.iter().filter(|step| matches!(step, Step::Call(..))).count() as u32;
    assert_eq!(console.cpu.r[S0 as usize], LOG + 4 * calls, "the program is not done");
    (0..calls).map(|n| console.bus.ram_word(LOG + 4 * n)).collect()
}

/// Whoever reads or writes in the background asks for events; it is no error, and nothing is done yet.
#[test]
fn transfers_in_the_background_return_0() {
    let wait = Step::Wait(12);
    let steps = [
        b(OPEN, &[TEST, 0x1_0200]),
        b(OPEN, &[TEST, 2]),
        b(WRITE, &[FILE, START, 0x100]),
        b(OPEN, &[TEST, 0x8002]),
        b(WRITE, &[FILE, START, 0x100]),
        wait.clone(),
        b(READ, &[FILE, BUFFER, 0x80]),
        wait,
        b(OPEN, &[TEST, 1]),
        b(READ, &[FILE, BUFFER, 0x80]),
    ];
    assert_eq!(returned(&steps, 60), [2, 3, 0x100, 4, 0, 0, 5, 0x80]);
}
