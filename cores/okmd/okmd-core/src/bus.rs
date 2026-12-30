//! The 68000's bus: what is at each address, and when.
//!
//! The clock is the 68000's. Everything else is brought up to it when the 68000 reaches for
//! it, and at the [`Bus::deadline`], the next moment at which something comes of itself: the
//! end of a line, the vertical interrupt, or what the Z80 takes from the bus. Both engines look at the deadline between
//! instructions, so that all of it happens at the same cycles with either.
//!
//! References: "The bus system" in Kabuto's notes on the hardware
//! (<https://plutiedev.com/mirror/kabuto-hardware-notes>) for the cycles that are stolen and those
//! that the Z80 takes; <http://gendev.spritesmind.net/forum/viewtopic.php?p=28829> and
//! <https://gendev.spritesmind.net/forum/viewtopic.php?t=1411> for the refresh of RAM, as seen on
//! the bus. Which accesses the stolen cycles spare, and what one to the Z80's bus takes, come from
//! a console's times in `instruction_times` of `tests/test_roms.rs`.

use std::io;

use serde::{Deserialize, Serialize};

use crate::arena::{self, ATTR_READ, ATTR_WRITE, Arena, PAGE_SHIFT, PAGE_SIZE, PAGES, Region};
use crate::cart::{self, Cartridge, Sram};
use crate::clock::CPU_DIVIDER;
use crate::io::{Io, Pad};
use crate::m68k;
use crate::patch::RomPatch;
use crate::sound::Sound;
use crate::sub::ahead::Ahead;
use crate::sub::{Engine, Sub};
use crate::vdp::{DmaSource, Repeat, Vdp};
use crate::watch::{BusWatch, WatchHit};

/// Of every 128 cycles something on the bus takes 2, except from an access to what is neither ROM nor
/// RAM. They are taken when the 68000 reaches for something of that kind, or at the deadline: until
/// then nothing tells the difference.
///
/// RAM has a refresh of its own, about every 130 cycles, for which an access then waits up to 3
/// cycles; what decides on them is not known well enough, and they are left out.
const STEAL: (u64, u64) = (128, 2);

/// Cycles that an access to the Z80's bus takes the 68000 more than others.
const Z80_WAIT: u64 = 1;

/// Master clocks from the request of an interrupt by the VDP until the 68000 sees it: it looks
/// at the lines before the last access of an instruction.
const INTERRUPT_DELAY: u64 = 4 * CPU_DIVIDER;

/// Cycles in which the 68000 acknowledges an interrupt, at least, and the period of its clock E:
/// as it makes the vector itself, the access ends with a period, as those to a 6800's devices do.
const ACKNOWLEDGE: u64 = 9;
const E_CLOCK: u64 = 10;

/// Pages of a bank of ROM that a register chooses, 512 KiB.
const BANK_PAGES: usize = 0x8_0000 / PAGE_SIZE;

/// The cartridge's side of the bus besides ROM: its SRAM and registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    #[serde(skip)]
    pub sram: Option<Sram>,
    /// The SRAM's bytes from its first address to its last, with the halves of words that it
    /// lacks.
    pub sram_bytes: Vec<u8>,
    /// $A130F1: the SRAM is there rather than ROM, and can be written.
    pub sram_on: bool,
    pub sram_writable: bool,
    /// The banks of ROM in the 4 MiB.
    pub banks: [u8; 8],
}

impl Board {
    fn new(cart: &Cartridge) -> Self {
        let sram = cart.header.sram;
        Self {
            sram,
            sram_bytes: vec![0xFF; sram.map_or(0, |s| s.span())],
            // Where ROM leaves room for it the SRAM needs no switch.
            sram_on: sram.is_some_and(|s| cart.rom.len() <= s.first as usize),
            sram_writable: true,
            banks: std::array::from_fn(|i| i as u8),
        }
    }

    /// The byte of `sram_bytes` at an address, if the SRAM is on and answers there.
    pub fn sram_at(&self, addr: u32) -> Option<usize> {
        let sram = self.sram.filter(|s| self.sram_on && s.holds(addr))?;
        Some((addr - sram.first) as usize)
    }

    fn covers(&self, addr: u32) -> bool {
        self.sram.is_some_and(|s| self.sram_on && (s.first..=s.last).contains(&addr))
    }

    fn read16(&self, addr: u32) -> Option<u16> {
        let at = |a| self.sram_at(a).map_or(0xFF, |i| self.sram_bytes[i]);
        self.covers(addr).then(|| u16::from_be_bytes([at(addr), at(addr | 1)]))
    }
}

/// What DMA reads.
struct Source<'a> {
    arena: &'a Arena,
    board: &'a Board,
}

impl DmaSource for Source<'_> {
    fn read(&self, addr: u32) -> u16 {
        let byte = |a: u32| self.arena.region(self.arena.resolve(a)?.0).get(self.arena.resolve(a)?.1).copied();
        if self.arena.attr(addr) & ATTR_READ != 0 {
            // SAFETY: the page is mapped readable, and holds both bytes, as `addr` is even.
            return u16::from_be_bytes(unsafe { self.arena.base().add(addr as usize).cast::<[u8; 2]>().read() });
        }
        match (byte(addr), byte(addr | 1)) {
            (Some(high), Some(low)) => u16::from_be_bytes([high, low]),
            _ => self.board.read16(addr).unwrap_or(0xFFFF),
        }
    }

    fn read_run(&self, addr: u32, bytes: &mut [u8]) {
        let (mut addr, mut rest) = (addr, bytes);
        while !rest.is_empty() {
            // The rest of a page, or a word where there is none to read.
            let page = self.arena.read_page_from(addr);
            let (now, later) = rest.split_at_mut(page.map_or(2, <[u8]>::len).min(rest.len()));
            match page {
                Some(page) => now.copy_from_slice(&page[..now.len()]),
                None => now.copy_from_slice(&self.read(addr).to_be_bytes()),
            }
            addr += now.len() as u32;
            rest = later;
        }
    }
}

/// Lends the VDP and what it reads by DMA.
macro_rules! vdp {
    ($bus:expr) => {
        (&mut $bus.vdp, &Source { arena: &$bus.arena, board: &$bus.board })
    };
}

/// A loop of the 68000 that does nothing but write one value to the VDP's data port and count, and where
/// it is ([`Bus::run_data_loop`]).
#[derive(Debug, Clone, Copy)]
pub struct DataLoop {
    /// What each of its writes writes, a word or a long,
    pub value: u32,
    pub bytes: u32,
    /// and the cycles of the instruction before that and after it.
    pub before: u32,
    pub after: u32,
    /// The writes of an iteration.
    pub writes: u32,
    /// The cycles of the branch after them when it goes back, and when it ends the loop.
    pub back: u32,
    pub over: u32,
    /// The next instruction: a write, after as many of the iteration, or the branch after them all.
    pub at: u32,
    /// The iterations that do not have their branch behind them.
    pub left: u32,
    /// The instructions done.
    pub done: u64,
}

/// A loop of the 68000 that reads the VDP's status with its first instruction, and does nothing else but
/// wait for bits of it to change ([`Bus::skip_status_loop`]).
#[derive(Debug, Clone, Copy)]
pub struct StatusLoop<'a> {
    /// The bits that decide where its branches go.
    pub tested: u16,
    /// The cycles of each instruction of an iteration, without the stolen ones,
    pub cycles: &'a [u32],
    /// and those of the first up to the end of the read.
    pub read: u32,
}

/// How far [`Bus::skip_status_loop`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusSkip {
    /// The instructions that it went past,
    pub done: u64,
    /// and how many of them are of the iteration that the loop is in: 0 at its start.
    pub at: usize,
    /// What the last read gave, without the bits that are not connected.
    pub status: u16,
}

#[derive(Debug)]
pub struct Bus {
    /// Cycles of the 68000 since power-on.
    pub clock: u64,
    /// The cycle from which on [`Bus::events`] is to run before the next instruction.
    pub deadline: u64,
    /// The level of the interrupt that is requested, or 0.
    pub irq: u8,
    /// The last word that the 68000 fetched: what a read gives where nothing answers.
    pub open: u16,
    /// The cycle from which on the next cycles are stolen ([`STEAL`]).
    pub(crate) steal: u64,
    /// Start and end, in master clocks, of the last time that the 68000 waited for the VDP
    /// with the bus, which the Z80 cannot have meanwhile.
    pub(crate) held: (u64, u64),
    pub arena: Arena,
    pub board: Board,
    banked: bool,
    pub vdp: Vdp,
    /// The words of [`Bus::run_data_loop`] that the VDP is still to be given, during events.
    repeat: Option<Repeat>,
    pub sound: Sound,
    pub sub: Sub,
    /// The 68000 while the Z80 runs ahead of it.
    pub(crate) ahead: Option<Ahead>,
    /// What runs the Z80's code, or else the interpreter.
    pub sub_engine: Option<Box<dyn Engine>>,
    pub io: Io,
    pub region: cart::Region,
    pub(crate) rom_patches: Vec<RomPatch>,
    watch: Option<Box<BusWatch>>,
    watch_pages: Vec<usize>,
    /// Counts the times that pages were mapped otherwise: the JIT looks at its code again then.
    pub map_generation: u64,
    /// Counts the bytes that the Z80 wrote to the 68000's memory. Nothing else changes that in
    /// [`Bus::events`], after which compiled code in RAM goes on if none was written.
    pub written_by_sub: u64,
}

impl Bus {
    pub fn new(cart: &Cartridge, region: cart::Region, pads: [Pad; 2]) -> io::Result<Self> {
        let mut arena = arena::new(cart.rom.len())?;
        arena.region_mut(Region::Rom).copy_from_slice(&cart.rom);
        let mut bus = Self {
            clock: 0,
            deadline: 0,
            irq: 0,
            open: 0xFFFF,
            steal: STEAL.0,
            held: (0, 0),
            arena,
            board: Board::new(cart),
            banked: cart.banked,
            vdp: Vdp::new(region.pal()),
            repeat: None,
            sound: Sound::default(),
            sub: Sub::default(),
            ahead: None,
            sub_engine: None,
            io: Io::new(pads),
            region,
            rom_patches: Vec::new(),
            watch: None,
            watch_pages: Vec::new(),
            map_generation: 0,
            written_by_sub: 0,
        };
        bus.map_rom()?;
        Ok(bus)
    }

    /// The master clock now.
    pub fn now(&self) -> u64 {
        self.clock * CPU_DIVIDER
    }

    /// The reset button's signal: the VDP does not have it.
    pub fn reset(&mut self) {
        let now = self.now();
        self.catch_up_sub(now);
        self.sub.reset();
        self.sound.fm.reset();
        self.io.reset();
        self.board.banks = std::array::from_fn(|i| i as u8);
        self.deadline = 0;
    }

    /// Takes over from `old`, whose console this one replaces, what the user set and the
    /// picture to show until there is another.
    pub(crate) fn keep_settings(&mut self, old: &mut Bus) {
        self.vdp.resume(std::mem::take(&mut old.vdp.renderer));
        self.sound.fm.muted = old.sound.fm.muted;
        self.sound.psg.muted = old.sound.psg.muted;
        self.io.held = old.io.held;
    }

    /// Maps ROM as the banks and the SRAM's switch say, with the cheats' patches.
    pub fn map_rom(&mut self) -> io::Result<()> {
        self.map_generation += 1;
        let size = self.arena.region_len(Region::Rom).div_ceil(PAGE_SIZE);
        for bank in 0..8 {
            let shown = if self.banked { usize::from(self.board.banks[bank]) } else { bank };
            let mut page = 0;
            while page < BANK_PAGES {
                let first = bank * BANK_PAGES + page;
                if self.board.covers((first << PAGE_SHIFT) as u32) {
                    self.arena.map(first, None, false)?;
                    page += 1;
                    continue;
                }
                let from = mirror(shown * BANK_PAGES + page, size);
                // The pages that follow each other in ROM too, up to the SRAM.
                let run = (1..BANK_PAGES - page)
                    .find(|&n| {
                        mirror(shown * BANK_PAGES + page + n, size) != from + n
                            || self.board.covers(((first + n) << PAGE_SHIFT) as u32)
                    })
                    .unwrap_or(BANK_PAGES - page);
                self.arena.map_run(first, run, Some((Region::Rom, from * PAGE_SIZE)), false)?;
                page += run;
            }
        }
        self.map_patches()?;
        self.watch_pages()
    }

    /// The offset in ROM of what a cartridge shows at an address, if it is ROM.
    pub fn rom_offset(&self, addr: u32) -> Option<usize> {
        let page = (addr as usize & 0xFF_FFFF) >> PAGE_SHIFT;
        self.arena.page(page).target.filter(|&(region, _)| region != Region::Ram)?;
        let bank = page / BANK_PAGES;
        let shown = if self.banked { usize::from(self.board.banks[bank]) } else { bank };
        let size = self.arena.region_len(Region::Rom).div_ceil(PAGE_SIZE);
        Some(mirror(shown * BANK_PAGES + page % BANK_PAGES, size) * PAGE_SIZE + addr as usize % PAGE_SIZE)
    }

    /// Watch accesses to the addresses of `watch`, or none: the pages with them go the slow way,
    /// wherever they appear.
    pub fn set_watch(&mut self, watch: Option<BusWatch>) -> io::Result<()> {
        self.map_generation += 1;
        self.watch = watch.map(Box::new);
        self.watch_pages()
    }

    /// Has the pages with watched addresses go the slow way, and no others.
    fn watch_pages(&mut self) -> io::Result<()> {
        for page in std::mem::take(&mut self.watch_pages) {
            self.arena.set_slow(page, false)?;
        }
        if let Some(watch) = &self.watch {
            let targets: Vec<_> = watch
                .ranges()
                .flat_map(|(first, last)| (first >> PAGE_SHIFT) as usize..=(last >> PAGE_SHIFT) as usize)
                .filter_map(|page| self.arena.page(page).target)
                .collect();
            for page in 0..PAGES {
                if self.arena.page(page).target.is_some_and(|t| targets.contains(&t)) {
                    self.arena.set_slow(page, true)?;
                    self.watch_pages.push(page);
                }
            }
        }
        Ok(())
    }

    /// The accesses that the watch saw since this was called, in their order.
    pub fn take_watch_hits(&mut self) -> Vec<WatchHit> {
        self.watch.as_mut().map_or_else(Vec::new, |watch| std::mem::take(&mut watch.hits))
    }

    #[inline]
    fn note(&mut self, addr: u32, value: u16, bytes: u32, write: bool) {
        if let Some(watch) = &mut self.watch
            && watch.watches(addr, bytes, write)
        {
            watch.hits.push(WatchHit { addr, value, bytes: bytes as u8, write, line: self.vdp.line });
        }
    }

    /// What comes of itself up to now: the VDP's lines and interrupts, the Z80's time. The next
    /// deadline is ahead after it.
    pub fn events(&mut self) {
        loop {
            self.take_stolen();
            self.event();
            // The Z80 may have kept the bus beyond it.
            if self.clock < self.deadline {
                break;
            }
        }
    }

    /// An event, for which the stolen cycles are taken.
    #[inline]
    pub(crate) fn event(&mut self) {
        let now = self.now();
        self.begin_event(now);
        self.end_event(now);
    }

    /// Brings the VDP to an event at the master clock `now`.
    #[inline]
    pub(crate) fn begin_event(&mut self, now: u64) {
        if self.repeat.is_some() && now >= self.vdp.next_event() {
            self.end_repeat();
        }
        let (vdp, source) = vdp!(self);
        vdp.run_events(now, source);
        self.sub.ahead = None;
    }

    /// Brings the Z80 to an event that has begun at the master clock `now`, since when it may have kept the
    /// bus, and sees when the next one is.
    #[inline]
    pub(crate) fn end_event(&mut self, now: u64) {
        self.go_on_sub(now);
        self.sub.adapt(self.clock);
        self.request();
    }

    /// Brings the VDP up to now, for a debugger to see its memories. It leaves the console as it
    /// runs, as the VDP does what it does by then anyway.
    pub fn catch_up_vdp(&mut self) {
        let now = self.now();
        let (vdp, source) = vdp!(self);
        vdp.run(now, source);
    }

    /// The VDP as it is once it has done what it left for later ([`Vdp::settle`]).
    pub(crate) fn settled_vdp(&self) -> Vdp {
        let mut vdp = self.vdp.clone();
        vdp.settle(&Source { arena: &self.arena, board: &self.board });
        vdp
    }

    /// Takes the cycles that are stolen by now.
    #[inline]
    pub(crate) fn take_stolen(&mut self) {
        if self.clock >= self.steal {
            let times = (self.clock - self.steal) / STEAL.0 + 1;
            self.clock += times * STEAL.1;
            self.steal += times * STEAL.0;
        }
    }

    /// Takes the cycles that were stolen before the access that the 68000 has just made.
    fn take_stolen_before(&mut self) {
        self.clock -= 4;
        self.take_stolen();
        self.clock += 4;
        if self.clock >= self.steal {
            self.steal += STEAL.0;
        }
    }

    /// Brings the sound up to now at the end of a frame.
    pub fn end_frame(&mut self) {
        let now = self.now();
        self.catch_up_sub(now);
        self.sound.run(now);
        self.sound.settle();
    }

    /// Sees which interrupt is requested, and when to look again.
    fn request(&mut self) {
        let now = self.now();
        self.irq = self.vdp.interrupt(now.saturating_sub(INTERRUPT_DELAY));
        self.deadline = if self.vdp.interrupt(now) == self.irq {
            self.vdp.next_event().div_ceil(CPU_DIVIDER).min(self.clock + self.sub.step)
        } else {
            self.clock + 1
        };
    }

    /// Has the 68000 wait up to the master clock `until`, as the VDP keeps the bus.
    fn wait(&mut self, until: u64) {
        let now = self.now();
        if until > now {
            self.held = (now, until);
            self.lose(until.div_ceil(CPU_DIVIDER) - self.clock);
        }
    }

    /// Has the 68000 lose cycles as another keeps the bus.
    pub(crate) fn lose(&mut self, cycles: u64) {
        // Nothing steals any from those that it waits.
        self.steal += cycles;
        self.clock += cycles;
    }

    fn write_vdp(&mut self, addr: u32, v: u16) {
        let now = self.now();
        let (vdp, source) = vdp!(self);
        match addr & 0x1E {
            0 | 2 => {
                let until = vdp.write_data(now, v, source);
                self.wait(until);
            }
            4 | 6 => {
                vdp.write_control(now, v, source);
                if vdp.holds_processor() {
                    let until = vdp.run_dma(u64::MAX, source);
                    self.wait(until);
                }
                // What the VDP asks for may have changed.
                self.deadline = 0;
            }
            0x10..=0x16 => {
                self.catch_up_sub(now);
                self.sound.write_psg(now, v as u8);
            }
            0x1C | 0x1E => vdp.write_test(now, v, source),
            _ => {}
        }
    }

    /// Writes a word or a long, of `bytes`, to the VDP's data port at `addr`, as [`m68k::Bus::write16`]
    /// does with one or two. Does nothing if `addr` is another, or a debugger's watch is to see it, and
    /// gives whether it wrote.
    ///
    /// Compiled code writes most of what it has for a device there: on the way that all accesses take, a
    /// frame in which a game clears VRAM took some 4% longer.
    pub fn write_data_port(&mut self, addr: u32, value: u32, bytes: u32) -> bool {
        if !is_data_port(addr, bytes) || self.watch.is_some() {
            return false;
        }
        for word in (0..bytes / 2).rev() {
            self.clock += 4;
            self.take_stolen_before();
            let now = self.now();
            let (vdp, source) = vdp!(self);
            let until = vdp.write_data(now, (value >> (16 * word)) as u16, source);
            self.wait(until);
        }
        true
    }

    /// Whether a debugger's watch sees the accesses.
    pub fn watched(&self) -> bool {
        self.watch.is_some()
    }

    /// Runs the loop `l`, whose next instruction can run, to its end, to an interrupt above `mask` or to
    /// the end of the frame. Gives whether events brought either, after which that is to be seen to. No
    /// watch may be set. A write that has the VDP end the line, and the frame, comes after an event is due.
    ///
    /// Games clear VRAM so: of 70 frames in which the processor of five games wrote 2000 words and more
    /// to the VDP, 69 spent most of them on such loops. With each word on its own, a frame of Toy Story
    /// that writes 18000 took six times as long as others. While the Z80 plays samples an event comes
    /// after every four words or so: with the VDP given those before each, a frame took a fifth longer.
    pub fn run_data_loop(&mut self, l: &mut DataLoop, mask: u8) -> bool {
        let frame = self.vdp.frames;
        let words = l.bytes / 2;
        let halves = if words == 2 { [(l.value >> 16) as u16, l.value as u16] } else { [l.value as u16; 2] };
        let (mut repeat, mut stopped) = (self.start_repeat(l, halves), false);
        while l.left != 0 {
            if self.clock >= self.deadline {
                if self.vdp.frames != frame {
                    break;
                }
                self.repeat = repeat;
                self.events();
                repeat = self.repeat.take();
                if self.irq > mask || self.vdp.frames != frame {
                    stopped = true;
                    break;
                }
                repeat = repeat.or_else(|| self.start_repeat(l, halves));
            }
            l.done += 1;
            if l.at == l.writes {
                (l.at, l.left) = (0, l.left - 1);
                self.clock += u64::from(if l.left == 0 { l.over } else { l.back });
                continue;
            }
            self.clock += u64::from(l.before);
            for &word in &halves[..words as usize] {
                self.clock += 4;
                self.take_stolen_before();
                let now = self.now();
                let until = repeat.as_mut().and_then(|r| r.write(now)).unwrap_or_else(|| {
                    if let Some(repeat) = repeat.take() {
                        self.vdp.end_repeat(&repeat);
                    }
                    let (vdp, source) = vdp!(self);
                    vdp.write_data(now, word, source)
                });
                self.wait(until);
            }
            self.clock += u64::from(l.after);
            l.at += 1;
        }
        if let Some(repeat) = repeat {
            self.vdp.end_repeat(&repeat);
        }
        stopped
    }

    /// Begins with the words of the loop `l`, `halves` in turn, for as many as there is time for before the
    /// VDP's next event if nothing steals any, or before any event if the line reads where some of those go.
    fn start_repeat(&mut self, l: &DataLoop, halves: [u16; 2]) -> Option<Repeat> {
        let words = l.bytes / 2;
        let left = u64::from(l.left) * u64::from(l.writes);
        let each = u64::from(l.before + 4 * words + l.after);
        [self.vdp.next_event().div_ceil(CPU_DIVIDER), self.deadline].into_iter().find_map(|until| {
            let writes = until.saturating_sub(self.clock).div_ceil(each);
            self.vdp.start_repeat(halves, writes.min(left) as u32 * words)
        })
    }

    /// Gives the VDP the words that are left of [`Bus::run_data_loop`], before anything else reaches it.
    fn end_repeat(&mut self) {
        if let Some(repeat) = self.repeat.take() {
            self.vdp.end_repeat(&repeat);
        }
    }

    fn read_vdp(&mut self, addr: u32) -> u16 {
        let now = self.now();
        let (vdp, source) = vdp!(self);
        match addr & 0x1E {
            0 | 2 => {
                let (v, until) = vdp.read_data(now, source);
                self.wait(until);
                v
            }
            4 | 6 => vdp.read_status(now, source) | self.open & 0xFC00,
            8..=0xE => vdp.read_counters(now, source),
            _ => self.open,
        }
    }

    /// Goes on with the loop `l`, which has just read the VDP's status and started again, no event having
    /// come since the read: past the reads that find the bits it waits for as that one did, up to one that
    /// finds them changed or ends the frame, or to an event after which an interrupt above `mask` or the end
    /// of the frame is to be seen to. `None` if it is not worth it, with nothing done.
    ///
    /// Events come every 64 cycles while the Z80 plays samples, some two iterations. With those between
    /// two events skipped alone, and the VDP brought up to each read, the frames in which Mega Turrican
    /// waits for a fill of VRAM took three times as long as others.
    pub fn skip_status_loop(&mut self, l: &StatusLoop<'_>, mask: u8) -> Option<StatusSkip> {
        let mut holds = self.vdp.status_holds(l.tested);
        // A watch sees each read. The flags of the sprites, which a read clears, never hold.
        if self.watch.is_some() || holds <= self.now() {
            return None;
        }
        let (seen, frame) = (self.vdp.status() & l.tested, self.vdp.frames);
        let (mut done, mut at) = (0, 0);
        loop {
            if self.clock >= self.deadline {
                self.events();
                if self.irq > mask || self.vdp.frames != frame {
                    break;
                }
                if !self.vdp.status_read_left() {
                    // Something reached the chip, and may have changed it.
                    let alike = self.vdp.status() & l.tested == seen;
                    holds = if alike { self.vdp.status_holds(l.tested) } else { 0 };
                }
            }
            let mut last = false;
            if at == 0 {
                self.clock += u64::from(l.read);
                self.take_stolen_before();
                let now = self.now();
                self.clock += u64::from(l.cycles[0] - l.read);
                let (vdp, source) = vdp!(self);
                vdp.leave_status_read(now);
                if now >= holds {
                    let changed = vdp.make_status_read(source).is_some_and(|status| status & l.tested != seen);
                    last = changed || vdp.frames != frame;
                    holds = vdp.status_holds(l.tested);
                }
            } else {
                self.clock += u64::from(l.cycles[at]);
            }
            done += 1;
            at = if at + 1 == l.cycles.len() { 0 } else { at + 1 };
            if last {
                break;
            }
        }
        let (vdp, source) = vdp!(self);
        Some(StatusSkip { done, at, status: vdp.end_status_reads(source)? })
    }

    /// The version register's value.
    pub fn version(&self) -> u8 {
        let overseas = self.region != cart::Region::Japan;
        // Nothing is plugged into the expansion port.
        0x20 | u8::from(overseas) << 7 | u8::from(self.region.pal()) << 6
    }

    #[cold]
    fn read_slow(&mut self, addr: u32) -> u16 {
        let v = self.read_devices(addr);
        self.note(addr, v, 2, false);
        v
    }

    /// The word with the byte at an address whose page goes the slow way.
    fn read_devices(&mut self, exact: u32) -> u16 {
        let addr = exact & !1;
        if let Some((region, offset)) = self.arena.resolve(addr) {
            let bytes = &self.arena.region(region)[offset..offset + 2];
            return u16::from_be_bytes([bytes[0], bytes[1]]);
        }
        self.take_stolen_before();
        match addr >> 16 {
            0..=0x3F => self.board.read16(addr).unwrap_or(self.open),
            0xA0 => {
                self.clock += Z80_WAIT;
                let now = self.now();
                self.catch_up_sub(now);
                if !self.sub.stopped() {
                    return self.open;
                }
                // The Z80's bus has 8 bits: a byte comes on both halves.
                u16::from(self.read_sub(exact as u16, self.now())) * 0x101
            }
            0xA1 => match addr >> 8 & 0xFF {
                0 if addr & 0xE0 == 0 => {
                    u16::from(self.io.read((addr >> 1 & 0xF) as usize, self.clock, self.version())) * 0x101
                }
                0x11 => {
                    let now = self.now();
                    self.catch_up_sub(now);
                    self.open & !0x100 | u16::from(!self.sub.stopped()) << 8
                }
                _ => self.open,
            },
            0xC0..=0xDF if addr & 0x7_00E0 == 0 => self.read_vdp(addr),
            _ => self.open,
        }
    }

    /// Writes a word, or a byte to one half of the bus: `lanes` has 0xFF for each half that is
    /// written.
    #[cold]
    fn write_slow(&mut self, addr: u32, v: u16, lanes: u16) {
        let (at, value, bytes) = match lanes {
            0xFF00 => (addr, v & 0xFF, 1),
            0x00FF => (addr | 1, v & 0xFF, 1),
            _ => (addr, v, 2),
        };
        self.note(at, value, bytes, true);
        if is_vdp(addr) {
            // Where most of these go, and no memory is.
            self.take_stolen_before();
            return self.write_vdp(addr, v);
        }
        let written = |i: u32| lanes >> (8 - 8 * i) & 0xFF != 0;
        let memory = self.arena.resolve(addr).is_some();
        if !memory {
            self.take_stolen_before();
        }
        match addr >> 16 {
            page if memory || page < 0x40 => {
                for i in (0..2).filter(|&i| written(i)) {
                    self.store(addr + i, v.to_be_bytes()[i as usize]);
                }
            }
            0xA0 => {
                self.clock += Z80_WAIT;
                let now = self.now();
                self.catch_up_sub(now);
                if self.sub.stopped() {
                    // Of a word the Z80's bus takes the high byte.
                    let (at, byte) = if written(0) { (addr, v >> 8) } else { (addr | 1, v) };
                    let until = self.write_sub(at as u16, byte as u8, self.now());
                    self.wait(until);
                }
            }
            0xA1 => match addr >> 8 & 0xFF {
                0 if addr & 0xE0 == 0 && written(1) => {
                    self.io.write((addr >> 1 & 0xF) as usize, self.clock, v as u8);
                }
                0x11 | 0x12 if written(0) => {
                    let now = self.now();
                    self.catch_up_sub(now);
                    let on = v & 0x100 != 0;
                    if addr >> 8 & 0xFF == 0x11 {
                        self.sub.requested = on;
                    } else if !on {
                        self.sub.reset();
                        self.sound.run(now);
                        self.sound.fm.reset();
                    } else {
                        self.sub.reset = false;
                    }
                }
                0x30 if written(1) => self.write_board(addr & 0xFE, v as u8),
                _ => {}
            },
            _ => {}
        }
    }

    /// Writes a byte to RAM or SRAM, if either is at the address.
    fn store(&mut self, addr: u32, v: u8) {
        if let Some((region, offset)) = self.arena.resolve(addr) {
            if region == Region::Ram {
                self.arena.region_mut(region)[offset] = v;
            }
        } else if let Some(at) = self.board.sram_at(addr).filter(|_| self.board.sram_writable) {
            self.board.sram_bytes[at] = v;
        }
    }

    /// The cartridge's registers at $A130F1 to $A130FF.
    fn write_board(&mut self, register: u32, v: u8) {
        let before = (self.board.sram_on, self.board.banks);
        match register {
            0xF0 => {
                if self.board.sram.is_some() {
                    self.board.sram_on = v & 1 != 0;
                    self.board.sram_writable = v & 2 == 0;
                }
            }
            0xF2..=0xFE if self.banked => self.board.banks[(register as usize & 0xF) / 2] = v & 0x3F,
            _ => {}
        }
        if before != (self.board.sram_on, self.board.banks) {
            self.map_rom().expect("the host maps pages of ROM");
        }
    }

    /// The byte at `addr` as a debugger sees it, without what a read would do; none where
    /// nothing answers or a read would change something.
    pub fn peek(&self, addr: u32) -> Option<u8> {
        let addr = addr & 0xFF_FFFF;
        if let Some((region, offset)) = self.arena.resolve(addr) {
            return self.arena.region(region).get(offset).copied();
        }
        match addr >> 16 {
            0..=0x3F => self.board.sram_at(addr).map(|i| self.board.sram_bytes[i]),
            0xA0 if addr & 0xFFFF < 0x4000 => Some(self.sub.ram()[addr as usize & 0x1FFF]),
            0xA1 if addr & 0xFFE0 == 0 => Some(self.io.read((addr >> 1 & 0xF) as usize, self.clock, self.version())),
            _ => None,
        }
    }

    /// The word at an even address as a debugger sees it, with 0 for bytes that none answers.
    pub fn peek16(&self, addr: u32) -> u16 {
        u16::from_be_bytes([0, 1].map(|i| self.peek(addr + i).unwrap_or(0)))
    }

    /// Changes memory at `addr` as a debugger does: work RAM, SRAM and the Z80's RAM. Gives
    /// whether it did.
    pub fn poke(&mut self, addr: u32, v: u8) -> bool {
        let addr = addr & 0xFF_FFFF;
        if let Some((Region::Ram, offset)) = self.arena.resolve(addr) {
            self.arena.region_mut(Region::Ram)[offset] = v;
        } else if let Some(at) = self.board.sram_at(addr) {
            self.board.sram_bytes[at] = v;
        } else if addr >> 16 == 0xA0 && addr & 0xFFFF < 0x4000 {
            self.sub.ram_mut()[addr as usize & 0x1FFF] = v;
        } else {
            return false;
        }
        true
    }

    /// The word that the Z80 reads from the 68000's bus; it does not see the devices there but
    /// the VDP.
    pub(crate) fn read16_for_sub(&mut self, addr: u32) -> u16 {
        let source = Source { arena: &self.arena, board: &self.board };
        match addr >> 16 {
            0..=0x3F | 0xE0..=0xFF => {
                let v = source.read(addr);
                self.note(addr, v, 2, false);
                v
            }
            0xC0..=0xDF if addr & 0x7_00E0 == 0 && addr & 0x1C != 0 => {
                self.join();
                self.end_repeat();
                let (vdp, source) = vdp!(self);
                vdp.make_status_read(source);
                vdp.settle(source);
                vdp.status()
            }
            _ => 0xFFFF,
        }
    }

    /// Writes a byte for the Z80 at the master clock `time`; gives when that goes on, which waits while the
    /// VDP's FIFO is full.
    pub(crate) fn write8_for_sub(&mut self, addr: u32, v: u8, time: u64) -> u64 {
        let word = u16::from(v) * 0x101;
        match addr >> 16 {
            0..=0x3F | 0xE0..=0xFF => {
                self.join();
                self.note(addr, u16::from(v), 1, true);
                self.store(addr, v);
                self.written_by_sub += 1;
            }
            // The PSG, which nothing else sees.
            0xC0..=0xDF if addr & 0x7_00F9 == 0x11 => self.sound.write_psg(time, v),
            0xC0..=0xDF if addr & 0x7_00E0 == 0 => {
                self.join();
                self.end_repeat();
                let (vdp, source) = vdp!(self);
                vdp.make_status_read(source);
                match addr & 0x1E {
                    0 | 2 => {
                        // The Z80 is brought up after the chip, which is ahead of it then: that is no time that it
                        // waits.
                        let ahead = *self.sub.ahead.get_or_insert(vdp.due().saturating_sub(time));
                        return time.max(vdp.write_data(time, word, source) - ahead);
                    }
                    4 | 6 => {
                        vdp.write_control(time, word, source);
                        self.deadline = 0;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        time
    }

    /// Reads the VDP's status or counters for the Z80.
    pub(crate) fn read_vdp_for_sub(&mut self, addr: u16, time: u64) -> u8 {
        self.join();
        self.end_repeat();
        let (vdp, source) = vdp!(self);
        vdp.make_status_read(source);
        let word = match addr & 0x1E {
            4 | 6 => vdp.read_status(time, source) | 0xFC00,
            8..=0xE => vdp.read_counters(time, source),
            _ => 0xFFFF,
        };
        word.to_be_bytes()[usize::from(addr & 1)]
    }
}

/// Whether the VDP's registers are at `addr`.
fn is_vdp(addr: u32) -> bool {
    matches!(addr >> 16 & 0xFF, 0xC0..=0xDF) && addr & 0x7_00E0 == 0
}

/// Whether a write of a word or a long, of `bytes`, at `addr` goes to the VDP's data port, which is
/// there twice, for the two words of a long.
pub fn is_data_port(addr: u32, bytes: u32) -> bool {
    is_vdp(addr) && addr & 0x1F <= 4 - bytes && addr & 1 == 0
}

/// Whether the VDP, the Z80's side, the controllers or the cartridge's registers may answer at
/// `addr`.
pub fn is_device(addr: u32) -> bool {
    matches!(addr >> 16 & 0xFF, 0xA0 | 0xA1 | 0xC0..=0xDF)
}

/// Whether a read at `addr` gives the VDP's status.
pub fn is_vdp_status(addr: u32) -> bool {
    matches!(addr >> 16 & 0xFF, 0xC0..=0xDF) && addr & 0x7_00FC == 4
}

/// The page of a ROM of `size` pages at `page` of its space: a chip appears again up to the next
/// power of two, and all of them after that.
fn mirror(page: usize, size: usize) -> usize {
    let (mut page, mut size, mut base) = (page % size.next_power_of_two(), size, 0);
    while page >= size {
        // The largest chip lies first; what is left is mirrored behind it.
        let chip = size.next_power_of_two() / 2;
        page -= chip;
        base += chip;
        size -= chip;
        page %= size.next_power_of_two();
    }
    base + page
}

impl m68k::Bus for Bus {
    #[inline]
    fn idle(&mut self, cycles: u32) {
        self.clock += u64::from(cycles);
    }

    #[inline]
    fn read16(&mut self, addr: u32) -> u16 {
        let addr = addr & 0xFF_FFFE;
        self.clock += 4;
        if self.arena.attr(addr) & ATTR_READ != 0 {
            // SAFETY: the page is mapped readable, and holds both bytes, as `addr` is even.
            return u16::from_be_bytes(unsafe { self.arena.base().add(addr as usize).cast::<[u8; 2]>().read() });
        }
        self.read_slow(addr)
    }

    #[inline]
    fn read8(&mut self, addr: u32) -> u8 {
        let addr = addr & 0xFF_FFFF;
        self.clock += 4;
        if let Some(v) = self.arena.read(addr) {
            return v;
        }
        let v = self.read_devices(addr).to_be_bytes()[(addr & 1) as usize];
        self.note(addr, u16::from(v), 1, false);
        v
    }

    #[inline]
    fn write16(&mut self, addr: u32, value: u16) {
        let addr = addr & 0xFF_FFFE;
        self.clock += 4;
        if self.arena.attr(addr) & ATTR_WRITE != 0 {
            // SAFETY: the page is mapped writable, and holds both bytes, as `addr` is even.
            unsafe { self.arena.base().add(addr as usize).cast::<[u8; 2]>().write(value.to_be_bytes()) };
        } else {
            self.write_slow(addr, value, 0xFFFF);
        }
    }

    #[inline]
    fn write8(&mut self, addr: u32, value: u8) {
        let addr = addr & 0xFF_FFFF;
        self.clock += 4;
        if !self.arena.write(addr, value) {
            self.write_slow(addr & !1, u16::from(value) * 0x101, if addr & 1 == 0 { 0xFF00 } else { 0xFF });
        }
    }

    #[inline]
    fn fetch(&mut self, addr: u32) -> u16 {
        let v = self.read16(addr);
        self.open = v;
        v
    }

    /// The bus's arbiter does not know this access: it gives the byte, and the write gets lost.
    fn read_modify_write(&mut self, addr: u32) -> u8 {
        let v = self.read8(addr);
        self.clock += 6;
        v
    }

    /// None of the devices listens to the processor's signal.
    fn reset_devices(&mut self) {}

    fn acknowledge(&mut self, level: u8) -> u8 {
        self.clock = (self.clock + ACKNOWLEDGE).next_multiple_of(E_CLOCK);
        self.vdp.acknowledge(level);
        self.request();
        24 + level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dma_reads_a_run_as_its_words() {
        // A ROM that ends within a page, with an SRAM behind it that has every other byte.
        let mut rom: Vec<u8> = (0..0x1_1800_u32).map(|i| ((i * 7) >> 3) as u8).collect();
        rom[0x1B0..0x1BC].copy_from_slice(b"RA\xF8\x20\x00\x20\x00\x01\x00\x20\x3F\xFF");
        let cart = Cartridge::parse(&rom).unwrap();
        assert!(cart.header.sram.is_some());
        let mut bus = Bus::new(&cart, cart::Region::Americas, [Pad::ThreeButtons; 2]).unwrap();
        bus.board.sram_bytes.iter_mut().enumerate().for_each(|(i, v)| *v = i as u8);
        for (i, v) in bus.arena.region_mut(Region::Ram).iter_mut().enumerate() {
            *v = ((i * 5) >> 2) as u8;
        }
        // A page that is watched goes the slow way.
        bus.arena.set_slow(0x3000 >> PAGE_SHIFT, true).unwrap();
        let source = Source { arena: &bus.arena, board: &bus.board };
        for first in [0, 0x2F80, 0x3F80, 0x1_1700, 0x1_FF80, 0x1F_FF80, 0x20_3F80, 0xA0_0000, 0xDF_FF80, 0xFF_FF00] {
            let mut run = [0; 0x100];
            source.read_run(first, &mut run);
            let words: Vec<u8> = (first..).step_by(2).take(0x80).flat_map(|a| source.read(a).to_be_bytes()).collect();
            assert_eq!(run[..], words, "{first:06X}");
        }
    }

    #[test]
    fn a_rom_appears_again_after_its_end() {
        let pages = |size: usize| (0..8).map(|p| mirror(p, size)).collect::<Vec<_>>();
        assert_eq!(pages(8), [0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(pages(2), [0, 1, 0, 1, 0, 1, 0, 1]);
        assert_eq!(pages(3), [0, 1, 2, 2, 0, 1, 2, 2]);
        assert_eq!(pages(6), [0, 1, 2, 3, 4, 5, 4, 5]);
    }
}
