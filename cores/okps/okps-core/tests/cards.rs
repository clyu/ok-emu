//! What the replacement BIOS does with memory cards, against what a console's own did when a program
//! made the same calls.

use std::sync::Arc;

use okps_core::asm::{Asm, reg::*};
use okps_core::exe::{Exe, Header};
use okps_core::memcard::MemoryCard;
use okps_core::system::{PlayStation, Setup};

const START: u32 = 0x8001_0000;
/// Two words for each [`Did`]: which it is, and its number.
const LOG: u32 = 0x8002_0000;
const HANDLES: u32 = 0x8002_F000;
const BUFFER: u32 = 0x8003_0000;
/// Counts lines.
const TIMER: u32 = 0x1F80_1110;
/// Lines of a field.
const FIELD: u32 = 263;

/// What a program does.
#[derive(Debug, Clone)]
enum Step {
    /// Calls a function of the table at an address, with these arguments.
    Call(u32, u32, Vec<u32>),
    /// Takes the events that come within so many fields.
    Events(u32),
}

/// What came of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Did {
    Return(u32),
    /// The event with this place in [`EVENTS`].
    Event(usize),
}
use Did::{Event, Return};

/// The classes and specs of events about cards.
const EVENTS: [(u32, u32); 4] = [(0xF400_0001, 4), (0xF400_0001, 0x8000), (0xF400_0001, 0x100), (0xF400_0001, 0x2000)];
/// The places of some of them.
const DONE: usize = 0;
const NEW: usize = 3;

/// Stands among arguments for the file that was opened last.
const FILE: u32 = 0xFFFF_0000;
/// The names of files, for arguments.
const NAMES: [&str; 1] = ["bu00:TEST"];
const TEST: u32 = START + 0xF000;

const OPEN: u32 = 0x32;
const READ: u32 = 0x34;
const WRITE: u32 = 0x35;
const START_FILES: u32 = 0x70;
const CARD_INFO: u32 = 0xAB;
const CARD_LOAD: u32 = 0xAC;

fn a(n: u32, arguments: &[u32]) -> Step {
    Step::Call(0xA0, n, arguments.to_vec())
}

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
    a.addiu(SP, SP, -0x20).li(S0, LOG).li(S1, TIMER).li(T0, 0x100).sw(T0, 4, S1).li(S3, HANDLES);
    for (i, (class, spec)) in (0..).zip(EVENTS) {
        call(&mut a, 0xB0, 0x08, &[class, spec, 0x2000, 0]);
        a.sw(V0, 4 * i, S3).mov(A0, V0);
        call(&mut a, 0xB0, 0x0C, &[]);
    }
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
                a.li(T0, 1).sw(T0, 0, S0).sw(V0, 4, S0).addiu(S0, S0, 8);
            }
            Step::Events(fields) => {
                let [again, test, none] = ["again", "test", "none"].map(|label| format!("{label} {i}"));
                a.lw(S2, 0, S1).label(&again).li(S4, 0).label(&test).sll(T0, S4, 2).addu(T0, T0, S3).lw(A0, 0, T0);
                call(&mut a, 0xB0, 0x0B, &[]);
                a.beq(V0, ZERO, &none).li(T0, 2).sw(T0, 0, S0).sw(S4, 4, S0).addiu(S0, S0, 8);
                a.label(&none).addiu(S4, S4, 1).slti(T0, S4, EVENTS.len() as i32).bne(T0, ZERO, &test).nop();
                a.lw(T0, 0, S1).li(T1, fields * FIELD).subu(T0, T0, S2).andi(T0, T0, 0xFFFF);
                a.sltu(T0, T0, T1).bne(T0, ZERO, &again).nop();
            }
        }
    }
    a.li(T0, 3).sw(T0, 0, S0).label("end").b("end").nop().pad_to(TEST);
    for name in NAMES {
        let mut bytes = name.as_bytes().to_vec();
        bytes.resize(32, 0);
        bytes.as_chunks().0.iter().for_each(|&w| _ = a.word(u32::from_le_bytes(w)));
    }
    let code: Vec<u8> = a.finish().0.into_iter().flat_map(u32::to_le_bytes).collect();
    Exe { header: Header { pc: START, address: START, size: code.len() as u32, ..Header::default() }, code }
}

/// What came of `steps`, with a formatted card in the first slot that was plugged in just now.
fn run(steps: &[Step]) -> Vec<Did> {
    let mut console = PlayStation::new(Setup {
        program: Some(Arc::new(program(steps))),
        cards: [Some(MemoryCard::formatted()), None],
        ..Setup::default()
    })
    .unwrap();
    let mut log = Vec::new();
    for _ in 0..1000 {
        console.run_frame();
        loop {
            let at = LOG + 8 * log.len() as u32;
            let v = console.bus.ram_word(at + 4);
            log.push(match console.bus.ram_word(at) {
                0 => break,
                1 => Return(v),
                2 => Event(v as usize),
                _ => return log,
            });
        }
    }
    panic!("the program is not done after {log:X?}");
}

/// Whoever reads or writes in the background asks for events; it is no error, and nothing is done yet.
#[test]
fn transfers_in_the_background_return_0() {
    let wait = Step::Events(12);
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
    let returned: Vec<_> = run(&steps).into_iter().filter(|did| matches!(did, Return(_))).collect();
    assert_eq!(returned, [2, 3, 0x100, 4, 0, 0, 5, 0x80].map(Return));
}

#[test]
fn a_card_is_new_until_its_files_are_made_ready() {
    let wait = Step::Events(4);
    let steps = [
        a(CARD_INFO, &[0]),
        wait.clone(),
        a(CARD_LOAD, &[0]),
        wait.clone(),
        a(START_FILES, &[]),
        a(CARD_INFO, &[0]),
        wait.clone(),
        a(CARD_LOAD, &[0]),
        wait,
    ];
    let events: Vec<_> = run(&steps).into_iter().filter(|did| matches!(did, Event(_))).collect();
    assert_eq!(events, [NEW, NEW, DONE, DONE].map(Event));
}
