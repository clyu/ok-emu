//! What the replacement BIOS answers and leaves behind, against what a console's own did when it was asked the
//! same.

use std::sync::Arc;

use ok_disc::Disc;
use ok_disc::testing::iso;
use okps_core::cdrom::DATA_MODE;
use okps_core::exe::HEADER;
use okps_core::memcard::MemoryCard;
use okps_core::pad::{Pad, PadKind};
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

/// A console that has just started the program of a disc with these files. Its first slot has an empty card.
fn started(files: &[(&str, &[u8])]) -> PlayStation {
    let disc = Arc::new(Disc::from_bytes(iso(files), DATA_MODE).unwrap());
    let cards = [Some(MemoryCard::formatted()), None];
    let mut console = PlayStation::new(Setup { discs: vec![disc], cards, ..Setup::default() }).unwrap();
    console.step();
    assert_eq!(console.cpu.pc, START);
    console
}

fn started_alone() -> PlayStation {
    started(&[("SYSTEM.CNF", b"BOOT = cdrom:\\MAIN.EXE;1\r\n"), ("MAIN.EXE", &waiting_program())])
}

const A: u32 = 0xA0;
const B: u32 = 0xB0;

/// Calls function `n` of a table from the waiting program: what it returns, and the cycles that it takes.
fn call(console: &mut PlayStation, table: u32, n: u32, arguments: &[u32]) -> (u32, u64) {
    const STACK: u32 = 0x801F_F000;
    for (i, &v) in arguments.iter().enumerate() {
        match i {
            0..4 => console.cpu.r[4 + i] = v,
            _ => console.bus.set_ram_word(STACK + 4 * i as u32, v),
        }
    }
    (console.cpu.r[9], console.cpu.r[29], console.cpu.r[31]) = (n, STACK, START);
    console.cpu.jump(table);
    let from = console.bus.clock;
    while console.cpu.pc != START {
        console.step();
        assert!(console.bus.clock - from < 100_000_000, "${table:X}({n:02X}) of {arguments:X?} does not return");
    }
    (console.cpu.register(2), console.bus.clock - from)
}

/// Games count on some of this without setting it: the library that most use for the drive waits for an interrupt
/// for seconds, and then starts over, if the drive has none on.
#[test]
fn programs_find_the_devices_as_the_original_leaves_them() {
    let console = started_alone();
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

#[test]
fn counters_go_by_their_events_classes_and_numbers() {
    let mut console = started_alone();
    let mut call = |n: u32, arguments: &[u32]| call(&mut console, B, n, arguments).0;
    for counter in [0xF200_0001, 1] {
        assert_eq!(call(0x02, &[counter, 0x1234, 0x1000]), 1);
        assert_eq!([call(0x04, &[counter]), call(0x06, &[counter]), call(0x05, &[counter])], [1; 3]);
        assert!(call(0x03, &[counter]) < 3, "it counts lines from 0 on");
    }
    // That of vertical blankings only has its interrupt.
    assert_eq!([0x02, 0x03, 0x04, 0x06, 0x05].map(|n| call(n, &[0xF200_0003, 1, 0x1000])), [0, 0, 0, 0, 1]);
    call(0x04, &[0xF200_0001]);
    call(0x04, &[0xF200_0003]);
    let registers = [0x1F80_1118, 0x1F80_1114, 0x1F80_1074].map(|at| console.bus.peek_word(at));
    assert_eq!((registers[0], registers[1] & 0x3FF, registers[2]), (0x1234, 0x158, 0x21));
}

#[test]
fn numbers_and_strings_have_the_originals_quirks() {
    const TEXT: u32 = 0x8002_0000;
    const OTHER: u32 = 0x8002_0100;
    let mut console = started_alone();
    let mut ask = |n: u32, text: &str, other: &str, arguments: &[u32]| {
        for (at, s) in [(TEXT, text), (OTHER, other)] {
            s.bytes().chain([0]).zip(at..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        }
        let v = call(&mut console, A, n, arguments).0;
        let string = (v..).map(|at| console.bus.peek(at).unwrap_or(0)).take_while(|&c| c != 0).map(char::from);
        (v, string.collect::<String>())
    };
    let random = [0; 4].map(|_| ask(0x2F, "", "", &[]).0);
    assert_eq!(random, [0, 0x53DC, 0x2704, 0x5665], "nothing has seeded them");

    // atoi and strtol.
    assert_eq!(["-17", "--17"].map(|s| ask(0x10, s, "", &[TEXT]).0), [-17i32 as u32, 17]);
    assert_eq!(ask(0x0D, "---0x1F.", "", &[TEXT, 0, 10]).0, -31i32 as u32);
    // Characters are signed: toupper and tolower.
    assert_eq!([0x25, 0x26].map(|n| ask(n, "", "", &[0x81]).0), [0xFFFF_FF81; 2]);
    // strstr.
    assert_eq!(ask(0x24, "abcabd", "abd", &[TEXT, OTHER]).1, "abd");
    assert_eq!(["", "c", "d"].map(|part| ask(0x24, "abc", part, &[TEXT, OTHER]).0), [0, TEXT, 0]);
    // strtok.
    let mut tokens = |text: &str, list: &str| {
        let next = |i| ask(0x23, text, list, &[if i == 0 { TEXT } else { 0 }, OTHER]);
        (0..).map(next).take_while(|t| t.0 != 0).map(|t| t.1).collect::<Vec<_>>()
    };
    assert_eq!(tokens("ab  cd,ef", " ,"), ["ab", "", "cd", "ef"]);
    assert_eq!(tokens("ab  cd  ef", " "), ["ab", "d", "f"]);
}

#[test]
fn printf_returns_what_its_conversions_made() {
    const TEXT: u32 = 0x8002_0000;
    let mut console = started_alone();
    let mut print = |text: &str, v: u32| {
        text.bytes().chain([0]).zip(TEXT..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        console.bus.tty.clear();
        let returned = call(&mut console, A, 0x3F, &[TEXT, v]).0;
        (String::from_utf8(console.bus.tty.clone()).unwrap(), returned)
    };
    for (text, v, printed, returned) in [
        ("value %d\n", 1234, "value 1234\n", 4),
        ("%05.12d|", -32767i32 as u32, "-00000032767|", 12),
        ("%.0x|%%", 0, "|%", 1),
        ("%#o %u", 0, "0 0", 2),
        ("%08s", 0, "00(null)", 8),
        ("%5.2-7d|", 74565, "74565  |", 7),
    ] {
        assert_eq!(print(text, v), (printed.to_owned(), returned), "{text:?}");
    }
}

/// Programs that write behind a block, or read what is there, find what the original has there.
#[test]
fn heaps_put_blocks_where_the_original_does() {
    const HEAP: u32 = 0x8004_0000;
    let mut console = started_alone();
    // Calls each function, and tells what it returned and what the heap is then.
    let mut heap = |calls: &[(u32, u32, u32, u32)]| {
        call(&mut console, A, 0x39, &[HEAP, 0x400]);
        for &(n, a0, a1, returned) in calls {
            let v = call(&mut console, A, n, &[a0, a1]).0;
            if n != 0x34 {
                assert_eq!(v, returned, "A({n:X}) of {a0:X} and {a1:X}");
            }
        }
        let mut blocks = Vec::new();
        let mut at = HEAP;
        loop {
            blocks.push(console.bus.ram_word(at));
            match blocks.last() {
                Some(0xFFFF_FFFE) => return blocks,
                Some(head) => at += 4 + (head & !3),
                None => {}
            }
        }
    };
    let [block, second, third] = [HEAP + 4, HEAP + 0x18, HEAP + 0x2C];
    let three = [(0x33, 0x10, 0, block), (0x33, 0xD, 0, second), (0x33, 0x10, 0, third)];
    let and_then = |more: &[_]| [&three, more].concat();
    // One is looked for from that allocated last on.
    let calls = [
        (0x34, block, 0, 0),
        (0x33, 4, 0, block),
        (0x33, 0x11, 0, HEAP + 0x40),
        (0x33, 0x3C0, 0, u32::MAX),
        (0x33, 4, 0, HEAP + 0xC),
    ];
    assert_eq!(heap(&and_then(&calls)), [4, 4, 1, 0x10, 0x10, 0x14, 0xFFFF_FFFE]);
    // Free blocks are one only when that is needed.
    let calls = [(0x34, block, 0, 0), (0x34, second, 0, 0), (0x33, 0x3C0, 0, HEAP + 0x40), (0x33, 0x20, 0, block)];
    assert_eq!(heap(&and_then(&calls)), [0x20, 1, 0x10, 0x3C0, 0xFFFF_FFFE]);
    let calls = [(0x34, third, 0, 0), (0x33, 0x400, 0, 0), (0x33, 4, 0, third)];
    assert_eq!(heap(&and_then(&calls)), [0x10, 0x10, 4, 9, 0xFFFF_FFFE]);
    // All of the heap, and more.
    assert_eq!(heap(&[(0x33, 0x3FD, 0, 0), (0x33, 0x3FC, 0, block), (0x33, 0, 0, u32::MAX)]), [0x3FC, 0xFFFF_FFFE]);
    // realloc.
    let calls = [(0x38, second, 6, second), (0x38, block, 0x14, HEAP + 0x40), (0x38, HEAP + 0x40, 0x20, HEAP + 0x40)];
    assert_eq!(heap(&and_then(&calls)), [0x11, 8, 5, 0x10, 0x20, 0xFFFF_FFFE]);
    // The kernel's has the control blocks, and then what is asked for.
    assert_eq!(call(&mut console, B, 0x00, &[5]).0, 0xA000_E4F8);
    assert_eq!(call(&mut console, B, 0x00, &[0x2000]).0, u32::MAX);
    let tables = [0x100, 0x108, 0x110, 0x120].map(|at| console.bus.ram_word(at));
    assert_eq!(tables, [0xA000_E004, 0xA000_E1EC, 0xA000_E1F4, 0xA000_E028]);
}

/// Puts a string in memory: its address.
fn text(console: &mut PlayStation, s: &str) -> u32 {
    const TEXT: u32 = 0x8002_8000;
    s.bytes().chain([0]).zip(TEXT..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
    TEXT
}

fn string(console: &PlayStation, at: u32) -> String {
    (at..).map(|at| console.bus.peek(at).unwrap()).take_while(|&c| c != 0).map(char::from).collect()
}

/// A disc with files in the root and a directory, and its console.
fn started_with_files() -> PlayStation {
    let data: Vec<u8> = (0..5000u32).map(|i| (i / 7) as u8).collect();
    let cnf = ("SYSTEM.CNF", &b"BOOT = cdrom:\\MAIN.EXE;1\r\n"[..]);
    let mut other = waiting_program();
    other[..8].copy_from_slice(b"NOT A PS");
    let files =
        [cnf, ("MAIN.EXE", &waiting_program()), ("B.DAT", &data), ("DIR/C.DAT", &data[..3000]), ("DIR/D.EXE", &other)];
    let mut console = started(&files);
    // ExitCriticalSection, as the drive's functions wait for its interrupts.
    console.cpu.cop0.sr |= 0x401;
    console
}

#[test]
fn files_on_discs_are_found_by_the_paths_that_the_original_takes() {
    let mut console = started_with_files();
    let mut ask = |n: u32, path: &str, argument: u32| {
        console.bus.tty.clear();
        let path = text(&mut console, path);
        let v = call(&mut console, B, n, &[path, argument]).0;
        (v, call(&mut console, B, 0x54, &[]).0, String::from_utf8(console.bus.tty.clone()).unwrap())
    };
    assert_eq!(ask(0x54, "", 0).0, 9, "no file is open");
    let mut opens = |path: &str| {
        let (handle, error, _) = ask(0x32, path, 1);
        if handle == u32::MAX { Err(error) } else { Ok(ask(0x36, "", 0).0) }
    };
    for path in ["cdrom:\\B.DAT;1", "cdrom:B.DAT;1", "cdrom0:\\b.dat", "cdrom:\\\\B.DAT;1", "cdrom:DIR\\C.DAT;1"] {
        assert!(opens(path).is_ok(), "{path}");
    }
    for path in ["cdrom:/B.DAT;1", "cdrom:\\B.DAT;2", "cdrom:\\DIR", "cdrom:DIR/C.DAT;1", "cdrom:C.DAT;1", "cdrom"] {
        assert_eq!(opens(path), Err(2), "{path}");
    }
    let mut from = |directory: &str, path: &str| {
        assert_eq!(ask(0x40, directory, 0).0, 0);
        ask(0x32, path, 1).0 != u32::MAX
    };
    assert!(from("cdrom:\\DIR", "cdrom:C.DAT;1"));
    // From the root on, and without a separator behind it.
    assert_eq!(["cdrom:DIR", "cdrom:\\DIR\\", "cdrom:"].map(|directory| from(directory, "cdrom:C.DAT;1")), [false; 3]);

    let known = "Known devices are:\n\ttty:\tCONSOLE\n\tcdrom:\tCD-ROM\n\tbu:\tMEMORY CARD\n";
    let message = |name: &str| format!("{name} is not known device\n{known}");
    assert_eq!(ask(0x32, "sim:\\B.DAT", 1), (u32::MAX, 0x13, message("sim")));
    assert_eq!(ask(0x40, "DIR", 1), (0, 0x13, message("DIR")));
    // Devices that change no files say that they did.
    assert_eq!(ask(0x45, "cdrom:\\B.DAT;1", 0), (1, 0x13, String::new()));
    assert_eq!(["tty:", "cdrom:", "bu00:"].map(|device| ask(0x59, device, 0).0), [1, 1, 0]);
}

#[test]
fn files_on_discs_are_read_and_listed_as_the_original_does() {
    const TO: u32 = 0x8003_0000;
    let mut console = started_with_files();
    let path = text(&mut console, "cdrom:\\B.DAT;1");
    let file = call(&mut console, B, 0x32, &[path, 1]).0;
    let mut ask = |n: u32, arguments: [u32; 2]| call(&mut console, B, n, &[file, arguments[0], arguments[1]]).0;
    // Whole sectors, and what there is of them; a position from the end on is the one that it has.
    assert_eq!(ask(0x34, [TO, 0x100]), u32::MAX);
    assert_eq!([ask(0x33, [0x800, 0]), ask(0x33, [0, 2]), ask(0x33, [0x800, 1])], [0x800, 0x800, 0x1000]);
    assert_eq!([ask(0x34, [TO, 0x1000]), ask(0x33, [0, 1])], [0x388, 0x1388]);
    assert_eq!(ask(0x34, [TO, 0x800]), u32::MAX);

    let mut list = |path: &str| {
        let path = text(&mut console, path);
        let mut found = Vec::new();
        let mut n = 0x42;
        let mut arguments = [path, TO];
        while call(&mut console, B, n, &arguments).0 == TO {
            found.push((string(&console, TO), console.bus.ram_word(TO + 0x18)));
            (n, arguments) = (0x43, [TO, 0]);
        }
        found
    };
    let entry = |name: &str, size: u32| (name.to_owned(), size);
    let all = [("\u{1}", 0x800), ("SYSTEM.CNF;1", 26), ("MAIN.EXE;1", 0x1000), ("B.DAT;1", 5000), ("DIR", 0x800)];
    assert_eq!(list("cdrom:\\*"), all.map(|(name, size)| entry(name, size)));
    assert_eq!(list("cdrom:\\DIR\\?.DAT;1"), [entry("C.DAT;1", 3000)]);
    assert!(list("cdrom:\\NODIR\\*").is_empty());

    // LoadTest and Load do not look whether it is a program.
    for n in [0x41, 0x42] {
        let path = text(&mut console, "cdrom:\\DIR\\D.EXE;1");
        assert_eq!(call(&mut console, A, n, &[path, TO]).0, 1);
        assert_eq!(console.bus.ram_word(TO), START);
        let path = text(&mut console, "cdrom:\\SYSTEM.CNF;1");
        assert_eq!(call(&mut console, A, n, &[path, TO]).0, 0, "it has less than a sector");
    }
}

/// Programs set the drive up by way of the kernel, and give up if that fails; those that then read sectors themselves
/// ask where their files are.
#[test]
fn the_drive_starts_and_sectors_of_files_are_found() {
    let mut console = started_with_files();
    assert_eq!(call(&mut console, A, 0x71, &[]).0, 1);
    assert_eq!(call(&mut console, A, 0x54, &[]).0, 1);
    let place = |file: &str| console.discs().0[0].find_file(file).unwrap().0 - 150;
    let expected = [place("B.DAT"), place("DIR\\C.DAT")];
    let mut sector = |path: &str| {
        let path = text(&mut console, path);
        call(&mut console, A, 0xA4, &[path]).0
    };
    assert_eq!(["\\B.DAT;1", "\\DIR\\C.DAT;1"].map(&mut sector), expected);
    assert_eq!(["\\DIR\\NONE;1", "\\B.DAT", "cdrom:\\B.DAT;1"].map(sector), [0; 3]);
}

/// The original reads a directory only if it has another, and the place of all of them whenever a program changes the
/// current one or searches; each part that it reads takes the drive more than ten sectors' time.
#[test]
fn discs_take_as_long_as_with_the_original() {
    const TO: u32 = 0x8005_0000;
    let mut console = started_with_files();
    let mut check = |table: u32, n: u32, path: &str, arguments: &[u32], cycles: u64| {
        let path = (!path.is_empty()).then(|| text(&mut console, path));
        let arguments: Vec<u32> = path.into_iter().chain(arguments.iter().copied()).collect();
        let (v, took) = call(&mut console, table, n, &arguments);
        assert!(took.abs_diff(cycles) < 3000 + cycles / 30, "{n:X} of {arguments:X?} took {took} for {cycles}");
        v
    };
    let file = check(B, 0x32, "cdrom:\\B.DAT;1", &[1], 71_000);
    check(B, 0x34, "", &[file, TO, 0x800], 2_487_000);
    check(B, 0x34, "", &[file, TO, 0x1000], 2_713_000);
    check(B, 0x32, "cdrom:\\DIR\\C.DAT;1", &[1], 2_533_000);
    check(B, 0x32, "cdrom:\\DIR\\NONE;1", &[1], 71_000);
    check(B, 0x32, "cdrom:\\B.DAT;1", &[1], 2_533_000);
    check(B, 0x42, "cdrom:\\*", &[TO], 7_576_000);
    check(B, 0x43, "", &[TO], 66_000);
    check(B, 0x32, "cdrom:\\B.DAT;1", &[1], 71_000);
    check(B, 0x40, "cdrom:\\DIR", &[], 5_135_000);
    check(B, 0x32, "cdrom:C.DAT;1", &[1], 2_531_000);
    check(A, 0x41, "cdrom:\\MAIN.EXE;1", &[TO], 5_150_000);
    check(A, 0x42, "cdrom:\\MAIN.EXE;1", &[TO], 5_070_000);
    check(A, 0x71, "", &[], 24_100_000);
    let main = console.discs().0[0].find_file("MAIN.EXE").unwrap().0;
    let file = console.discs().0[0].find_file("B.DAT").unwrap().0;
    assert_eq!(started_with_files().bus.cdrom.view().sector, main + 1, "the program was read last");
    call(&mut console, A, 0xA5, &[2, file - 150, TO]);
    assert_eq!(console.bus.cdrom.view().sector, file + 1);
}

#[test]
fn files_on_cards_answer_as_with_the_original() {
    const TO: u32 = 0x8003_0000;
    let mut console = started_with_files();
    // Without InitCARD, no card is asked: _card_info and _card_read.
    assert_eq!([0x4D, 0x4F].map(|n| call(&mut console, B, n, &[0, 0, TO]).0), [0, 0]);
    let device = text(&mut console, "bu00:");
    let error = |console: &mut PlayStation| call(console, B, 0x54, &[]).0;
    for (table, n, answer) in [(B, 0x32, u32::MAX), (B, 0x42, 0), (B, 0x41, 0), (A, 0x70, 0)] {
        let (v, cycles) = call(&mut console, table, n, &[device, TO]);
        assert_eq!((v, error(&mut console)), (answer, 0x10), "{n:X}");
        assert!(cycles < 400_000, "{n:X} took {cycles}");
    }
    let card = console.bus.controllers.cards[0].as_ref().unwrap();
    assert!(card.data == MemoryCard::formatted(), "nothing formats it");
    // InitCARD, StartCARD and _bu_init.
    for (table, n) in [(B, 0x4A), (B, 0x4B), (A, 0x70)] {
        call(&mut console, table, n, &[1]);
    }
    let mut open = |path: &str, mode: u32| {
        let path = text(&mut console, path);
        let handle = call(&mut console, B, 0x32, &[path, mode]).0;
        if handle == u32::MAX { Err(call(&mut console, B, 0x54, &[]).0) } else { Ok(handle) }
    };
    // A file of no blocks is made, but is empty, and one of more blocks than there are is not.
    let empty = open("bu00:EMPTY", 0x200).unwrap();
    assert_eq!(open("bu00:LARGE", 0xF_0200), Err(0x1C));
    let file = open("bu00:ONE", 0x1_0200).unwrap();
    assert_eq!(open("bu00:ONE", 0x1_0200), Err(0x11));
    assert_eq!(call(&mut console, B, 0x34, &[empty, TO, 0x80]).0, u32::MAX);
    // Renaming looks for the new name first, and bringing back for the name.
    let mut rename = |old: &str, new: &str| {
        let at = 0x8002_9000;
        new.bytes().chain([0]).zip(at..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        let old = text(&mut console, old);
        let v = call(&mut console, B, 0x44, &[old, at]).0;
        (v, call(&mut console, B, 0x54, &[]).0)
    };
    assert_eq!(rename("bu00:NONE", "bu00:ONE"), (0, 0x11));
    assert_eq!(rename("bu00:NONE", "bu00:OTHER"), (0, 0x02));
    assert_eq!(rename("bu00:ONE", "bu10:ONE"), (0, 0x10));
    assert_eq!(rename("bu00:ONE", "cdrom:ONE"), (0, 0x12));
    assert_eq!(rename("bu00:EMPTY", "bu00:TWO"), (1, 0x12));
    let undelete = text(&mut console, "bu00:ONE");
    assert_eq!(call(&mut console, B, 0x46, &[undelete]).0, 0);
    assert_eq!(call(&mut console, B, 0x54, &[]).0, 0x11);
    // What is no whole frame is left out, and 0 returned; what is behind the end counts.
    let mut on_file = |n: u32, a1: u32, a2: u32| call(&mut console, B, n, &[file, a1, a2]).0;
    assert_eq!([on_file(0x35, TO, 0x81), on_file(0x33, 0, 1), on_file(0x35, TO, 0x7F)], [0, 0x80, 0]);
    assert_eq!([on_file(0x33, 0, 2), on_file(0x33, 0x1F80, 0)], [0x80, 0x1F80]);
    assert_eq!([on_file(0x34, TO, 0x100), on_file(0x33, 0, 1)], [0x100, 0x2080]);
    assert_eq!(on_file(0x34, TO, 0x80), u32::MAX);
    // Formatting a card that is not there says that it did, and neither that nor a search there leaves an error.
    let absent = text(&mut console, "bu10:");
    assert_eq!([0x41, 0x42].map(|n| call(&mut console, B, n, &[absent, TO]).0), [1, 0]);
    assert_eq!(call(&mut console, B, 0x54, &[]).0, 0x16);
}

/// What functions for files answer and the error that they leave when the card is at work, is gone, is another one, or
/// has nothing on it: some leave that of before.
#[test]
fn files_on_cards_fail_as_with_the_original() {
    const TO: u32 = 0x8003_0000;
    const NONE: u32 = u32::MAX;
    let mut console = started_alone();
    let [file, all, nowhere] = [("bu00:FILE", 0x8002_9000), ("bu00:*", 0x8002_9100), ("none:", 0x8002_9200)].map(|p| {
        p.0.bytes().chain([0]).zip(p.1..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        p.1
    });
    for (table, n) in [(B, 0x4A), (B, 0x4B), (A, 0x70)] {
        call(&mut console, table, n, &[0]);
    }
    assert_eq!(call(&mut console, B, 0x32, &[file, 0x1_0200]).0, 2);
    let check = |console: &mut PlayStation, what: &str, calls: &[(u32, [u32; 3], (u32, u32))]| {
        for &(n, arguments, expected) in calls {
            // That there is no such device is the error of before.
            call(console, B, 0x32, &[nowhere, 1]);
            let v = call(console, B, n, &arguments).0;
            assert_eq!((v, call(console, B, 0x54, &[]).0), expected, "{n:X} of a card that is {what}");
        }
    };
    let (read, write) = ([2, TO, 0x80], [2, TO, 0x80]);
    assert_eq!(call(&mut console, A, 0xAC, &[0]).0, 1);
    let at_work = [
        (0x42, [all, TO, 0], (0, 0x13)),
        (0x34, read, (NONE, 0x10)),
        (0x45, [file, 0, 0], (0, 0x10)),
        (0x41, [all, 0, 0], (0, 0x10)),
        (0x32, [file, 1, 0], (NONE, 0x10)),
    ];
    check(&mut console, "at work", &at_work);
    // The work's frames that are left.
    for left in [18, 0] {
        step_until(&mut console, |console| console.bus.ram_word(0x75A0) <= left && console.cpu.pc == START);
    }
    console.bus.controllers.cards[0] = None;
    let gone = [
        (0x34, read, (-2i32 as u32, 0)),
        (0x35, write, (-2i32 as u32, 0)),
        (0x42, [all, TO, 0], (0, 0x13)),
        (0x45, [file, 0, 0], (0, 0x10)),
        (0x41, [all, 0, 0], (1, 0x13)),
    ];
    check(&mut console, "gone", &gone);
    console.bus.controllers.cards[0] = Some(MemoryCard::new(MemoryCard::formatted()));
    let another =
        [(0x34, read, (-3i32 as u32, 0)), (0x35, write, (-3i32 as u32, 0)), (0x32, [file, 1, 0], (NONE, 0x02))];
    check(&mut console, "another", &another);
    console.bus.controllers.cards[0] = Some(MemoryCard::new(vec![0; 0x2_0000].into_boxed_slice().try_into().unwrap()));
    check(&mut console, "empty", &[(0x34, read, (-3i32 as u32, 0)), (0x45, [file, 0, 0], (0, 0x10))]);
}

/// The slots have their turns at every other vertical blanking, the second one first after InitCARD, whatever was
/// before.
#[test]
fn slots_have_their_turns_from_init_card_on() {
    for blankings in 0..3 {
        let mut console = started_alone();
        let next_blanking = |console: &mut PlayStation| {
            console.cpu.cop0.sr |= 0x401;
            console.bus.irq.mask |= 1;
            let fields = console.bus.gpu.frames;
            step_until(console, |console| console.bus.gpu.frames != fields);
            let from = console.bus.clock;
            step_until(console, |console| console.bus.clock > from + 40_000 && console.cpu.pc == START);
            // _card_status.
            call(console, B, 0x5C, &[0]).0
        };
        call(&mut console, B, 0x4A, &[0]);
        call(&mut console, B, 0x4B, &[]);
        (0..blankings).for_each(|_| _ = next_blanking(&mut console));
        call(&mut console, B, 0x4A, &[0]);
        assert_eq!(call(&mut console, A, 0xAB, &[0]).0, 1);
        assert_eq!([(); 2].map(|()| next_blanking(&mut console)), [8, 1], "after {blankings}");
    }
}

#[test]
fn the_kernel_is_configured_as_the_original() {
    let mut console = started_alone();
    // ChangeClearPad tells what was set before, and StartPAD sets it.
    assert_eq!([0, 1, 0].map(|v| call(&mut console, B, 0x5B, &[v]).0), [0, 0, 1]);
    call(&mut console, B, 0x13, &[]);
    assert_eq!(call(&mut console, B, 0x5B, &[0]).0, 1);
    // StartPAD, StopPAD, StartCARD and StopCARD let interrupts through, and InitCARD does not.
    for (n, sr) in [(0x13, 0x401), (0x14, 0x401), (0x4A, 0), (0x4B, 0x401), (0x4C, 0x401)] {
        console.cpu.cop0.sr &= !0x401;
        call(&mut console, B, n, &[0]);
        assert_eq!(console.cpu.cop0.sr & 0x401, sr, "{n:X}");
    }
    // SetConf, which leaves no interrupt on.
    assert_ne!(console.bus.irq.mask, 0);
    assert_eq!(call(&mut console, A, 0x9C, &[0x20, 6, 0x801F_FF00]).0, 1);
    assert_eq!((console.bus.irq.mask, console.bus.ram_word(0x124), console.bus.ram_word(0x114)), (0, 0x380, 0x480));
    // SetMem.
    assert_eq!([8, 4].map(|megabytes| call(&mut console, A, 0x9F, &[megabytes]).0), [1, 0]);
    assert_eq!((console.bus.ram_word(0x60), console.bus.peek_word(0x1F80_1060)), (8, 0xB88));
    let printed = "KERNEL SETUP!\n\nConfiguration : EvCB\t0x20\t\tTCB\t0x06\nChange effective memory : 8 MBytes\n\
                   Effective memory must be 2/8 MBytes\n";
    assert_eq!(String::from_utf8_lossy(&console.bus.tty), printed);
}

/// How long functions take that games call often or with much to do, in the settings of memory that a program finds.
/// Those in ROM always take the same on the original, and the others depend on what the cache has.
#[test]
fn functions_take_as_long_as_the_original_s() {
    const TO: u32 = 0x8003_0000;
    let mut console = started_alone();
    let mut texts = 0x8002_8000..;
    let [word, number, format, empty] = ["abcdefgh", "12345678", "%d", ""].map(|s| {
        let at = texts.nth(15).unwrap();
        s.bytes().chain([0]).zip(at..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        at
    });
    let mut check = |table: u32, n: u32, arguments: &[u32], cycles: u64| {
        // The first call has the cache take the way to the function.
        call(&mut console, table, n, arguments);
        let took = call(&mut console, table, n, arguments).1;
        assert!(took.abs_diff(cycles) <= 12, "${table:X}({n:02X}) of {arguments:X?} took {took} for {cycles}");
    };
    check(A, 0x10, &[number], 9026);
    check(A, 0x13, &[TO], 576);
    check(A, 0x15, &[TO, empty], 558);
    check(A, 0x17, &[word, word], 2257);
    check(A, 0x19, &[TO, word], 1766);
    check(A, 0x1B, &[word], 1322);
    check(A, 0x21, &[word, word], 9159);
    check(A, 0x28, &[TO, 0x40], 8742);
    check(A, 0x2A, &[TO, word, 8], 1816);
    check(A, 0x2A, &[TO, word, 0], 232);
    check(A, 0x2B, &[TO, 5, 0x10], 2406);
    check(A, 0x2C, &[TO, word, 8], 2002);
    check(A, 0x2F, &[], 391);
    check(A, 0x39, &[0x8010_0000, 0x4_0000], 481);
    check(A, 0x3F, &[word], 12_128);
    check(A, 0x3F, &[format, 1234], 11_273);
    check(B, 0x3F, &[word], 4486);
    check(B, 0x0B, &[0xF100_0000], 45);
    for blocks in 0..4 {
        let cycles = if blocks == 0 { 3682 } else { 4608 + 609 * blocks };
        let took = call(&mut console, A, 0x33, &[64]).1;
        assert!(took.abs_diff(cycles) <= 12, "malloc after {blocks} blocks took {took}");
    }
}

/// Steps until `done`, which has to be within a second.
fn step_until(console: &mut PlayStation, done: impl Fn(&PlayStation) -> bool) {
    let from = console.bus.clock;
    while !done(console) {
        console.step();
        assert!(console.bus.clock - from < 33_868_800, "at {:08X}", console.cpu.pc);
    }
}

/// An interrupt comes in the middle of a function that takes long, not after it, and the function's time goes on
/// after the interrupt's; but the original has some functions run without any.
#[test]
fn interrupts_come_while_functions_run() {
    // The first instruction of the handler comes with the interrupt.
    let is_interrupted = |console: &PlayStation| console.cpu.pc & 0x1FFF_FFFF == 0x84;
    let mut console = started_alone();
    console.cpu.cop0.sr |= 0x401;
    (console.bus.irq.mask, console.bus.irq.status) = (1, 0);
    let next_blanking = |console: &mut PlayStation| {
        step_until(console, |console| console.cpu.pc == START);
        step_until(console, is_interrupted);
        console.bus.clock
    };
    let [_, second, third] = [(); 3].map(|()| next_blanking(&mut console));
    // A field has a line more than the next.
    const LINES: u64 = 3000;
    let mut at = third + (third - second);
    for (n, arguments, may_come) in [(0x2B, &[0x8003_0000, 1, 0x1000][..], true), (0x44, &[], false)] {
        let alone = call(&mut started_alone(), A, n, arguments).1;
        step_until(&mut console, |console| console.bus.clock >= at - 2 * LINES && console.cpu.pc == START);
        console.cpu.r[4..4 + arguments.len()].copy_from_slice(arguments);
        (console.cpu.r[9], console.cpu.r[31]) = (n, START);
        console.cpu.jump(A);
        let from = console.bus.clock;
        step_until(&mut console, is_interrupted);
        let came = console.bus.clock - from;
        let expected = if may_come { LINES..3 * LINES } else { alone - 100..alone + 100 };
        assert!(expected.contains(&came), "it came after {came} of {alone} cycles");
        step_until(&mut console, |console| console.cpu.pc == START);
        let took = console.bus.clock - from;
        assert!((alone + 300..alone + 2000).contains(&took), "{took} cycles for {alone} and the interrupt");
        at += third - second;
    }
}

/// How long the kernel takes for a vertical blanking, which is most of what it does while a game runs: programs have
/// that much less of each frame.
#[test]
fn interrupts_take_as_long_as_the_original_s() {
    const BUFFERS: [u32; 4] = [0x8003_0000, 0x22, 0x8003_0040, 0x22];
    let nobody: fn(&mut PlayStation) = |_| {};
    let pads: fn(&mut PlayStation) = |console| {
        call(console, B, 0x12, &BUFFERS);
        call(console, B, 0x13, &[]);
    };
    let cards: fn(&mut PlayStation) = |console| {
        call(console, B, 0x4A, &[0]);
        call(console, B, 0x4B, &[]);
    };
    let kinds = [PadKind::None, PadKind::Digital];
    for (start, pad, cycles) in
        [(nobody, kinds[0], 877), (pads, kinds[0], 13_074), (pads, kinds[1], 16_563), (cards, kinds[0], 3101)]
    {
        let mut console = started_alone();
        console.bus.controllers.pads = [Pad::new(pad), Pad::new(PadKind::None)];
        start(&mut console);
        console.cpu.cop0.sr |= 0x401;
        (console.bus.irq.mask, console.bus.irq.status) = (1, 0);
        // The first has the cache take the handler.
        let took = [(); 2].map(|()| {
            step_until(&mut console, |console| console.cpu.pc & 0x1FFF_FFFF == 0x84);
            let from = console.bus.clock;
            step_until(&mut console, |console| console.cpu.pc >= START && console.cpu.pc < 0x8002_0000);
            console.bus.clock - from
        });
        assert!(took[1].abs_diff(cycles) < 80, "{pad:?} took {took:?} for {cycles}");
    }
}

/// Classes of the events that tell of a card, from the interface's handler and from the functions for files.
const CARD: u32 = 0xF000_0011;
const CARD_FILES: u32 = 0xF400_0001;

/// The waiting program with its cards made ready, events for what becomes of them, and interrupts let through.
fn started_with_cards(cards: [Option<Box<[u8; 0x2_0000]>>; 2]) -> PlayStation {
    let mut console = started_alone();
    console.bus.controllers.cards = cards.map(|data| data.map(MemoryCard::new));
    // InitCARD, StartCARD and _bu_init, for which the cards are only new the first time.
    for (table, n) in [(B, 0x4A), (B, 0x4B), (A, 0x70)] {
        call(&mut console, table, n, &[0]);
    }
    for class in [CARD, CARD_FILES] {
        for spec in [4, 0x100, 0x2000, 0x8000] {
            let event = call(&mut console, B, 0x08, &[class, spec, 0x2000]).0;
            call(&mut console, B, 0x0C, &[event]);
        }
    }
    console.cpu.cop0.sr |= 0x401;
    (console.bus.irq.mask, console.bus.irq.status) = (0x81, 0);
    console
}

/// The events that came since this was asked last, by class and spec.
fn events(console: &mut PlayStation) -> Vec<(u32, u32)> {
    let (first, size) = (console.bus.ram_word(0x120), console.bus.ram_word(0x124));
    let mut events = vec![];
    for event in (first..first + size).step_by(0x1C) {
        if console.bus.ram_word(event + 4) == 0x4000 {
            console.bus.set_ram_word(event + 4, 0x2000);
            events.push((console.bus.ram_word(event), console.bus.ram_word(event + 8)));
        }
    }
    events
}

/// Has all events have come, as if the program had not looked at them yet.
fn set_all_events(console: &mut PlayStation) {
    let (first, size) = (console.bus.ram_word(0x120), console.bus.ram_word(0x124));
    for event in (first..first + size).step_by(0x1C) {
        if console.bus.ram_word(event + 4) == 0x2000 {
            console.bus.set_ram_word(event + 4, 0x4000);
        }
    }
}

/// A field in which a card was at work: how many bytes it acknowledged, and when the program went on after the last,
/// from the vertical blanking on.
type Field = (u32, u64);

/// Has the program wait until neither card has done anything for three fields, or run what it does until it comes back
/// there: the fields in which one did, when the program came back in the last, and the events that came.
fn watch_cards(console: &mut PlayStation, until_return: bool) -> (Vec<Field>, u64, Vec<(u32, u32)>) {
    let mut fields: Vec<Field> = vec![];
    let mut came = vec![];
    let (mut blanking, mut idle) = (console.bus.clock, 0);
    loop {
        console.step();
        let clock = console.bus.clock;
        if console.cpu.pc & 0x1FFF_FFFF == 0x84 {
            // The next vertical blanking takes back those of the interface.
            came.extend(events(console));
            let is_blanking = console.bus.irq.status & 1 != 0;
            if is_blanking {
                (blanking, idle) = (clock, idle + 1);
            } else if idle != 0 {
                (_, idle) = (fields.push((0, 0)), 0);
            }
            let sr = console.cpu.cop0.sr;
            step_until(console, |console| console.cpu.cop0.sr & 1 != 0 && console.cpu.cop0.sr != sr);
            if !is_blanking && let Some(field) = fields.last_mut() {
                *field = (field.0 + 1, console.bus.clock - blanking);
            }
        }
        if if until_return { console.cpu.pc == START } else { idle == 3 } {
            came.extend(events(console));
            return (fields, console.bus.clock - blanking, came);
        }
    }
}

fn check_fields(what: &str, fields: &[Field], expected: &[Field]) {
    let is_near = |(field, expected): (&Field, &Field)| field.0 == expected.0 && field.1.abs_diff(expected.1) < 400;
    assert!(
        fields.len() == expected.len() && fields.iter().zip(expected).all(is_near),
        "{what}: {fields:?} for {expected:?}"
    );
}

/// A game sees a card's frame come byte by byte, loses the time of the interrupts for it, and has its event half a
/// field after the vertical blanking that starts it.
#[test]
fn cards_work_in_the_background_as_with_the_original() {
    const DATA: u32 = 0x8003_0000;
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    let path = text(&mut console, "bu00:FILE");
    assert_eq!(call(&mut console, B, 0x32, &[path, 0x1_0200]).0, 2);
    assert_eq!(call(&mut console, B, 0x32, &[path, 0x8003]).0, 3);
    (0..0x100).for_each(|i| console.bus.set_ram_byte(DATA + i, i as u8 ^ 0x35));
    events(&mut console);
    // The first frame, those of the blocks, and those of others in place of which there are more.
    let ends = [(1, 348_423), (14, 298_997), (1, 325_821), (19, 293_410), (1, 294_124)];
    let load: Vec<Field> = ends.into_iter().flat_map(|(n, end)| vec![(139, end); n]).collect();
    let mut check = |what: &str, table: u32, n: u32, arguments: &[u32], answer: u32, expected: &[Field]| {
        assert_eq!(call(&mut console, table, n, arguments).0, answer, "{what}");
        let (fields, _, came) = watch_cards(&mut console, false);
        check_fields(what, &fields, expected);
        assert_eq!(console.bus.irq.mask, 0x81);
        // _card_status.
        assert_eq!(call(&mut console, B, 0x5C, &[0]).0, 1, "{what}");
        came
    };
    // One of each frame, and one of the whole.
    let both = |frames: usize| [vec![(CARD, 4); frames], vec![(CARD_FILES, 4)]].concat();
    assert_eq!(check("_card_info", A, 0xAB, &[0], 1, &[(3, 14_297)]), both(1));
    assert_eq!(check("_card_write", B, 0x4E, &[0, 0x50, DATA], 1, &[(137, 234_928)]), [(CARD, 4)]);
    assert_eq!(check("_card_read", B, 0x4F, &[0, 0x50, DATA + 0x80], 1, &[(139, 271_614)]), [(CARD, 4)]);
    assert_eq!(check("_card_clear", A, 0xAF, &[0], 1, &[(137, 236_551)]), both(1));
    assert_eq!(check("_card_load", A, 0xAC, &[0], 1, &load), both(36));
    let written = [(137, 242_840), (137, 236_987), (3, 15_328)];
    assert_eq!(check("write", B, 0x35, &[3, DATA, 0x100], 0, &written), both(3));
    assert_eq!(check("lseek", B, 0x33, &[3, 0, 0], 0, &[]), []);
    let read = [(139, 279_386), (139, 274_248)];
    assert_eq!(check("read", B, 0x34, &[3, DATA + 0x100, 0x100], 0, &read), both(2));
    // Both frames went there and back.
    let bytes = |at: u32| (at..at + 0x80).map(|at| console.bus.peek(at).unwrap()).collect::<Vec<_>>();
    assert!(bytes(DATA) == bytes(DATA + 0x80) && bytes(DATA) == bytes(DATA + 0x100));
    assert!(bytes(DATA + 0x80) == bytes(DATA + 0x180) && bytes(DATA)[..3] == [0x35, 0x34, 0x37]);
}

/// Where a program looks that does not wait for the event: at the memory that it has read, the file's position, which
/// the last frame leaves alone, and the card's status.
#[test]
fn files_of_cards_go_on_while_the_program_runs() {
    const DATA: u32 = 0x8003_0000;
    let mut card = MemoryCard::formatted();
    // A file with the first block, whose data says where it is.
    card[0x80..0x8A].copy_from_slice(&[0x51, 0, 0, 0, 0, 0x20, 0, 0, 0xFF, 0xFF]);
    card[0x8A..0x8E].copy_from_slice(b"FILE");
    card[0xFF] = card[0x80..0xFF].iter().fold(0, |sum, b| sum ^ b);
    card[0x2000..0x4000].iter_mut().enumerate().for_each(|(i, b)| *b = 1 + (i / 0x80) as u8);
    let mut console = started_with_cards([Some(card), None]);
    let path = text(&mut console, "bu00:FILE");
    let file = call(&mut console, B, 0x32, &[path, 0x8001]).0;
    assert_eq!(call(&mut console, B, 0x34, &[file, DATA, 0x180]).0, 0);
    // The card is at work, which lets it do nothing else: another read, and _card_info.
    assert_eq!(call(&mut console, B, 0x34, &[file, DATA, 0x80]).0, u32::MAX);
    assert_eq!(call(&mut console, A, 0xAB, &[0]).0, 0);
    let status = |console: &mut PlayStation| call(console, B, 0x5C, &[0]).0;
    let position = |console: &mut PlayStation| call(console, B, 0x33, &[file, 0, 1]).0;
    let there = |console: &PlayStation| (DATA..DATA + 0x200).take_while(|&at| console.bus.peek(at) != Some(0)).count();
    for frame in 0..3 {
        step_until(&mut console, |console| there(console) == 0x80 * frame + 0x40 && console.cpu.pc == START);
        assert_eq!(status(&mut console), 2);
        assert_eq!(position(&mut console), 0x80 * frame as u32);
    }
    watch_cards(&mut console, false);
    assert_eq!((status(&mut console), position(&mut console), there(&console)), (1, 0x100, 0x180));
    assert_eq!(console.bus.peek(DATA + 0x100), Some(3));
    // Behind the end of the file, it reads a frame that the card has for others that do not work.
    call(&mut console, B, 0x33, &[file, 0x1F80, 0]);
    call(&mut console, B, 0x34, &[file, DATA, 0x100]);
    watch_cards(&mut console, false);
    let ends = [0, 0x80].map(|at| console.bus.peek_word(DATA + at));
    assert_eq!((position(&mut console), ends), (0x2000, [0x4040_4040, 0]));
}

/// A card that does not answer, one that was not written since it was plugged in, one that was never formatted, and a
/// frame that cards do not have.
#[test]
fn cards_fail_as_with_the_original() {
    const DATA: u32 = 0x8003_0000;
    let mut plugged = MemoryCard::new(MemoryCard::formatted());
    assert!(plugged.is_new());
    let mut check =
        |port: u32, table: u32, n: u32, rest: [u32; 2], fields: &[Field], answers: [u32; 2], status: u32| {
            let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
            if status == 1 {
                console.bus.controllers.cards[0] = Some(std::mem::replace(
                    &mut plugged,
                    MemoryCard::new(vec![0; 0x2_0000].into_boxed_slice().try_into().unwrap()),
                ));
            }
            assert_eq!(call(&mut console, table, n, &[port, rest[0], rest[1]]).0, 1);
            let (came_in, _, came) = watch_cards(&mut console, false);
            check_fields("failing", &came_in, fields);
            let expected = [(CARD, answers[0]), (CARD_FILES, answers[1])];
            let expected: Vec<_> = expected.into_iter().filter(|event| event.1 != 0).collect();
            assert_eq!(came, expected);
            assert_eq!(call(&mut console, B, 0x5C, &[port >> 4]).0, status);
        };
    check(0x10, A, 0xAB, [0, 0], &[], [0x100, 0x100], 0x11);
    check(0x10, B, 0x4F, [1, DATA], &[], [0x100, 0], 0x11);
    check(0, B, 0x4F, [0x400, DATA], &[(9, 56_904)], [0x8000, 0], 0x21);
    check(0, A, 0xAB, [0, 0], &[(2, 11_714)], [0x2000, 0x2000], 1);
    // The next is new, too, and has nothing on it.
    check(0, A, 0xAC, [0, 0], &[(2, 11_883)], [0x2000, 0x2000], 1);
}

/// Functions that wait have the card do as many frames as the original's, and go on where those have.
#[test]
fn functions_wait_for_cards_as_the_original_s() {
    const DATA: u32 = 0x8003_0000;
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    let [file, other] = ["bu00:FILE", "bu00:OTHER"].map(|name| {
        let at = if name == "bu00:FILE" { 0x8002_9000 } else { 0x8002_9100 };
        name.bytes().chain([0]).zip(at..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        at
    });
    let mut check = |what: &str, table: u32, n: u32, arguments: &[u32], answer: u32, frames: usize, end: u64| {
        (console.cpu.r[9], console.cpu.r[31]) = (n, START);
        console.cpu.r[4..4 + arguments.len()].copy_from_slice(arguments);
        console.cpu.jump(table);
        let (fields, ended, _) = watch_cards(&mut console, true);
        assert_eq!((console.cpu.r[2], fields.len()), (answer, frames), "{what}");
        assert!(ended.abs_diff(end) < 2000, "{what} ended at {ended} for {end}");
    };
    check("open for a new file", B, 0x32, &[file, 0x1_0200], 2, 4, 19_408);
    check("write", B, 0x35, &[2, DATA, 0x100], 0x100, 3, 19_709);
    check("lseek", B, 0x33, &[2, 0, 0], 0, 0, 0);
    check("read", B, 0x34, &[2, DATA, 0x100], 0x100, 2, 286_689);
    check("open", B, 0x32, &[file, 1], 3, 1, 291_456);
    check("open for none", B, 0x32, &[other, 1], u32::MAX, 1, 296_854);
    check("firstfile", B, 0x42, &[file, DATA], DATA, 1, 300_305);
    check("erase", B, 0x45, &[file], 1, 4, 18_893);
    check("undelete", B, 0x46, &[file], 1, 4, 19_491);
    check("rename", B, 0x44, &[file, other], 1, 4, 19_733);
    check("format", B, 0x41, &[file], 1, 36, 248_988);
    check("_bu_init", A, 0x70, &[], 0, 37, 81_744);
}

/// States of before cards were asked through the interface have work under way of which only the time passes.
#[test]
fn cards_end_what_older_states_have_them_do() {
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    // The frames that are left, the hardware's spec, the software's and the file.
    [2, 4, 0x2000, 0].into_iter().zip((0x75A0..).step_by(4)).for_each(|(v, at)| console.bus.set_ram_word(at, v));
    // They have nothing where the rest is now.
    (0x78F0..0x7900).step_by(4).for_each(|at| console.bus.set_ram_word(at, 0));
    assert_eq!(call(&mut console, A, 0xAB, &[0]).0, 0);
    assert_eq!(watch_cards(&mut console, false).0, []);
    console.bus.set_ram_word(0x75A0, 1);
    step_until(&mut console, |console| console.bus.ram_word(0x75A0) == 0 && console.cpu.pc == START);
    assert_eq!(events(&mut console), [(CARD, 4), (CARD_FILES, 0x2000)]);
    assert_eq!(call(&mut console, A, 0xAB, &[0]).0, 1);
}

/// A program that asks for a file does not see what came of the card before: each function for files of cards forgets
/// the events of those, and one that waits for the card also those of the interface.
#[test]
fn functions_for_files_of_cards_forget_events() {
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    let path = text(&mut console, "bu00:FILE");
    assert_eq!(call(&mut console, B, 0x32, &[path, 0x1_8200]).0, 2);
    let of = |class: u32| [4, 0x100, 0x2000, 0x8000].map(|spec| (class, spec));
    let (all, interface) = ([of(CARD), of(CARD_FILES)].concat(), of(CARD).to_vec());
    let functions = [
        (A, 0xAB, vec![0], all.clone()),
        (B, 0x33, vec![2, 0, 0], all),
        (B, 0x34, vec![2, START, 0], interface.clone()),
        (B, 0x43, vec![0x8003_0000], interface.clone()),
        (B, 0x36, vec![2], interface.clone()),
        (B, 0x32, vec![path, 0x8001], interface),
        // What comes of the card while these wait stays, and the last ends with the slot that has none.
        (B, 0x32, vec![path, 1], vec![(CARD, 4)]),
        (A, 0x70, vec![0], vec![(CARD, 0x100)]),
    ];
    for (table, n, arguments, left) in functions {
        watch_cards(&mut console, false);
        step_until(&mut console, |console| console.cpu.pc == START);
        set_all_events(&mut console);
        call(&mut console, table, n, &arguments);
        assert_eq!(events(&mut console), left, "${table:X}({n:02X})");
    }
}

/// How long functions take that only start what a card does, by the files that there are.
#[test]
fn functions_for_cards_take_as_long_as_the_original_s() {
    const TO: u32 = 0x8003_0000;
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    let mut paths = (0x8002_9000..).step_by(0x100);
    let [first, second, none, all] = ["BISLPS-01397LUNAR000", "BISLPS-01397LUNAR001", "AAAA", "*"].map(|name| {
        let at = paths.next().unwrap();
        "bu00:".bytes().chain(name.bytes()).chain([0]).zip(at..).for_each(|(c, at)| console.bus.set_ram_byte(at, c));
        at
    });
    let mut check = |table: u32, n: u32, arguments: &[u32], answer: u32, cycles: u64| {
        // The card is done, and no vertical blanking comes in between.
        watch_cards(&mut console, false);
        step_until(&mut console, |console| console.cpu.pc == START);
        let (v, took) = call(&mut console, table, n, arguments);
        assert_eq!(v, answer, "${table:X}({n:02X}) of {arguments:X?}");
        let is_near = cycles == 0 || took.abs_diff(cycles) <= 100;
        assert!(is_near, "${table:X}({n:02X}) of {arguments:X?} took {took} for {cycles}");
    };
    check(A, 0xAB, &[0], 1, 955);
    check(A, 0xAC, &[0], 1, 1394);
    check(A, 0xAF, &[0], 1, 1459);
    check(B, 0x4E, &[0, 0x3F, TO], 1, 189);
    check(B, 0x4F, &[0, 0x3F, TO], 1, 159);
    check(B, 0x32, &[none, 0x8001], u32::MAX, 16_831);
    for (path, file) in [(first, 2), (second, 3)] {
        check(B, 0x32, &[path, 0x1_0200], file, 0);
        check(B, 0x36, &[file], file, 3680);
        check(B, 0x32, &[path, 0x8002], file, 0);
    }
    check(B, 0x36, &[3], 3, 3680);
    check(B, 0x32, &[second, 0x8003], 3, 30_122);
    check(B, 0x36, &[2], 2, 3680);
    check(B, 0x32, &[first, 0x8003], 2, 20_054);
    check(B, 0x32, &[none, 0x8001], u32::MAX, 23_897);
    check(B, 0x34, &[2, TO, 0x80], 0, 15_273);
    check(B, 0x35, &[2, TO, 0x80], 0, 15_409);
    check(B, 0x42, &[all, TO], TO, 0);
    check(B, 0x43, &[TO], TO, 19_155);
    check(B, 0x43, &[TO], 0, 12_096);
}

/// What a program does not look at in the field in which it comes, it does not see any more: the vertical blanking takes
/// back the interface's events, whether or not a card is at work, but only while cards are started.
#[test]
fn events_of_the_interface_last_for_a_field() {
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    let left_after = |console: &mut PlayStation, cycles: u64| {
        set_all_events(console);
        let to = console.bus.clock + cycles;
        step_until(console, |console| console.bus.clock > to && console.cpu.pc == START);
        events(console)
    };
    let of = |class: u32| [4, 0x100, 0x2000, 0x8000].map(|spec| (class, spec));
    assert_eq!(left_after(&mut console, 600_000), of(CARD_FILES));
    // StopCARD.
    call(&mut console, B, 0x4C, &[]);
    assert_eq!(left_after(&mut console, 600_000), [of(CARD), of(CARD_FILES)].concat());
}

/// An acknowledgement may come right before the handler looks for it, while it handles something else, and its line is
/// low for some cycles, in which the interface's interrupt cannot be ended. Two games had frames fail that way.
#[test]
fn cards_go_on_while_programs_call_the_system() {
    const DATA: u32 = 0x8003_0000;
    const LOOP: u32 = START + 0x100;
    let mut console = started_with_cards([Some(MemoryCard::formatted()), None]);
    // System calls that do nothing, each a different time after the last, so that a byte comes at all places of them.
    let code = [0x2529_0065, 0x3128_03FF, 0x1D00_FFFF, 0x2508_FFFF, 0x2404_0000, 0x0000_000C, 0x1000_FFF9, 0];
    code.into_iter().zip((LOOP..).step_by(4)).for_each(|(v, at)| console.bus.set_ram_word(at, v));
    for frame in 0..8 {
        assert_eq!(call(&mut console, B, 0x4F, &[0, frame, DATA]).0, 1);
        console.cpu.jump(LOOP);
        step_until(&mut console, |console| console.bus.ram_word(0x75A0) == 0);
        assert_eq!(events(&mut console), []);
        step_until(&mut console, |console| (LOOP..LOOP + 0x20).contains(&console.cpu.pc));
        assert_eq!(events(&mut console), [(CARD, 4)], "frame {frame}");
    }
}
