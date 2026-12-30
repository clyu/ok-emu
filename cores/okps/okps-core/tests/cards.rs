//! What the replacement BIOS does with memory cards, against what a console's own did when a program
//! made the same calls.

use std::sync::Arc;

use okps_core::asm::{Asm, reg::*};
use okps_core::exe::{Exe, Header};
use okps_core::memcard::MemoryCard;
use okps_core::system::{PlayStation, Setup};

const START: u32 = 0x8001_0000;
/// Three words for each [`Did`]: which it is, its number, and the lines since its step began.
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

const SOFTWARE: u32 = 0xF400_0001;
const HARDWARE: u32 = 0xF000_0011;
/// The classes and specs of events about cards: done, no card, a new card.
const EVENTS: [(u32, u32); 6] =
    [(SOFTWARE, 4), (SOFTWARE, 0x100), (SOFTWARE, 0x2000), (HARDWARE, 4), (HARDWARE, 0x100), (HARDWARE, 0x2000)];
/// The places of some of them.
const DONE: usize = 0;
const MISSING: usize = 1;
const NEW: usize = 2;
const HARDWARE_DONE: usize = 3;
const HARDWARE_MISSING: usize = 4;

/// Stands among arguments for the file that was opened last.
const FILE: u32 = 0xFFFF_0000;
/// The names of files, for arguments.
const NAMES: [&str; 3] = ["bu00:TEST", "bu00:*", "bu00:"];
const TEST: u32 = START + 0xF000;
const ALL: u32 = TEST + 32;
const CARD: u32 = TEST + 64;

const OPEN: u32 = 0x32;
const READ: u32 = 0x34;
const WRITE: u32 = 0x35;
const FIRST_FILE: u32 = 0x42;
const FORMAT: u32 = 0x41;
const ERASE: u32 = 0x45;
const READ_FRAME: u32 = 0x4F;
const CARD_WAIT: u32 = 0x5D;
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
        a.lw(S2, 0, S1);
        match step {
            Step::Call(table, n, arguments) => {
                call(&mut a, *table, *n, arguments);
                if *n == OPEN {
                    a.mov(S7, V0);
                }
                a.li(T0, 1).mov(S4, V0).jal("log").nop();
            }
            Step::Events(fields) => {
                let [again, test, none] = ["again", "test", "none"].map(|label| format!("{label} {i}"));
                a.label(&again).li(S4, 0).label(&test).sll(T0, S4, 2).addu(T0, T0, S3).lw(A0, 0, T0);
                call(&mut a, 0xB0, 0x0B, &[]);
                a.beq(V0, ZERO, &none).li(T0, 2).jal("log").nop();
                a.label(&none).addiu(S4, S4, 1).slti(T0, S4, EVENTS.len() as i32).bne(T0, ZERO, &test).nop();
                a.lw(T0, 0, S1).li(T1, fields * FIELD).subu(T0, T0, S2).andi(T0, T0, 0xFFFF);
                a.sltu(T0, T0, T1).bne(T0, ZERO, &again).nop();
            }
        }
    }
    a.li(T0, 3).sw(T0, 0, S0).label("end").b("end").nop();
    a.label("log").lw(T1, 0, S1).sw(T0, 0, S0).subu(T1, T1, S2).andi(T1, T1, 0xFFFF).sw(S4, 4, S0).sw(T1, 8, S0);
    a.jr(RA).addiu(S0, S0, 12).pad_to(TEST);
    for name in NAMES {
        let mut bytes = name.as_bytes().to_vec();
        bytes.resize(32, 0);
        bytes.as_chunks().0.iter().for_each(|&w| _ = a.word(u32::from_le_bytes(w)));
    }
    let code: Vec<u8> = a.finish().0.into_iter().flat_map(u32::to_le_bytes).collect();
    Exe { header: Header { pc: START, address: START, size: code.len() as u32, ..Header::default() }, code }
}

/// What came of `steps`, with a formatted card in the first slot that was plugged in just now, and when, in
/// fields since the step began.
fn run(steps: &[Step]) -> Vec<(Did, f64)> {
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
            let at = LOG + 12 * log.len() as u32;
            let [kind, v, lines] = [0, 4, 8].map(|field| console.bus.ram_word(at + field));
            let did = match kind {
                0 => break,
                1 => Return(v),
                2 => Event(v as usize),
                _ => return log,
            };
            log.push((did, f64::from(lines) / f64::from(FIELD)));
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
    let returned: Vec<_> = run(&steps).into_iter().map(|(did, _)| did).filter(|did| matches!(did, Return(_))).collect();
    assert_eq!(returned, [2, 3, 0x100, 4, 0, 0, 5, 0x80].map(Return));
}

#[test]
fn a_card_is_new_until_its_files_are_made_ready() {
    let steps = [
        a(CARD_INFO, &[0]),
        Step::Events(4),
        a(CARD_LOAD, &[0]),
        Step::Events(4),
        a(START_FILES, &[]),
        a(CARD_INFO, &[0]),
        Step::Events(4),
        a(CARD_LOAD, &[0]),
        Step::Events(80),
    ];
    let is_software = |did: &Did| matches!(did, Event(n) if EVENTS[*n].0 == SOFTWARE);
    let events: Vec<_> = run(&steps).into_iter().map(|(did, _)| did).filter(is_software).collect();
    assert_eq!(events, [NEW, NEW, DONE, DONE].map(Event));
}

/// Programs count on what goes on in the background while the kernel is busy with a card: Tobal 2 fades a
/// picture out meanwhile, on top of what comes next if it comes too early.
#[test]
fn functions_take_the_time_of_the_original() {
    let ready = vec![a(START_FILES, &[])];
    let with_file = [&ready[..], &[b(OPEN, &[TEST, 0x1_0200])]].concat();
    let opened = |mode: u32| [&with_file[..], &[b(OPEN, &[TEST, mode])]].concat();
    /// What came of it with the original, how often, and when it last did.
    type Came = (Did, usize, f64);
    // The event of the second slot's card, which _bu_init asks last, is still there when a program looks for events right
    // after it.
    const OF_BEFORE: Came = (Event(HARDWARE_MISSING), 1, 0.0);
    // What is done before, and what is measured.
    let cases: [(&[Step], Vec<Step>, &[Came]); 17] = [
        (&[], vec![a(START_FILES, &[])], &[(Return(0), 1, 75.0)]),
        (
            &ready,
            vec![a(CARD_INFO, &[0]), Step::Events(6)],
            &[(Return(1), 1, 0.0), OF_BEFORE, (Event(DONE), 1, 0.9), (Event(HARDWARE_DONE), 1, 0.9)],
        ),
        (
            &ready,
            vec![a(CARD_INFO, &[0x10]), Step::Events(6)],
            &[(Return(1), 1, 0.0), (Event(MISSING), 1, 2.9), (Event(HARDWARE_MISSING), 2, 2.9)],
        ),
        (
            &ready,
            vec![a(CARD_LOAD, &[0]), Step::Events(90)],
            &[(Return(1), 1, 0.0), OF_BEFORE, (Event(DONE), 1, 71.4), (Event(HARDWARE_DONE), 36, 71.4)],
        ),
        // It is refused while the card works, and what waits for that lasts as long.
        (&ready, vec![a(CARD_LOAD, &[0]), a(CARD_INFO, &[0])], &[(Return(1), 1, 0.0), (Return(0), 1, 0.0)]),
        (&ready, vec![a(CARD_LOAD, &[0]), b(CARD_WAIT, &[0])], &[(Return(1), 2, 71.4)]),
        (
            &ready,
            vec![b(READ_FRAME, &[0, 1, BUFFER]), Step::Events(6)],
            &[(Return(1), 1, 0.0), OF_BEFORE, (Event(HARDWARE_DONE), 1, 1.4)],
        ),
        (
            &ready,
            vec![b(READ_FRAME, &[0x10, 1, BUFFER]), Step::Events(6)],
            &[(Return(1), 1, 0.0), (Event(HARDWARE_MISSING), 2, 2.9)],
        ),
        (&ready, vec![b(OPEN, &[TEST, 0x1_0200])], &[(Return(2), 1, 6.9)]),
        (&ready, vec![b(OPEN, &[TEST, 0x3_0200])], &[(Return(2), 1, 10.9)]),
        (&ready, vec![b(FORMAT, &[CARD])], &[(Return(1), 1, 71.3)]),
        (&with_file, vec![b(OPEN, &[TEST, 1])], &[(Return(3), 1, 2.5)]),
        (&with_file, vec![b(FIRST_FILE, &[ALL, BUFFER])], &[(Return(BUFFER), 1, 2.5)]),
        (&with_file, vec![b(ERASE, &[TEST])], &[(Return(1), 1, 8.0)]),
        (&opened(1), vec![b(READ, &[FILE, BUFFER, 0x2000])], &[(Return(0x2000), 1, 128.0)]),
        (&opened(2), vec![b(WRITE, &[FILE, START, 0x200])], &[(Return(0x200), 1, 9.5)]),
        (
            &opened(0x8002),
            vec![b(WRITE, &[FILE, START, 0x200]), Step::Events(20)],
            // That of the last frame of open is there, too.
            &[(Return(0), 1, 0.0), (Event(DONE), 1, 10.0), (Event(HARDWARE_DONE), 6, 10.0)],
        ),
    ];
    for (before, steps, expected) in cases {
        let came = run(&[before, &steps].concat()).split_off(before.len());
        for &(did, times, last) in expected {
            let of_it: Vec<f64> = came.iter().filter(|(d, _)| *d == did).map(|&(_, at)| at).collect();
            assert_eq!(of_it.len(), times, "{did:X?} of {steps:X?}: {came:X?}");
            // The slots take turns, and where in that the function was called is chance.
            assert!((of_it[times - 1] - last).abs() < 2.0, "{did:X?} of {steps:X?} not at {last}: {came:X?}");
        }
        assert_eq!(came.len(), expected.iter().map(|e| e.1).sum::<usize>(), "of {steps:X?} came also: {came:X?}");
    }
}
