//! How long functions take on the original. Programs poll some hundreds of times in a frame, and copy, print
//! and wait for the controllers with others, which are slow enough there to take a good part of one.
//!
//! Most of table A's run from ROM, past the instruction cache, so that theirs is a number of instructions, each as
//! long as the ROM is set to take, and the cycles of all else. Those of the other tables are in RAM, and what they
//! take depends on what the cache has: theirs are between the times of a first call and of the next.

use super::{Bus, CALL, Kernel, TRAP_OP, inner};
use crate::cpu::Cpu;

/// What a call takes up to the function and back, which the kernel here does itself.
const DISPATCH: u64 = 17;

/// How long a function that waits for something takes from one look to the next.
const AGAIN: u64 = 200;

/// Where the rest of a function's time passes after an interrupt. It is in the cached ROM, not among the
/// kernel's code, which states of before it existed do not have.
const REST: u32 = 0x9FC0_0300;

/// What is at [`REST`].
pub(super) const REST_CODE: (usize, u32) = (REST as usize & 0x7_FFFF, TRAP_OP | inner::REST);

/// The instructions from ROM and the other cycles of functions that always take the same, or to which those are
/// added that depend on what they are given.
fn least(n: u32) -> (u32, i32) {
    match n {
        // The strings' that take a time for each character are where they run.
        0x13 | 0x14 => (15, 111),
        0x2F => (12, 19),
        0x30 => (3, 15),
        0x34 => (5, 19),
        0x39 => (14, 47),
        0x37 => (20, 30),
        0x44 | 0x207 => (1445, 38),
        0x45 => (67, 159),
        0x46 => (50, 142),
        0x47 => (85, 152),
        0x48 => (5, 15),
        0x49 | 0x4B => (35, 74),
        0x4A => (39, 85),
        0x4C => (15, 37),
        0x4D => (7, 16),
        0x4E => (21, 50),
        0x72 => (150, 0),
        0x96 | 0x97 | 0x99 => (1946, 1462),
        0x9D => (10, 43),
        0xAB => (23, 242),
        0xAC => (37, 247),
        0xAF => (37, 312),
        0xB4 => (21, 13),
        0x100 => (0, 460),
        0x102 | 0x203 => (0, 90),
        0x103..=0x106 | 0x10B => (0, 45),
        0x108 => (0, 210),
        0x109 | 0x10C | 0x10D | 0x15B | 0x20A => (0, 40),
        0x10E => (0, 260),
        0x10F | 0x201 => (0, 55),
        0x110 => (0, 800),
        0x112 => (908, 17871),
        0x113 | 0x14B => (0, 2300),
        0x114 | 0x14C => (0, 1200),
        0x115 => (1885, 40_968),
        0x116 => (0, 165),
        0x117 => (0, 20),
        0x118 | 0x119 | 0x156 | 0x157 => (0, 21),
        0x120 => (0, 264),
        0x13D => (0, 6),
        0x13F => (0, 62),
        0x133 => (0, 133),
        0x136 => (0, 230),
        0x139 => (0, 65),
        0x14A => (1445, 464),
        0x14D | 0x14E => (0, 176),
        0x14F => (0, 153),
        0x150 => (0, 31),
        0x154 | 0x202 => (0, 33),
        0x158 | 0x15C | 0x15D => (0, 41),
        0x151 => (0, 190),
        0x153 => (0, 117),
        0x155 => (0, 60),
        0x200 => (0, 450),
        0x204 | 0x205 => (0, 150),
        _ => (0, 0),
    }
}

/// Whether function `n` lets no interrupt come before it is done.
fn is_undisturbed(n: u32) -> bool {
    matches!(n, 0x44 | 0x45 | 0x112 | 0x115 | 0x14A | 0x207)
}

/// What the characters of a text take, which the terminal's device gets one by one, a tab as spaces.
fn output(text: &[u8]) -> (u32, i32) {
    let mut column = 0;
    let mut time = (0, 0);
    for c in text {
        let (rom, cycles) = match c {
            b'\t' => {
                let spaces = 8 - column % 8;
                column += spaces;
                (2 * spaces, 532 * spaces as i32)
            }
            b'\n' => {
                column = 0;
                (4, 885)
            }
            _ => {
                column += 1;
                (2, 491)
            }
        };
        time = (time.0 + rom, time.1 + cycles);
    }
    time
}

impl Kernel<'_> {
    /// The function takes so many instructions from ROM and cycles beside them, and what was said before.
    pub(super) fn takes(&mut self, rom: u32, cycles: i32) {
        let instruction = self.board.memctrl.rom_fetch_wait() + 1;
        self.time += u64::from(rom) * instruction;
        self.time = self.time.saturating_add_signed(cycles.into());
    }

    /// The function takes at least what its number says.
    pub(super) fn takes_least(&mut self, n: u32) {
        let (rom, cycles) = least(n);
        self.takes(rom, cycles);
    }

    /// The function takes `each` for one of `count` characters, bytes or words, beside what it takes `once`.
    #[inline]
    pub(super) fn takes_each(&mut self, count: u32, each: (u32, i32), once: (u32, i32)) {
        // No more than RAM has.
        let count = count.min(0x20_0000);
        self.takes(once.0 + each.0 * count, once.1 + each.1 * count as i32);
    }

    /// The function looks for each character of `text` in `list`, up to the first for which where it was found is what
    /// `ends` the search. One that is found takes the first of `once` beside the characters before it, and one that is
    /// not the second.
    pub(super) fn takes_search(
        &mut self,
        text: &[u8],
        list: &[u8],
        once: [(u32, i32); 2],
        ends: impl Fn(Option<usize>) -> bool,
    ) {
        for c in text {
            let found = list.iter().position(|l| l == c);
            self.takes_each(found.unwrap_or(list.len()) as u32, (6, 4), once[usize::from(found.is_none())]);
            if ends(found) {
                break;
            }
        }
    }

    /// The function's loop has gone by the bytes that a program had copied or filled, with cycles of its own.
    pub(super) fn takes_bytes(&mut self, n: u32) {
        let bytes = self.cpu.r[9];
        match (n, bytes) {
            (inner::COPIED, _) => self.takes_each(bytes, (6, 12 - 14), (7, 15 - 17)),
            (_, 0) => self.takes(6, 15 - 21),
            _ => self.takes_each(bytes, (4, 8 - 4), (9, 15 - 21)),
        }
    }

    /// The handler of vertical blankings asks both ports for controllers, which say so many bytes in all: each takes the
    /// port's time, and one that is not there the time that the handler waits for it.
    pub(super) fn takes_controllers(&mut self, answers: usize) {
        self.takes(0, 11_440 + 1163 * answers as i32);
    }

    /// The function goes by the text of a printf that has so many characters without conversions.
    pub(super) fn takes_text(&mut self, len: usize) {
        self.takes_each(len as u32, (22, 10), (63, 215));
    }

    /// The function sends `text` to the terminal.
    pub(super) fn takes_output(&mut self, text: &[u8]) {
        let (rom, cycles) = output(text);
        self.takes(rom, cycles);
    }

    /// Has the time of function `n` pass, which started at `start` and is followed by the instruction at `after`
    /// unless it went elsewhere. What accesses to devices took is part of it.
    pub(super) fn finish(&mut self, n: u32, start: u64, after: u32) {
        let dispatch = if n < inner::RESET { DISPATCH } else { 0 };
        let time = match self.time {
            0 => CALL,
            time => time.saturating_sub(dispatch + (self.board.clock - start)),
        };
        let returns = n < inner::RESET || matches!(n, inner::COPIED | inner::FILLED);
        let rest = self.pass(time, returns && !is_undisturbed(n) && self.cpu.pc == after);
        if rest != 0 {
            self.wait_on(rest);
        }
    }

    /// Has the function whose instruction is at `at` run again after a while, or when an interrupt came.
    pub(super) fn look_again(&mut self, at: u32) {
        self.pass(AGAIN, true);
        self.cpu.jump(at);
    }

    /// Goes on with the time of a function that an interrupt came in.
    pub(super) fn rest(&mut self) {
        match self.pass(self.cpu.r[1].into(), true) {
            0 => self.cpu.jump(self.cpu.r[31]),
            rest => self.wait_on(rest),
        }
    }

    /// Has `rest` cycles pass after the interrupt that comes now, before the function returns. The register is one
    /// that no caller expects to be kept and that the handler of interrupts keeps.
    fn wait_on(&mut self, rest: u64) {
        self.cpu.r[1] = rest as u32;
        self.cpu.jump(REST);
    }

    /// Has `cycles` pass, with the events in them at their times, up to an interrupt if it may come: how many are left.
    pub(super) fn pass(&mut self, mut cycles: u64, interruptible: bool) -> u64 {
        let Kernel { cpu, board, .. } = self;
        let is_interrupted = |cpu: &Cpu, irq: bool| interruptible && cpu.interrupted(irq);
        loop {
            let step = cycles.min(board.sched.deadline().saturating_sub(board.clock));
            board.clock += step;
            cycles -= step;
            if cycles == 0 {
                return 0;
            }
            board.events();
            if is_interrupted(cpu, board.irq()) {
                return cycles;
            }
        }
    }
}
