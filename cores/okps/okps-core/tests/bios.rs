//! What the replacement BIOS answers and leaves behind, against what a console's own did when it was asked the
//! same.

use std::sync::Arc;

use ok_disc::Disc;
use ok_disc::testing::iso;
use okps_core::cdrom::DATA_MODE;
use okps_core::exe::HEADER;
use okps_core::system::{PlayStation, Setup};

const START: u32 = 0x8001_0000;

/// A disc's program that waits at [`START`].
fn waiting_program() -> Vec<u8> {
    let mut file = vec![0; HEADER + 0x800];
    file[..8].copy_from_slice(b"PS-X EXE");
    for (at, v) in [(0x10, START), (0x18, START), (0x1C, 0x800)] {
        file[at..at + 4].copy_from_slice(&u32::to_le_bytes(v));
    }
    // It branches to itself.
    file[HEADER..HEADER + 4].copy_from_slice(&0x1000_FFFFu32.to_le_bytes());
    file
}

/// A console that has just started the program of a disc with these files.
fn started(files: &[(&str, &[u8])]) -> PlayStation {
    let disc = Arc::new(Disc::from_bytes(iso(files), DATA_MODE).unwrap());
    let mut console = PlayStation::new(Setup { discs: vec![disc], ..Setup::default() }).unwrap();
    console.step();
    assert_eq!(console.cpu.pc, START);
    console
}

/// Games count on some of this without setting it: the library that most use for the drive waits for an interrupt
/// for seconds, and then starts over, if the drive has none on.
#[test]
fn programs_find_the_devices_as_the_original_leaves_them() {
    let console = started(&[("SYSTEM.CNF", b"BOOT = cdrom:\\MAIN.EXE;1\r\n"), ("MAIN.EXE", &waiting_program())]);
    let registers = [0x1F80_1018, 0x1F80_1020, 0x1F80_1070, 0x1F80_10F0, 0x1F80_10F4].map(|a| console.bus.peek_word(a));
    assert_eq!(registers, [0x2_0943, 0x132C, 1, 0x9099, 0x8C_0000]);
    assert_eq!(console.cpu.cop0.sr, 0x4000_0000, "interrupts are for the program to let through");
    let drive = console.bus.cdrom.view();
    assert_eq!((drive.status, drive.mode, drive.interrupt_enable), (2, 0x80, 0x1F));
    let gpu = &console.bus.gpu;
    assert_eq!(gpu.display_area(), (0, 2, 640, 478));
    assert_eq!(gpu.drawing_area(), ((0, 2, 639, 479), (0, 2)));
    assert!(gpu.video.interlaced);
}

#[test]
fn a_disc_says_what_its_program_starts_with() {
    let mut program = waiting_program();
    // The stack that its own file names is not used.
    program[0x30..0x34].copy_from_slice(&0x801F_8000u32.to_le_bytes());
    // The stack, the argument, and the control blocks of threads and events.
    let start = |text: &str| {
        let console = started(&[("SYSTEM.CNF", text.as_bytes()), ("MAIN.EXE", &program)]);
        let argument = (0x180..0x200).map(|at| console.bus.peek(at).unwrap()).take_while(|&c| c != 0).map(char::from);
        let [threads, events] = [0x114, 0x124].map(|at| console.bus.ram_word(at));
        assert_eq!(console.cpu.r[30], console.cpu.r[29]);
        (console.cpu.r[29], argument.collect::<String>(), threads / 0xC0, events / 0x1C)
    };
    assert_eq!(
        start("BOOT = cdrom:\\MAIN.EXE;1\r\nTCB = 4\r\nEVENT = 10\r\nSTACK = 801FFFF0\r\n"),
        (0x801F_FFF0, String::new(), 4, 0x10)
    );
    assert_eq!(
        start("BOOT=cdrom:MAIN.EXE;1 a b  \r\nTCB=5\r\nEVENT=18\r\nSTACK=801fff00\r\n"),
        (0x801F_FF00, "a b  \r".into(), 5, 0x18)
    );
    // Without a stack that it can read, the original gives the program its own.
    assert_eq!(
        start("BOOT = cdrom:\\MAIN.EXE;1\tq\nTCB = 7\nEVENT = 40\nSTACK = 0x801FFFF0\n"),
        (0x801F_FDD8, "q".into(), 7, 0x40)
    );
    let console = started(&[("PSX.EXE", &program)]);
    assert_eq!(console.cpu.r[29], 0x801F_FF00);
}
