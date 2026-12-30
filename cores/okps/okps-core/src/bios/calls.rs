//! The kernel's functions, but for those with files. Where the original is known to answer
//! otherwise than its documentation, so do these.

use super::kernel::{self, B, at};
use super::{Again, EVENT_SIZE, FILE_SIZE, Go, Kernel, Return, THREAD_SIZE, Then, VERSION, font, tcb, up_to, var};
use std::ops::Range;

use crate::cpu::exec::{Bus, Size};
use crate::exe::{HEADER, Header};

const GP0: u32 = 0x1F80_1810;
const GP1: u32 = 0x1F80_1814;
const NONE: u32 = u32::MAX;

/// The states of an event.
const DISABLED: u32 = 0x1000;
const ENABLED: u32 = 0x2000;
const READY: u32 = 0x4000;

/// What strtol and its likes take for a prefix of octal numbers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Octal {
    Letter,
    Zero,
}

/// Appends the digits of `v`, those above 9 as the letters from `ten` on.
#[inline]
fn append_number<const BASE: u32>(text: &mut Vec<u8>, mut v: u32, ten: u8) {
    // Octal numbers have the most.
    let mut digits = [0; 11];
    let mut first = digits.len();
    loop {
        first -= 1;
        let digit = (v % BASE) as u8;
        digits[first] = if digit < 10 { b'0' + digit } else { ten + digit - 10 };
        v /= BASE;
        if v == 0 {
            break;
        }
    }
    text.extend_from_slice(&digits[first..]);
}

/// A heap. Each of its blocks has a word before it, its size, with bit 0 if it is free, and [`HEAP_TOP`] follows the
/// last. It has none at first and grows when none has room, which it looks for from the one allocated last on.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Heap {
    Program,
    Kernel,
}

const HEAP_TOP: u32 = 0xFFFF_FFFE;
const UNCACHED: u32 = 0xA000_0000;

/// Whether that is a block's address: a heap without room has 0 or [`NONE`].
fn is_block(block: u32) -> bool {
    !matches!(block, 0 | NONE)
}

/// Where the block after `block` is, whose word is `head`. A program may have written over that.
fn after(block: u32, head: u32) -> Option<u32> {
    block.checked_add(4)?.checked_add(head & !3)
}

impl Kernel<'_> {
    /// Runs function `n` of the tables.
    pub(super) fn function(&mut self, n: u32) -> Then {
        // The functions of files are in two tables.
        let n = match n {
            0x000..=0x009 => n + (B | 0x32),
            0x03B..=0x03E => n - 0x3B + (B | 0x3C),
            _ => n,
        };
        let [a0, a1, a2, a3] = [self.cpu.r[4], self.cpu.r[5], self.cpu.r[6], self.cpu.r[7]];
        // The registers of the counter that a function is given, which is none for vertical blankings.
        let counter = (a0 & 0xFFFF < 3).then_some(0x1F80_1100 + 16 * (a0 & 0xFFFF));
        self.takes_least(n);
        match n {
            // ---------------------------------------------- numbers and characters
            0x0A => {
                let c = a0 as u8;
                let (rom, cycles, v) = match c {
                    b'0'..=b'9' => (16, 33, u32::from(c - b'0')),
                    b'A'..=b'Z' => (36, 39, u32::from(c - b'A') + 10),
                    b'a'..=b'z' => (33, 39, u32::from(c - b'a') + 10),
                    _ => (18, 33, 9_999_999),
                };
                self.takes(rom, cycles);
                Return(v)
            }
            0x0C | 0x0D => {
                let (v, end) = self.parse_number(a0, a2, n == 0x0D, Octal::Letter);
                match n {
                    0x0C => self.takes_each(end.wrapping_sub(a0), (26, 22), (82, 133)),
                    _ => self.takes_each(end.wrapping_sub(a0), (28, 34), (95, 182)),
                }
                if a0 != 0 && a1 != 0 {
                    self.set_word(a1, end);
                }
                Return(v)
            }
            0x0E | 0x0F => {
                self.takes(if a0 as i32 >= 0 { 6 } else { 4 }, 15);
                Return((a0 as i32).wrapping_abs() as u32)
            }
            0x10 | 0x11 => {
                let (v, end) = self.parse_number(a0, 10, true, Octal::Zero);
                self.takes_each(end.wrapping_sub(a0), (26, 22), if n == 0x10 { (73, 139) } else { (81, 151) });
                Return(v)
            }
            0x12 => {
                let (v, end) = self.parse_number(a0, 10, true, Octal::Letter);
                self.takes_each(end.wrapping_sub(a0), (28, 34), (108, 218));
                self.set_word(a1, v);
                Return(end)
            }
            0x25 | 0x26 => {
                let c = a0 as u8;
                let v = if n == 0x25 { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() };
                self.takes(if v == c { 12 } else { 15 }, 21);
                Return(v as i8 as u32)
            }
            0x13 => {
                self.save_context(a0);
                Return(0)
            }
            0x14 => self.restore_context(a0, a1),
            // ---------------------------------------------- strings
            0x15..=0x24 | 0x29 | 0x2C..=0x2E => self.string_function(n, [a0, a1, a2]),
            0x2F => {
                let next = self.word(var::RANDOM).wrapping_mul(0x41C6_4E6D).wrapping_add(0x3039);
                self.set_word(var::RANDOM, next);
                Return(next >> 16 & 0x7FFF)
            }
            0x30 => {
                self.set_word(var::RANDOM, a0);
                Go
            }
            // ---------------------------------------------- the heap
            0x33 => Return(self.allocate(Heap::Program, a0)),
            0x34 | 0x101 => {
                self.free(a0);
                Go
            }
            0x37 => {
                let size = a0.wrapping_mul(a1);
                let block = self.allocate(Heap::Program, size);
                if is_block(block) {
                    self.takes_each(size, (4, 8), (9, 15));
                    (0..size).step_by(4).for_each(|i| self.set_word(block + i, 0));
                }
                Return(block)
            }
            0x38 => {
                if a0 == 0 {
                    return Return(self.allocate(Heap::Program, a1));
                }
                if a1 == 0 {
                    self.free(a0);
                    return Return(a0);
                }
                Return(self.resize(a0, a1))
            }
            0x39 => {
                let first = a0.next_multiple_of(4);
                self.set_word(var::HEAP, first);
                self.set_word(var::HEAP_END, a0.wrapping_add(a1));
                self.set_word(var::HEAP_TOP, first);
                self.set_word(var::HEAP_LAST, first);
                Go
            }
            // ---------------------------------------------- the console
            0x13D => {
                // What programs print by way of the tables was taken there.
                self.takes_output(&[a0 as u8]);
                Return(0)
            }
            0x13F => Return(self.print_by(|k, out| {
                match a0 {
                    0 => out.extend_from_slice(b"<NULL>"),
                    _ => k.append_string(a0, out),
                }
                0
            })),
            0x3F => Return(self.print_by(|k, out| k.format(a0, out))),
            0x13C => Return(0),
            0x13E => {
                self.set_byte(a0, 0);
                Return(a0)
            }
            // ---------------------------------------------- programs
            0x40 => {
                self.explain_exception();
                self.cpu.jump(kernel::image().label("over"));
                Go
            }
            0x3A | 0x4F | 0x50 | 0x53 | 0x9A | 0x9B | 0xA1 => Again,
            0x138 => {
                self.print(&format!("BIOS: the program ended with {a0}\n"));
                self.cpu.jump(kernel::image().label("over"));
                Go
            }
            0x41 | 0x42 | 0x51 => self.load_file(n, [a0, a1, a2]),
            0x44 => {
                self.flush_cache();
                Go
            }
            0x45 => {
                self.install_vectors();
                Go
            }
            0xA0 => {
                self.cpu.jump(crate::cpu::RESET_VECTOR);
                Go
            }
            // ---------------------------------------------- the GPU
            0x46 => {
                self.gpu(GP0, 0xA000_0000);
                self.gpu(GP0, a1 << 16 | a0 & 0xFFFF);
                self.gpu(GP0, a3 << 16 | a2 & 0xFFFF);
                let source = self.arg(4);
                let words = (a2 & 0xFFFF) * (a3 & 0xFFFF) / 2;
                for i in 0..words {
                    let w = self.word(source.wrapping_add(4 * i));
                    self.gpu(GP0, w);
                }
                self.takes_each(words, (6, 5), (0, 0));
                Return(source.wrapping_add(4 * words))
            }
            0x47 => {
                if !self.gpu_is_ready() {
                    return Again;
                }
                self.gpu(GP0, 0xA000_0000);
                self.gpu(GP0, a1 << 16 | a0 & 0xFFFF);
                self.gpu(GP0, a3 << 16 | a2 & 0xFFFF);
                let blocks = (a2 & 0xFFFF) * (a3 & 0xFFFF) / 32;
                let source = self.arg(4);
                self.gpu_dma(source, blocks << 16 | 0x10, 0x0100_0201);
                Return(GP0)
            }
            0x48 => {
                self.gpu(GP1, a0);
                Go
            }
            0x49 => {
                if !self.gpu_is_ready() {
                    return Again;
                }
                self.gpu(GP0, a0);
                Return(0)
            }
            0x4A => {
                if !self.gpu_is_ready() {
                    return Again;
                }
                let words = a1.min(0x1_0000);
                for i in 0..words {
                    let w = self.word(a0.wrapping_add(4 * i));
                    self.gpu(GP0, w);
                }
                self.takes_each(words, (6, 5), (0, 0));
                Return(0)
            }
            0x4B => {
                if !self.gpu_is_ready() {
                    return Again;
                }
                self.gpu_dma(a0, 0, 0x0100_0401);
                Go
            }
            0x4C => {
                self.register(0x1F80_10A8, 0x401);
                for command in [0x0400_0000, 0x0200_0000, 0x0100_0000] {
                    self.gpu(GP1, command);
                }
                Return(GP1)
            }
            0x4D => Return(self.board.peek_word(GP1)),
            0x4E => {
                if self.gpu_is_ready() {
                    Return(0)
                } else {
                    Again
                }
            }
            // ---------------------------------------------- what the kernel is made of
            0x9C => {
                self.print(&format!("KERNEL SETUP!\n\nConfiguration : EvCB\t0x{a0:02x}\t\tTCB\t0x{a1:02x}\n"));
                self.make_control_blocks(a0.clamp(1, 64), a1.clamp(1, 32));
                self.set_word(var::CONFIGURATION + 8, a2);
                self.board.irq.mask = 0;
                Return(1)
            }
            0x9D => {
                for (to, n) in [(a0, 1), (a1, 0), (a2, 2)] {
                    let v = self.word(var::CONFIGURATION + 4 * n);
                    self.set_word(to, v);
                }
                Go
            }
            0x9F => {
                if !matches!(a0, 2 | 8) {
                    self.print("Effective memory must be 2/8 MBytes\n");
                    return Return(0);
                }
                self.print(&format!("Change effective memory : {a0} MBytes\n"));
                self.set_word(at::RAM_MEGABYTES, a0);
                self.register(0x1F80_1060, if a0 == 8 { 0xB88 } else { 0x888 });
                Return(1)
            }
            0xB4 => Return(match a0 {
                0 => 0x1995_1204,
                1 => 3,
                2 => VERSION,
                5 => self.word(at::RAM_MEGABYTES) << 10,
                _ => 0,
            }),
            0x100 => Return(self.allocate(Heap::Kernel, a0)),
            // ---------------------------------------------- counters, by their classes of events or numbers
            0x102 => {
                let Some(at) = counter else { return Return(0) };
                self.register(at + 4, 0);
                self.register(at + 8, a1);
                let mode =
                    0x48 | u32::from(a2 & 0x10 != 0) | u32::from(a2 & 1 == 0) << 8 | u32::from(a2 & 0x1000 != 0) << 4;
                self.register(at + 4, mode);
                Return(1)
            }
            0x103 => Return(counter.map_or(0, |at| self.board.peek_word(at) & 0xFFFF)),
            0x104 | 0x105 => {
                let line = Self::counter_line(a0 & 3);
                if n == 0x104 {
                    self.board.irq.mask |= line;
                    Return(u32::from(counter.is_some()))
                } else {
                    self.board.irq.mask &= !line;
                    Return(1)
                }
            }
            0x106 => {
                let Some(at) = counter else { return Return(0) };
                self.register(at, 0);
                Return(1)
            }
            0x20A => {
                let flag = var::COUNTER_ACKS + 4 * (a0 & 3);
                let was = self.word(flag);
                self.set_word(flag, a1);
                Return(was)
            }
            // ---------------------------------------------- events
            0x108 => {
                let Some(slot) = self.free_event() else { return Return(NONE) };
                self.takes_each(slot, (0, 12), (0, 0));
                let event = self.word(at::EVCB) + slot * EVENT_SIZE;
                for (i, v) in [a0, DISABLED, a1, a2, a3].into_iter().enumerate() {
                    self.set_word(event + 4 * i as u32, v);
                }
                Return(0xF100_0000 | slot)
            }
            0x109 | 0x10C | 0x10D => {
                if let Some(event) = self.event(a0) {
                    let was = self.word(event + 4);
                    match n {
                        0x109 => self.set_word(event + 4, 0),
                        0x10C if was != 0 => self.set_word(event + 4, ENABLED),
                        0x10D if was != 0 => self.set_word(event + 4, DISABLED),
                        _ => {}
                    }
                }
                Return(1)
            }
            0x10A | 0x10B => {
                let Some(event) = self.event(a0) else { return Return(0) };
                match self.word(event + 4) {
                    READY => {
                        self.set_word(event + 4, ENABLED);
                        Return(1)
                    }
                    ENABLED if n == 0x10A => Again,
                    _ => Return(0),
                }
            }
            0x120 => {
                self.take_back(a0, a1);
                Go
            }
            0x204 => Return(self.free_event().unwrap_or(NONE)),
            // ---------------------------------------------- threads
            0x10E => {
                let Some(slot) = self.free_thread() else { return Return(NONE) };
                let thread = self.word(at::TCB) + slot * THREAD_SIZE;
                self.set_word(thread, 0x4000);
                self.set_word(thread + 4, 0x1000);
                self.set_word(thread + tcb::EPC, a0);
                for (r, v) in [(28, a2), (29, a1), (30, a1)] {
                    self.set_word(thread + tcb::REGISTERS + 4 * r, v);
                }
                Return(0xFF00_0000 | slot)
            }
            0x10F => {
                if let Some(thread) = self.thread_of(a0) {
                    self.set_word(thread, 0x1000);
                }
                Return(1)
            }
            0x110 => {
                let Some(to) = self.thread_of(a0) else { return Return(0) };
                self.change_thread(to)
            }
            0x205 => Return(self.free_thread().unwrap_or(NONE)),
            // ---------------------------------------------- exceptions
            0x117 => self.return_from_exception(),
            0x118 => Return(self.reset_hook()),
            0x119 => {
                self.set_word(var::HOOK, a0);
                Go
            }
            0x202 => {
                self.enqueue(a0, a1);
                Return(0)
            }
            0x203 => Return(self.dequeue(a0, a1)),
            0x207 => {
                self.install_exception_vector();
                Go
            }
            0x20D => {
                self.set_word(var::DEFAULT_ACKS + 4 * a0.min(10), a1);
                Go
            }
            0x156 => Return(at::TABLES[2]),
            0x157 => Return(at::TABLES[1]),
            // ---------------------------------------------- controllers
            0x112 => {
                for (i, v) in [a0, a1, a2, a3].into_iter().enumerate() {
                    self.set_word(var::PAD_BUFFERS + 4 * i as u32, v);
                }
                for (buffer, size) in [(a0, a1), (a2, a3)] {
                    if buffer != 0 {
                        (0..size.min(0x100)).for_each(|i| self.set_byte(buffer + i, 0));
                    }
                }
                self.set_word(var::PADS_ENABLED, 1);
                Return(1)
            }
            0x113 | 0x14B => self.start_pads(),
            0x114 | 0x14C => {
                self.dequeue(2, Self::pads_element());
                self.set_word(var::PADS_STARTED, 0);
                self.end_critical_section();
                Return(1)
            }
            0x115 => {
                if a0 & !1 != 0x2000_0000 {
                    return Return(0);
                }
                for (i, v) in [var::HIDDEN_PADS, 0x22, var::HIDDEN_PADS + 0x22, 0x22].into_iter().enumerate() {
                    self.set_word(var::PAD_BUFFERS + 4 * i as u32, v);
                }
                self.set_bytes(var::HIDDEN_PADS, &[0; 0x44]);
                self.set_word(var::PAD_BUTTONS, a1);
                self.set_word(var::PADS_ENABLED, 1);
                _ = self.start_pads();
                Return(2)
            }
            0x116 => {
                let v = self.pad_buttons();
                let to = self.word(var::PAD_BUTTONS);
                self.set_word(to, v);
                Return(v)
            }
            0x15B => {
                let was = self.word(var::PADS_ACK);
                self.set_word(var::PADS_ACK, a0);
                Return(was)
            }
            0x14A => {
                self.set_word(var::PADS_ENABLED, a0);
                self.set_word(var::NO_CARDS, 0);
                self.set_word(var::CARD_TURN, 0);
                // A place for what games add to the handling of a card's acknowledgements.
                let early = kernel::image().label("early_card");
                for (i, w) in
                    [0x3C02_0000 | early >> 16, 0x2442_0000 | early & 0xFFFF, 0x0040_F809, 0].iter().enumerate()
                {
                    self.set_word(at::HANDLER + 0x70 + 4 * i as u32, *w);
                }
                self.flush_cache();
                Go
            }
            // ---------------------------------------------- characters
            0x151 => Return(font::address(a0 as u16).unwrap_or(NONE)),
            0x153 => Return(font::number_of_kind(a0 as u16).unwrap_or(a0 & 0xFFFF)),
            _ => self.file_function(n, [a0, a1, a2]),
        }
    }

    /// The registers that a function changes go by their addresses.
    pub(super) fn register(&mut self, addr: u32, v: u32) {
        _ = self.board.at_once(|b| b.write(addr, Size::Word, v));
    }

    // ------------------------------------------------------------------ strings

    fn string_function(&mut self, n: u32, [a0, a1, a2]: [u32; 3]) -> Then {
        let signed = |c: Option<&u8>| i32::from(c.copied().unwrap_or(0) as i8);
        Return(match n {
            0x15 | 0x16 | 0x19 | 0x1A => {
                if a0 == 0 || a1 == 0 {
                    return Return(0);
                }
                let mut text = self.string(a1);
                match n {
                    0x15 | 0x16 => {
                        let there = self.string(a0).len() as u32;
                        let end = a0.wrapping_add(there);
                        self.takes_each(there, (4, 4), (17, 31));
                        if n == 0x16 {
                            text.truncate((a2 as i32).max(0) as usize);
                        }
                        self.takes_each(text.len() as u32, (if n == 0x15 { 5 } else { 8 }, 12), (0, 0));
                        text.push(0);
                        self.set_bytes(end, &text);
                    }
                    0x19 => {
                        self.takes_each(text.len() as u32, (5, 12), (13, 27));
                        text.push(0);
                        self.set_bytes(a0, &text);
                    }
                    _ => {
                        text.resize((a2 as i32).clamp(0, 0x20_0000) as usize, 0);
                        self.takes_each(text.len() as u32, (8, 12), (10, 15));
                        self.set_bytes(a0, &text);
                    }
                }
                a0
            }
            0x17 | 0x18 => {
                if a0 == 0 || a1 == 0 {
                    return Return(i32::from(a0 != 0).wrapping_sub(i32::from(a1 != 0)) as u32);
                }
                let (mut a, mut b) = (self.string(a0), self.string(a1));
                if n == 0x18 {
                    a.truncate((a2 as i32).max(0) as usize);
                    b.truncate((a2 as i32).max(0) as usize);
                }
                let len = a.len().max(b.len());
                let at = (0..len).find(|&i| a.get(i) != b.get(i));
                let looked = at.unwrap_or(len) as u32;
                self.takes_each(
                    looked,
                    (if n == 0x17 { 7 } else { 10 }, 8),
                    if n == 0x17 { (14, 23) } else { (14, 15) },
                );
                at.map_or(0, |i| signed(a.get(i)).wrapping_sub(signed(b.get(i))) as u32)
            }
            0x1B => {
                let len = self.string(a0).len() as u32;
                self.takes_each(len, (4, 4), (9, 19));
                len
            }
            0x1C..=0x1F => {
                if a0 == 0 {
                    return Return(0);
                }
                let mut text = self.string(a0);
                text.push(0);
                let is_it = |c: &u8| *c == a1 as u8;
                let at = if n & 1 == 0 { text.iter().position(is_it) } else { text.iter().rposition(is_it) };
                match n & 1 {
                    0 => self.takes_each(at.unwrap_or(text.len() - 1) as u32, (7, 4), (13, 19)),
                    _ => self.takes_each(text.len() as u32 - 1, (11, 8), (18, 23)),
                }
                at.map_or(0, |i| a0 + i as u32)
            }
            0x20 => {
                let (text, list) = (self.string(a0), self.string(a1));
                self.takes(10, 23);
                self.takes_search(&text, &list, [(10, 8), (8, 8)], |found| found.is_some());
                match text.iter().position(|c| list.contains(c)) {
                    Some(i) => a0 + i as u32,
                    None if text.is_empty() => 0,
                    None => a0,
                }
            }
            0x21 | 0x22 => {
                let (text, list) = (self.string(a0), self.string(a1));
                self.takes(8, 23);
                let each = if n == 0x22 { [(10, 8), (12, 12)] } else { [(14, 12), (8, 8)] };
                self.takes_search(&text, &list, each, |found| found.is_some() == (n == 0x22));
                text.iter().position(|c| list.contains(c) == (n == 0x22)).unwrap_or(text.len()) as u32
            }
            0x23 => self.next_token(a0, a1),
            0x24 => {
                let (text, part) = (self.string(a0), self.string(a1));
                // After a part that matched only at first, it goes on behind that.
                let (mut i, mut matched) = (0, 0);
                self.takes(8, 19);
                while matched < part.len() && i < text.len() {
                    matched = if text[i] == part[matched] { matched + 1 } else { 0 };
                    self.takes(if matched > 0 { 14 } else { 10 }, if matched > 0 { 12 } else { 8 });
                    i += 1;
                }
                // Nothing is in no text, and a single character is where the text starts.
                match matched {
                    0 => 0,
                    _ if matched < part.len() => 0,
                    1 => a0,
                    _ => a0 + (i - matched) as u32,
                }
            }
            0x29 | 0x2D => {
                if a0 == 0 || a1 == 0 {
                    return Return(0);
                }
                let len = if a2 as i32 <= 0 { 0 } else { a2.min(0x20_0000) };
                let at = (0..len).find(|&i| self.byte(a0.wrapping_add(i)) != self.byte(a1.wrapping_add(i)));
                self.takes_each(at.unwrap_or(len), (8, 8), (13, 15));
                // It returns the difference of the bytes after those that differ.
                at.map_or(0, |i| {
                    let (a, b) = (self.byte(a0.wrapping_add(i + 1)), self.byte(a1.wrapping_add(i + 1)));
                    (i32::from(a) - i32::from(b)) as u32
                })
            }
            0x2C => {
                if a0 == 0 || a2 as i32 <= 0 {
                    return Return(a0);
                }
                let backward = a0 >= a1.wrapping_add(a2);
                let len = a2.min(0x20_0000);
                self.takes_each(len, (6, 12), (if backward { 13 } else { 9 }, 15));
                if backward {
                    // One byte too many.
                    for i in (0..=len).rev() {
                        let v = self.byte(a1.wrapping_add(i));
                        self.set_byte(a0.wrapping_add(i), v);
                    }
                } else {
                    for i in 0..len {
                        let v = self.byte(a1.wrapping_add(i));
                        self.set_byte(a0.wrapping_add(i), v);
                    }
                }
                a0
            }
            _ => {
                if a0 == 0 || a2 as i32 <= 0 {
                    return Return(0);
                }
                let len = a2.min(0x20_0000);
                let at = (0..len).find(|&i| self.byte(a0.wrapping_add(i)) == a1 as u8);
                self.takes_each(at.unwrap_or(len), (6, 4), (9, 15));
                at.map_or(0, |i| a0.wrapping_add(i))
            }
        })
    }

    /// strtok, which works on a copy of the string. Of separators after each other, a list of several takes
    /// the first alone, so that an empty token follows; a list of one takes them all, and the character after them.
    fn next_token(&mut self, text: u32, list: u32) -> u32 {
        if text != 0 {
            let mut copy = self.string(text);
            copy.truncate(255);
            copy.push(0);
            self.set_bytes(var::TOKENS, &copy);
            self.set_word(var::TOKEN, var::TOKENS);
        }
        let list = self.string(list);
        let start = self.word(var::TOKEN);
        if start == 0 {
            return 0;
        }
        let rest = self.string(start);
        if rest.is_empty() {
            self.set_word(var::TOKEN, 0);
            return 0;
        }
        let next = match rest.iter().position(|c| list.contains(c)) {
            Some(end) => {
                let separators = match list[..] {
                    [one] => rest[end..].iter().take_while(|&&c| c == one).count() + 1,
                    _ => 1,
                };
                self.set_bytes(start + end as u32, &vec![0; separators]);
                end + separators
            }
            None => rest.len(),
        };
        self.set_word(var::TOKEN, start + next.min(rest.len()) as u32);
        start
    }

    /// The number that the string at `addr` starts with, and the address after it.
    fn parse_number(&mut self, addr: u32, base: u32, signed: bool, octal: Octal) -> (u32, u32) {
        if addr == 0 {
            return (0, 0);
        }
        let text = self.string(addr);
        let mut i = text.iter().take_while(|&&c| matches!(c, 9..=13 | b' ')).count();
        // Each sign turns the number around.
        let signs = if signed { text[i..].iter().take_while(|&&c| c == b'-').count() } else { 0 };
        let negative = signs % 2 != 0;
        i += signs;
        let mut base = if (2..=36).contains(&base) { base } else { 10 };
        let at = |i: usize| text.get(i).map_or(0, u8::to_ascii_lowercase);
        match (at(i), at(i + 1)) {
            (b'0', b'x') => (base, i) = (16, i + 2),
            (b'0', b'b') => (base, i) = (2, i + 2),
            (b'o', _) if octal == Octal::Letter => (base, i) = (8, i + 1),
            (b'0', _) if octal == Octal::Zero => (base, i) = (8, i + 1),
            _ => {}
        }
        let mut v = 0u32;
        while let Some(digit) = char::from(at(i)).to_digit(base) {
            v = v.wrapping_mul(base).wrapping_add(digit);
            i += 1;
        }
        (if negative { v.wrapping_neg() } else { v }, addr.wrapping_add(i as u32))
    }

    // ------------------------------------------------------------------ the heap

    /// Has a block of `heap` for `size` bytes, or 0 or [`NONE`]. Where it puts one matters to programs that write
    /// behind theirs, and so do the words between them.
    pub(super) fn allocate(&mut self, heap: Heap, size: u32) -> u32 {
        let before = self.time;
        let block = self.place(heap, size.wrapping_add(3) & !3);
        if heap == Heap::Kernel {
            // The time is that of the program's, whose code is in ROM.
            self.time = before;
        }
        block
    }

    /// [`Kernel::allocate`] for whole words.
    fn place(&mut self, heap: Heap, size: u32) -> u32 {
        let (top_at, last_at) = match heap {
            Heap::Program => (var::HEAP_TOP, var::HEAP_LAST),
            Heap::Kernel => (var::KERNEL_HEAP_TOP, var::KERNEL_HEAP_LAST),
        };
        let (first, top, end) = self.bounds(heap);
        let last = self.word(last_at).max(first);
        self.takes(43, 91);
        let mut found = self.fit(last..top, top, size).or_else(|| self.fit(first..last, top, size));
        if found.is_none() {
            let highest = self.blocks(first..top).last();
            let is_free = highest.is_some_and(|(_, head)| head & 1 != 0);
            let larger = u64::from(top) + u64::from(size) + 4;
            if larger > u64::from(end) {
                self.takes(69, 40);
                self.set_word(last_at, highest.filter(|_| is_free).map_or(first, |(block, _)| block));
                return if highest.is_none() || is_free { 0 } else { NONE };
            }
            self.takes(if highest.is_some() { 100 } else { 70 }, 85);
            self.set_word(top_at, larger as u32);
            self.set_word(larger as u32, HEAP_TOP);
            // A free block before it grows.
            found = Some(match highest {
                Some((block, head)) if is_free => (block, head.wrapping_add(4 + size)),
                _ => (top, size | 1),
            });
        }
        let Some((block, head)) = found else { return 0 };
        let there = head & !3;
        if there > size {
            self.set_word(block.wrapping_add(4 + size), (there - size - 4) | 1);
        }
        self.set_word(block, size);
        self.set_word(last_at, block);
        block + 4
    }

    /// Where a heap starts, where its blocks end, and how far they may go.
    fn bounds(&mut self, heap: Heap) -> (u32, u32, u32) {
        // States of before heaps grew have no second: all of a program's was blocks, and nothing of the kernel's.
        match heap {
            Heap::Program => {
                let [first, top, end] = [var::HEAP, var::HEAP_TOP, var::HEAP_END].map(|variable| self.word(variable));
                (first, if top == 0 { end } else { top }, end)
            }
            Heap::Kernel => {
                let first = self.word(var::KERNEL_HEAP) | UNCACHED;
                (first, self.word(var::KERNEL_HEAP_TOP).max(first), 0x1_0000 | UNCACHED)
            }
        }
    }

    /// Makes a block of the program's heap smaller or larger, where it is if there is room behind it: its address.
    /// The original has the free blocks after it larger than they are then, and the program's next ones in them.
    fn resize(&mut self, block: u32, size: u32) -> u32 {
        let rounded = size.wrapping_add(3) & !3;
        let (_, top, end) = self.bounds(Heap::Program);
        let old = self.word(block.wrapping_sub(4)) & !3;
        self.takes(59, 103);
        let mut there = old;
        while there < rounded {
            let next = u64::from(block) + u64::from(there);
            if next == u64::from(top) {
                let larger = u64::from(block) + u64::from(rounded);
                if larger > u64::from(end) {
                    break;
                }
                self.set_word(var::HEAP_TOP, larger as u32);
                self.set_word(larger as u32, HEAP_TOP);
                there = rounded;
                break;
            }
            let after = if next < u64::from(top) { self.word(next as u32) } else { 0 };
            if after & 1 == 0 {
                break;
            }
            there = there.saturating_add(4).saturating_add(after & !3);
        }
        if there >= rounded {
            if there > rounded {
                self.set_word(block.wrapping_add(rounded), (there - rounded - 4) | 1);
            }
            self.set_word(block.wrapping_sub(4), rounded);
            return block;
        }
        let new = self.allocate(Heap::Program, size);
        if is_block(new) {
            let bytes = self.bytes(block, old);
            self.takes_each(old, (6, 12), (7, 15));
            self.set_bytes(new, &bytes);
            self.free(block);
        }
        new
    }

    /// The first of a heap's `blocks` that is free and has `size` bytes, together with free ones after it.
    fn fit(&mut self, blocks: Range<u32>, top: u32, size: u32) -> Option<(u32, u32)> {
        let mut block = blocks.start;
        while block < blocks.end {
            self.takes(19, 20);
            let mut head = self.word(block);
            if head & 1 != 0 {
                while head & !3 < size {
                    let next = after(block, head)?;
                    let more = if next < top { self.word(next) } else { 0 };
                    if more & 1 == 0 {
                        break;
                    }
                    head = head.wrapping_add(4 + (more & !3));
                    self.set_word(block, head);
                }
                if head & !3 >= size {
                    return Some((block, head));
                }
            }
            block = after(block, head)?;
        }
        None
    }

    /// The blocks of a heap in a part of it, with the words before them.
    fn blocks(&mut self, part: Range<u32>) -> impl Iterator<Item = (u32, u32)> {
        let mut next = Some(part.start);
        std::iter::from_fn(move || {
            let block = next.filter(|&block| block < part.end)?;
            let head = self.word(block);
            next = after(block, head);
            Some((block, head))
        })
    }

    fn free(&mut self, block: u32) {
        let head = self.word(block.wrapping_sub(4));
        self.set_word(block.wrapping_sub(4), head | 1);
    }

    // ------------------------------------------------------------------ printing

    /// Prints what `write` appends to the text that it is given, which has what the program printed
    /// before; what `write` returns.
    fn print_by(&mut self, write: impl FnOnce(&mut Self, &mut Vec<u8>) -> u32) -> u32 {
        let mut out = std::mem::take(&mut self.board.tty);
        let from = out.len();
        let v = write(self, &mut out);
        self.takes_output(&out[from..]);
        self.board.tty = out;
        self.board.printed(from);
        v
    }

    /// Appends what printf prints for the text at `addr` and the arguments after it to `out`.
    /// How many characters its conversions made, which printf returns: those between them do not count.
    fn format(&mut self, addr: u32, out: &mut Vec<u8>) -> u32 {
        let mut text = std::mem::take(&mut self.board.format);
        text.clear();
        self.append_string(addr, &mut text);
        self.takes_text(0);
        let count = self.format_text(&text, out);
        self.board.format = text;
        count
    }

    /// [`Kernel::format`] for `text`.
    fn format_text(&mut self, text: &[u8], out: &mut Vec<u8>) -> u32 {
        let mut count = 0;
        let mut next = 1;
        let mut i = 0;
        loop {
            let plain = up_to(&text[i..], b'%');
            out.extend_from_slice(&text[i..i + plain]);
            self.takes_each(plain as u32, (22, 10), (0, 0));
            i += plain + 1;
            if i > text.len() {
                return count;
            }
            let conversion = i;
            let mut argument = |k: &mut Self| {
                next += 1;
                k.arg(next - 1)
            };
            let (mut left, mut zeros, mut plus, mut space, mut alternate) = (false, false, false, false, false);
            let (mut short, mut long, mut width, mut precision) = (false, false, 0, None);
            let mut number = |k: &mut Self, i: &mut usize| {
                if text.get(*i) == Some(&b'*') {
                    *i += 1;
                    return argument(k) as i32;
                }
                let digits = text[*i..].iter().take_while(|c| c.is_ascii_digit());
                *i += digits.clone().count();
                digits.fold(0i32, |v, c| v.wrapping_mul(10).wrapping_add(i32::from(c - b'0')))
            };
            // They come in any order.
            while let Some(c) = text.get(i) {
                match c {
                    b'1'..=b'9' | b'*' => {
                        width = number(self, &mut i);
                        continue;
                    }
                    b'.' => {
                        i += 1;
                        // A negative one, which is an argument, is none.
                        precision = usize::try_from(number(self, &mut i)).ok();
                        continue;
                    }
                    b'-' => left = true,
                    b'0' => zeros = true,
                    b'+' => plus = true,
                    b' ' => space = true,
                    b'#' => alternate = true,
                    b'h' => short = true,
                    b'l' | b'L' => long = true,
                    _ => break,
                }
                i += 1;
            }
            let short = short && !long;
            if width < 0 {
                (left, width) = (true, width.wrapping_neg());
            }
            let Some(&kind) = text.get(i) else { return count };
            self.takes_each((i - conversion) as u32, (20, 2), (0, 0));
            i += 1;
            let mut sign = "";
            // What the sign and the spaces go around.
            let body = out.len();
            match kind {
                b'c' => out.push(argument(self) as u8),
                b's' => {
                    match argument(self) {
                        0 => out.extend_from_slice(b"(null)"),
                        at => self.append_string(at, out),
                    }
                    out.truncate(body.saturating_add(precision.unwrap_or(usize::MAX)));
                }
                b'd' | b'i' | b'D' => {
                    let v = argument(self) as i32;
                    let v = if short { i32::from(v as i16) } else { v };
                    sign = match v {
                        ..0 => "-",
                        _ if plus => "+",
                        _ if space => " ",
                        _ => "",
                    };
                    append_number::<10>(out, v.unsigned_abs(), b'a');
                }
                b'u' | b'U' | b'o' | b'O' | b'x' | b'X' | b'p' => {
                    let v = argument(self);
                    let v = if short { v as i16 as u32 } else { v };
                    match kind {
                        b'u' | b'U' => append_number::<10>(out, v, b'a'),
                        b'o' | b'O' => {
                            out.extend((alternate && v != 0).then_some(b'0'));
                            append_number::<8>(out, v, b'a');
                        }
                        b'X' => {
                            sign = if alternate && v != 0 { "0X" } else { "" };
                            append_number::<16>(out, v, b'A');
                        }
                        _ => {
                            sign = if alternate && v != 0 && kind == b'x' { "0x" } else { "" };
                            append_number::<16>(out, v, b'a');
                        }
                    }
                }
                b'n' => {
                    let to = argument(self);
                    self.set_word(to, count);
                    continue;
                }
                c => {
                    self.takes(57, 34);
                    out.push(c);
                    count += 1;
                    continue;
                }
            }
            let is_number = !matches!(kind, b'c' | b's');
            let made = (out.len() - body) as u32;
            match kind {
                b'c' => self.takes(110, 130),
                b's' => self.takes_each(made, (20, 14), (114, 116)),
                b'x' | b'X' | b'p' => self.takes_each(made, (27, 24), (114, 132)),
                _ => self.takes_each(made, (27, 24), (107, 132)),
            }
            if precision == Some(0) && out[body..] == *b"0" && is_number {
                out.pop();
            }
            let width = (width as usize).min(0x1000);
            let mut least = if is_number { precision.unwrap_or(0).min(0x1000) } else { 0 };
            if is_number && zeros && !left && precision.is_none() {
                least = width;
            }
            let zeros_before_text = zeros && !is_number;
            let len = out.len() - body;
            let zeros = least.saturating_sub(sign.len() + len);
            let spaces = width.saturating_sub(sign.len() + zeros + len);
            if left {
                out.resize(out.len() + spaces, b' ');
            }
            let front = if left { 0 } else { spaces };
            let before = front + sign.len() + zeros;
            if before > 0 {
                let end = out.len();
                out.resize(end + before, b' ');
                out.copy_within(body..end, body + before);
                let (spaces, rest) = out[body..][..before].split_at_mut(front);
                let (signs, zeros) = rest.split_at_mut(sign.len());
                spaces.fill(if zeros_before_text { b'0' } else { b' ' });
                signs.copy_from_slice(sign.as_bytes());
                zeros.fill(b'0');
            }
            let all = (out.len() - body) as u32;
            self.takes_each(all - made.min(all), (20, 10), (0, 0));
            count += all;
        }
    }

    // ------------------------------------------------------------------ programs

    /// LoadTest(file, header), Load(file, header) and LoadExec(file, stack, offset).
    fn load_file(&mut self, n: u32, [name, a1, a2]: [u32; 3]) -> Then {
        // The search for the file, which tells how long it takes, is not for each time either.
        if self.is_busy() {
            return Again;
        }
        let path = self.text(name);
        let found = match self.program_file(&path, n == 0x41) {
            Ok(found) => found,
            Err(busy) => return busy,
        };
        if let Some((disc, place)) = &found
            && n != 0x51
            && place.1 >= HEADER as u32
            && let Some(head) = disc.read_file((place.0, HEADER as u32))
        {
            // It may be of anything else than a program.
            for (i, w) in head[..].chunks_exact(4).skip(4).take(0x3C / 4).enumerate() {
                let w = u32::from_le_bytes(w.try_into().expect("four bytes"));
                self.set_word(a1.wrapping_add(4 * i as u32), w);
            }
            if n == 0x42 {
                self.load(disc, *place, Header::of_sector);
            }
            return Return(1);
        }
        if n != 0x51 {
            return Return(0);
        }
        match found.and_then(|(disc, place)| self.load(&disc, place, Header::of_sector)) {
            Some(Ok(header)) => {
                let stack = if a1 != 0 { a1.wrapping_add(a2) } else { header.stack };
                self.start(&header, stack, [1, 0]);
                Go
            }
            problem => {
                let why = problem.and_then(Result::err).map_or(String::new(), |why| format!(": {why}"));
                self.print(&format!("BIOS: cannot start {path}{why}\n"));
                self.cpu.jump(kernel::image().label("over"));
                Go
            }
        }
    }

    // ------------------------------------------------------------------ the GPU

    fn gpu(&mut self, register: u32, v: u32) {
        self.register(register, v);
        self.board.clock += 4;
    }

    /// Whether no transfer runs and the GPU takes a command, as gpu_sync waits for.
    fn gpu_is_ready(&mut self) -> bool {
        let status = self.board.peek_word(GP1);
        if status >> 29 & 3 != 0 {
            if self.board.peek_word(0x1F80_10A8) & 1 << 24 != 0 || status & 1 << 28 == 0 {
                return false;
            }
            self.gpu(GP1, 0x0400_0000);
        }
        status & 1 << 28 != 0
    }

    fn gpu_dma(&mut self, from: u32, blocks: u32, control: u32) {
        self.gpu(GP1, 0x0400_0002);
        let priorities = self.board.peek_word(0x1F80_10F0);
        self.register(0x1F80_10F0, priorities | 0x800);
        self.register(0x1F80_10A0, from);
        self.register(0x1F80_10A4, blocks);
        self.register(0x1F80_10A8, control);
    }

    // ------------------------------------------------------------------ events and threads

    /// Has an event wait again that was delivered, but that the program did not see yet.
    pub(super) fn take_back(&mut self, class: u32, spec: u32) {
        let (first, size) = (self.word(at::EVCB), self.word(at::EVCB + 4));
        for event in (first..first + size).step_by(EVENT_SIZE as usize) {
            let found = [0, 4, 8, 12].map(|o| self.word(event + o));
            if found == [class, READY, spec, ENABLED] {
                self.set_word(event + 4, ENABLED);
            }
        }
    }

    fn free_event(&mut self) -> Option<u32> {
        let (first, size) = (self.word(at::EVCB), self.word(at::EVCB + 4));
        (0..size / EVENT_SIZE).find(|i| self.word(first + i * EVENT_SIZE + 4) == 0)
    }

    fn event(&mut self, handle: u32) -> Option<u32> {
        let (first, size) = (self.word(at::EVCB), self.word(at::EVCB + 4));
        let at = (handle & 0xFFFF) * EVENT_SIZE;
        (at < size).then_some(first + at)
    }

    fn free_thread(&mut self) -> Option<u32> {
        let (first, size) = (self.word(at::TCB), self.word(at::TCB + 4));
        (0..size / THREAD_SIZE).find(|i| self.word(first + i * THREAD_SIZE) == 0x1000)
    }

    fn thread_of(&mut self, handle: u32) -> Option<u32> {
        let (first, size) = (self.word(at::TCB), self.word(at::TCB + 4));
        let at = (handle & 0xFFFF) * THREAD_SIZE;
        (at < size).then_some(first + at)
    }

    /// ChangeTh, which the original does with an exception: this thread goes on after the call
    /// when another changes back.
    fn change_thread(&mut self, to: u32) -> Then {
        let from = self.thread();
        self.cpu.r[2] = 1;
        for i in 1..32 {
            self.set_word(from + tcb::REGISTERS + 4 * i, self.cpu.r[i as usize]);
        }
        let sr = self.cpu.cop0.sr;
        for (at, v) in [
            (tcb::EPC, self.cpu.pc),
            (tcb::HI, self.cpu.hi),
            (tcb::LO, self.cpu.lo),
            (tcb::SR, sr & !0x3F | (sr << 2 & 0x3C)),
        ] {
            self.set_word(from + at, v);
        }
        let pcb = self.word(at::PCB);
        self.set_word(pcb, to);
        self.return_from_exception()
    }

    // ------------------------------------------------------------------ controllers

    fn start_pads(&mut self) -> Then {
        let element = Self::pads_element();
        self.dequeue(2, element);
        self.enqueue(2, element);
        self.set_word(var::PADS_STARTED, 1);
        self.set_word(var::PADS_ACK, 1);
        self.board.irq.status &= !1;
        self.board.irq.mask |= 1;
        self.end_critical_section();
        Return(1)
    }

    /// Lets interrupts through, as the original does at the end of some functions, even if they were not before.
    fn end_critical_section(&mut self) {
        self.cpu.cop0.sr |= 0x401;
    }

    /// Fills the programs' buffers with what the controllers say.
    pub(super) fn read_pads(&mut self) {
        let mut answers = 0;
        for port in 0..2 {
            let buffer = self.word(var::PAD_BUFFERS + 8 * port);
            let output = self.word(var::PAD_OUTPUT + 8 * port);
            let motors = if output != 0 { self.bytes(output, 2) } else { vec![0; 2] };
            let state = self.board.controllers.poll(port as usize, [motors[0], motors[1]]);
            answers += state.as_ref().map_or(0, |state| state.len());
            if buffer == 0 {
                continue;
            }
            match state {
                Some(state) => {
                    self.set_byte(buffer, 0);
                    self.set_bytes(buffer + 1, &state);
                }
                None => self.set_byte(buffer, 0xFF),
            }
        }
        self.takes_controllers(answers);
        let to = self.word(var::PAD_BUTTONS);
        if to != 0 {
            let v = self.pad_buttons();
            self.set_word(to, v);
        }
    }

    /// The buttons of both digital controllers, as PAD_dr has them.
    fn pad_buttons(&mut self) -> u32 {
        let mut v = 0;
        for port in 0..2 {
            let at = var::HIDDEN_PADS + 0x22 * port;
            let state = self.bytes(at, 4);
            let buttons = if state[0] == 0 && state[1] == 0x41 { [state[3], state[2]] } else { [0xFF; 2] };
            v |= u32::from(u16::from_le_bytes(buttons)) << (16 * port);
        }
        v
    }

    /// The control block of an open file.
    pub(super) fn file(&mut self, handle: u32) -> Option<u32> {
        let file = var::FILES + (handle & 0xFF) * FILE_SIZE;
        (handle < 16 && self.word(file) != 0).then_some(file)
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::sync::Arc;

    use ok_disc::testing::iso;
    use ok_disc::{Disc, LEAD_IN, When};

    use super::super::files;
    use super::*;
    use crate::arena::RAM_SIZE;
    use crate::cdrom::{Cdrom, DATA_MODE};
    use crate::exe::Exe;
    use crate::system::{PlayStation, Setup};
    use crate::testing::Rng;

    #[test]
    fn what_a_program_has_cleared_is_words() {
        const AT: u32 = 0x8001_0000;
        for (from, len) in [(0, 0), (0, 1), (0, 4), (4, 9), (3, 5), (2, 0x1000), (0x1001, 0x1002)] {
            let mut console = PlayStation::new(Setup::default()).unwrap();
            console.bus.arena.ram_mut().fill(0xFF);
            let mut expected = console.bus.arena.ram().to_vec();
            for i in (0..len).step_by(4) {
                expected[(AT as usize & 0x1F_FFFF) + ((from + i) & !3)..][..4].fill(0);
            }
            let header = Header { clear: (AT + from as u32, len as u32), ..Header::default() };
            Kernel { cpu: &mut console.cpu, board: &mut console.bus, time: 0 }.clear(&header);
            assert!(console.bus.arena.ram()[..] == expected, "{len:X} bytes at {from:X}");
            assert_eq!((console.bus.clock, console.bus.stored), (0, 0));
        }
    }

    /// Its file is not read whole for that, as [`Exe::parse`] has it.
    #[test]
    fn a_program_is_loaded_from_the_disc_as_from_its_file() {
        let mut errors = 0;
        // Where it goes, the size that its header has, and the bytes that follow that.
        for (address, size, there) in [
            (0x8001_0000, 5 * 2048, 5 * 2048),
            (0x0001_0123, 5000, 5000),
            (0x801F_F800, 5 * 2048, 5 * 2048),
            (0xA001_0000, 5 * 2048, 4 * 2048 + 1),
            (0x8001_0000, 5 * 2048, 4 * 2048),
            (0x8001_0000, 100, 4 * 2048),
            (0x8001_0000, 0, 0),
            (0x8001_0000, 1, 0),
        ] {
            let mut file: Vec<u8> = (0..HEADER + there).map(|i| (i / 7) as u8).collect();
            file[..8].copy_from_slice(b"PS-X EXE");
            for (at, v) in [(0x18, address), (0x1C, size)] {
                file[at..at + 4].copy_from_slice(&u32::to_le_bytes(v));
            }
            let image = iso(&[("A.EXE", &file)]);
            let cut = image[..image.len() - 2048].to_vec();
            for (image, is_whole) in [(image, true), (cut, false)] {
                let disc = Disc::from_bytes(image, DATA_MODE).unwrap();
                let mut console = PlayStation::new(Setup::default()).unwrap();
                console.bus.arena.ram_mut().fill(0xEE);
                console.bus.cache.tags.fill(1);
                let mut expected = console.bus.arena.ram().to_vec();
                let program = is_whole.then(|| {
                    let exe = Exe::parse(&file)?;
                    for (i, &byte) in exe.code.iter().enumerate() {
                        expected[(address as usize + i) % RAM_SIZE] = byte;
                    }
                    Ok(exe.header)
                });
                let mut kernel = Kernel { cpu: &mut console.cpu, board: &mut console.bus, time: 0 };
                assert_eq!(kernel.load(&disc, disc.find_file("A.EXE").unwrap(), Header::parse), program);
                assert!(console.bus.arena.ram()[..] == expected, "{size} of {there} bytes to {address:X}");
                let is_loaded = matches!(program, Some(Ok(_)));
                assert!(console.bus.cache.tags.iter().all(|&tag| (tag == 0) == is_loaded));
                errors += u32::from(matches!(program, Some(Err(_))));
            }
        }
        assert_eq!(errors, 2);
    }

    /// What a function reads once the drive's time is over is expected when that starts.
    #[test]
    fn what_is_read_of_a_disc_is_loaded_ahead() {
        const NAME: u32 = 0x8001_0000;
        const TO: u32 = 0x8002_0000;
        const PROGRAM: u32 = 0x8010_0000;
        let mut exe = vec![0x5A; crate::exe::HEADER + 5 * 2048];
        exe[..crate::exe::HEADER].fill(0);
        exe[..8].copy_from_slice(b"PS-X EXE");
        for (at, v) in [(0x10, PROGRAM), (0x18, PROGRAM), (0x1C, 5 * 2048)] {
            exe[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        let data: Vec<u8> = (0..5000).map(|i| (i / 7) as u8).collect();
        let disc = Disc::from_bytes(iso(&[("A.EXE", &exe), ("B.DAT", &data)]), DATA_MODE).unwrap();
        let (program, file) = (disc.find_file("A.EXE").unwrap(), disc.find_file("B.DAT").unwrap());
        let disc = Arc::new(disc);
        let mut console = PlayStation::new(Setup { discs: vec![disc.clone()], ..Setup::default() }).unwrap();
        // The first instruction has passed.
        console.bus.clock = 100;
        // Runs a function to its end: the cycles that it takes, its result, and what it read.
        let mut run = |n: u32, name: &str, arguments: [u32; 3], expected: Range<u32>| {
            let mut kernel = Kernel { cpu: &mut console.cpu, board: &mut console.bus, time: 0 };
            kernel.set_bytes(NAME, format!("{name}\0").as_bytes());
            let start = kernel.board.clock;
            let mut expected = expected;
            loop {
                kernel.cpu.r[4..7].copy_from_slice(&arguments);
                let then = kernel.function(n);
                assert_eq!(disc.expected(When::Later), expected, "function {n:X}");
                // It is told once.
                expected = 0..0;
                disc.expect(When::Later, 0..0);
                match then {
                    Again => kernel.board.clock += 100,
                    Return(v) => break (kernel.board.clock - start, v, kernel.bytes(TO, 5000)),
                    Go => break (kernel.board.clock - start, kernel.cpu.pc, Vec::new()),
                }
            }
        };
        // What it takes for parts of the disc after each other, by their first sectors and how many they are.
        let mut head = LEAD_IN;
        let mut lasts = |(clocks, v, _): &(u64, u32, Vec<u8>), own: u64, parts: &[(u32, u32)]| {
            let mut least = own;
            for &(first, sectors) in parts {
                least += files::READ + Cdrom::seek_time(head, first) + u64::from(sectors) * files::SECTOR;
                head = first + sectors - 1;
            }
            assert!((least..least + 100).contains(clocks), "{clocks} cycles, not {least}");
            *v
        };
        let of = |(first, size): (u32, u32)| first..first + size.div_ceil(2048);
        const SEARCH: u64 = files::SEARCH;
        const NOTHING_READ: u64 = SEARCH + files::STATUS;
        // The directory first, which the kernel has from then on.
        let parts = [(disc.find_file("").unwrap().0, 1), (program.0, 1)];
        let header = run(0x41, "cdrom:\\A.EXE;1", [NAME, TO, 0], program.0..program.0 + 1);
        assert_eq!(lasts(&header, SEARCH, &parts), 1);
        let parts = [(program.0, 1), (program.0 + 1, 5)];
        assert_eq!(lasts(&run(0x42, "cdrom:\\A.EXE;1", [NAME, TO, 0], of(program)), SEARCH, &parts), 1);
        assert_eq!(lasts(&run(0x51, "cdrom:\\A.EXE;1", [NAME, 0, 0], of(program)), SEARCH, &parts), PROGRAM);
        // What is not there ends the program if it is to start.
        assert_eq!(lasts(&run(0x42, "cdrom:\\C.EXE;1", [NAME, TO, 0], 0..0), NOTHING_READ, &[]), 0);
        let over = kernel::image().label("over");
        assert_eq!(lasts(&run(0x51, "cdrom:\\C.EXE;1", [NAME, 0, 0], 0..0), NOTHING_READ, &[]), over);
        let handle = lasts(&run(0x00, "cdrom:\\B.DAT;1", [NAME, 1, 0], 0..0), NOTHING_READ, &[]);
        run(0x01, "", [handle, 2048, 0], 0..0);
        let read = run(0x02, "", [handle, TO, 0x2000], file.0 + 1..file.0 + 3);
        assert_eq!(lasts(&read, 0, &[(file.0 + 1, 2)]), 5000 - 2048);
        assert!(read.2[..5000 - 2048] == data[2048..]);
        let read = run(0xA5, "", [2, file.0 - LEAD_IN, TO], file.0..file.0 + 2);
        assert_eq!(lasts(&read, 0, &[(file.0, 2)]), 2);
        assert!(read.2[..4096] == data[..4096]);
        // More than RAM has room for is not.
        let mut kernel = Kernel { cpu: &mut console.cpu, board: &mut console.bus, time: 0 };
        kernel.cpu.r[4..7].copy_from_slice(&[0x1000, 0, TO]);
        assert!(matches!(kernel.function(0xA5), Again));
        assert_eq!(disc.expected(When::Later), LEAD_IN..LEAD_IN + 1 + 1024);
    }

    #[test]
    fn a_byte_is_found_where_it_comes_first() {
        let mut rng = Rng(1);
        for i in 0..20_000 {
            let end = [0, b'%', b'\r', 0xFF][i % 4];
            // Those that differ from it by one or in the upper bit are the easiest to take for it.
            let others = [end ^ 1, end.wrapping_add(1), end.wrapping_sub(1), end ^ 0x80, end ^ 0x81];
            let bytes: Vec<u8> = (0..rng.next() % 40)
                .map(|_| if rng.next().is_multiple_of(20) { end } else { others[rng.next() as usize % 5] })
                .collect();
            let first = bytes.iter().position(|&b| b == end).unwrap_or(bytes.len());
            assert_eq!(up_to(&bytes, end), first, "{end:02X} in {bytes:02X?}");
        }
    }

    /// A state of before heaps grew has blocks to the end of the program's, and none in the kernel's.
    #[test]
    fn heaps_of_older_states_go_on() {
        const HEAP: u32 = 0x8004_0000;
        let mut console = PlayStation::new(Setup::default()).unwrap();
        // The first instruction has passed.
        console.bus.clock = 100;
        let mut kernel = Kernel { cpu: &mut console.cpu, board: &mut console.bus, time: 0 };
        for (at, v) in [
            (var::HEAP, HEAP),
            (var::HEAP_END, HEAP + 0xFC),
            (var::HEAP_TOP, 0),
            (var::HEAP_LAST, 0),
            (HEAP, 0x10),
            (HEAP + 0x14, 0xE4 | 1),
            (var::KERNEL_HEAP, 0xE4E4),
            (var::KERNEL_HEAP_TOP, 0),
            (var::KERNEL_HEAP_LAST, 0),
        ] {
            kernel.set_word(at, v);
        }
        assert_eq!(
            [0x80, 0x60, 0x10].map(|size| kernel.allocate(Heap::Program, size)),
            [HEAP + 0x18, HEAP + 0x9C, NONE]
        );
        kernel.free(HEAP + 4);
        assert_eq!(kernel.allocate(Heap::Program, 0x10), HEAP + 4);
        assert_eq!([0, 0].map(|_| kernel.allocate(Heap::Kernel, 8)), [0xA000_E4E8, 0xA000_E4F4]);
    }

    #[test]
    fn printf_prints_as_its_conversions_do_alone() {
        const FORMAT: u32 = 0x8001_0000;
        const STACK: u32 = 0x8002_0000;
        const TEXT: u32 = 0x8003_0000;
        const COUNT: u32 = 0x8004_0000;
        let mut rng = Rng(1);
        let mut console = PlayStation::new(Setup::default()).unwrap();
        // The first instruction has passed.
        console.bus.clock = 100;
        for i in 0..4000 {
            let (mut format, mut expected) = (String::new(), String::new());
            // What was printed before stays as it is.
            let before = &"printed"[..i % 8];
            let (mut arguments, mut count, mut counted) = (Vec::new(), 0, None);
            for _ in 0..rng.next() % 6 {
                let plain = &"plain\r text\r\n"[..rng.next() as usize % 14];
                format += plain;
                expected += plain;
                let v = rng.next() >> (rng.next() % 32);
                let v = if rng.next().is_multiple_of(4) { v.wrapping_neg() } else { v };
                let mut flag = |c: &'static str| if rng.next().is_multiple_of(4) { c } else { "" };
                let (left, zeros, plus, space, alternate) = (flag("-"), flag("0"), flag("+"), flag(" "), flag("#"));
                let short = flag("h");
                let mut number = |most: u32| (!rng.next().is_multiple_of(3)).then(|| (rng.next() % most) as usize);
                let (width, precision) = (number(20), number(14));
                let kind = char::from(b"diuoxXpcs%n"[rng.next() as usize % 11]);
                format += &format!("%{left}{zeros}{plus}{space}{alternate}");
                // Some widths are arguments.
                match width {
                    Some(w) if rng.next().is_multiple_of(4) => {
                        format.push('*');
                        arguments.push(w as u32);
                    }
                    // A zero would be a flag.
                    Some(w @ 1..) => format += &w.to_string(),
                    _ => {}
                }
                format += &precision.map_or_else(String::new, |p| format!(".{p}"));
                format += short;
                format.push(kind);
                if kind == '%' {
                    expected.push('%');
                    count += 1;
                    continue;
                }
                if kind == 'n' {
                    counted = Some(count);
                    arguments.push(COUNT);
                    continue;
                }
                let signed = if short.is_empty() { v as i32 } else { i32::from(v as i16) };
                let v32 = signed as u32;
                let prefixed = |prefix| if !alternate.is_empty() && v32 != 0 { prefix } else { "" };
                let (sign, digits) = match kind {
                    'd' | 'i' if signed < 0 => ("-", v32.wrapping_neg().to_string()),
                    'd' | 'i' if !plus.is_empty() => ("+", v32.to_string()),
                    'd' | 'i' => (space, v32.to_string()),
                    'u' => ("", v32.to_string()),
                    'o' => (prefixed("0"), format!("{v32:o}")),
                    'X' => (prefixed("0X"), format!("{v32:X}")),
                    'x' => (prefixed("0x"), format!("{v32:x}")),
                    'p' => ("", format!("{v32:x}")),
                    'c' => ("", char::from(b'a' + v as u8 % 26).to_string()),
                    _ if v % 8 == 0 => ("", "(null)".to_owned()),
                    _ => ("", "a string"[v as usize % 8..].to_owned()),
                };
                arguments.push(match kind {
                    'c' => v & !0xFF | u32::from(digits.as_bytes()[0]),
                    's' if v % 8 == 0 => 0,
                    's' => TEXT + v % 8,
                    _ => v,
                });
                let (width, is_number) = (width.unwrap_or(0), !matches!(kind, 'c' | 's'));
                let zeros = !zeros.is_empty() && left.is_empty();
                // The least characters of a number, its sign or prefix among them.
                let number = |least: usize| format!("{sign}{digits:0>0$}", least.saturating_sub(sign.len()));
                let body = match precision {
                    Some(0) if is_number && digits == "0" => sign.to_owned(),
                    Some(p) if is_number => number(p),
                    Some(p) if kind == 's' => digits.chars().take(p).collect(),
                    None if is_number && zeros => number(width),
                    _ => format!("{sign}{digits}"),
                };
                let body = match () {
                    () if !left.is_empty() => format!("{body:<width$}"),
                    () if zeros && !is_number => format!("{body:0>width$}"),
                    () => format!("{body:>width$}"),
                };
                count += body.len() as u32;
                expected += &body;
            }
            let mut kernel = Kernel { cpu: &mut console.cpu, board: &mut console.bus, time: 0 };
            kernel.set_bytes(FORMAT, format!("{format}\0").as_bytes());
            kernel.set_bytes(TEXT, b"a string\0");
            kernel.cpu.r[4] = FORMAT;
            kernel.cpu.r[29] = STACK;
            for (n, v) in (1..).zip(arguments) {
                match n {
                    1..4 => kernel.cpu.r[4 + n] = v,
                    _ => kernel.set_word(STACK + 4 * n as u32, v),
                }
            }
            kernel.board.tty = before.into();
            let returned = kernel.print_by(|k, out| k.format(FORMAT, out));
            let printed = std::mem::take(&mut kernel.board.tty);
            assert_eq!(returned, count, "{format:?}");
            // Carriage returns are not kept.
            let expected = expected.replace('\r', "");
            assert_eq!(String::from_utf8(printed).unwrap(), format!("{before}{expected}"), "{format:?}");
            if let Some(n) = counted {
                assert_eq!(kernel.word(COUNT), n, "{format:?}");
            }
        }
    }
}
