//! A replacement for the BIOS, for programs that run without a dump of the original.
//!
//! Its kernel has the original's tables of functions and control blocks where programs look for
//! them, code that handles exceptions as the original does ([`kernel`]), and functions that are an
//! instruction of its own each, which this module runs. Everything that it remembers is in RAM.
//!
//! It shows nothing: it starts the program in the file or on the disc at once. Programs that
//! draw with the characters of the ROM get those of a [`Font`], or else question marks. Files on discs
//! are read at once, without the drive's registers and interrupts being used, but a program learns of it when
//! the original would be done ([`files`]): some count on what goes on in the background meanwhile. The head of the
//! drive is where the original leaves it. Memory cards are read and written as by the original ([`cards`]).
//!
//! Functions do their work at once, and then have the time pass that the original's take ([`times`]).

mod calls;
mod cards;
mod files;
mod font;
pub mod kernel;
mod times;

use kernel::{TRAP as TRAP_OP, at, inner};
use ok_disc::{Disc, When};

pub use font::Font;
pub use kernel::TRAP;

use crate::bus::{Board, ROM_SIZE};
use crate::cdrom::{Cdrom, Region};
use crate::cpu::exec::{Bus, Size};
use crate::cpu::{Cpu, Exception};
use crate::exe::{ExeError, HEADER, Header};
use crate::sched::Line;

/// The replacement's variables, from [`at::VARIABLES`] on.
mod var {
    pub const RANDOM: u32 = 0x7460;
    /// The heaps of the program and the kernel: where they start and end.
    pub const HEAP: u32 = 0x7464;
    pub const HEAP_END: u32 = 0x7468;
    pub const KERNEL_HEAP: u32 = 0x746C;
    /// Whether the handler of each counter, the vertical blanking as the fourth, acknowledges its
    /// interrupt and ends the exception.
    pub const COUNTER_ACKS: u32 = 0x7470;
    pub const DEFAULT_ACKS: u32 = 0x7480;
    pub const PADS_ACK: u32 = 0x74AC;
    /// The registers that follow an exception's handlers, and where they are by default.
    pub const HOOK: u32 = 0x74B0;
    pub const DEFAULT_HOOK: u32 = 0x74B4;
    /// The buffers of InitPAD2 and their sizes.
    pub const PAD_BUFFERS: u32 = 0x74E8;
    pub const PADS_ENABLED: u32 = 0x74F8;
    /// The handler of controllers and cards is in its chain.
    pub const PADS_STARTED: u32 = 0x74FC;
    pub const PAD_BUTTONS: u32 = 0x7500;
    pub const PAD_OUTPUT: u32 = 0x7504;
    pub const CARD_STATUS: u32 = 0x7514;
    pub const CARD_PORT: u32 = 0x751C;
    /// Events that the next vertical blanking delivers: how many, and class and spec of each.
    pub const EVENTS: u32 = 0x7520;
    pub const MAX_EVENTS: u32 = 8;
    /// How many threads and events there are, and the stack.
    pub const CONFIGURATION: u32 = 0x7570;
    pub const ERROR: u32 = 0x7580;
    pub const NEW_CARD: u32 = 0x7584;
    /// The clock at which a function that takes its time is done.
    pub const BUSY: u32 = 0x7588;
    pub const TOKEN: u32 = 0x7590;
    pub const CD_SECTOR: u32 = 0x7594;
    pub const FIND_DELETED: u32 = 0x7598;
    /// What the card of each slot does in the background, the first four words of its `cards::Work`, and the slot that
    /// had its turn last.
    pub const CARD_WORK: u32 = 0x75A0;
    pub const CARD_TURN: u32 = 0x75C0;
    /// That InitCARD is still to come, before which no card is asked anything.
    pub const NO_CARDS: u32 = 0x75C4;
    /// Where the blocks of the heaps end, and the block allocated last.
    pub const HEAP_TOP: u32 = 0x75D0;
    pub const HEAP_LAST: u32 = 0x75D4;
    pub const KERNEL_HEAP_TOP: u32 = 0x75D8;
    pub const KERNEL_HEAP_LAST: u32 = 0x75DC;
    /// The first sector of the directory that the original would have in its memory, or 0: it reads one that
    /// it does not have, and has one at a time.
    pub const DIRECTORY_READ: u32 = 0x75E0;
    /// Of the frame that goes to or from a card: how many bytes were sent, 0 if there is none, the sum of its data, and
    /// whether the interface's interrupt was masked before.
    pub const CARD_STEP: u32 = 0x75E4;
    pub const CARD_SUM: u32 = 0x75E8;
    pub const CARD_MASKED: u32 = 0x75EC;
    /// How the last work of a card went, by the spec of its event.
    pub const CARD_RESULT: u32 = 0x75F0;
    /// Of the function that waits for works of a card: how many it has started, 0 for none, and for which card.
    pub const CARD_WAIT: u32 = 0x75F4;
    pub const CARD_WAIT_PORT: u32 = 0x75F8;
    /// That the interrupt that the handler of controllers and cards took was not the vertical blanking.
    pub const NO_BLANKING: u32 = 0x75FC;
    pub const TOKENS: u32 = 0x7600;
    /// The search for files: the device's port, the number of the next file, the pattern.
    pub const SEARCH_PORT: u32 = 0x7700;
    pub const SEARCH_NEXT: u32 = 0x7704;
    pub const SEARCH_PATTERN: u32 = 0x7710;
    pub const DIRECTORY: u32 = 0x7790;
    pub const HIDDEN_PADS: u32 = 0x7820;
    /// The elements of the exception chains.
    pub const ELEMENTS: u32 = 0x7880;
    /// The other four words for the card of each slot.
    pub const CARD_FRAMES: u32 = 0x78F0;
    /// Whether the card of the function that waits was new at its start, and the slot that _bu_init is at.
    pub const CARD_WAS_NEW: u32 = 0x7910;
    pub const CARD_SLOT: u32 = 0x7914;
    pub const NAMES: u32 = 0x7920;
    pub const DEVICES: u32 = 0x7980;
    pub const FILES: u32 = 0x8000;
}

/// Bytes of the control blocks.
const EVENT_SIZE: u32 = 0x1C;
const THREAD_SIZE: u32 = 0xC0;
const FILE_SIZE: u32 = 0x2C;
const DEVICE_SIZE: u32 = 0x50;

/// Where the registers are in a thread's control block.
mod tcb {
    pub const REGISTERS: u32 = 0x08;
    pub const EPC: u32 = 0x88;
    pub const HI: u32 = 0x8C;
    pub const LO: u32 = 0x90;
    pub const SR: u32 = 0x94;
    pub const CAUSE: u32 = 0x98;
}

/// The stack of a program that names none.
const STACK: u32 = 0x801F_FF00;
/// Where the stack of the original's kernel is when it starts a program.
const KERNEL_STACK: u32 = 0x801F_FDD8;
/// Cycles that a function takes of which nothing else is known.
const CALL: u64 = 40;

/// The replacement's ROM with the characters of `font`: it starts and does the rest at once.
pub fn rom(font: &Font) -> Box<[u8; ROM_SIZE]> {
    let mut rom = rom_without_characters();
    font.put(&mut rom);
    let (at, code) = times::REST_CODE;
    rom[at..at + 4].copy_from_slice(&code.to_le_bytes());
    rom
}

/// What names the replacement in save states. Characters are data at addresses that do not change, so
/// a state goes on with others than it was made with, or after none were there; and so it does without
/// the code that functions wait in, which none was in then.
pub fn sha1() -> [u8; 20] {
    sha1_smol::Sha1::from(&rom_without_characters()[..]).digest().bytes()
}

fn rom_without_characters() -> Box<[u8; ROM_SIZE]> {
    let mut rom: Box<[u8; ROM_SIZE]> = vec![0; ROM_SIZE].into_boxed_slice().try_into().expect("its size");
    let mut put = |at: usize, bytes: &[u8]| rom[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, &(TRAP_OP | inner::RESET).to_le_bytes());
    put(0x180, &(TRAP_OP | inner::ROM_EXCEPTION).to_le_bytes());
    put(VERSION as usize & 0x7_FFFF, b"OK-PS replacement kernel\0");
    put(0x7_FF32, b"OK-PS replacement BIOS\0");
    rom
}

/// The replacement reads the program of `disc` at once, in the frame in which the console is switched on, and
/// one from a CHD took the host longer than a frame then: it is loaded from now on. It stays until a function
/// reads a file, for when the console is reset.
pub fn expect_program(disc: &Disc) {
    if let Some(place) = disc.find_file(&Configuration::of(Some(disc)).file) {
        expect(disc, place);
    }
}

/// A part of a file, given by its first sector and its size, is read after a while.
fn expect(disc: &Disc, (first, size): (u32, u32)) {
    disc.expect(When::Later, first..first.saturating_add(size.div_ceil(2048).min(files::AHEAD)));
}

/// Where the kernel's version is in ROM.
const VERSION: u32 = 0xBFC0_0200;

/// Runs an instruction that the processor does not have, if it is one of the replacement's, which
/// are in the memory that the BIOS keeps for itself and in ROM.
pub fn trap(cpu: &mut Cpu, board: &mut Board, op: u32) -> bool {
    let after = cpu.pc;
    let ours = matches!(after & 0x1FFF_FFFF, 0..=0x1_0000 | 0x1FC0_0000..);
    if op & 0xFFFF_0000 != TRAP_OP || !ours || !board.has_replacement() {
        return false;
    }
    let n = op & 0xFFFF;
    let start = board.clock;
    let mut kernel = Kernel { cpu, board, time: 0 };
    if n == inner::REST {
        kernel.rest();
        return true;
    }
    match kernel.call(n) {
        Then::Return(v) => {
            kernel.cpu.set_register(2, v);
            kernel.finish(n, start, after);
        }
        Then::Go => kernel.finish(n, start, after),
        Then::Again => kernel.look_again(after.wrapping_sub(4)),
    }
    true
}

/// What follows a function.
enum Then {
    /// It returns this.
    Return(u32),
    /// It is done, and has set what it changes.
    Go,
    /// It is not done: it runs again, after interrupts that came meanwhile.
    Again,
}
use Then::{Again, Go, Return};

/// How many of `bytes` come before the first `end`: all if there is none.
#[inline]
pub(crate) fn up_to(bytes: &[u8], end: u8) -> usize {
    const ONES: u64 = u64::MAX / 0xFF;
    let (words, rest) = bytes.as_chunks();
    for (n, &word) in words.iter().enumerate() {
        let v = u64::from_le_bytes(word) ^ (ONES * u64::from(end));
        // The lowest bit that is set is that of the first byte that is 0.
        let zeros = v.wrapping_sub(ONES) & !v & ONES << 7;
        if zeros != 0 {
            return 8 * n + zeros.trailing_zeros() as usize / 8;
        }
    }
    8 * words.len() + rest.iter().position(|&b| b == end).unwrap_or(rest.len())
}

struct Kernel<'a> {
    cpu: &'a mut Cpu,
    board: &'a mut Board,
    /// The cycles that the function takes in all, as far as is known.
    time: u64,
}

// ---------------------------------------------------------------------- memory

impl Kernel<'_> {
    // Accesses of functions cost no time of their own.

    fn byte(&mut self, addr: u32) -> u8 {
        self.board.at_once(|b| b.read(addr, Size::Byte)).unwrap_or(0) as u8
    }

    fn word(&mut self, addr: u32) -> u32 {
        self.board.at_once(|b| b.read(addr & !3, Size::Word)).unwrap_or(0)
    }

    fn set_byte(&mut self, addr: u32, v: u8) {
        _ = self.board.at_once(|b| b.write(addr, Size::Byte, v.into()));
    }

    fn set_word(&mut self, addr: u32, v: u32) {
        _ = self.board.at_once(|b| b.write(addr & !3, Size::Word, v));
    }

    fn bytes(&mut self, addr: u32, len: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(len as usize);
        self.board.load_bytes(addr, len as usize, |part| {
            bytes.extend_from_slice(part);
            false
        });
        bytes
    }

    fn set_bytes(&mut self, addr: u32, bytes: &[u8]) {
        self.board.store_bytes(addr, bytes);
    }

    /// The string at `addr`, without its end.
    fn string(&mut self, addr: u32) -> Vec<u8> {
        let mut text = Vec::new();
        self.append_string(addr, &mut text);
        text
    }

    /// Appends [`Kernel::string`] to `text`.
    fn append_string(&mut self, addr: u32, text: &mut Vec<u8>) {
        if addr != 0 {
            self.board.load_bytes(addr, 0x4000, |part| {
                let len = up_to(part, 0);
                text.extend_from_slice(&part[..len]);
                len < part.len()
            });
        }
    }

    fn text(&mut self, addr: u32) -> String {
        self.string(addr).into_iter().map(char::from).collect()
    }

    /// Argument `n` of the function.
    fn arg(&mut self, n: u32) -> u32 {
        match n {
            0..4 => self.cpu.r[4 + n as usize],
            _ => self.word(self.cpu.r[29].wrapping_add(4 * n)),
        }
    }

    /// Prints what the original does with its printf.
    fn print(&mut self, text: &str) {
        self.takes_text(text.len());
        self.takes_output(text.as_bytes());
        self.board.print(text.as_bytes());
    }

    /// Whether what takes `cycles` is still under way, from the first time that this is asked.
    /// What a function does before it asks, it does again each time, every few cycles.
    fn busy(&mut self, cycles: u64) -> bool {
        let now = self.board.clock;
        let next = match self.busy_until() {
            0 => now + cycles.max(1),
            until if now < until => until,
            _ => 0,
        };
        self.set_word(var::BUSY, next as u32);
        self.set_word(var::BUSY + 4, (next >> 32) as u32);
        next != 0
    }

    /// Whether what [`Kernel::busy`] was asked about before is still under way, for a function that
    /// has to work out how long it takes.
    fn is_busy(&mut self) -> bool {
        self.board.clock < self.busy_until() || self.waits_for_works()
    }

    /// Whether the drive is still busy with `parts` of the disc after each other, each given by its first sector and its
    /// size, and the function with `own` cycles. They are read at once when that is over, and a program from a CHD took
    /// the host longer than a frame then: `file`, the part that the function wants, is loaded meanwhile.
    fn is_reading(&mut self, disc: &Disc, file: (u32, u32), parts: &[(u32, u32)], own: u64) -> bool {
        if self.busy_until() == 0 {
            expect(disc, file);
        }
        let mut head = self.board.cdrom.head();
        let mut cycles = own;
        for &(first, size) in parts {
            let sectors = size.div_ceil(2048);
            cycles += files::READ + Cdrom::seek_time(head, first) + u64::from(sectors) * files::SECTOR;
            head = first + sectors.max(1) - 1;
        }
        let is_busy = self.busy(cycles);
        if !is_busy {
            self.board.cdrom.move_head(head);
        }
        is_busy
    }

    fn busy_until(&mut self) -> u64 {
        u64::from(self.word(var::BUSY)) | u64::from(self.word(var::BUSY + 4)) << 32
    }
}

// ---------------------------------------------------------------------- starting

/// What a disc's SYSTEM.CNF says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Configuration {
    /// The program's path on the disc,
    pub file: String,
    /// and what it is given, up to the end of the line.
    pub argument: String,
    /// The control blocks of threads and of events that the kernel makes.
    pub threads: u32,
    pub events: u32,
    /// The program's stack, whatever its file says.
    pub stack: u32,
}

impl Default for Configuration {
    fn default() -> Self {
        Self { file: "PSX.EXE".into(), argument: String::new(), threads: 4, events: 16, stack: STACK }
    }
}

impl Configuration {
    /// That of `disc`; what the BIOS takes instead if it has none.
    pub fn of(disc: Option<&Disc>) -> Self {
        let text = disc.and_then(|disc| disc.read_file(disc.find_file("SYSTEM.CNF")?));
        text.map_or_else(Self::default, |b| Self::parse(&b.into_iter().map(char::from).collect::<String>()))
    }

    fn parse(text: &str) -> Self {
        // A program that is given no stack goes on with the kernel's.
        let mut c = Self { stack: KERNEL_STACK, ..Self::default() };
        for line in text.split('\n') {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim_start();
            let number = u32::from_str_radix(value.split_whitespace().next().unwrap_or(""), 16);
            match (key.trim().to_ascii_uppercase().as_str(), number) {
                ("BOOT", _) => {
                    let (file, argument) = value.split_once([' ', '\t', '\r']).unwrap_or((value, ""));
                    c.file = files::without_device(file).to_owned();
                    c.argument = argument.trim_start_matches([' ', '\t']).to_owned();
                }
                ("TCB", Ok(n)) => c.threads = n.clamp(1, 32),
                ("EVENT", Ok(n)) => c.events = n.clamp(1, 64),
                ("STACK", Ok(n)) => c.stack = n,
                _ => {}
            }
        }
        c
    }
}

impl Kernel<'_> {
    /// What the original does from its first instruction to that of the program.
    fn reset(&mut self) -> Then {
        self.set_bytes(0, &vec![0; 0x1_0000]);
        let disc = self.board.cdrom.disc().cloned();
        let configuration = Configuration::of(disc.as_deref());

        let image = kernel::image();
        for (i, &w) in image.code.iter().enumerate() {
            self.set_word(at::CODE + 4 * i as u32, w);
        }
        for (addresses, table) in image.tables.iter().zip(at::TABLES) {
            for (i, &w) in addresses.iter().enumerate() {
                self.set_word(table + 4 * i as u32, w);
            }
        }
        self.set_word(at::RAM_MEGABYTES, 2);
        self.set_word(at::RAM_MEGABYTES + 8, 0xFF);
        self.install_vectors();
        self.install_exception_vector();
        let argument = configuration.argument.chars().map(|c| c as u8).take(0x7F).collect::<Vec<_>>();
        self.set_bytes(at::COMMAND_LINE, &argument);
        self.set_word(var::RANDOM, 0);
        self.set_word(var::ERROR, files::NO_FILE);
        self.set_word(var::NO_CARDS, 1);
        self.set_word(var::CONFIGURATION + 8, configuration.stack);
        self.install_devices();
        self.make_control_blocks(configuration.events, configuration.threads);
        self.init_registers();

        let mut stack = configuration.stack;
        let program = if let Some(exe) = self.board.program.clone() {
            self.set_bytes(exe.header.address, &exe.code);
            self.flush_cache();
            stack = if exe.header.stack != 0 { exe.header.stack } else { STACK };
            Ok(exe.header)
        } else {
            let loaded = disc.and_then(|disc| {
                let file = disc.find_file(&configuration.file)?;
                let directory = self.disc_file(&format!("cdrom:{}", configuration.file)).map_or(0, |s| s.directory.0);
                self.set_word(var::DIRECTORY_READ, directory);
                self.board.cdrom.move_head(file.0 + file.1.div_ceil(2048).max(1) - 1);
                self.load(&disc, file, Header::parse)
            });
            loaded.map_or_else(|| Err("it is not there".to_owned()), |header| header.map_err(|e| e.to_string()))
        };
        match program {
            Ok(header) => {
                self.cpu.cop0.sr = 0x4000_0000;
                self.start(&header, stack, [1, 0]);
            }
            Err(why) => {
                self.print(&format!("BIOS: cannot start {}: {why}\n", configuration.file));
                self.cpu.jump(image.label("over"));
            }
        }
        Go
    }

    /// Leaves the devices as the original does for the first program, which some never set up themselves:
    /// libraries of games wait seconds for the drive's first answer if its interrupts are off. The picture is
    /// as large as that of its logo, but empty.
    fn init_registers(&mut self) {
        let pal = self.board.cdrom.region == Region::Europe;
        let (first, last) = if pal { (0x2B, 0x11A) } else { (0x10, 0xFF) };
        for command in [
            0x0000_0000,
            2 << 10 | 0x0500_0000,
            0x0600_0000 | 0x260 | (0x260 + 320 * 8) << 12,
            0x0700_0000 | first | last << 10,
            0x0800_0027 | u32::from(pal) << 3,
            0x0300_0000,
        ] {
            self.register(0x1F80_1814, command);
        }
        // Where it draws: all over that picture, with dithering.
        for command in [0xE100_060B, 0xE300_0800, 0xE400_0000 | 479 << 10 | 639, 0xE500_1000] {
            self.register(0x1F80_1810, command);
        }
        for (addr, v) in [
            // The times of accesses to the drive.
            (0x1F80_1018, 0x0002_0943),
            (0x1F80_1020, 0x0000_132C),
            // The channels of the decoder and the drive may run; those of the GPU and the drive interrupt.
            (0x1F80_10F0, 0x0000_9099),
            (0x1F80_10F4, 0x008C_0000),
        ] {
            self.register(addr, v);
        }
        self.board.cdrom.leave_initialized();
        // Vertical blankings have come, and nobody took them.
        self.board.irq.status |= 1;
    }

    /// Puts the program of a disc's file in memory, sector by sector: it may be as large as RAM, and the host
    /// takes longer to have room for a copy of it than to copy it. `None` if the disc ends before the file.
    fn load(
        &mut self,
        disc: &Disc,
        (first, size): (u32, u32),
        parse: fn(&[u8]) -> Result<Header, ExeError>,
    ) -> Option<Result<Header, ExeError>> {
        disc.read_data(first.checked_add(size.div_ceil(2048).saturating_sub(1))?)?;
        let head = disc.read_file((first, size.min(HEADER as u32)))?;
        let program = parse(&head).and_then(|header| Ok((header, header.loaded(size as usize - HEADER)?)));
        let (header, loaded) = match program {
            Ok(program) => program,
            Err(why) => return Some(Err(why)),
        };
        for (sector, at) in (first + 1..).zip((0..loaded).step_by(2048)) {
            let data = disc.read_data(sector)?;
            self.set_bytes(header.address.wrapping_add(at as u32), &data[..data.len().min(loaded - at)]);
        }
        self.flush_cache();
        Some(Ok(header))
    }

    /// Goes on in a program that is in memory.
    fn start(&mut self, header: &Header, stack: u32, arguments: [u32; 2]) {
        self.clear(header);
        self.cpu.r = [0; 32];
        self.cpu.r[4..6].copy_from_slice(&arguments);
        self.cpu.r[28] = header.gp;
        self.cpu.r[29] = stack;
        self.cpu.r[30] = stack;
        self.cpu.r[31] = kernel::image().label("over");
        self.cpu.jump(header.pc);
    }

    fn clear(&mut self, header: &Header) {
        let (from, len) = header.clear;
        // Whole words.
        self.set_bytes(from & !3, &vec![0; len.min(0x20_0000).next_multiple_of(4) as usize]);
    }

    fn flush_cache(&mut self) {
        self.board.cache.tags.fill(0);
    }

    fn install_vectors(&mut self) {
        for (vector, label) in at::VECTORS.into_iter().zip(["call_a", "call_b", "call_c"]) {
            let to = kernel::image().label(label);
            // Its first two instructions load the address into the register t0.
            for (i, w) in [0x3C08_0000, 0x2508_0000 | to, 0x0100_0008, 0].into_iter().enumerate() {
                self.set_word(vector + 4 * i as u32, w);
            }
        }
    }

    fn install_exception_vector(&mut self) {
        for vector in [0, at::EXCEPTION_VECTOR] {
            for (i, w) in [0x3C1A_0000, 0x275A_0000 | at::HANDLER, 0x0340_0008, 0].into_iter().enumerate() {
                self.set_word(vector + 4 * i as u32, w);
            }
        }
        self.set_word(0, 3);
    }

    /// Makes the tables of handlers, events and threads anew, the current thread's kept.
    fn make_control_blocks(&mut self, events: u32, threads: u32) {
        self.set_word(var::CONFIGURATION, threads);
        self.set_word(var::CONFIGURATION + 4, events);
        self.set_word(var::KERNEL_HEAP, at::CONTROL_BLOCKS);
        self.set_word(var::KERNEL_HEAP_TOP, 0);
        self.set_word(var::KERNEL_HEAP_LAST, 0);
        let size = [(at::EXCB, 4 * 8), (at::EVCB, events * EVENT_SIZE), (at::PCB, 4), (at::TCB, threads * THREAD_SIZE)];
        for (table, size) in size {
            let block = self.allocate(calls::Heap::Kernel, size);
            for i in (0..size).step_by(4) {
                self.set_word(block + i, 0);
            }
            self.set_word(table, block);
            self.set_word(table + 4, size);
        }
        let (pcb, threads_at) = (self.word(at::PCB), self.word(at::TCB));
        self.set_word(pcb, threads_at);
        for i in 0..threads {
            self.set_word(threads_at + i * THREAD_SIZE, if i == 0 { 0x4000 } else { 0x1000 });
        }

        let image = kernel::image();
        // In the order of their chain, each chain from its end.
        let elements = [
            (0, "syscall_irq"),
            (1, "counter_0"),
            (1, "counter_1"),
            (1, "counter_2"),
            (1, "counter_3"),
            (3, "default_irq"),
            (2, "pads_irq"),
        ];
        for (i, (priority, label)) in elements.into_iter().enumerate() {
            let element = var::ELEMENTS + 16 * i as u32;
            self.set_word(element + 8, image.label(label));
            if label != "pads_irq" {
                self.enqueue(priority, element);
            }
        }
        self.set_word(var::PADS_STARTED, 0);
        for n in 0..4 {
            self.set_word(var::COUNTER_ACKS + 4 * n, 1);
        }
        self.reset_hook();
    }

    fn pads_element() -> u32 {
        var::ELEMENTS + 16 * 6
    }

    fn reset_hook(&mut self) -> u32 {
        for i in 0..12 {
            self.set_word(var::DEFAULT_HOOK + 4 * i, 0);
        }
        self.set_word(var::DEFAULT_HOOK, self.board.ram_word(at::TABLES[1] + 4 * 0x17));
        self.set_word(var::DEFAULT_HOOK + 4, at::EXCEPTION_STACK - 4);
        self.set_word(var::HOOK, var::DEFAULT_HOOK);
        var::DEFAULT_HOOK
    }

    fn enqueue(&mut self, priority: u32, element: u32) {
        let head = self.word(at::EXCB) + 8 * (priority & 3);
        let first = self.word(head);
        self.set_word(element, first);
        self.set_word(head, element);
    }

    fn dequeue(&mut self, priority: u32, element: u32) -> u32 {
        let mut link = self.word(at::EXCB) + 8 * (priority & 3);
        for _ in 0..64 {
            let next = self.word(link);
            if next == 0 {
                return 0;
            }
            if next == element {
                let after = self.word(element);
                self.set_word(link, after);
                return element;
            }
            link = next;
        }
        0
    }
}

// ---------------------------------------------------------------------- exceptions

impl Kernel<'_> {
    fn thread(&mut self) -> u32 {
        let pcb = self.word(at::PCB);
        self.word(pcb)
    }

    fn call(&mut self, n: u32) -> Then {
        match n {
            inner::RESET => self.reset(),
            inner::ROM_EXCEPTION => {
                self.cpu.jump(0x8000_0080);
                Go
            }
            inner::SAVE => {
                if self.has_data_byte() {
                    self.exchange_data();
                    return self.leave_early();
                }
                let thread = self.thread();
                for i in (4..31).filter(|i| *i != 26) {
                    self.set_word(thread + tcb::REGISTERS + 4 * i, self.cpu.r[i as usize]);
                }
                let (cpu, cop0) = (&self.cpu, &self.cpu.cop0);
                for (at, v) in [(tcb::HI, cpu.hi), (tcb::LO, cpu.lo), (tcb::SR, cop0.sr), (tcb::CAUSE, cop0.cause)] {
                    self.board.set_ram_word(thread + at, v);
                }
                self.cpu.r[29] = at::EXCEPTION_STACK;
                self.takes(0, 155);
                Go
            }
            inner::HOOK => {
                let from = self.word(var::HOOK);
                self.restore_context(from, 1)
            }
            inner::SYSCALL => self.syscall(),
            inner::COUNTER_CHECK => {
                let n = self.cpu.r[4] & 3;
                self.check_line(Self::counter_line(n), 0xF200_0000 | n, 2)
            }
            inner::COUNTER_DONE => {
                let n = self.cpu.r[4] & 3;
                let is_pads = n == 3 && self.word(var::PADS_STARTED) != 0;
                if self.word(var::COUNTER_ACKS + 4 * n) != 0 && !is_pads {
                    self.board.irq.status &= !Self::counter_line(n);
                    return self.return_from_exception();
                }
                Go
            }
            inner::DEFAULT_CHECK => {
                let n = self.cpu.r[4];
                self.takes(0, 8);
                let class = [1, 2, 3, 4, 5, 6, 6, 8, 0xB, 9, 0xA][(n % 11) as usize];
                self.check_line(1 << n, 0xF000_0000 | class, 0x1000)
            }
            inner::DEFAULT_DONE => {
                let n = self.cpu.r[4];
                if self.word(var::DEFAULT_ACKS + 4 * n) != 0 {
                    self.board.irq.status &= !(1 << n);
                }
                Go
            }
            inner::PADS_CHECK => {
                let due = self.is_due(1 << Line::VBlank as u32);
                self.set_word(var::NO_BLANKING, u32::from(!due));
                if due {
                    if self.word(var::PADS_ENABLED) != 0 {
                        self.read_pads();
                    }
                    if self.word(var::NO_CARDS) == 0 {
                        self.takes(0, 1450);
                    }
                    self.give_card_its_turn();
                }
                let has_events = due || self.exchange_byte();
                Return(u32::from(has_events))
            }
            inner::NEXT_EVENT => {
                let count = self.word(var::EVENTS);
                if count == 0 {
                    return Return(0);
                }
                self.set_word(var::EVENTS, count - 1);
                let (class, spec) = (self.word(var::EVENTS + 4), self.word(var::EVENTS + 8));
                for i in 0..2 * (count - 1) {
                    let v = self.word(var::EVENTS + 12 + 4 * i);
                    self.set_word(var::EVENTS + 4 + 4 * i, v);
                }
                self.deliver(class, spec)
            }
            inner::PADS_DONE => {
                if self.word(var::PADS_ACK) != 0 && self.word(var::NO_BLANKING) == 0 {
                    self.board.irq.status &= !1;
                }
                Go
            }
            inner::EXEC => {
                let [at, first, second] = [self.cpu.r[4], self.cpu.r[5], self.cpu.r[6]];
                let header = Header::from_words(|n| self.word(at.wrapping_add(4 * n as u32)));
                self.clear(&header);
                if header.stack != 0 {
                    (self.cpu.r[29], self.cpu.r[30]) = (header.stack, header.stack);
                }
                self.cpu.r[28] = header.gp;
                (self.cpu.r[4], self.cpu.r[5]) = (first, second);
                Return(header.pc)
            }
            inner::COPIED | inner::FILLED => {
                self.takes_bytes(n);
                Go
            }
            inner::SET_PAD_OUTPUT => {
                for i in 0..4 {
                    let v = self.arg(i);
                    self.set_word(var::PAD_OUTPUT + 4 * i, v);
                }
                Go
            }
            inner::SET_PAD_ENABLE | inner::CLEAR_PAD_ENABLE => {
                self.set_word(var::PADS_ENABLED, u32::from(n == inner::SET_PAD_ENABLE));
                Go
            }
            _ => self.function(n),
        }
    }

    /// Has the code after this deliver an event.
    fn deliver(&mut self, class: u32, spec: u32) -> Then {
        (self.cpu.r[4], self.cpu.r[5]) = (class, spec);
        Return(1)
    }

    /// Has an event delivered with the next vertical blanking.
    fn post(&mut self, class: u32, spec: u32) {
        let count = self.word(var::EVENTS);
        if count < var::MAX_EVENTS {
            self.set_word(var::EVENTS + 4 + 8 * count, class);
            self.set_word(var::EVENTS + 8 + 8 * count, spec);
            self.set_word(var::EVENTS, count + 1);
        }
    }

    fn is_due(&self, line: u32) -> bool {
        self.board.irq.status & self.board.irq.mask & line != 0
    }

    fn check_line(&mut self, line: u32, class: u32, spec: u32) -> Then {
        if self.is_due(line) { self.deliver(class, spec) } else { Return(0) }
    }

    /// The interrupt of a counter, the vertical blanking as the fourth.
    fn counter_line(n: u32) -> u32 {
        if n < 3 { 1 << (4 + n) } else { 1 }
    }

    /// The handler of exceptions that are no interrupts: 0 if it is one, 1 to deliver the event of
    /// one that nobody expects, 2 that of an unknown system call.
    fn syscall(&mut self) -> Then {
        let thread = self.thread();
        let why = self.word(thread + tcb::CAUSE) >> 2 & 0x1F;
        let sr = self.word(thread + tcb::SR);
        if why == Exception::Interrupt as u32 {
            return Return(0);
        }
        let epc = self.word(thread + tcb::EPC);
        if why != Exception::Syscall as u32 {
            return self.deliver(0xF000_0010, 0x1000);
        }
        self.set_word(thread + tcb::EPC, epc.wrapping_add(4));
        self.takes(0, 380);
        let register = |n: u32| thread + tcb::REGISTERS + 4 * n;
        // The enabled bits of the state that the exception's end brings back.
        const ENABLED: u32 = 0x404;
        match self.word(register(4)) {
            0 => {}
            1 => {
                self.set_word(register(2), u32::from(sr & ENABLED == ENABLED));
                self.set_word(thread + tcb::SR, sr & !ENABLED);
            }
            2 => self.set_word(thread + tcb::SR, sr | ENABLED),
            3 => {
                let (pcb, to) = (self.word(at::PCB), self.word(register(5)));
                self.set_word(pcb, to);
            }
            _ => {
                self.deliver(0xF000_0010, 0x4000);
                return Return(2);
            }
        }
        self.return_from_exception()
    }

    /// Prints why the program stops.
    fn explain_exception(&mut self) {
        let thread = self.thread();
        let [why, epc, ra] = [tcb::CAUSE, tcb::EPC, tcb::REGISTERS + 4 * 31].map(|at| self.word(thread + at));
        let why = why >> 2 & 0x1F;
        let name = match why {
            4 => "misaligned load",
            5 => "misaligned store",
            6 => "fetch from nowhere",
            7 => "access to nowhere",
            9 => "BREAK",
            10 => "unknown instruction",
            11 => "coprocessor off",
            12 => "overflow",
            _ => "unknown",
        };
        self.print(&format!("BIOS: exception ${why:X} ({name}) at ${epc:08X}, called from ${ra:08X}\n"));
    }

    fn return_from_exception(&mut self) -> Then {
        self.takes(0, 200);
        let thread = self.thread();
        for i in (1..32).filter(|i| *i != 26) {
            self.cpu.r[i as usize] = self.word(thread + tcb::REGISTERS + 4 * i);
        }
        self.cpu.hi = self.word(thread + tcb::HI);
        self.cpu.lo = self.word(thread + tcb::LO);
        let sr = self.word(thread + tcb::SR);
        self.cpu.cop0.sr = sr & !0xF | sr >> 2 & 0xF;
        let epc = self.word(thread + tcb::EPC);
        self.cpu.r[26] = epc;
        self.cpu.jump(epc);
        Go
    }

    /// Returns from an exception whose handler has only saved the registers that the vector's code uses.
    fn leave_early(&mut self) -> Then {
        let thread = self.thread();
        for i in [1, 2, 3, 31] {
            self.cpu.r[i as usize] = self.word(thread + tcb::REGISTERS + 4 * i);
        }
        let epc = self.word(thread + tcb::EPC);
        let sr = self.cpu.cop0.sr;
        self.cpu.cop0.sr = sr & !0xF | sr >> 2 & 0xF;
        self.cpu.r[26] = epc;
        self.cpu.jump(epc);
        Go
    }

    /// Goes on where setjmp saved the registers at `from`, which returns `v`.
    fn restore_context(&mut self, from: u32, v: u32) -> Then {
        let mut word = |n: u32| self.word(from.wrapping_add(4 * n));
        let ra = word(0);
        let registers = [29, 30, 16, 17, 18, 19, 20, 21, 22, 23, 28].into_iter().zip(1..).map(|(r, n)| (r, word(n)));
        for (r, v) in registers.collect::<Vec<(usize, u32)>>() {
            self.cpu.r[r] = v;
        }
        self.cpu.r[31] = ra;
        self.cpu.r[2] = v;
        self.cpu.jump(ra);
        Go
    }

    fn save_context(&mut self, to: u32) {
        for (r, n) in [31, 29, 30, 16, 17, 18, 19, 20, 21, 22, 23, 28].into_iter().zip(0..) {
            self.set_word(to.wrapping_add(4 * n), self.cpu.r[r]);
        }
    }
}
