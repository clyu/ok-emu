//! What the processor is connected to: memory, the instruction cache, and the registers of all
//! devices, with the time that each access takes.
//!
//! Addresses are those of the program: the upper bits choose a segment, of which two go through the
//! instruction cache, and the others the physical address.

use std::io;
use std::ops::Range;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::arena::{Arena, RAM_SIZE, SCRATCHPAD_SIZE};
use crate::bios;
use crate::cdrom::{self, Cdrom};
use crate::cpu::Cpu;
use crate::cpu::exec::{Bus, Size, Unanswered, merge_store, read_parts, write_parts};
use crate::dma::Dma;
use crate::exe::Exe;
use crate::gpu::Gpu;
use crate::mdec::Mdec;
use crate::sched::{Event, Irq, Line, NEVER, Scheduler};
use crate::sio::{Controllers, Link};
use crate::spu::Spu;
use crate::timers::{self, Timers};
use crate::watch::{BusWatch, WatchHit};

/// Bytes of the BIOS ROM.
pub const ROM_SIZE: usize = 0x8_0000;
/// Cycles that a load from RAM or an instruction outside the cache waits.
pub const RAM_READ_WAIT: u64 = 4;
/// Cycles that reading a whole line of the cache from RAM takes.
pub const RAM_FILL: u64 = 7;
/// Cycles until RAM has taken a store that comes alone, and one that comes behind another. The
/// processor does not wait for them, unless [`RAM_WRITE_LEAD`] cycles of stores are still under
/// way, but what reads from RAM or a device does.
pub const RAM_WRITE: u64 = 8;
pub const RAM_WRITE_NEXT: u64 = 4;
/// The processor has room for four stores.
pub const RAM_WRITE_LEAD: u64 = 16;
/// Cycles that a store to a register waits.
const IO_WRITE_WAIT: u64 = 1;
/// Cycles that a register's access waits.
const IO_WAIT: u64 = 2;

/// Bit of [`InstructionCache::tags`]: memory has changed since the line was read, so that its code
/// is only in the cache.
pub const STALE: u32 = 1 << 4;
/// Lines of the instruction cache.
pub const CACHE_LINES: usize = 256;

/// The instruction cache: 256 lines of 4 words.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[repr(C)]
pub struct InstructionCache {
    /// For each line, the physical address in the upper 20 bits, and a bit for each word that is
    /// there in the lower 4.
    #[serde(with = "crate::arrays::items")]
    pub tags: [u32; CACHE_LINES],
    #[serde(with = "crate::arrays::items")]
    pub words: [[u32; 4]; CACHE_LINES],
}

/// Bits of the register that controls the cache.
mod cache_control {
    pub const TAG_TEST: u32 = 1 << 2;
    pub const ENABLE: u32 = 1 << 11;
}

/// The cycles that a load, and a store, of 1, 2 and 4 bytes wait for.
type Waits = [[u16; 3]; 2];

/// The registers that say how fast the devices outside the processor's chip are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryControl {
    /// From $1F801000 on.
    registers: [u32; 9],
    ram_size: u32,
    /// Of each device, by its register from $1F801008 on.
    waits: [Waits; 6],
}

const EXPANSION: usize = 0;
const DEBUG_PORT: usize = 1;
const ROM: usize = 2;
const SOUND: usize = 3;
const DISC: usize = 4;
const DEBUG: usize = 5;

impl Default for MemoryControl {
    fn default() -> Self {
        // As the BIOS sets them.
        let registers = [
            0x1F00_0000,
            0x1F80_2000,
            0x0013_243F,
            0x0000_3022,
            0x0013_243F,
            0x2009_31E1,
            0x0002_0843,
            0x0007_0777,
            0x0003_1125,
        ];
        let mut m = Self { registers, ram_size: 0xB88, waits: Default::default() };
        m.work_out();
        m
    }
}

impl MemoryControl {
    fn write(&mut self, n: usize, v: u32) {
        self.registers[n] = match n {
            0 | 1 => 0x1F00_0000 | v & 0xFF_FFFF,
            8 => v & 0x3_FFFF,
            _ => v & 0xAF1F_FFFF | self.registers[n] & !v & 1 << 28,
        };
        self.work_out();
    }

    /// The first unit of an access takes the device's delay and 4 cycles, each after it the delay
    /// and what the common delays add.
    fn work_out(&mut self) {
        let common = self.registers[8];
        for (waits, &r) in self.waits.iter_mut().zip(&self.registers[2..8]) {
            let mut between = 2;
            if r & 1 << 8 != 0 {
                between += common & 0xF;
            }
            if r & 1 << 10 != 0 {
                between += common >> 8 & 0xF;
            }
            let wide = r & 1 << 12 != 0;
            for (delay, waits) in [r >> 4 & 0xF, r & 0xF].into_iter().zip(waits) {
                for (i, wait) in waits.iter_mut().enumerate() {
                    let units = if wide { [1, 1, 2] } else { [1, 2, 4] }[i];
                    // The instruction itself has one of the cycles.
                    *wait = (delay + 4 + (units - 1) * (delay + between) - 1) as u16;
                }
            }
        }
    }

    fn wait(&self, device: usize, size: Size, write: bool) -> u64 {
        u64::from(self.waits[device][usize::from(write)][size as usize / 2])
    }

    /// Cycles that DMA takes for a word of the CD-ROM drive.
    pub fn cdrom_word_time(&self) -> u64 {
        u64::from(self.waits[DISC][0][2]) + 1 - 2
    }

    /// Cycles that a word of the BIOS takes, as an instruction.
    pub fn rom_fetch_wait(&self) -> u64 {
        u64::from(self.waits[ROM][0][2])
    }
}

/// Everything but the processor.
#[derive(Debug)]
pub struct Board {
    /// The processor's cycles since power-on.
    pub clock: u64,
    /// When RAM has taken the last store.
    pub stored: u64,
    pub sched: Scheduler,
    pub irq: Irq,
    pub arena: Arena,
    pub cache: InstructionCache,
    pub cache_control: u32,
    /// Loads and stores go to the instruction cache.
    pub isolated: bool,
    pub(crate) rom: Box<[u8; ROM_SIZE]>,
    pub memctrl: MemoryControl,

    pub gpu: Gpu,
    pub timers: Timers,
    pub(crate) dma: Dma,
    pub spu: Spu,
    pub cdrom: Cdrom,
    pub mdec: Mdec,
    pub controllers: Controllers,
    pub(crate) link: Link,
    /// The digit that the BIOS shows on a debugging port.
    pub post: u8,

    /// For each 16 bytes of RAM, whether compiled code was made of them.
    compiled: Box<[u64; RAM_SIZE / 16 / 64]>,
    /// Lines of [`Board::compiled`] that were written to since they were taken.
    pub code_writes: Vec<u32>,

    /// The ROM is [`crate::bios`]'s.
    replacement: bool,
    /// The program that starts instead of what is on the disc.
    pub program: Option<Arc<Exe>>,
    /// The BIOS has not come to its shell yet.
    pub(crate) shell_awaited: bool,

    watch: Option<Box<BusWatch>>,
    /// What the program printed and nobody took yet.
    pub tty: Vec<u8>,
    /// The memory in which [`crate::bios`] has the format that it prints by, kept from one to the next.
    pub(crate) format: Vec<u8>,
}

/// What a console is built from.
#[derive(Debug)]
pub struct Parts {
    /// A dump of a BIOS; without one, [`crate::bios`] takes its place.
    pub rom: Option<Box<[u8; ROM_SIZE]>>,
    /// The characters of that one.
    pub font: bios::Font,
    pub region: cdrom::Region,
    pub cdrom: Cdrom,
    pub controllers: Controllers,
    pub program: Option<Arc<Exe>>,
}

impl Board {
    pub fn new(parts: Parts) -> io::Result<Self> {
        let replacement = parts.rom.is_none();
        let mut board = Self {
            clock: 0,
            stored: 0,
            sched: Scheduler::default(),
            irq: Irq::default(),
            arena: Arena::new()?,
            cache: InstructionCache { tags: [0; CACHE_LINES], words: [[0; 4]; CACHE_LINES] },
            cache_control: 0x1_E988,
            isolated: false,
            rom: parts.rom.unwrap_or_else(|| bios::rom(&parts.font)),
            replacement,
            program: parts.program,
            shell_awaited: false,
            memctrl: MemoryControl::default(),
            gpu: Gpu::new(parts.region == cdrom::Region::Europe),
            timers: Timers::default(),
            dma: Dma::default(),
            spu: Spu::default(),
            cdrom: parts.cdrom,
            mdec: Mdec::default(),
            controllers: parts.controllers,
            link: Link::default(),
            post: 0,
            compiled: Box::new([0; RAM_SIZE / 16 / 64]),
            code_writes: Vec::new(),
            watch: None,
            tty: Vec::new(),
            format: Vec::new(),
        };
        board.sched.set(Event::Line, board.gpu.video.next_line());
        Ok(board)
    }

    pub fn rom(&self) -> &[u8; ROM_SIZE] {
        &self.rom
    }

    /// Whether [`crate::bios`] stands in for a BIOS.
    pub fn has_replacement(&self) -> bool {
        self.replacement
    }

    /// Takes what the program prints.
    pub fn print(&mut self, text: &[u8]) {
        let from = self.tty.len();
        self.tty.extend_from_slice(text);
        self.printed(from);
    }

    /// The program printed what [`Board::tty`] has from `from` on, which stays there but for the carriage
    /// returns, unless too much waits before it.
    pub(crate) fn printed(&mut self, from: usize) {
        const KEPT: usize = 1 << 20;
        if from >= KEPT {
            self.tty.truncate(from);
            return;
        }
        let mut end = from + bios::up_to(&self.tty[from..], b'\r');
        let mut at = end;
        while at < self.tty.len() {
            // What follows the carriage return there moves up.
            let next = at + 1;
            let len = bios::up_to(&self.tty[next..], b'\r');
            self.tty.copy_within(next..next + len, end);
            end += len;
            at = next + len;
        }
        self.tty.truncate(end);
    }

    /// Takes what a debugger set from the board that this one follows.
    pub(crate) fn keep_settings(&mut self, other: &mut Self) {
        self.watch = other.watch.take();
        self.tty = std::mem::take(&mut other.tty);
        self.spu.muted = other.spu.muted;
        self.gpu.keep_picture(&mut other.gpu);
        self.forget_compiled();
    }

    // ------------------------------------------------------------------ events

    /// Does what is due.
    #[cold]
    pub fn events(&mut self) {
        while self.sched.deadline() <= self.clock {
            let now = self.clock;
            if self.sched.take(Event::Line, now) {
                self.line();
            }
            if self.sched.take(Event::Blanking, now) {
                let blank = self.gpu.video.hblank(now);
                self.timers.before_change(0, !blank, around(now, &self.gpu, &mut self.irq, &mut self.sched));
                self.timers.blanking(0, around(now, &self.gpu, &mut self.irq, &mut self.sched));
                self.schedule_blanking();
            }
            for (n, event) in [Event::Timer0, Event::Timer1, Event::Timer2].into_iter().enumerate() {
                if self.sched.take(event, now) {
                    self.timers.event(n, around(now, &self.gpu, &mut self.irq, &mut self.sched));
                }
            }
            if self.sched.take(Event::Cdrom, now) {
                self.run_spu();
                let (irq, sched, spu) = (&mut self.irq, &mut self.sched, &mut self.spu);
                self.cdrom.event(&mut cdrom::Around { now, irq, sched, spu });
            }
            // At its own time, as an acknowledgement is over sooner than some DMA transfers, which
            // the processor stands still for.
            let at = self.sched.time(Event::Sio);
            if self.sched.take(Event::Sio, now) {
                self.controllers.event(at, &mut self.irq, &mut self.sched);
            }
            if self.sched.take(Event::Spu, now) {
                self.run_spu();
            }
            // Last, as it takes the processor's time.
            if self.sched.take(Event::Dma, now) {
                self.run_dma();
            }
        }
    }

    /// Lines of the picture have started.
    fn line(&mut self) {
        while self.gpu.video.next_line() <= self.clock {
            let now = self.clock;
            let was = self.gpu.video.vblank();
            self.timers.before_change(1, was, around(now, &self.gpu, &mut self.irq, &mut self.sched));
            self.gpu.video.start_line();
            self.gpu.show_line();
            if self.gpu.video.line == self.gpu.last_line() {
                self.gpu.end_picture();
            }
            if self.gpu.video.picture_ended() {
                self.irq.raise(Line::VBlank);
            }
            if self.gpu.video.vblank() != was {
                self.timers.blanking(1, around(now, &self.gpu, &mut self.irq, &mut self.sched));
            }
        }
        self.sched.set(Event::Line, self.gpu.video.next_line());
    }

    fn schedule_blanking(&mut self) {
        let at = if self.timers.need_blankings() { self.gpu.video.next_edge(self.clock) } else { NEVER };
        self.sched.set(Event::Blanking, at);
    }

    /// Brings the SPU up to now.
    pub fn run_spu(&mut self) {
        if self.spu.run(self.clock) {
            self.irq.raise(Line::Spu);
        }
        self.sched.set(Event::Spu, self.spu.next_irq().unwrap_or(NEVER));
    }

    // ------------------------------------------------------------------ code

    /// Whether compiled code can run: the cache works as usual.
    pub fn cache_is_usual(&self) -> bool {
        !self.isolated && self.cache_control & cache_control::ENABLE != 0
    }

    /// Compiled code was made of the 16 bytes at `offset` of RAM: writes there are noted from now on.
    pub fn mark_compiled(&mut self, offset: usize) {
        let line = offset / 16;
        self.compiled[line / 64] |= 1 << (line % 64);
        self.arena.mark_code(offset);
    }

    fn is_compiled(&self, line: usize) -> bool {
        self.compiled[line / 64] >> (line % 64) & 1 != 0
    }

    /// Whether the cache has the 16 bytes at `line` of RAM as they are.
    fn is_cached(&self, line: usize) -> bool {
        let tag = self.cache.tags[line % CACHE_LINES];
        tag & 0xF != 0 && tag & STALE == 0 && tag < 0x80_0000 && (tag as usize ^ (line * 16)) & 0x1F_F000 == 0
    }

    /// The 4 bytes at `offset` of RAM change.
    #[inline(always)]
    pub fn ram_changes(&mut self, offset: usize) {
        if self.arena.is_code(offset) {
            self.code_changes(offset);
        }
    }

    #[cold]
    fn code_changes(&mut self, offset: usize) {
        let line = offset / 16;
        if self.is_cached(line) {
            self.cache.tags[line % CACHE_LINES] |= STALE;
        }
        if self.is_compiled(line) {
            self.compiled[line / 64] &= !(1 << (line % 64));
            self.code_writes.push(line as u32);
        }
        let first = line & !3;
        if (first..first + 4).all(|line| !self.is_cached(line) && !self.is_compiled(line)) {
            self.arena.forget_code(offset);
        }
    }

    /// Whether the instruction at `addr` is where the processor gets it without having the cache filled.
    #[inline]
    pub fn has_code(&self, addr: u32) -> bool {
        let phys = addr & 0x1FFF_FFFF;
        let word = 1 << (phys >> 2 & 3);
        let tag = self.cache.tags[phys as usize >> 4 & 0xFF];
        !is_cached_segment(addr) || tag & (0xFFFF_F000 | word) == phys & 0xFFFF_F000 | word
    }

    /// Forgets which code was compiled, and has RAM as it is after a state was loaded: what the
    /// cache has of it is watched.
    pub fn forget_compiled(&mut self) {
        self.compiled.fill(0);
        self.code_writes.clear();
        self.arena.forget_all_code();
        for line in 0..CACHE_LINES {
            let tag = self.cache.tags[line];
            if tag & 0xF != 0 && tag < 0x80_0000 {
                self.arena.mark_code((tag as usize & 0x1F_F000) + line * 16);
            }
        }
    }

    /// The instruction at the physical address `phys`, if the cache has it.
    #[inline(always)]
    fn cached(&self, phys: u32) -> Option<u32> {
        let (line, word) = (phys as usize >> 4 & 0xFF, phys as usize >> 2 & 3);
        let tag = self.cache.tags[line];
        ((tag ^ phys) & 0xFFFF_F000 == 0 && tag >> word & 1 != 0).then(|| self.cache.words[line][word])
    }

    /// Reads the line of the cache that has the instruction at the physical address `phys`, from
    /// there to its end, and gives that instruction.
    #[cold]
    #[inline(never)]
    pub fn fill_line(&mut self, phys: u32) -> Result<u32, Unanswered> {
        let (line, word) = (phys as usize >> 4 & 0xFF, phys as usize >> 2 & 3);
        let first = phys & !0xF;
        if phys < 0x80_0000 {
            let offset = first as usize & (RAM_SIZE - 1);
            self.drain();
            self.clock += RAM_FILL - word as u64;
            self.arena.mark_code(offset);
            for i in word..4 {
                self.cache.words[line][i] = self.ram_word(offset as u32 + 4 * i as u32);
            }
        } else {
            for i in word..4 {
                self.cache.words[line][i] = self.fetch_outside(first + 4 * i as u32)?;
            }
        }
        let tag = &mut self.cache.tags[line];
        let filled = 0xF << word & 0xF;
        let same = *tag & 0xFFFF_F000 == phys & 0xFFFF_F000;
        let kept = if same { *tag & 0xF & !filled } else { 0 };
        let stale = if kept != 0 { *tag & STALE } else { 0 };
        *tag = phys & 0xFFFF_F000 | filled | kept | stale;
        Ok(self.cache.words[line][word])
    }

    /// Waits until RAM has taken all stores.
    #[inline(always)]
    fn drain(&mut self) {
        self.clock = self.clock.max(self.stored);
    }

    /// A store to RAM comes.
    #[inline(always)]
    fn queue_store(&mut self) {
        self.stored = (self.clock + RAM_WRITE).max(self.stored + RAM_WRITE_NEXT);
        self.clock = self.clock.max(self.stored - RAM_WRITE_LEAD);
    }

    /// The instruction at a physical address that is not in RAM.
    fn fetch_outside(&mut self, phys: u32) -> Result<u32, Unanswered> {
        self.drain();
        match phys {
            0x1FC0_0000..0x1FC8_0000 => {
                self.clock += self.memctrl.rom_fetch_wait();
                Ok(word_at(&self.rom[..], phys as usize & (ROM_SIZE - 1)))
            }
            // Only the expansion port and some registers give the processor code.
            0x1F00_0000..0x1F08_0000 => {
                self.clock += self.memctrl.wait(EXPANSION, Size::Word, false);
                Ok(u32::MAX)
            }
            0x1F80_1080..0x1F80_1100 | 0x1F80_1C00..0x1F80_2000 => self.read_register(phys, Size::Word),
            _ => Err(Unanswered),
        }
    }

    // ------------------------------------------------------------------ RAM for the devices

    /// The word at `address` of RAM, without any time.
    #[inline(always)]
    pub fn ram_word(&self, address: u32) -> u32 {
        word_at(self.arena.ram(), address as usize & (RAM_SIZE - 4))
    }

    /// Changes the word at `address` of RAM.
    #[inline(always)]
    pub fn set_ram_word(&mut self, address: u32, v: u32) {
        let offset = address as usize & (RAM_SIZE - 4);
        self.ram_changes(offset);
        self.arena.ram_mut()[offset..offset + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// Reads the words from `address` of RAM on.
    pub fn ram_words(&self, address: u32, words: &mut [u32]) {
        let offset = address as usize & (RAM_SIZE - 4);
        if let Some(bytes) = self.arena.ram().get(offset..offset + 4 * words.len()) {
            words.iter_mut().zip(bytes.as_chunks().0).for_each(|(w, &b)| *w = u32::from_le_bytes(b));
        } else {
            for (i, w) in words.iter_mut().enumerate() {
                *w = self.ram_word(address.wrapping_add(4 * i as u32));
            }
        }
    }

    /// Changes the words from `address` of RAM on, which are some.
    #[inline]
    pub fn set_ram_words(&mut self, address: u32, words: &[u32]) {
        let offset = address as usize & (RAM_SIZE - 4);
        let end = offset + 4 * words.len();
        if end <= RAM_SIZE && !self.arena.has_code(offset..end) {
            let bytes = self.arena.ram_mut()[offset..end].as_chunks_mut().0;
            bytes.iter_mut().zip(words).for_each(|(b, w)| *b = w.to_le_bytes());
        } else {
            for (i, &w) in words.iter().enumerate() {
                self.set_ram_word(address.wrapping_add(4 * i as u32), w);
            }
        }
    }

    /// Changes the byte at `address` of RAM.
    pub fn set_ram_byte(&mut self, address: u32, v: u8) {
        let offset = address as usize & (RAM_SIZE - 1);
        self.ram_changes(offset);
        self.arena.ram_mut()[offset] = v;
    }

    // ------------------------------------------------------------------ memory for the kernel

    /// Does accesses that cost no time.
    #[inline]
    pub(crate) fn at_once<T>(&mut self, access: impl FnOnce(&mut Self) -> T) -> T {
        let before = (self.clock, self.stored);
        let v = access(self);
        (self.clock, self.stored) = before;
        v
    }

    /// Where in RAM the bytes from `addr` on lie behind each other, up to `len` of them, if all that a
    /// program's accesses there do is to read or write them.
    #[inline]
    fn plain_ram(&self, addr: u32, len: usize) -> Option<Range<usize>> {
        let phys = addr & 0x1FFF_FFFF;
        let plain = phys < 0x80_0000 && matches!(addr >> 29, 0 | 4 | 5) && !self.isolated && self.watch.is_none();
        let offset = phys as usize & (RAM_SIZE - 1);
        plain.then(|| offset..RAM_SIZE.min(offset + len))
    }

    /// Loads the `len` bytes from `addr` on as a program does one by one, but in no time, and gives them
    /// to `take` in some parts, until that says that it has enough. What does not answer reads as 0.
    #[inline]
    pub(crate) fn load_bytes(&mut self, mut addr: u32, mut len: usize, mut take: impl FnMut(&[u8]) -> bool) {
        while len > 0 {
            let (count, enough) = match self.plain_ram(addr, len) {
                Some(place) => (place.len(), take(&self.arena.ram()[place])),
                None => (1, take(&[self.at_once(|b| b.read(addr, Size::Byte)).unwrap_or(0) as u8])),
            };
            if enough {
                return;
            }
            addr = addr.wrapping_add(count as u32);
            len -= count;
        }
    }

    /// Stores `bytes` from `addr` on as a program does one by one, but in no time.
    pub(crate) fn store_bytes(&mut self, mut addr: u32, mut bytes: &[u8]) {
        while let Some(&first) = bytes.first() {
            let count = if let Some(place) = self.plain_ram(addr, bytes.len()) {
                if self.arena.has_code(place.clone()) {
                    // What is made of code is noted by 16 bytes.
                    (place.start & !15..place.end).step_by(16).for_each(|line| self.ram_changes(line));
                }
                let count = place.len();
                self.arena.ram_mut()[place].copy_from_slice(&bytes[..count]);
                count
            } else {
                _ = self.at_once(|b| b.write(addr, Size::Byte, first.into()));
                1
            };
            addr = addr.wrapping_add(count as u32);
            bytes = &bytes[count..];
        }
    }

    // ------------------------------------------------------------------ registers

    /// Has the timers go by the picture's timing as `change` leaves it.
    fn change_mode(&mut self, change: impl FnOnce(&mut Gpu)) {
        let now = self.clock;
        self.timers.before_mode(around(now, &self.gpu, &mut self.irq, &mut self.sched));
        change(&mut self.gpu);
        self.timers.after_mode(around(now, &self.gpu, &mut self.irq, &mut self.sched));
        self.schedule_blanking();
        self.sched.set(Event::Line, self.gpu.video.next_line());
    }

    fn read_register(&mut self, phys: u32, size: Size) -> Result<u32, Unanswered> {
        let now = self.clock;
        let shift = 8 * (phys & 3);
        self.clock += IO_WAIT;
        let word = match phys & !3 {
            0x1F80_1040 => match size {
                Size::Word => {
                    let v = self.controllers.read_data();
                    (0..3).for_each(|_| _ = self.controllers.read_data());
                    return Ok(v);
                }
                _ => self.controllers.read_data(),
            },
            // Programs wait for the end of a channel's work with these: they are what `peek_register` gives.
            r @ 0x1F80_1080..0x1F80_1100 => self.dma.read(r & 0x7F),
            0x1F80_1100..0x1F80_1130 => {
                let (n, register) = ((phys >> 4 & 3) as usize, phys >> 2 & 3);
                self.timers.read(n, register, around(now, &self.gpu, &mut self.irq, &mut self.sched))
            }
            0x1F80_1800 => {
                self.clock = now + self.memctrl.wait(DISC, size, false);
                // Each byte of an access is one of the same register.
                let v = (0..size as u32).fold(0, |v, i| v | u32::from(self.cdrom.read(phys & 3, now)) << (8 * i));
                return Ok(v);
            }
            0x1F80_1810 => self.gpu.read_gp0(),
            // Programs wait for the GPU with this: it is what `peek_register` gives.
            0x1F80_1814 => self.gpu.status(self.clock),
            0x1F80_1820 => self.mdec.read(now),
            0x1F80_1824 => self.mdec.status(now),
            0x1F80_1C00..0x1F80_2000 => {
                self.clock = now + self.memctrl.wait(SOUND, size, false);
                self.run_spu();
                let half = |at: u32| u32::from(self.spu.read(at & 0x3FE, now));
                return Ok(match size {
                    Size::Word => half(phys) | half(phys + 2) << 16,
                    _ => half(phys) >> (8 * (phys & 1)),
                });
            }
            0x1F80_2000..0x1F80_2080 => {
                self.clock = now + self.memctrl.wait(DEBUG, size, false);
                u32::MAX
            }
            register => self.peek_register(register).ok_or(Unanswered)?,
        };
        Ok(word >> shift)
    }

    /// The word of registers at the physical address `phys`, for those that a read does not
    /// change, or that show something without one.
    pub fn peek_register(&self, phys: u32) -> Option<u32> {
        let now = self.clock;
        let halves = |low: u16, high: u16| u32::from(low) | u32::from(high) << 16;
        Some(match phys & !3 {
            r @ 0x1F80_1000..0x1F80_1024 => self.memctrl.registers[(r as usize & 0xFF) / 4],
            0x1F80_1060 => self.memctrl.ram_size,
            0x1F80_1040 => self.controllers.peek_data(),
            0x1F80_1044 => self.controllers.status(now),
            0x1F80_1048 => halves(self.controllers.mode(), self.controllers.control()),
            0x1F80_104C => halves(0, self.controllers.baud()),
            0x1F80_1050 => 0xFF,
            0x1F80_1054 => self.link.status(),
            0x1F80_1058 => halves(self.link.mode, self.link.control),
            0x1F80_105C => halves(self.link.unknown, self.link.baud),
            0x1F80_1070 => self.irq.status,
            0x1F80_1074 => self.irq.mask,
            r @ 0x1F80_1080..0x1F80_1100 => self.dma.read(r & 0x7F),
            r @ 0x1F80_1100..0x1F80_1130 => self.timers.peek((r >> 4 & 3) as usize, r >> 2 & 3),
            0x1F80_1800 => u32::from_le_bytes(std::array::from_fn(|n| self.cdrom.peek(n as u32, now))),
            0x1F80_1810 => self.gpu.peek_gp0(),
            0x1F80_1814 => self.gpu.status(now),
            0x1F80_1820 => 0,
            0x1F80_1824 if now < self.mdec.steady_until() => self.mdec.peek_status(),
            0x1F80_1824 => self.mdec.clone().status(now),
            r @ 0x1F80_1C00..0x1F80_2000 => {
                let half = |at: u32| self.spu.read(at & 0x3FE, now);
                halves(half(r), half(r + 2))
            }
            0x1F80_2000..0x1F80_2080 => u32::MAX,
            0x1F80_1024..0x1F80_2000 => 0,
            _ => return None,
        })
    }

    /// From which time on a read of the register at the physical address `phys` may give something else than
    /// one now, by the clock after it, unless an event or a store comes before. Until then it changes nothing
    /// that shows after the next event. `None` for registers that each read may change, and for those that
    /// programs are not known to wait for.
    pub fn steady_until(&self, phys: u32) -> Option<u64> {
        match phys & !3 {
            0x1F80_1044 => Some(self.controllers.steady_until(self.clock)),
            0x1F80_1070 | 0x1F80_1074 | 0x1F80_1080..0x1F80_1100 => Some(NEVER),
            0x1F80_1110 => self.timers.steady_until(&self.gpu.video),
            0x1F80_1814 => Some(self.gpu.busy_until()).filter(|&t| t > self.clock).or(Some(NEVER)),
            0x1F80_1824 => Some(self.mdec.steady_until()),
            _ => None,
        }
    }

    /// Whether that register's device keeps the time that it has come to, a timer, so that it cannot be read
    /// as of a time before the last event.
    pub fn keeps_time(phys: u32) -> bool {
        phys & !3 == 0x1F80_1110
    }

    /// Whether `addr` is that of one of the GPU's two registers, GP0 or GP1. Programs that draw without DMA
    /// reach these more often than all others, which [`Board::read_gpu`] and [`Board::write_gpu`] do without
    /// a search for them.
    #[inline(always)]
    pub fn is_gpu(&self, addr: u32) -> bool {
        // The segments from 0, $80000000 and $A0000000 on have the registers.
        addr & 0x1FFF_FFFB == 0x1F80_1810 && matches!(addr >> 29, 0 | 4 | 5) && !self.isolated
    }

    /// [`Bus::read`] of a word there, for a program that no debugger watches.
    #[inline(always)]
    pub fn read_gpu(&mut self, addr: u32) -> u32 {
        self.drain();
        self.clock += IO_WAIT;
        if addr & 4 == 0 { self.gpu.read_gp0() } else { self.gpu.status(self.clock) }
    }

    /// [`Bus::write`] there, which is that of a word whatever its size.
    #[inline(always)]
    pub fn write_gpu(&mut self, addr: u32, word: u32) {
        self.drain();
        let now = self.clock;
        self.clock += IO_WRITE_WAIT;
        if addr & 4 == 0 { self.write_gp0(word, now) } else { self.write_gp1(word) }
    }

    #[inline(always)]
    fn write_gp0(&mut self, word: u32, now: u64) {
        if self.gpu.write_gp0(word, now) {
            self.irq.raise(Line::Gpu);
        }
    }

    #[inline(always)]
    fn write_gp1(&mut self, word: u32) {
        match word >> 24 & 0x3F {
            0 | 6 | 7 | 8 => self.change_mode(|gpu| gpu.write_gp1(word)),
            _ => self.gpu.write_gp1(word),
        }
    }

    fn write_register(&mut self, phys: u32, size: Size, value: u32) -> Result<(), Unanswered> {
        let now = self.clock;
        let shift = 8 * (phys & 3);
        // Most registers take a whole word of whatever size of store: the processor's register,
        // moved to the bytes that the address says.
        let word = value << shift;
        let half = (value << (8 * (phys & 1))) as u16;
        self.clock += IO_WRITE_WAIT;
        match phys & !3 {
            r @ 0x1F80_1000..0x1F80_1024 => self.memctrl.write((r as usize & 0xFF) / 4, word),
            0x1F80_1060 => self.memctrl.ram_size = word,
            0x1F80_1040..0x1F80_1050 => {
                let (irq, sched) = (&mut self.irq, &mut self.sched);
                match phys & 0xE {
                    0 => self.controllers.write_data(value as u8, now, irq, sched),
                    8 => self.controllers.write_mode(half),
                    0xA => self.controllers.write_control(half, now, irq, sched),
                    0xE => self.controllers.write_baud(half),
                    _ => {}
                }
            }
            0x1F80_1050..0x1F80_1060 => match phys & 0xE {
                8 => self.link.mode = half & 0xFF,
                0xA => self.link.write_control(half),
                0xC => self.link.unknown = half,
                0xE => self.link.baud = half,
                _ => {}
            },
            0x1F80_1070 => self.irq.status &= word,
            0x1F80_1074 => self.irq.mask = word & 0xFFFF_07FF,
            r @ 0x1F80_1080..0x1F80_1100 => {
                let mask = match size {
                    Size::Byte => 0xFF << shift,
                    Size::Half => 0xFFFF << shift,
                    Size::Word => u32::MAX,
                };
                if !self.dma.write_part(r & 0x7F, word, mask) && self.dma.write(r & 0x7F, word, now, &mut self.irq) {
                    self.schedule_dma();
                }
            }
            0x1F80_1100..0x1F80_1130 => {
                let (n, register) = ((phys >> 4 & 3) as usize, phys >> 2 & 3);
                self.timers.write(n, register, word, around(now, &self.gpu, &mut self.irq, &mut self.sched));
                if n == 0 {
                    self.schedule_blanking();
                }
            }
            0x1F80_1800 => {
                self.clock = now + self.memctrl.wait(DISC, size, true);
                for i in 0..size as u32 {
                    let v = (value >> (8 * i)) as u8;
                    self.cdrom.write(phys & 3, v, now, &mut self.irq, &mut self.sched);
                }
            }
            0x1F80_1810 => self.write_gp0(word, now),
            0x1F80_1814 => self.write_gp1(word),
            0x1F80_1820 => self.mdec.write(word, now),
            0x1F80_1824 => self.mdec.write_control(word),
            0x1F80_1C00..0x1F80_2000 => {
                self.clock = now + self.memctrl.wait(SOUND, size, true);
                // A store of a byte is one of a halfword at an even address, and none at an odd one.
                if size == Size::Byte && phys & 1 != 0 {
                    return Ok(());
                }
                self.run_spu();
                let at = phys & 0x3FE;
                let mut raised = self.spu.write(at, value as u16, now);
                if size == Size::Word {
                    raised |= self.spu.write(at + 2, (value >> 16) as u16, now);
                }
                if raised {
                    self.irq.raise(Line::Spu);
                }
                self.sched.set(Event::Spu, self.spu.next_irq().unwrap_or(NEVER));
            }
            0x1F80_2000..0x1F80_2080 => {
                self.clock = now + self.memctrl.wait(DEBUG, size, true);
                if phys == 0x1F80_2041 {
                    self.post = value as u8;
                }
            }
            0x1F80_1024..0x1F80_2000 => {}
            _ => return Err(Unanswered),
        }
        Ok(())
    }

    // ------------------------------------------------------------------ the debugger

    /// Watch accesses to the addresses of `watch`, or none. Compiled code does not look: the
    /// interpreter runs while there is a watch.
    pub fn set_watch(&mut self, watch: Option<BusWatch>) {
        self.watch = watch.map(Box::new);
    }

    /// Whether a debugger watches accesses.
    pub fn watched(&self) -> bool {
        self.watch.is_some()
    }

    /// The accesses that the watch saw since this was called, in their order.
    pub fn take_watch_hits(&mut self) -> Vec<WatchHit> {
        self.watch.as_mut().map_or_else(Vec::new, |watch| std::mem::take(&mut watch.hits))
    }

    #[cold]
    fn look(&mut self, addr: u32, size: Size, value: u32, write: bool) {
        if let Some(watch) = &mut self.watch
            && watch.watches(addr, size as u32, write)
        {
            let value = value & mask_of(size);
            watch.hits.push(WatchHit { addr, value, bytes: size as u8, write, line: self.gpu.video.line as u16 });
        }
    }

    /// The byte at `addr` as a program would read it, but without any effect; `None` where nothing
    /// answers.
    pub fn peek(&self, addr: u32) -> Option<u8> {
        if addr & !3 == 0xFFFE_0130 {
            return Some(self.cache_control.to_le_bytes()[addr as usize & 3]);
        }
        if (0x2000_0000..0x8000_0000).contains(&addr) || addr >= 0xC000_0000 {
            return None;
        }
        let phys = addr & 0x1FFF_FFFF;
        match phys {
            0..0x80_0000 => Some(self.arena.ram()[phys as usize & (RAM_SIZE - 1)]),
            0x1F80_0000..0x1F80_0400 => Some(self.arena.scratchpad()[phys as usize & (SCRATCHPAD_SIZE - 1)]),
            0x1FC0_0000..0x1FC8_0000 => Some(self.rom[phys as usize & (ROM_SIZE - 1)]),
            _ => self.peek_register(phys).map(|w| w.to_le_bytes()[phys as usize & 3]),
        }
    }

    /// The word at `addr` for a debugger; what does not answer reads as ones.
    pub fn peek_word(&self, addr: u32) -> u32 {
        u32::from_le_bytes(std::array::from_fn(|i| self.peek(addr.wrapping_add(i as u32)).unwrap_or(0xFF)))
    }

    /// Changes the byte at `addr` for a debugger, in RAM, the scratchpad or ROM; whether it did.
    pub fn poke(&mut self, addr: u32, v: u8) -> bool {
        if (0x2000_0000..0x8000_0000).contains(&addr) || addr >= 0xC000_0000 {
            return false;
        }
        let phys = addr & 0x1FFF_FFFF;
        match phys {
            0..0x80_0000 => self.set_ram_byte(phys, v),
            0x1F80_0000..0x1F80_0400 => self.arena.scratchpad_mut()[phys as usize & (SCRATCHPAD_SIZE - 1)] = v,
            0x1FC0_0000..0x1FC8_0000 => self.rom[phys as usize & (ROM_SIZE - 1)] = v,
            _ => return false,
        }
        true
    }

    /// Reads the instruction at `addr` as the processor would now: from the cache if it is there.
    pub fn peek_code(&self, addr: u32) -> u32 {
        let phys = addr & 0x1FFF_FFFF;
        let (line, word) = (phys as usize >> 4 & 0xFF, phys as usize >> 2 & 3);
        let there = phys & 0xFFFF_F000 | 1 << word;
        if is_cached_segment(addr) && self.cache.tags[line] & (0xFFFF_F000 | 1 << word) == there {
            return self.cache.words[line][word];
        }
        self.peek_word(addr & !3)
    }
}

/// Whether instructions at `addr` go through the cache.
#[inline(always)]
pub fn is_cached_segment(addr: u32) -> bool {
    addr & 0x7FFF_FFFF < 0x2000_0000
}

fn mask_of(size: Size) -> u32 {
    match size {
        Size::Byte => 0xFF,
        Size::Half => 0xFFFF,
        Size::Word => u32::MAX,
    }
}

#[inline(always)]
fn word_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn around<'a>(now: u64, gpu: &'a Gpu, irq: &'a mut Irq, sched: &'a mut Scheduler) -> timers::Around<'a> {
    timers::Around { now, video: &gpu.video, irq, sched }
}

impl Bus for Board {
    #[inline(always)]
    fn clock(&mut self) -> &mut u64 {
        &mut self.clock
    }

    #[inline(always)]
    fn irq(&self) -> bool {
        self.irq.pending()
    }

    #[inline(always)]
    fn fetch(&mut self, addr: u32) -> Result<u32, Unanswered> {
        let phys = addr & 0x1FFF_FFFF;
        if is_cached_segment(addr) && self.cache_control & cache_control::ENABLE != 0 {
            return match self.cached(phys) {
                Some(op) => Ok(op),
                None => self.fill_line(phys),
            };
        }
        if (0x2000_0000..0x8000_0000).contains(&addr) || addr >= 0xC000_0000 {
            return Err(Unanswered);
        }
        if phys < 0x80_0000 {
            self.drain();
            self.clock += RAM_READ_WAIT;
            return Ok(self.ram_word(phys));
        }
        self.fetch_outside(phys)
    }

    #[inline(always)]
    fn read(&mut self, addr: u32, size: Size) -> Result<u32, Unanswered> {
        let phys = addr & 0x1FFF_FFFF;
        let segment = addr >> 29;
        let v = if phys < 0x80_0000 && matches!(segment, 0 | 4 | 5) && !self.isolated {
            self.drain();
            self.clock += RAM_READ_WAIT;
            read_bytes(self.arena.ram(), phys as usize & (RAM_SIZE - 1), size)
        } else if phys & !0x3FF == 0x1F80_0000 && matches!(segment, 0 | 4) && !self.isolated {
            read_bytes(self.arena.scratchpad(), phys as usize & (SCRATCHPAD_SIZE - 1), size)
        } else {
            self.read_outside(addr, size)? & mask_of(size)
        };
        if self.watch.is_some() {
            self.look(addr, size, v, false);
        }
        Ok(v)
    }

    #[inline(always)]
    fn write(&mut self, addr: u32, size: Size, value: u32) -> Result<(), Unanswered> {
        if self.watch.is_some() {
            self.look(addr, size, value, true);
        }
        let phys = addr & 0x1FFF_FFFF;
        let segment = addr >> 29;
        if phys < 0x80_0000 && matches!(segment, 0 | 4 | 5) && !self.isolated {
            self.queue_store();
            let offset = phys as usize & (RAM_SIZE - 1);
            self.ram_changes(offset);
            write_bytes(self.arena.ram_mut(), offset, size, value);
            Ok(())
        } else if phys & !0x3FF == 0x1F80_0000 && matches!(segment, 0 | 4) && !self.isolated {
            write_bytes(self.arena.scratchpad_mut(), phys as usize & (SCRATCHPAD_SIZE - 1), size, value);
            Ok(())
        } else {
            self.write_outside(addr, size, value)
        }
    }

    #[inline]
    fn read_side(&mut self, addr: u32, right: bool) -> Result<u32, Unanswered> {
        let phys = addr & 0x1FFF_FFFF;
        // RAM and the scratchpad always give the whole word.
        if phys < 0x80_0000 || phys & !0x3FF == 0x1F80_0000 {
            self.read(addr & !3, Size::Word)
        } else {
            read_parts(self, addr, right)
        }
    }

    #[inline]
    fn write_side(&mut self, addr: u32, right: bool, value: u32) -> Result<(), Unanswered> {
        let phys = addr & 0x1FFF_FFFC;
        let segment = addr >> 29;
        if self.isolated || self.watch.is_some() {
            return write_parts(self, addr, right, value);
        }
        if phys < 0x80_0000 && matches!(segment, 0 | 4 | 5) {
            self.queue_store();
            self.set_ram_word(phys, merge_store(self.ram_word(phys), value, addr, right));
        } else if phys & !0x3FF == 0x1F80_0000 && matches!(segment, 0 | 4) {
            let at = phys as usize & (SCRATCHPAD_SIZE - 1);
            let word = merge_store(word_at(self.arena.scratchpad(), at), value, addr, right);
            write_bytes(self.arena.scratchpad_mut(), at, Size::Word, word);
        } else {
            return write_parts(self, addr, right, value);
        }
        Ok(())
    }

    fn isolate(&mut self, isolated: bool) {
        self.isolated = isolated;
    }

    fn trap(&mut self, cpu: &mut Cpu, op: u32) -> bool {
        bios::trap(cpu, self, op)
    }
}

#[inline(always)]
fn read_bytes(memory: &[u8], at: usize, size: Size) -> u32 {
    match size {
        Size::Byte => u32::from(memory[at]),
        Size::Half => u32::from(u16::from_le_bytes([memory[at], memory[at + 1]])),
        Size::Word => word_at(memory, at),
    }
}

#[inline(always)]
fn write_bytes(memory: &mut [u8], at: usize, size: Size, value: u32) {
    let bytes = value.to_le_bytes();
    match size {
        Size::Byte => memory[at] = bytes[0],
        Size::Half => memory[at..at + 2].copy_from_slice(&bytes[..2]),
        Size::Word => memory[at..at + 4].copy_from_slice(&bytes),
    }
}

impl Board {
    /// Reads what is neither RAM nor the scratchpad.
    #[inline(never)]
    fn read_outside(&mut self, addr: u32, size: Size) -> Result<u32, Unanswered> {
        self.drain();
        if self.isolated && addr < 0xA000_0000 {
            let (line, word) = (addr as usize >> 4 & 0xFF, addr as usize >> 2 & 3);
            let (tag, code) = (self.cache.tags[line], self.cache.words[line][word]);
            let v = if self.cache_control & cache_control::TAG_TEST != 0 {
                code & !0x1F | tag & 0xF | u32::from(tag & 0xFFFF_F000 == addr & 0x1FFF_F000) << 4
            } else {
                code
            };
            return Ok(v >> (8 * (addr & 3)));
        }
        if addr & !3 == 0xFFFE_0130 {
            self.clock += u64::from(size != Size::Byte);
            return Ok(self.cache_control >> (8 * (addr & 3)));
        }
        if (0x2000_0000..0x8000_0000).contains(&addr) || addr >= 0xC000_0000 {
            return Err(Unanswered);
        }
        let phys = addr & 0x1FFF_FFFF;
        match phys {
            0..0x80_0000 => {
                // The segment that does not go through the cache, while that is isolated.
                self.clock += RAM_READ_WAIT;
                Ok(read_bytes(self.arena.ram(), phys as usize & (RAM_SIZE - 1), size))
            }
            0x1FC0_0000..0x1FC8_0000 => {
                self.clock += self.memctrl.wait(ROM, size, false);
                Ok(read_bytes(&self.rom[..], phys as usize & (ROM_SIZE - 1), size))
            }
            0x1F80_1000..0x1F80_2080 => self.read_register(phys, size),
            0x1F00_0000..0x1F08_0000 => {
                self.clock += self.memctrl.wait(EXPANSION, size, false);
                Ok(u32::MAX)
            }
            0x1FA0_0000..0x1FC0_0000 => {
                self.clock += self.memctrl.wait(DEBUG_PORT, size, false);
                Ok(u32::MAX)
            }
            _ => Err(Unanswered),
        }
    }

    /// Writes to what is neither RAM nor the scratchpad.
    #[inline(never)]
    fn write_outside(&mut self, addr: u32, size: Size, value: u32) -> Result<(), Unanswered> {
        self.drain();
        if self.isolated && addr < 0xA000_0000 {
            let (line, word) = (addr as usize >> 4 & 0xFF, addr as usize >> 2 & 3);
            if self.cache_control & cache_control::TAG_TEST != 0 {
                self.cache.tags[line] = addr & 0x1FFF_F000 | value & 0xF;
                if value & 0xF != 0 {
                    // The words were there before, whatever memory has.
                    self.cache.tags[line] |= STALE;
                }
            } else if self.cache_control & cache_control::ENABLE != 0 {
                self.cache.words[line][word] = value << (8 * (addr & 3));
                if self.cache.tags[line] & 0xF != 0 {
                    self.cache.tags[line] |= STALE;
                }
            }
            return Ok(());
        }
        if addr & !3 == 0xFFFE_0130 {
            if addr & 3 == 0 {
                self.cache_control = value;
            }
            self.clock += 1;
            return Ok(());
        }
        if (0x2000_0000..0x8000_0000).contains(&addr) || addr >= 0xC000_0000 {
            return Err(Unanswered);
        }
        let phys = addr & 0x1FFF_FFFF;
        match phys {
            0..0x80_0000 => {
                self.queue_store();
                let offset = phys as usize & (RAM_SIZE - 1);
                self.ram_changes(offset);
                write_bytes(self.arena.ram_mut(), offset, size, value);
                Ok(())
            }
            0x1F80_1000..0x1F80_2080 => self.write_register(phys, size, value),
            0x1FC0_0000..0x1FC8_0000 | 0x1F00_0000..0x1F08_0000 | 0x1FA0_0000..0x1FC0_0000 => {
                self.clock += IO_WRITE_WAIT;
                Ok(())
            }
            _ => Err(Unanswered),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::{PlayStation, Setup};
    use crate::testing::Rng;

    #[test]
    fn what_is_printed_has_no_carriage_returns_and_waits_up_to_a_megabyte() {
        let (mut rng, mut expected) = (Rng(1), Vec::new());
        let mut board = PlayStation::new(Setup::default()).unwrap().bus;
        while expected.len() < 10_000 {
            // Half of them have none.
            let from = &b"\rtext\n"[rng.next() as usize % 2..];
            let text: Vec<u8> = (0..rng.next() % 30).map(|_| from[rng.next() as usize % from.len()]).collect();
            board.print(&text);
            expected.extend(text.into_iter().filter(|&c| c != b'\r'));
            assert!(board.tty == expected, "{:?}", String::from_utf8_lossy(&board.tty));
        }
        board.tty.resize((1 << 20) - 1, b'.');
        board.print(b"the \rlast");
        board.print(b"more\r");
        assert!(board.tty.len() == (1 << 20) + 7 && board.tty.ends_with(b".the last"));
    }

    #[test]
    fn the_dma_s_registers_read_as_they_are() {
        let mut rng = Rng(2);
        let mut board = PlayStation::new(Setup::default()).unwrap().bus;
        for _ in 0..4000 {
            // No channel starts.
            let v = rng.next() & !(1 << 24);
            board.write(0x1F80_1080 + (rng.next() & 0x7C), Size::Word, v).unwrap();
            let size = [Size::Byte, Size::Half, Size::Word][rng.next() as usize % 3];
            let at = 0x1F80_1080 + (rng.next() & 0x7F & !(size as u32 - 1));
            let (clock, word) = (board.clock, board.peek_register(at).unwrap());
            let read = board.read(at, size).unwrap();
            assert_eq!((read, board.clock), (word >> (8 * (at & 3)) & mask_of(size), clock + IO_WAIT), "{at:X}");
        }
    }

    #[test]
    fn the_gpu_s_status_is_that_after_the_access() {
        let mut board = PlayStation::new(Setup::default()).unwrap().bus;
        // A fill of a few lines, for whose end the program waits.
        for word in [0x0200_0000, 0, 8 << 16 | 0x40] {
            board.write(0x1F80_1810, Size::Word, word).unwrap();
        }
        let done = board.gpu.busy_until();
        for clock in done - 10..done + 10 {
            board.clock = clock;
            let status = board.read(0x1F80_1814, Size::Word).unwrap();
            assert_eq!(board.clock, clock + IO_WAIT);
            assert_eq!(status >> 26 & 1, u32::from(clock + IO_WAIT >= done), "{clock} of {done}");
            assert_eq!(Some(status), board.peek_register(0x1F80_1814));
        }
    }

    #[test]
    fn the_gpu_s_registers_are_found_alike() {
        const SEGMENTS: [u32; 8] = [0, 0, 0x8000_0000, 0xA000_0000, 0x2000_0000, 0x4000_0000, 0x6000_0000, 0xC000_0000];
        // GP0, GP1, and others around them.
        const REGISTERS: [u32; 8] = [0x1810, 0x1810, 0x1810, 0x1814, 0x1814, 0x1818, 0x181C, 0x1824];
        let mut rng = Rng(4);
        let mut consoles = [(); 2].map(|()| PlayStation::new(Setup::default()).unwrap());
        let (mut found, mut raised) = (0, 0);
        for n in 0..60_000 {
            let addr = SEGMENTS[rng.next() as usize % 8] + 0x1F80_0000 + REGISTERS[rng.next() as usize % 8];
            // Commands of small sizes, and GP1's that end them, let the next interrupt come, and set modes.
            let gp0 = [0x02, 0x1F, 0x1F, 0x28, 0x60, 0x68, 0x80, 0xA0, 0xC0, 0xE1, 0xE3, 0xE4, 0xE5, 0xE6];
            let gp1 = [0, 1, 1, 2, 2, 2, 3, 4, 5, 6, 7, 8, 9, 0x10];
            let word = match addr & 0x1C {
                0x10 => gp0[rng.next() as usize % gp0.len()] << 24 | rng.next() & 0x1F_001F,
                _ => gp1[rng.next() as usize % gp1.len()] << 24 | rng.next() & 0xFF_FFFF,
            };
            let write = rng.next().is_multiple_of(2);
            let size = if write { [Size::Byte, Size::Half, Size::Word][rng.next() as usize % 3] } else { Size::Word };
            let (isolated, later, stored) = (rng.next().is_multiple_of(16), rng.next() % 300, rng.next() % 8);
            let [searched, direct] = consoles.each_mut().map(|console| {
                let b = &mut console.bus;
                b.isolated = isolated;
                b.clock += u64::from(later);
                if b.clock >= b.sched.deadline() {
                    b.events();
                }
                b.stored = b.clock + u64::from(stored);
                b
            });
            let is_gpu = direct.is_gpu(addr);
            found += u32::from(is_gpu);
            let expected = if write { searched.write(addr, size, word).map(|()| 0) } else { searched.read(addr, size) };
            let given = match (is_gpu, write) {
                (true, true) => {
                    direct.write_gpu(addr, word);
                    Ok(0)
                }
                (true, false) => Ok(direct.read_gpu(addr)),
                (false, true) => direct.write(addr, size, word).map(|()| 0),
                (false, false) => direct.read(addr, size),
            };
            let what = |b: &Board| (b.clock, b.gpu.busy_until(), b.irq.status, b.sched.deadline());
            assert_eq!(given.ok(), expected.ok(), "round {n}: {addr:08X}, {size:?}, {word:08X}, write: {write}");
            assert_eq!(what(direct), what(searched), "round {n}: {addr:08X}, {size:?}, {word:08X}, write: {write}");
            raised += u32::from(searched.irq.status & 2 != 0);
            consoles.iter_mut().for_each(|c| c.bus.irq.status = 0);
        }
        assert!(consoles[0].save_state() == consoles[1].save_state());
        assert!(found > 15_000 && raised > 200, "{found} {raised}");
    }

    #[test]
    fn registers_give_the_same_while_they_are_steady() {
        let mut rng = Rng(3);
        let mut board = PlayStation::new(Setup::default()).unwrap().bus;
        // How often each kind of register was read again, and how many of those had changed at the end.
        let mut reads = [(0, 0); 6];
        for n in 0..40_000 {
            let r = rng.next();
            match n % 8 {
                0 => {
                    // Timer 1's mode or its target.
                    board.write(0x1F80_1114 + (r & 4), Size::Word, r >> 16 & 0x1FFF).unwrap();
                }
                1 => {
                    // A fill, which takes the GPU some time.
                    for word in [0x0200_0000, 0, (r & 0x3F) << 16 | 0x100] {
                        board.write(0x1F80_1810, Size::Word, word).unwrap();
                    }
                }
                2 => {
                    // Blocks that have nothing but an end each.
                    board.write(0x1F80_1824, Size::Word, 1 << 31).unwrap();
                    board.write(0x1F80_1820, Size::Word, 1 << 29 | 24).unwrap();
                    (0..24).for_each(|_| board.write(0x1F80_1820, Size::Word, 0xFE00_0400).unwrap());
                }
                3 => {
                    // Room for another one.
                    (0..r % 20).for_each(|_| _ = board.read(0x1F80_1820, Size::Word).unwrap());
                }
                4 => {
                    // A byte to a controller, which acknowledges it for a while.
                    for (at, v) in [(0x1F80_104E, 0x88), (0x1F80_104A, 0), (0x1F80_104A, 0x1003), (0x1F80_1040, 1)] {
                        board.write(at, Size::Half, v).unwrap();
                    }
                }
                _ => {}
            }
            let kind = rng.next() as usize % reads.len();
            let at = match kind {
                0 => 0x1F80_1070 + (r & 4),
                1 => 0x1F80_1080 + (r & 0x7C),
                2 => 0x1F80_1110,
                3 => 0x1F80_1814,
                4 => 0x1F80_1824,
                _ => 0x1F80_1044,
            };
            let first = board.read(at, Size::Word).unwrap();
            if let Some(until) = board.steady_until(at) {
                // The clock after a read counts.
                let room = until.min(board.sched.deadline()).saturating_sub(board.clock + IO_WAIT + 1);
                if room > 0 {
                    board.clock += u64::from(rng.next()) % room;
                    assert_eq!(board.read(at, Size::Word).unwrap(), first, "{at:X}, {until}");
                    reads[kind].0 += 1;
                }
                if (board.clock..board.sched.deadline()).contains(&until) {
                    board.clock = until;
                    reads[kind].1 += u32::from(board.read(at, Size::Word).unwrap() != first);
                }
            }
            board.events();
            // Some time later, or just after what comes next.
            let next = if rng.next().is_multiple_of(2) { board.sched.deadline() } else { board.clock };
            board.clock = next + u64::from(rng.next() % if next == board.clock { 3000 } else { 50 });
            board.events();
        }
        assert!(reads.iter().all(|r| r.0 > 100) && reads[2..].iter().all(|r| r.1 > 100), "{reads:?}");
    }

    /// What accesses to memory change, but for the contents of RAM.
    type State<'a> = ((u64, u64), &'a InstructionCache, &'a [u64], &'a [u32], &'a [u8], Vec<bool>);

    fn state(b: &Board) -> State<'_> {
        let code = (0..RAM_SIZE).step_by(64).map(|at| b.arena.is_code(at)).collect();
        ((b.clock, b.stored), &b.cache, &b.compiled[..], &b.code_writes, b.arena.scratchpad(), code)
    }

    #[test]
    fn the_kernel_s_bytes_move_as_one_by_one() {
        // Around the ends of RAM and of its repetitions, code, the scratchpad, and what does not answer.
        const PLACES: [u32; 8] =
            [0x1000, 0x1F_FF80, 0x7F_FF80, 0x1F7F_FF80, 0x1F80_0000, 0x1F80_0380, 0x1FC0_0000, 0x1FFF_FF80];
        let mut rng = Rng(1);
        let mut boards = [(); 2].map(|()| PlayStation::new(Setup::default()).unwrap().bus);
        for at in (0..RAM_SIZE as u32).step_by(4) {
            let word = rng.next();
            boards.iter_mut().for_each(|b| b.set_ram_word(at, word));
        }
        let (mut noted, mut watched) = (0, 0);
        for n in 0..6000 {
            if n % 100 == 0 {
                let (isolated, watch) = (rng.next().is_multiple_of(4), rng.next().is_multiple_of(4));
                for b in &mut boards {
                    b.isolated = isolated;
                    let mut ranges = BusWatch::default();
                    ranges.add(0x1040, 0x10C0, true, true);
                    b.set_watch(watch.then_some(ranges));
                }
            }
            // Code that is compiled, that only the cache has, or both.
            let (code, compiled, fetched) = (0x1000 + rng.next() % 0x180, rng.next(), rng.next());
            let now = u64::from(rng.next() % 40);
            for b in &mut boards {
                if compiled % 2 == 0 {
                    b.mark_compiled(code as usize);
                }
                if fetched % 2 == 0 {
                    _ = b.fill_line(code);
                }
                b.clock += now;
            }
            let segment = [0, 0x8000_0000, 0xA000_0000, 0x4000_0000, 0xC000_0000][rng.next() as usize % 5];
            let addr = segment + PLACES[rng.next() as usize % PLACES.len()] + rng.next() % 0x180;
            let len = [1, 3, 40, 300][rng.next() as usize % 4].min(1 + rng.next() as usize % 300);
            let [one_by_one, together] = &mut boards;
            if rng.next().is_multiple_of(2) {
                let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
                for (at, &v) in (addr..=u32::MAX).chain(0..).zip(&bytes) {
                    _ = one_by_one.at_once(|b| b.write(at, Size::Byte, v.into()));
                }
                together.store_bytes(addr, &bytes);
            } else {
                // Up to the first byte that is under a limit.
                let limit = rng.next() as u8 % 4;
                let expected: Vec<u8> = (addr..=u32::MAX)
                    .chain(0..)
                    .take(len)
                    .map(|at| one_by_one.at_once(|b| b.read(at, Size::Byte)).unwrap_or(0) as u8)
                    .take_while(|&v| v >= limit)
                    .collect();
                let mut loaded = Vec::new();
                together.load_bytes(addr, len, |part| {
                    let end = part.iter().position(|&v| v < limit);
                    loaded.extend_from_slice(&part[..end.unwrap_or(part.len())]);
                    end.is_some()
                });
                assert_eq!(loaded, expected, "{len} bytes at {addr:08X}");
            }
            assert!(state(one_by_one) == state(together), "{len} bytes at {addr:08X}");
            let near = |b: &Board| [&b.arena.ram()[..0x2000], &b.arena.ram()[RAM_SIZE - 0x400..]].concat();
            assert!(near(one_by_one) == near(together), "{len} bytes at {addr:08X}");
            noted += one_by_one.code_writes.len();
            let hits = boards.each_mut().map(|b| {
                b.code_writes.clear();
                b.take_watch_hits()
            });
            assert_eq!(hits[0], hits[1]);
            watched += hits[0].len();
        }
        assert!(boards[0].arena.ram() == boards[1].arena.ram());
        assert!(noted > 400 && watched > 1000, "{noted} {watched}");
    }
}
