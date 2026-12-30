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
