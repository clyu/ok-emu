//! The VDP: its ports, memories, FIFO and DMA, the counters and interrupts, and the picture
//! ([`render`]).
//!
//! The chip is run up to a time whenever something reaches for it ([`Vdp::run`]) and at the end
//! of every line. It uses the slots of a line ([`timing`]) as they come: what the processor
//! writes waits in the FIFO of four words for a free one, and so do DMA and reads. A line is
//! drawn when it ends, and up to where the beam is before something that shows changes.
//!
//! References: Kabuto's notes on the hardware (<https://plutiedev.com/mirror/kabuto-hardware-notes>)
//! for the counters, the slots, DMA, the mode with 128 KiB of VRAM and the test register;
//! <https://md.railgun.works/index.php?title=VDP> for the registers;
//! <https://gendev.spritesmind.net/forum/viewtopic.php?t=787> for the lines on which the counter
//! of the horizontal interrupt goes on. The delays of the FIFO, of DMA and of reads below are
//! those with which the programs of `vdp_ports` and `instruction_times` in `tests/test_roms.rs`
//! find what they expect of a console.

pub mod render;
pub mod timing;

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use render::Renderer;
use timing::{H32, H40, LINE, Timing};

use crate::clock::CPU_DIVIDER;
use crate::counters;

pub const VRAM_SIZE: usize = 0x1_0000;

/// Master clocks from a write to the data port until a slot can take the word.
const FIFO_DELAY: u64 = 3 * 16;
/// Master clocks from the command of a DMA from the processor's memory until its first word is
/// fetched.
const DMA_DELAY: u64 = 32;
/// Master clocks from the end of the command of a read, or of the read before, until the slots can
/// fetch a word, and from the slot that does until the processor has it.
const READ_DELAY: u64 = 28;
const READ_TIME: u64 = 20;

/// Where DMA reads the processor's memory.
pub trait DmaSource {
    fn read(&self, addr: u32) -> u16;

    /// Reads words from `addr` on into `bytes`, the high byte of each first.
    fn read_run(&self, addr: u32, bytes: &mut [u8]) {
        for (addr, word) in (addr..).step_by(2).zip(bytes.as_chunks_mut::<2>().0) {
            *word = self.read(addr).to_be_bytes();
        }
    }
}

/// The VDP's memories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Memory {
    Vram,
    Cram,
    Vsram,
}

/// A word on its way to a memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Entry {
    data: u16,
    address: u32,
    code: u8,
    /// VRAM takes a word in two slots: the first was.
    half: bool,
    /// When a slot can take it.
    ready: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Dma {
    #[default]
    None,
    /// From the processor's memory, while the processor waits.
    Bus,
    /// Waits for a word at the data port,
    FillWait,
    /// or for that word to leave the FIFO,
    FillStart,
    /// and fills.
    Fill,
    /// Within VRAM, with the byte that it read.
    Copy(Option<u8>),
}

/// What the processor waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Nothing,
    /// Room in the FIFO.
    Room,
    /// A word to read.
    Read,
    /// The end of DMA from its memory.
    Dma,
}

/// Reads of the status that the chip was left to make later ([`Vdp::leave_status_read`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum StatusRead {
    #[default]
    None,
    /// The last came at this time, and is still to be made, as is the one before it, if any was left.
    Left { at: u64, before: Option<u64> },
    /// The last gave this.
    Made(u16),
}

/// Words that the processor writes to the data port over and over, which go side by side to a part of
/// VRAM that nothing reads for the rest of the line: what [`Vdp::write_data`] does for each, without
/// a look at the rest of the chip. From [`Vdp::start_repeat`] to [`Vdp::end_repeat`] nothing else may
/// reach the chip but events that are not its own ([`Vdp::run_events`]).
#[derive(Debug)]
pub struct Repeat {
    timing: &'static Timing,
    blank: bool,
    line_start: u64,
    /// What is written, in turn.
    words: [u16; 2],
    /// The words so far, with the `before` that the FIFO had, and how many there may be.
    count: u32,
    before: u32,
    most: u32,
    /// Of each of the last four, the second of its slots, or the end of the line if that is over
    /// before, and when it was written.
    ends: [u16; 4],
    times: [u64; 4],
    /// The end of the word before those.
    gone: u16,
    /// The first slot that the next one can have, and the time of the last.
    slot: u16,
    last: u64,
}

impl Repeat {
    /// The second of the slots of a word that is ready at `ready`, after those of the word before it.
    #[inline]
    fn end(&self, ready: u64) -> u16 {
        let ready = self.timing.slot_from(ready.saturating_sub(self.line_start).min(LINE));
        let first = self.timing.next_free(self.blank, self.slot.max(ready));
        self.timing.next_free(self.blank, (first + 1).min(self.timing.slots))
    }

    /// Writes the next word at the master clock `now`; gives when the processor goes on. `None`, with
    /// nothing done, if that is not in this line, or if there are as many words as there may be.
    #[inline]
    pub fn write(&mut self, now: u64) -> Option<u64> {
        let at = (self.count & 3) as usize;
        let mut now = now.max(self.last);
        if self.count >= 4 {
            // Once the word before the last three has left the FIFO there is room.
            now = now.max(self.line_start + self.timing.slot_time(self.ends[at]));
        }
        if self.count == self.most || now >= self.line_start + LINE {
            return None;
        }
        self.gone = self.ends[at];
        self.ends[at] = self.end(now + FIFO_DELAY);
        self.slot = (self.ends[at] + 1).min(self.timing.slots);
        (self.times[at], self.last) = (now, now);
        self.count += 1;
        Some(now)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vdp {
    pub regs: [u8; 24],
    /// The undocumented register for tests, at $C0001C. Bit 6 hides the planes and the sprites,
    /// and bits 7-8 have one of them seen everywhere: the sprites, plane A or plane B.
    pub test: u16,
    #[serde(with = "crate::arrays::bytes")]
    pub vram: Box<[u8; VRAM_SIZE]>,
    /// 64 colours of 9 bits: blue, green, red.
    #[serde(with = "crate::arrays::items")]
    pub cram: [u16; 64],
    /// The vertical scroll of 20 columns of planes A and B, 11 bits.
    #[serde(with = "crate::arrays::items")]
    pub vsram: [u16; 40],
    /// Position, size and link of 80 sprites, which the chip keeps a copy of and only updates
    /// as VRAM is written.
    #[serde(with = "crate::arrays::bytes")]
    sprite_cache: Box<[u8; 320]>,
    /// The address that the next access has, 17 bits,
    address: u32,
    /// and its code, 6 bits: which memory, reading or writing, and DMA.
    code: u8,
    /// The next word at the control port is the second half of a command.
    second: bool,
    fifo: [Entry; 4],
    /// The entry that goes first, and how many wait.
    first: u8,
    waiting: u8,
    dma: Dma,
    /// When the DMA can start.
    dma_ready: u64,
    /// The word that a read gives, once it is fetched, and when the processor can have it.
    read: Option<(u16, u64)>,
    /// A read is to be fetched, in the slots from this time on.
    reading: Option<u64>,
    /// VRAM gives a word in two slots: the first was.
    half_read: bool,
    /// Of a European console: 313 lines of 50 frames a second.
    pub pal: bool,
    /// The master clock up to which the chip has run.
    now: u64,
    /// That up to which [`Vdp::run_events`] left it to run. A state is saved once it has.
    #[serde(skip)]
    left: u64,
    #[serde(skip)]
    status_read: StatusRead,
    /// The master clock at which the line started,
    line_start: u64,
    /// its number, from the first of the picture on,
    pub line: u16,
    /// and its first slot that has not been used.
    slot: u16,
    hint_count: u8,
    hint: bool,
    vint: bool,
    /// When they came.
    hint_time: u64,
    vint_time: u64,
    /// The dot of this line at which the vertical interrupt may come is past.
    vint_done: bool,
    /// The border below the picture has started, which lasts until the next one.
    border: bool,
    /// The picture is finished: all lines that a screen shows are drawn.
    finished: bool,
    overflow: bool,
    collision: bool,
    /// The second field of an interlaced picture.
    odd: bool,
    /// The counters as latched, with register 0's bit 1.
    latched: Option<u16>,
    /// Frames finished.
    pub frames: u64,
    #[serde(skip)]
    pub renderer: Renderer,
}

/// Has the tables ready that lines are timed with.
pub fn prepare() {
    LazyLock::force(&H40);
    LazyLock::force(&H32);
}

impl Vdp {
    pub fn new(pal: bool) -> Self {
        Self {
            regs: [0; 24],
            test: 0,
            vram: vec![0; VRAM_SIZE].into_boxed_slice().try_into().expect("its size"),
            cram: [0; 64],
            vsram: [0; 40],
            sprite_cache: Box::new([0; 320]),
            address: 0,
            code: 0,
            second: false,
            fifo: [Entry::default(); 4],
            first: 0,
            waiting: 0,
            dma: Dma::None,
            dma_ready: 0,
            read: None,
            reading: None,
            half_read: false,
            pal,
            now: 0,
            left: 0,
            status_read: StatusRead::None,
            line_start: 0,
            line: 0,
            slot: 0,
            hint_count: 0,
            hint: false,
            vint: false,
            hint_time: 0,
            vint_time: 0,
            vint_done: false,
            border: false,
            finished: false,
            overflow: false,
            collision: false,
            odd: false,
            latched: None,
            frames: 0,
            renderer: Renderer::default(),
        }
    }

    fn timing(&self) -> &'static Timing {
        if self.h40() { &H40 } else { &H32 }
    }

    /// 40 cells to a line rather than 32.
    pub fn h40(&self) -> bool {
        self.regs[12] & 1 != 0
    }

    /// Lines of the picture.
    pub fn height(&self) -> u16 {
        if self.regs[1] & 8 != 0 { 240 } else { 224 }
    }

    /// Lines of a frame.
    pub fn lines(&self) -> u16 {
        if self.pal { 313 } else { 262 }
    }

    fn display(&self) -> bool {
        self.regs[1] & 0x40 != 0
    }

    /// The chip is in the border, but not in its last line, which prepares the picture.
    fn vertical_blank(&self) -> bool {
        self.border && self.line != self.lines() - 1
    }

    /// The chip draws nothing now, and leaves its slots to the processor.
    fn blank(&self) -> bool {
        !self.display() || self.vertical_blank()
    }

    /// The border starts in the line after the picture, by the height that it has at any time in
    /// that line. So a height that is 240 in line 224 and 224 in line 240 lets the picture go
    /// on through all lines of the frame.
    fn check_border(&mut self) {
        self.border |= self.line == self.height();
    }

    /// The master clock at which something happens next that the processors may notice: the end
    /// of the line, or the vertical interrupt.
    pub fn next_event(&self) -> u64 {
        let interrupt = self.interrupt_time();
        if self.line == self.height() && !self.vint_done && interrupt > self.now {
            return interrupt;
        }
        self.line_start + LINE
    }

    fn interrupt_time(&self) -> u64 {
        self.line_start + self.timing().interrupt_time
    }

    /// When the current frame's picture ended, if it has: the Z80's interrupt starts with the
    /// 68000's vertical one, and lasts a line.
    pub fn z80_interrupt(&self) -> u64 {
        self.vint_time
    }

    /// The level of the interrupts that the chip requested before `before`, and asks for.
    pub fn interrupt(&self, before: u64) -> u8 {
        if self.vint && self.regs[1] & 0x20 != 0 && self.vint_time <= before {
            6
        } else if self.hint && self.regs[0] & 0x10 != 0 && self.hint_time <= before {
            4
        } else {
            0
        }
    }

    /// The processor took the interrupt of `level`.
    pub fn acknowledge(&mut self, level: u8) {
        if level == 6 { self.vint = false } else { self.hint = false }
    }

    /// Runs up to the master clock `until`.
    pub fn run(&mut self, until: u64, source: &impl DmaSource) {
        self.advance(until, Wait::Nothing, source);
    }

    /// Runs up to the master clock `until` if something happens by then that the processors may notice
    /// ([`Vdp::next_event`]). If not, the next access or event takes the chip there first
    /// ([`Vdp::due`]).
    ///
    /// While the Z80 plays samples the console has an event every 64 cycles or so, some 1900 in a frame,
    /// and 263 of them are the chip's.
    #[inline]
    pub fn run_events(&mut self, until: u64, source: &impl DmaSource) {
        if until < self.next_event() {
            self.left = until;
        } else {
            self.make_status_read(source);
            self.run(until, source);
        }
    }

    /// Runs up to the last access of a processor or the last event, where [`Vdp::write_data`] and
    /// [`Vdp::run_events`] may have left that.
    pub fn settle(&mut self, source: &impl DmaSource) {
        if self.due() > self.now {
            self.advance(self.now, Wait::Nothing, source);
        }
    }

    /// Whether the processor waits for DMA from its memory.
    pub fn holds_processor(&self) -> bool {
        self.dma == Dma::Bus
    }

    /// Runs up to `until` or to the end of DMA from the processor's memory: gives when that
    /// was.
    pub fn run_dma(&mut self, until: u64, source: &impl DmaSource) -> u64 {
        self.advance(until, Wait::Dma, source);
        self.now
    }

    fn done(&self, wait: Wait) -> bool {
        match wait {
            Wait::Nothing => false,
            Wait::Room => self.waiting < 4,
            Wait::Read => self.read.is_some(),
            Wait::Dma => self.dma != Dma::Bus,
        }
    }

    /// The master clock up to which the chip is to have run, which [`Vdp::write_data`] and
    /// [`Vdp::run_events`] may leave to the next [`Vdp::advance`]: the time of the last word in the FIFO,
    /// or of the last event, if it has not run up to there.
    pub(crate) fn due(&self) -> u64 {
        debug_assert!(!self.status_read_left(), "something reached the chip before a read that was left");
        let now = self.now.max(self.left);
        if self.waiting == 0 {
            return now;
        }
        let last = self.fifo[usize::from((self.first + self.waiting - 1) & 3)];
        now.max(last.ready - FIFO_DELAY)
    }

    /// Runs up to `until`, or to where what the processor waits for is there.
    fn advance(&mut self, until: u64, wait: Wait, source: &impl DmaSource) {
        let until = until.max(self.due());
        while self.now < until && !self.done(wait) {
            if self.waiting == 0 {
                if self.reading.is_none() && matches!(self.dma, Dma::None | Dma::FillWait) {
                    self.pass(until);
                    return;
                }
                if self.dma == Dma::Fill && self.code & 0xF == 1 && !self.wide() {
                    self.fill_vram(until);
                    continue;
                }
            }
            let (timing, blank) = (self.timing(), self.blank());
            let full = || self.waiting == 4 && self.line_start + timing.slot_time(self.slot) >= self.dma_ready;
            if self.waiting != 0 && self.words_next() && (self.dma != Dma::Bus || full()) {
                if self.write_words(until, wait, source) && self.now >= until {
                    return;
                }
                continue;
            }
            // Nothing happens before the next free slot, unless DMA has room for a word in the FIFO.
            let fetches = self.dma == Dma::Bus && self.waiting < 4;
            let slot = if fetches { self.slot } else { timing.next_free(blank, self.slot) };
            let time = self.line_start + timing.slot_time(slot);
            if slot >= timing.slots || time > until {
                // The slots that start up to then are gone, too.
                let until = until.min(self.line_start + LINE);
                self.slot = self.slot.max(timing.slot_after(until - self.line_start));
                self.pass(until);
                continue;
            }
            self.slot = slot + 1;
            self.now = self.now.max(time);
            if timing.free(blank, slot) {
                self.use_slot(time);
            }
            if self.dma == Dma::Bus && time >= self.dma_ready && self.waiting < 4 && !timing.stalls_dma(slot) {
                self.fetch(time, source);
            }
        }
        self.pass(self.now);
    }

    /// Lets time go by up to `until`, with the ends of lines and the vertical interrupt.
    #[inline]
    fn pass(&mut self, until: u64) {
        let timing = self.timing();
        loop {
            let interrupt = self.line_start + timing.interrupt_time;
            if !self.vint_done && until >= interrupt {
                self.vint_done = true;
                if self.line == self.height() {
                    self.vint = true;
                    self.vint_time = interrupt;
                }
            }
            if until < self.line_start + LINE {
                break;
            }
            self.next_line();
        }
        let slot = timing.slot_from(until - self.line_start);
        self.slot = self.slot.max(slot);
        self.now = until;
    }

    #[inline(never)]
    fn next_line(&mut self) {
        self.finish_line();
        self.line_start += LINE;
        self.line += 1;
        self.slot = 0;
        self.vint_done = false;
        if self.line >= self.lines() {
            self.line = 0;
            self.border = false;
            self.finished = false;
        }
        // The line after the picture still counts.
        if self.border {
            self.hint_count = self.regs[10];
        } else if self.hint_count == 0 {
            self.hint_count = self.regs[10];
            self.hint = true;
            self.hint_time = self.line_start;
        } else {
            self.hint_count -= 1;
        }
        self.check_border();
        if !self.finished && (self.border || usize::from(self.line) >= render::ROWS) {
            self.finished = true;
            self.finish_frame();
        }
        self.start_line();
    }

    /// Uses a free slot: for the word that has waited longest, or DMA within the chip, or a
    /// read.
    fn use_slot(&mut self, time: u64) {
        if self.waiting != 0 {
            let index = usize::from(self.first);
            let entry = self.fifo[index];
            if entry.ready > time {
                return;
            }
            if entry.code & 7 == 1 && self.wide() {
                if entry.code & 8 == 0 {
                    self.write_wide(entry.address, entry.data, time);
                }
            } else if entry.code & 7 == 1 {
                // Two bytes, of which the low one goes first, and nowhere with bit 3 of the code.
                let [high, low] = entry.data.to_be_bytes();
                let there = entry.code & 8 == 0;
                if there {
                    let (address, v) = if entry.half { (entry.address, high) } else { (entry.address ^ 1, low) };
                    self.write_vram(address, v, time);
                }
                if !entry.half {
                    self.fifo[index].half = true;
                    return;
                }
            } else {
                self.write_word(entry.code, entry.address, entry.data, time);
            }
            self.first = (self.first + 1) & 3;
            self.waiting -= 1;
            if self.waiting == 0 && self.dma == Dma::FillStart {
                self.dma = Dma::Fill;
            }
            return;
        }
        match self.dma {
            Dma::Fill => {
                // One of the 64 KiB of VRAM is `fill_vram`'s.
                if self.code & 0xF == 1 {
                    self.write_wide(self.address, self.fill_byte().into(), time);
                } else {
                    // The other memories take the word that the FIFO has next.
                    let data = self.fifo[usize::from(self.first)].data;
                    self.write_word(self.code, self.address, data, time);
                }
                self.step_address();
                self.count_dma(1);
                return;
            }
            Dma::Copy(None) => {
                let from = u32::from(self.regs[22]) << 8 | u32::from(self.regs[21]);
                self.dma = Dma::Copy(Some(self.vram[(from ^ 1) as usize]));
                return;
            }
            Dma::Copy(Some(byte)) => {
                self.write_vram(self.address ^ 1, byte, time);
                self.dma = Dma::Copy(None);
                self.step_address();
                self.count_dma(1);
                return;
            }
            _ => {}
        }
        if self.reading.is_some_and(|from| from <= time) {
            if self.code & 0xF == 0 && !self.half_read {
                self.half_read = true;
                return;
            }
            self.half_read = false;
            self.reading = None;
            self.read = Some((self.fetch_read(), time + READ_TIME));
            self.step_address();
        }
    }

    /// Whether the word that has waited longest goes to VRAM, a byte in each of two slots.
    fn words_next(&self) -> bool {
        self.fifo[usize::from(self.first)].code & 0xF == 1 && !self.wide()
    }

    /// Goes on with the words for VRAM that the FIFO has next, to the end of the line, up to `until`
    /// or to where what the processor waits for is there. DMA from the processor's memory starts
    /// here with a full FIFO, as it has but for its first slots, and has it full again after each
    /// word. Gives whether it has let the time go by up to the first two of these.
    ///
    /// Each slot on its own took a third of the time of the frames in which games move the most to
    /// VRAM, and three fifths of one in which the processor clears it.
    fn write_words(&mut self, until: u64, wait: Wait, source: &impl DmaSource) -> bool {
        let (timing, blank, start) = (self.timing(), self.blank(), self.line_start);
        let end = timing.slot_after(until - start);
        // The slot from which on DMA can fetch the next word: it fetches one in a slot.
        let mut fetches = if self.dma == Dma::Bus { self.move_words(end, source) } else { self.slot };
        while self.waiting != 0 && self.words_next() && !self.done(wait) {
            let index = usize::from(self.first);
            let Entry { data, address, half, ready, .. } = self.fifo[index];
            let [high, low] = data.to_be_bytes();
            let mut slot = timing.next_free(blank, self.slot);
            if !half {
                if start + timing.slot_time(slot) < ready {
                    slot = timing.next_free(blank, timing.slot_from((ready - start).min(LINE)));
                }
                if slot < end {
                    let second = timing.next_free(blank, slot + 1);
                    let times = [slot, second].map(|slot| start + timing.slot_time(slot));
                    if second < end {
                        self.write_vram_word(address, data, times);
                    } else {
                        self.write_vram(address ^ 1, low, times[0]);
                    }
                    self.fifo[index].half = true;
                    slot = second;
                }
            } else if slot < end {
                self.write_vram(address, high, start + timing.slot_time(slot));
            }
            if slot >= end {
                self.slot = self.slot.max(end);
                self.pass(until.min(start + LINE));
                return true;
            }
            self.first = (self.first + 1) & 3;
            self.waiting -= 1;
            self.slot = slot + 1;
            self.now = self.now.max(start + timing.slot_time(slot));
            if self.waiting == 0 && self.dma == Dma::FillStart {
                self.dma = Dma::Fill;
                break;
            }
            if self.dma == Dma::Bus {
                let fetch = timing.next_fetch(slot.max(fetches));
                // The next word does not end before a fetch in a later slot if it is for VRAM, too, but
                // may be done in part, while DMA ends with its last fetch.
                if fetch >= end || fetch != slot && (self.dma_left() == 1 || !self.words_next()) {
                    break;
                }
                self.fetch(start + timing.slot_time(fetch), source);
                fetches = fetch + 1;
            }
        }
        false
    }

    /// Has VRAM take the words of the FIFO whose slots are over by `until`, which is in this line, all
    /// but `left` of them, while there is no DMA and no read. The chip has then run up to the last
    /// that it took, no further.
    ///
    /// [`Vdp::advance`], which has more to look at, took half as long again for them, and a third of a
    /// frame in which the processor clears VRAM.
    fn take_words(&mut self, until: u64, left: u8) {
        let (timing, blank, start) = (self.timing(), self.blank(), self.line_start);
        while self.waiting > left && self.words_next() {
            let entry = &self.fifo[usize::from(self.first)];
            let mut slot = timing.next_free(blank, self.slot);
            if start + timing.slot_time(slot) < entry.ready {
                slot = timing.next_free(blank, timing.slot_from((entry.ready - start).min(LINE)));
            }
            let second = timing.next_free(blank, (slot + 1).min(timing.slots));
            let times = [slot, second].map(|slot| start + timing.slot_time(slot));
            if entry.half || times[1] > until {
                return;
            }
            let (address, data) = (entry.address, entry.data);
            self.write_vram_word(address, data, times);
            // Not before: the compiler loads the word together with this byte, which waits for a store of
            // it that has just been made.
            self.fifo[usize::from(self.first)].half = true;
            self.first = (self.first + 1) & 3;
            self.waiting -= 1;
            (self.slot, self.now) = (second + 1, times[1]);
        }
    }

    /// Goes on at once with DMA from the processor's memory to VRAM, whose FIFO is full, for the words
    /// that VRAM has taken by the slot `end` but one, if nothing reads where they go and they lie side
    /// by side. DMA is not over then. Gives the slot from which on it can fetch the next word.
    fn move_words(&mut self, end: u16, source: &impl DmaSource) -> u16 {
        let (timing, blank, first) = (self.timing(), self.blank(), self.slot);
        let half = u32::from(self.fifo[usize::from(self.first)].half);
        let taken = (timing.free_slots(blank, first, end.max(first)) + half) / 2;
        let count = taken.min(self.dma_left()).saturating_sub(1);
        let source_word = u32::from(u16::from_le_bytes([self.regs[21], self.regs[22]]));
        let to = self.address.wrapping_sub(8) & 0xFFFF;
        // The FIFO's words have to be ready by the first of the two slots of each.
        let from = self.line_start + timing.slot_time(first);
        let in_line = (0..4).all(|i| {
            let entry = self.fifo[(u32::from(self.first) + i) as usize & 3];
            let ready = entry.ready + 16 * u64::from(half) <= from + 32 * u64::from(i);
            ready && entry.code & 0xF == 1 && entry.address == self.address.wrapping_sub(8 - 2 * i) & 0x1_FFFF
        });
        let bytes = to..to + 2 * count;
        if count < 4
            || !in_line
            || self.regs[15] != 2
            || to & 1 != 0
            || self.code & 0xF != 1
            || bytes.end > 0x1_0000
            || source_word + count > 0x1_0000
            || self.sprites_read(bytes.clone())
            || self.parts_read(bytes.clone())
        {
            return first;
        }
        for (i, to) in self.vram[bytes.start as usize..][..8].as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *to = self.fifo[(usize::from(self.first) + i) & 3].data.to_be_bytes();
        }
        let source_addr = u32::from(self.regs[23] & 0x7F) << 17 | source_word << 1;
        source.read_run(source_addr, &mut self.vram[bytes.start as usize + 8..bytes.end as usize]);
        // The last words fetched stay in the FIFO. A fetch that is put off, as DMA cannot fetch in some
        // slots, may put off the next one, but not the one after that. Whether the first of these was is
        // left out: it is ready long before its turn.
        let (mut fetches, mut last) = (first, first);
        for word in count - 3..=count {
            last = timing.free_slot(blank, first, 2 * word - half).expect("a slot of the line");
            let fetch = timing.next_fetch(last.max(fetches));
            fetches = fetch + 1;
            self.fifo[(u32::from(self.first) + word - 1) as usize & 3] = Entry {
                data: source.read(source_addr + 2 * (word - 1)),
                address: (self.address + 2 * (word - 1)) & 0x1_FFFF,
                code: self.code,
                half: false,
                ready: self.line_start + timing.slot_time(fetch) + FIFO_DELAY,
            };
        }
        self.first = ((u32::from(self.first) + count) & 3) as u8;
        self.address = (self.address + 2 * count) & 0x1_FFFF;
        self.count_dma(count as u16);
        if counters::ENABLED {
            self.renderer.counters.dma_words += u64::from(count);
        }
        self.slot = last + 1;
        self.now = self.now.max(self.line_start + timing.slot_time(last));
        fetches
    }

    /// The byte that a fill of VRAM writes: the upper one of the word that left the FIFO last.
    fn fill_byte(&self) -> u8 {
        (self.fifo[usize::from((self.first + 3) & 3)].data >> 8) as u8
    }

    /// Goes on with a fill of VRAM, of 64 KiB, to the end of the line or up to `until`: a byte in
    /// each free slot, as nothing waits in the FIFO. A game that clears VRAM as it starts has over
    /// 300 lines of them, which took three fifths of its first frame with each slot on its own.
    ///
    /// Bytes that the line does not read are written at once. Of the others each that changes has the
    /// line drawn up to it first: with that for all of them, a game that clears the planes' maps with
    /// the picture on drew its lines in 1400 parts, a third of the frame's time.
    fn fill_vram(&mut self, until: u64) {
        let (timing, blank, byte) = (self.timing(), self.blank(), self.fill_byte());
        let (first, left, step) = (self.slot, self.dma_left(), u32::from(self.regs[15]));
        let mut end = timing.slot_after(until - self.line_start).max(first);
        let count = timing.free_slots(blank, first, end).min(left);
        if let Some(last) = timing.free_slot(blank, first, left).filter(|&last| last < end) {
            end = last + 1;
        }
        let (from, to) = (self.address & 0xFFFF, (self.address & 0xFFFF) + count);
        let words = from & !1..to.next_multiple_of(2);
        if count != 0 && step == 1 && to <= 0x1_0000 && !self.sprites_read(words.clone()) && !self.line_reads(words) {
            // Each byte goes to the other address of its word, of which the first and the last may take
            // one only.
            let (from, to) = (from as usize, to as usize);
            if from & 1 != 0 {
                self.vram[from - 1] = byte;
            }
            if to & 1 != 0 {
                self.vram[to] = byte;
            }
            self.vram[from.next_multiple_of(2)..to & !1].fill(byte);
        } else {
            let (sprites, mut address) = (self.cached_sprites(), self.address);
            for slot in (first..end).filter(|&slot| timing.free(blank, slot)) {
                let to = address ^ 1;
                // Much of what a game clears is clear already.
                if self.vram[(to & 0xFFFF) as usize] != byte || sprites.contains(&to) {
                    self.write_vram(to, byte, self.line_start + timing.slot_time(slot));
                }
                address = (address + step) & 0x1_FFFF;
            }
        }
        (self.slot, self.address) = (end, (self.address + count * step) & 0x1_FFFF);
        if count != 0 {
            self.now = self.now.max(self.line_start + timing.slot_time(end - 1));
            self.count_dma(count as u16);
        }
        if self.dma == Dma::Fill {
            self.pass(until.min(self.line_start + LINE));
        }
    }

    fn step_address(&mut self) {
        self.address = (self.address + u32::from(self.regs[15])) & 0x1_FFFF;
    }

    /// The units of DMA that are left: 0 in the registers stands for 64 KiB.
    fn dma_left(&self) -> u32 {
        u32::from(u16::from_le_bytes([self.regs[19], self.regs[20]]).wrapping_sub(1)) + 1
    }

    /// Counts units of DMA, one or more and no more than are left, in the registers of its length
    /// and source.
    fn count_dma(&mut self, units: u16) {
        let [low, high] = u16::from_le_bytes([self.regs[21], self.regs[22]]).wrapping_add(units).to_le_bytes();
        (self.regs[21], self.regs[22]) = (low, high);
        let length = u16::from_le_bytes([self.regs[19], self.regs[20]]).wrapping_sub(units);
        [self.regs[19], self.regs[20]] = length.to_le_bytes();
        if length == 0 {
            self.dma = Dma::None;
            self.code &= !0x20;
        }
    }

    /// Fetches a word from the processor's memory into the FIFO.
    fn fetch(&mut self, time: u64, source: &impl DmaSource) {
        let [low, mid, high] = [self.regs[21], self.regs[22], self.regs[23]].map(u32::from);
        let addr = (high & 0x7F) << 17 | mid << 9 | low << 1;
        let data = source.read(addr);
        if counters::ENABLED {
            self.renderer.counters.dma_words += 1;
        }
        self.push(data, time);
        self.count_dma(1);
    }

    /// Puts a word into the FIFO, which has room.
    fn push(&mut self, data: u16, time: u64) {
        let index = usize::from((self.first + self.waiting) & 3);
        self.fifo[index] =
            Entry { data, address: self.address, code: self.code, half: false, ready: time + FIFO_DELAY };
        self.waiting += 1;
        self.step_address();
    }

    fn write_vram(&mut self, address: u32, v: u8, time: u64) {
        let at = (address & 0xFFFF) as usize;
        self.cache_sprite(address, v, time);
        if self.vram[at] != v {
            let word = at as u32 & !1;
            if !self.changes_unseen(word, [time; 2]) {
                self.fetch_to(time);
            }
            if self.sprites_read(word..word + 2) {
                self.sprites_to(time);
            }
            self.vram[at] = v;
        }
    }

    /// Writes a word of the FIFO: its low byte, which goes first, and then the high one, each at the
    /// time given for it.
    fn write_vram_word(&mut self, address: u32, data: u16, times: [u64; 2]) {
        let [high, low] = data.to_be_bytes();
        let word = address & 0xFFFE;
        if !self.sprites_read(word..word + 2) {
            let (at, other) = ((address & 0xFFFF) as usize, (address & 0xFFFF ^ 1) as usize);
            if (self.vram[at], self.vram[other]) == (high, low) {
                return;
            }
            if self.changes_unseen(word, times) {
                (self.vram[at], self.vram[other]) = (high, low);
                return;
            }
        }
        self.write_vram(address ^ 1, low, times[0]);
        self.write_vram(address, high, times[1]);
    }

    /// Whether the chip reads VRAM at `addresses` as the sprites' table.
    fn sprites_read(&self, addresses: std::ops::Range<u32>) -> bool {
        let table = self.sprite_table();
        table < addresses.end && addresses.start < table + 640
    }

    /// The addresses of the sprites' table for the copy of it, which heeds bit 16 of them, which
    /// VRAM lacks.
    fn cached_sprites(&self) -> std::ops::Range<u32> {
        let table = self.sprite_table() | u32::from(self.regs[5] & 0x80) << 9;
        table..table + if self.h40() { 640 } else { 512 }
    }

    /// Keeps the copy of the sprites' table up to date.
    fn cache_sprite(&mut self, address: u32, v: u8, time: u64) {
        let (sprites, address) = (self.cached_sprites(), address & 0x1_FFFF);
        if sprites.contains(&address) && address & 4 == 0 {
            let sprite = (address - sprites.start) as usize;
            let at = sprite >> 3 << 2 | sprite & 3;
            if self.sprite_cache[at] != v {
                self.sprites_to(time);
                self.sprite_cache[at] = v;
                self.renderer.sprites_changed();
            }
        }
    }

    /// The chip is set to 128 KiB of VRAM: chips side by side that take a word at once, of which
    /// the console lacks the one of the upper bytes.
    fn wide(&self) -> bool {
        self.regs[1] & 0x80 != 0
    }

    /// Writes a word of the 128 KiB: its low byte gets to where [`wide_address`] says.
    fn write_wide(&mut self, address: u32, data: u16, time: u64) {
        let [high, low] = data.to_be_bytes();
        self.cache_sprite(address & !1, high, time);
        self.cache_sprite(address | 1, low, time);
        self.write_vram(wide_address(address), low, time);
    }

    /// The address of the sprites' table.
    pub fn sprite_table(&self) -> u32 {
        let mask = if self.h40() { 0x7E } else { 0x7F };
        u32::from(self.regs[5] & mask) << 9
    }

    /// Writes a word to CRAM or VSRAM.
    fn write_word(&mut self, code: u8, address: u32, data: u16, time: u64) {
        // An odd address does not swap the bytes, as it does in VRAM.
        let index = (address >> 1 & 0x3F) as usize;
        match code & 0xF {
            3 => {
                self.set_colour(index, data >> 1 & 7 | data >> 2 & 0x38 | data >> 3 & 0x1C0, time);
            }
            5 if index < 40 => {
                self.draw_to(time);
                self.vsram[index] = data & 0x7FF;
            }
            _ => {}
        }
    }

    /// The word at the address that a read's command gave. Where the memory has fewer bits,
    /// the others come from the FIFO.
    fn fetch_read(&self) -> u16 {
        let at = (self.address & 0xFFFE) as usize;
        let index = (self.address >> 1 & 0x3F) as usize;
        let rest = self.fifo[usize::from((self.first + self.waiting) & 3)].data;
        match self.code & 0xF {
            0 if self.wide() => u16::from(self.vram[wide_address(self.address) as usize]) * 0x101,
            0 => u16::from_be_bytes([self.vram[at], self.vram[at + 1]]),
            8 => rest & !0xEEE | colour_word(self.cram[index]),
            4 => rest & !0x7FF | self.vsram.get(index).copied().unwrap_or(self.vsram[0]),
            // Bytes of VRAM: an undocumented code.
            12 => rest & 0xFF00 | u16::from(self.vram[(self.address & 0xFFFF ^ 1) as usize]),
            _ => rest,
        }
    }

    /// Writes a word to the data port at the master clock `now`; gives when the processor goes
    /// on, which waits while the FIFO is full.
    ///
    /// While there is room in any case and nothing else goes on, the chip need not run up to `now`: the
    /// words tell when they came, for the slots to take them as they would have. It then runs for a
    /// few words at a time, and up to every event that another part of the console sees.
    pub fn write_data(&mut self, now: u64, data: u16, source: &impl DmaSource) -> u64 {
        let mut now = now.max(self.due());
        let quiet = self.dma == Dma::None
            && self.reading.is_none()
            && self.line != self.height()
            && now < self.line_start + LINE;
        if quiet && self.waiting == 4 {
            self.take_words(now, 0);
            if self.waiting == 4 {
                // The processor waits until there is room.
                self.take_words(self.line_start + LINE - 1, 3);
                now = now.max(self.now);
            }
        }
        if !quiet || self.waiting == 4 {
            self.advance(now, Wait::Nothing, source);
            if self.waiting == 4 {
                self.advance(u64::MAX, Wait::Room, source);
            }
            now = self.now;
        }
        self.second = false;
        self.cancel_read();
        self.push(data, now);
        if self.dma == Dma::FillWait {
            self.dma = Dma::FillStart;
        }
        now
    }

    /// Begins with words that the processor writes to the data port, `words` in turn and `most` of them
    /// at most. `None` if [`Vdp::write_data`] is to have each.
    pub fn start_repeat(&mut self, words: [u16; 2], most: u32) -> Option<Repeat> {
        let (before, fifo, first, address) = (u32::from(self.waiting), self.fifo, self.first, self.address);
        let entry = |i: u32| &fifo[(u32::from(first) + i) as usize & 3];
        let bytes = self.repeat_bytes(before, before + most);
        let in_line = |i: u32| {
            let address = address.wrapping_sub(2 * (before - i)) & 0x1_FFFF;
            entry(i).code & 0xF == 1 && entry(i).address == address
        };
        if most == 0
            || self.dma != Dma::None
            || self.reading.is_some()
            || self.line == self.height()
            || self.code & 0xF != 1
            || self.wide()
            || self.regs[15] != 2
            || bytes.start & 1 != 0
            || bytes.end > 0x1_0000
            || !(0..before).all(in_line)
            || self.sprites_read(bytes.clone())
            || self.parts_read(bytes)
        {
            return None;
        }
        let mut repeat = Repeat {
            timing: self.timing(),
            blank: self.blank(),
            line_start: self.line_start,
            words,
            count: before,
            before,
            most: before + most,
            ends: [0; 4],
            times: [0; 4],
            gone: 0,
            slot: self.slot,
            last: self.due(),
        };
        for i in 0..before {
            let end = if entry(i).half {
                repeat.timing.next_free(repeat.blank, repeat.slot)
            } else {
                repeat.end(entry(i).ready)
            };
            repeat.ends[i as usize] = end;
            repeat.slot = (end + 1).min(repeat.timing.slots);
        }
        Some(repeat)
    }

    /// Where `count` words go, of which the FIFO has the first `before`.
    fn repeat_bytes(&self, before: u32, count: u32) -> std::ops::Range<u32> {
        let from = self.address.wrapping_sub(2 * before) & 0xFFFF;
        from..from + 2 * count
    }

    /// Ends with words that the processor wrote, as [`Vdp::write_data`] leaves the chip after them: the
    /// last four are in the FIFO, and the chip has run up to the last slot of those before them.
    pub fn end_repeat(&mut self, repeat: &Repeat) {
        let &Repeat { words, count, before, gone, .. } = repeat;
        if count == before {
            return;
        }
        self.second = false;
        self.cancel_read();
        let taken = count.saturating_sub(4);
        let bytes = self.repeat_bytes(before, taken);
        let (waited, written) = self.vram[bytes.start as usize..bytes.end as usize]
            .as_chunks_mut::<2>()
            .0
            .split_at_mut(before.min(taken) as usize);
        for (i, to) in waited.iter_mut().enumerate() {
            *to = self.fifo[(usize::from(self.first) + i) & 3].data.to_be_bytes();
        }
        let bytes = words.map(u16::to_be_bytes);
        for (i, to) in written.iter_mut().enumerate() {
            *to = bytes[i & 1];
        }
        for i in before.max(taken)..count {
            self.fifo[(u32::from(self.first) + i) as usize & 3] = Entry {
                data: words[((i - before) & 1) as usize],
                address: (self.address + 2 * (i - before)) & 0x1_FFFF,
                code: self.code,
                half: false,
                ready: repeat.times[(i & 3) as usize] + FIFO_DELAY,
            };
        }
        if taken != 0 {
            self.slot = gone + 1;
            self.now = self.now.max(self.line_start + repeat.timing.slot_time(gone));
        }
        self.first = ((u32::from(self.first) + taken) & 3) as u8;
        self.waiting = (count - taken) as u8;
        self.address = (self.address + 2 * (count - before)) & 0x1_FFFF;
    }

    /// Reads a word from the data port.
    pub fn read_data(&mut self, now: u64, source: &impl DmaSource) -> (u16, u64) {
        self.advance(now, Wait::Nothing, source);
        self.second = false;
        if self.code & 1 != 0 {
            // A console would wait forever for a read with the code of a write.
            return (self.fifo[usize::from(self.first)].data, self.now);
        }
        if self.read.is_none() {
            self.reading.get_or_insert(self.now);
            self.advance(u64::MAX, Wait::Read, source);
        }
        let (data, from) = self.read.take().unwrap_or((0, 0));
        let done = from.max(self.now).next_multiple_of(CPU_DIVIDER);
        self.reading = Some(done + READ_DELAY);
        (data, done)
    }

    /// Forgets the word that was fetched ahead, or is to be.
    fn cancel_read(&mut self) {
        self.read = None;
        self.reading = None;
        self.half_read = false;
    }

    /// Writes a word to the control port: a register, or half of a command.
    pub fn write_control(&mut self, now: u64, v: u16, source: &impl DmaSource) {
        self.advance(now, Wait::Nothing, source);
        if self.second {
            self.second = false;
            self.address = self.address & 0x3FFF | u32::from(v & 7) << 14;
            let dma = self.regs[1] & 0x10 != 0;
            let code = self.code & 3 | (v >> 2) as u8 & 0x3C;
            // Without DMA the bit for it keeps its value.
            self.code = if dma { code } else { code & 0x1F | self.code & 0x20 };
            self.command();
            return;
        }
        // Either way the low halves of address and code change.
        self.address = self.address & 0x1_C000 | u32::from(v & 0x3FFF);
        self.code = self.code & 0x3C | (v >> 14) as u8;
        if v >> 14 == 2 {
            self.set_register(usize::from(v >> 8 & 0x1F), v as u8);
        } else {
            self.second = true;
        }
    }

    /// Carries a whole command out.
    fn command(&mut self) {
        self.cancel_read();
        if self.code & 0x20 != 0 && self.regs[1] & 0x10 != 0 {
            match self.regs[23] >> 6 {
                2 => self.dma = Dma::FillWait,
                3 => self.dma = Dma::Copy(None),
                _ => {
                    self.dma = Dma::Bus;
                    self.dma_ready = self.now + DMA_DELAY;
                }
            }
        } else if self.code & 1 == 0 {
            self.reading = Some(self.now + READ_DELAY);
        }
    }

    pub fn set_register(&mut self, register: usize, v: u8) {
        // In mode 4 there are only the first 11.
        if register >= 24 || register > 10 && self.regs[1] & 4 == 0 || self.regs[register] == v {
            return;
        }
        self.draw_to(self.now);
        if register == 0 && v & 2 != self.regs[0] & 2 {
            self.latched = if v & 2 != 0 { Some(self.counters()) } else { None };
        }
        if register == 12 && v & 1 != self.regs[12] & 1 {
            // The line goes on with the other timing.
            self.regs[12] = v;
            self.slot = self.timing().slot_from(self.now - self.line_start);
            self.renderer.sprite_slot = self.slot;
        }
        self.regs[register] = v;
        if register == 12 {
            self.renderer.sprites_changed();
        }
        self.check_border();
        self.renderer.registers_changed();
    }

    /// Writes the register for tests.
    pub fn write_test(&mut self, now: u64, v: u16, source: &impl DmaSource) {
        self.advance(now, Wait::Nothing, source);
        self.draw_to(self.now);
        self.test = v;
    }

    /// Reads the status register, whose upper 6 bits are not connected.
    pub fn read_status(&mut self, now: u64, source: &impl DmaSource) -> u16 {
        self.advance(now, Wait::Nothing, source);
        self.sprites_to(self.now);
        let status = self.status();
        self.second = false;
        self.overflow = false;
        self.collision = false;
        status
    }

    /// Leaves a read of the status at the master clock `now` for later, whose tested bits are known
    /// ([`Vdp::status_holds`]). It is made ([`Vdp::make_status_read`]) before anything else reaches the
    /// chip, or before its next event: until then the chip need not run up to it, and the last two that are
    /// left do all that those before them would have done. The last one finds the flags of the sprites
    /// that came since the one before it.
    pub fn leave_status_read(&mut self, now: u64) {
        let before = if let StatusRead::Left { at, .. } = self.status_read { Some(at) } else { None };
        self.status_read = StatusRead::Left { at: now, before };
    }

    /// Whether a read is left: nothing reached the chip since then.
    pub fn status_read_left(&self) -> bool {
        matches!(self.status_read, StatusRead::Left { .. })
    }

    /// Makes the reads of the status that were left, if they were not made yet. Gives what the last one
    /// gave, up to [`Vdp::end_status_reads`].
    #[inline]
    pub fn make_status_read(&mut self, source: &impl DmaSource) -> Option<u16> {
        // Mostly none is, at the end of a line or as the Z80 reads the status, for which a call took up to 4%
        // more instructions.
        if let StatusRead::Left { at, before } = self.status_read {
            self.make_left_reads(at, before, source);
        }
        match self.status_read {
            StatusRead::Made(status) => Some(status),
            _ => None,
        }
    }

    #[inline(never)]
    fn make_left_reads(&mut self, at: u64, before: Option<u64>, source: &impl DmaSource) {
        self.status_read = StatusRead::None;
        // The events since then come after it.
        let left = std::mem::take(&mut self.left);
        if let Some(before) = before {
            self.read_status(before, source);
        }
        self.status_read = StatusRead::Made(self.read_status(at, source));
        self.left = left;
    }

    /// [`Vdp::make_status_read`], after which no more are left.
    pub fn end_status_reads(&mut self, source: &impl DmaSource) -> Option<u16> {
        let status = self.make_status_read(source);
        self.status_read = StatusRead::None;
        status
    }

    /// The status register as it reads at the time that the chip has run up to.
    pub fn status(&self) -> u16 {
        let dot = self.timing().dot_at(self.now - self.line_start);
        let (on, off) = self.timing().blank;
        let busy = self.dma != Dma::None;
        [
            self.pal,
            busy,
            (on..off).contains(&dot),
            self.blank(),
            self.odd,
            self.collision,
            self.overflow,
            self.vint,
            self.waiting == 4,
            self.waiting == 0,
        ]
        .into_iter()
        .enumerate()
        .fold(0, |status, (bit, on)| status | u16::from(on) << bit)
    }

    /// The master clock before which the bits `tested` of the status read as they do now, no later
    /// than the end of the line, if the processors do nothing but read the status; 0 if the next read
    /// may find others in any case. The chip may be ahead of the 68000, by what the Z80 did.
    pub fn status_holds(&self, tested: u16) -> u64 {
        const BUSY: u16 = 1 << 1;
        const HORIZONTAL_BLANK: u16 = 1 << 2;
        const SPRITES: u16 = 3 << 5;
        const INTERRUPT: u16 = 1 << 7;
        const FIFO: u16 = 3 << 8;
        if self.due() > self.now {
            // It has not run up to the last write yet.
            return 0;
        }
        let timing = self.timing();
        let mut until = self.line_start + LINE;
        let mut change = |bits: u16, time: u64| {
            if tested & bits != 0 {
                until = until.min(time);
            }
        };
        // A read clears those of the sprites.
        change(SPRITES, 0);
        for dot in [timing.blank.0, timing.blank.1] {
            let time = self.line_start + timing.dot_time(dot);
            change(HORIZONTAL_BLANK, if time > self.now { time } else { u64::MAX });
        }
        if self.line == self.height() && !self.vint_done {
            change(INTERRUPT, self.interrupt_time());
        }
        if self.waiting != 0 || self.dma == Dma::Bus {
            change(FIFO, 0);
        }
        match self.dma {
            Dma::None | Dma::FillWait => {}
            Dma::Bus => change(BUSY, 0),
            // Each unit that is left takes a free slot at least.
            Dma::FillStart | Dma::Fill | Dma::Copy(_) => {
                if let Some(slot) = timing.free_slot(self.blank(), self.slot, self.dma_left()) {
                    change(BUSY, self.line_start + timing.slot_time(slot));
                }
            }
        }
        until
    }

    /// Reads the V counter and, below it, the H counter.
    pub fn read_counters(&mut self, now: u64, source: &impl DmaSource) -> u16 {
        self.advance(now, Wait::Nothing, source);
        self.latched.unwrap_or_else(|| self.counters())
    }

    fn counters(&self) -> u16 {
        let dot = self.timing().dot_at(self.now - self.line_start);
        let h = self.timing().h_counter(dot) >> 1;
        let v = self.v_counter(self.line);
        let v = match self.regs[12] >> 1 & 3 {
            1 => v & 0xFE | v >> 8 & 1,
            3 => v << 1 & 0xFE | v >> 7 & 1,
            _ => v & 0xFF,
        };
        v << 8 | h & 0xFF
    }

    /// The V counter in a line, 9 bits: it jumps back below the picture, so that the last line is
    /// $1FF.
    fn v_counter(&self, line: u16) -> u16 {
        let last = match (self.pal, self.height()) {
            (false, _) => 0xEA,
            (true, 224) => 0x102,
            _ => 0x10A,
        };
        if line > last { 0x200 + line - self.lines() } else { line }
    }

    /// Goes on with a renderer from before a state was loaded.
    pub fn resume(&mut self, renderer: Renderer) {
        self.renderer = renderer;
        self.renderer.registers_changed();
        self.renderer.sprites_changed();
    }

    /// The interrupts that wait, and what the chip does: for the debugger.
    pub fn describe(&self) -> Description {
        Description {
            address: self.address,
            code: self.code,
            waiting: self.waiting,
            dma: match self.dma {
                Dma::None => "none",
                Dma::Bus => "68000",
                Dma::FillWait | Dma::FillStart | Dma::Fill => "fill",
                Dma::Copy(_) => "copy",
            },
            hint: self.hint,
            vint: self.vint,
            dot: self.timing().dot_at(self.now.saturating_sub(self.line_start).min(LINE - 1)),
        }
    }

    /// Changes a byte of a memory otherwise than through the ports.
    pub fn poke(&mut self, memory: Memory, address: usize, v: u8) {
        match memory {
            Memory::Vram => self.write_vram(address as u32, v, self.now),
            Memory::Cram => {
                let mut bytes = colour_word(self.cram[address >> 1 & 63]).to_be_bytes();
                bytes[address & 1] = v;
                self.write_word(3, (address & 0x7E) as u32, u16::from_be_bytes(bytes), self.now);
            }
            Memory::Vsram => {
                let mut bytes = self.vsram[(address >> 1) % 40].to_be_bytes();
                bytes[address & 1] = v;
                self.write_word(5, (address & 0x7E) as u32, u16::from_be_bytes(bytes), self.now);
            }
        }
    }

    pub fn peek(&self, memory: Memory, address: usize) -> u8 {
        match memory {
            Memory::Vram => self.vram[address & 0xFFFF],
            Memory::Cram => colour_word(self.cram[address >> 1 & 63]).to_be_bytes()[address & 1],
            Memory::Vsram => self.vsram[(address >> 1) % 40].to_be_bytes()[address & 1],
        }
    }
}

/// What the chip is doing, for the debugger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Description {
    pub address: u32,
    pub code: u8,
    pub waiting: u8,
    pub dma: &'static str,
    pub hint: bool,
    pub vint: bool,
    pub dot: u32,
}

/// Where a byte of 128 KiB of VRAM with an even address or the one after it lies in the 64 KiB
/// that there are: the chip gives the memory's rows and columns other bits of the address then.
fn wide_address(address: u32) -> u32 {
    let a = address;
    (a >> 1 & 1 ^ 1) | (a & 0x400) >> 9 | a & 0x3FC | (a & 0x1_F800) >> 1
}

/// A colour of 9 bits as the word that CRAM is written with: `0000 bbb0 ggg0 rrr0`.
pub fn colour_word(colour: u16) -> u16 {
    (colour & 7) << 1 | (colour & 0x38) << 2 | (colour & 0x1C0) << 3
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;

    impl DmaSource for Nothing {
        fn read(&self, _: u32) -> u16 {
            0
        }
    }

    /// The V counters of a frame that horizontal interrupts come with.
    fn interrupts(every: u8) -> Vec<u16> {
        let mut vdp = Vdp::new(false);
        vdp.set_register(0, 0x14);
        vdp.set_register(1, 0x44);
        vdp.set_register(10, every);
        let mut lines = Vec::new();
        for line in 1..2 * 262 {
            vdp.run(line * LINE, &Nothing);
            if vdp.interrupt(vdp.now) == 4 {
                vdp.acknowledge(4);
                lines.extend((line >= 262).then_some(vdp.line));
            }
        }
        lines
    }

    #[test]
    fn the_first_horizontal_interrupt_comes_before_the_line_of_its_counter() {
        assert_eq!(interrupts(0), (0..=224).collect::<Vec<_>>());
        assert_eq!(interrupts(99), [99, 199]);
        assert_eq!(interrupts(224), [224]);
        assert_eq!(interrupts(225), [0; 0]);
    }

    #[test]
    fn the_vertical_scroll_of_a_picture_holds_for_a_line() {
        let mut vdp = Vdp::new(false);
        for (register, v) in [(0, 0x04), (1, 0x44), (2, 0x30), (12, 0x81), (15, 2), (16, 0x01)] {
            vdp.set_register(register, v);
        }
        // Tile 1 is colour 1, and covers the rows of plane A from 8 on.
        vdp.vram[32..64].fill(0x11);
        for cell in 64..128 {
            vdp.vram[0xC000 + 2 * cell + 1] = 1;
        }
        vdp.poke(Memory::Cram, 3, 0x0E);
        let picture = |vdp: &mut Vdp| {
            let end = (vdp.frames + 1) * 262 * LINE;
            vdp.run(end, &Nothing);
        };
        picture(&mut vdp);
        // In the middle of line 3 of the picture the scroll becomes 5: line 4 shows row 9.
        let start = vdp.line_start + (262 - u64::from(vdp.line)) * LINE;
        let now = start + 3 * LINE + LINE / 2;
        vdp.run(now, &Nothing);
        vdp.write_control(now, 0x4000, &Nothing);
        vdp.write_control(now, 0x0010, &Nothing);
        vdp.write_data(now, 5, &Nothing);
        picture(&mut vdp);
        let (pixels, width, _) = vdp.renderer.picture();
        let lit = |line: usize| {
            let row = &pixels[(line + 8) * render::STRIDE..][..width as usize];
            (row[0] != 0, row[width as usize - 1] != 0)
        };
        assert_eq!(
            [2, 3, 4, 10, 11].map(lit),
            [(false, false), (false, false), (true, true), (true, true), (false, false)]
        );
    }

    /// A chip whose picture is on, and which draws what the test pokes into it.
    fn chip(more: &[(usize, u8)]) -> Vdp {
        let mut vdp = Vdp::new(false);
        for &(register, v) in [(0, 0x04), (1, 0x44), (2, 0x30), (4, 7), (12, 0x81), (15, 2), (16, 1)].iter().chain(more)
        {
            vdp.set_register(register, v);
        }
        vdp
    }

    /// Runs to the start of a line, of the next frame if it is past.
    fn run_to(vdp: &mut Vdp, line: u16) {
        let left = (line + 262 - vdp.line - 1) % 262 + 1;
        vdp.run(vdp.line_start + u64::from(left) * LINE, &Nothing);
    }

    /// The first and the last pixel of a line of the last picture. Negative ones are above it.
    fn edges(vdp: &Vdp, line: i32) -> (u16, u16) {
        let (pixels, width, _) = vdp.renderer.picture();
        let row = &pixels[(line + 8) as usize * render::STRIDE..][..width as usize];
        (row[0], row[width as usize - 1])
    }

    #[test]
    fn a_height_that_changes_twice_opens_the_border() {
        let mut vdp = chip(&[(0, 0x14)]);
        // Everything is tile 0, of colour 1.
        vdp.vram[..32].fill(0x11);
        vdp.poke(Memory::Cram, 3, 0x0E);
        run_to(&mut vdp, 225);
        assert_eq!((edges(&vdp, 0), edges(&vdp, 223)), ((7, 7), (7, 7)));
        assert_eq!((edges(&vdp, -1), edges(&vdp, 224)), ((0, 0), (0, 0)), "the border");
        assert!(vdp.vint);

        vdp.acknowledge(6);
        for _ in 0..2 {
            run_to(&mut vdp, 220);
            vdp.set_register(1, 0x4C);
            run_to(&mut vdp, 230);
            vdp.set_register(1, 0x44);
        }
        assert!(!vdp.vint, "no line was the first below the picture");
        let frames = vdp.frames;
        let mut interrupts = 0;
        for line in (231..262).chain(0..220) {
            run_to(&mut vdp, line);
            interrupts += u32::from(vdp.interrupt(vdp.now) == 4);
            vdp.acknowledge(4);
        }
        assert_eq!(interrupts, 251, "one in every line");
        assert_eq!(vdp.frames, frames + 1);
        assert_eq!([-8, -1, 0, 223, 224, 231].map(|line| edges(&vdp, line)), [(7, 7); 6]);
    }

    #[test]
    fn half_of_what_is_written_for_128_kib_gets_to_vram() {
        assert_eq!([0, 2, 4, 0x400, 0x800, 0x1_F800].map(wide_address), [1, 0, 5, 3, 0x401, 0xFC01]);
        let mut vdp = chip(&[(1, 0xD4), (5, 2)]);
        // The sprites' table is at $400. The copy of it gets both bytes.
        run_to(&mut vdp, 1);
        let now = vdp.now;
        vdp.write_control(now, 0x4404, &Nothing);
        vdp.write_control(now, 0, &Nothing);
        vdp.write_data(now, 0x1234, &Nothing);
        vdp.write_control(now, 0x4400, &Nothing);
        vdp.write_control(now, 0, &Nothing);
        vdp.write_data(now, 0x0156, &Nothing);
        run_to(&mut vdp, 2);
        assert_eq!(vdp.vram[..8], [0, 0, 0, 0x56, 0, 0, 0, 0x34]);
        assert_eq!(vdp.sprite_cache[..4], [1, 0x56, 0, 0]);
    }

    #[test]
    fn a_word_for_128_kib_takes_one_slot() {
        let slots = |mode: u8| {
            let mut vdp = chip(&[(1, mode)]);
            run_to(&mut vdp, 1);
            let now = vdp.now;
            vdp.write_control(now, 0x4000, &Nothing);
            vdp.write_control(now, 0, &Nothing);
            for _ in 0..4 {
                vdp.write_data(now, 0x1111, &Nothing);
            }
            // The picture is on: few slots are free.
            while vdp.waiting != 0 {
                vdp.run(vdp.now + 8, &Nothing);
            }
            vdp.now - now
        };
        // The free slots are at dots 32, 84, 100, 116, 148 (one is for refresh), 164, 180, 212.
        assert_eq!([slots(0x54), slots(0xD4)].map(|time| H40.dot_at(time) / 2 * 2), [212, 116]);
    }

    #[test]
    fn the_test_register_hides_and_shows_layers() {
        let mut vdp = chip(&[(13, 0x3F)]);
        // Plane A has colour 3 everywhere, and plane B colour 5.
        vdp.vram[32..64].fill(0x33);
        vdp.vram[64..96].fill(0x55);
        for cell in 0..0x800 {
            vdp.vram[0xC001 + 2 * cell] = 1;
            vdp.vram[0xE001 + 2 * cell] = 2;
        }
        for colour in 0..8 {
            vdp.set_colour(colour, 0x10 + colour as u16, 0);
        }
        let seen = |vdp: &mut Vdp, test: u16| {
            vdp.write_test(vdp.now, test, &Nothing);
            run_to(vdp, 224);
            run_to(vdp, 224);
            edges(vdp, 100).0
        };
        assert_eq!(seen(&mut vdp, 0), 0x13);
        assert_eq!(seen(&mut vdp, 0x40), 0x10, "nothing but the background");
        assert_eq!([0x140, 0x1C0].map(|test| seen(&mut vdp, test)), [0x13, 0x15], "one plane");
        assert_eq!(seen(&mut vdp, 0x180), 0x11, "plane B, and what is seen in any case");
        // The shadow of planes without priority.
        vdp.set_register(12, vdp.regs[12] | 8);
        assert_eq!([0, 0x180].map(|test| seen(&mut vdp, test)), [render::SHADOW | 0x13, render::SHADOW | 0x11]);
    }

    /// Numbers below the one asked for, the same ones every time.
    fn numbers() -> impl FnMut(u32) -> u32 {
        let mut state = 1_u32;
        move |below| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            // Its upper bits: the lower ones repeat soon.
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        }
    }

    /// A chip with a picture of planes, a window, sprites and scrolling of all kinds.
    fn varied(mut random: impl FnMut(u32) -> u32) -> Vdp {
        // The display on or off, 240 lines, VRAM of 128 KiB at times, 40 cells or 32, interlaced
        // pictures, and the sprites' table where fills get to it.
        let mode = [0x54, 0x54, 0x5C, 0x14, 0xD4][random(5) as usize];
        let width = [0x80, 0x81, 0x81, 0x87][random(4) as usize];
        let mut vdp = chip(&[(1, mode), (12, width), (5, 0x20), (13, 0x3F)]);
        // A window, planes and scrolling of all kinds.
        for register in [2, 3, 4, 13, 16, 17, 18] {
            if random(3) == 0 {
                vdp.set_register(register, random(0x100) as u8);
            }
        }
        vdp.set_register(11, [0, 0, 2, 3, 7][random(5) as usize]);
        for scroll in &mut vdp.vsram {
            *scroll = random(0x400) as u16;
        }
        for (at, v) in vdp.vram.iter_mut().enumerate() {
            // Some of it is what the fill writes.
            *v = if at & 0x40 == 0 { 0x21 } else { random(0x100) as u8 };
        }
        for sprite in 0..20 {
            // Some have the last tiles, after which come the first ones.
            let entry = random(0x1_0000) | if random(4) == 0 { 0x7F8 } else { 0 };
            let words = [128 + random(224), (random(16) << 8) | ((sprite + 1) % 20), entry, 100 + random(350)];
            for (at, v) in words.iter().flat_map(|w| (*w as u16).to_be_bytes()).enumerate() {
                vdp.poke(Memory::Vram, vdp.sprite_table() as usize + 8 * sprite as usize + at, v);
            }
        }
        for colour in 0..64 {
            vdp.set_colour(colour, 8 * colour as u16, 0);
        }
        vdp
    }

    #[test]
    fn a_picture_is_what_a_screen_has_after_its_field() {
        let mut random = numbers();
        let mut vdp = chip(&[]);
        // The colours of the lines of both fields on a screen. A picture without fields has each line on both.
        let mut screen = [[0; 2]; render::ROWS];
        let (mut interlaced, mut odd) = (false, false);
        let show = |both: &mut [u16; 2], interlaced: bool, odd: bool, colour| {
            if interlaced { both[usize::from(odd)] = colour } else { *both = [colour; 2] }
        };
        let (mut changes, mut within, mut unseen, mut seen) = ([0; 2], [0; 2], 0, 0);
        for _ in 0..400 {
            // Some pictures have no border below: their last lines are not on the screen.
            let opened = random(2) == 0;
            let lines = if opened { 232 } else { 224 };
            // It may change between two pictures, in the middle of one, and in those last lines.
            let changes_at = [0, 0, 1 + random(223) as u16, 236][random(4) as usize];
            // From some line on, or never, nobody looks at the picture; before, the last one is there.
            let hides = [0, 0, random(224) as u16, !0][random(4) as usize];
            let (frames, last) = (vdp.frames, vdp.renderer.picture().0.to_vec());
            // All that is seen is the background, of another colour on each line, and the borders have the last.
            let mut colour = 0;
            for line in (0..lines).chain(opened.then_some(236)) {
                while vdp.line != line {
                    vdp.run(vdp.line_start + LINE, &Nothing);
                }
                if line == 223 && opened {
                    vdp.set_register(1, 0x4C);
                }
                if line == changes_at && random(3) == 0 {
                    interlaced = !interlaced;
                    vdp.set_register(12, 0x81 | u8::from(interlaced) << 1);
                    changes[usize::from(interlaced)] += 1;
                    within[usize::from(line == 236)] += u32::from(line > 0);
                    if !interlaced {
                        screen.iter_mut().for_each(|both| *both = [both[usize::from(odd)]; 2]);
                    }
                }
                if line == hides {
                    vdp.renderer.go_unseen();
                    unseen += 1;
                }
                if line < lines {
                    colour = random(0x200) as u16;
                    vdp.set_colour(0, colour, vdp.now);
                    show(&mut screen[usize::from(line) + 8], interlaced, odd, colour);
                }
                if line < hides && line % 32 == 31 {
                    assert!(vdp.renderer.picture().0 == last, "line {line}");
                    seen += 1;
                }
            }
            while vdp.frames == frames {
                vdp.run(vdp.line_start + LINE, &Nothing);
            }
            vdp.set_register(1, 0x44);
            for row in (0..8).chain(8 + usize::from(lines)..render::ROWS) {
                show(&mut screen[row], interlaced, odd, colour);
            }

            let (pixels, width, height) = vdp.renderer.picture();
            assert_eq!((width, height as usize), (320, if interlaced { 2 } else { 1 } * render::ROWS));
            for (row, line) in pixels.chunks(render::STRIDE).enumerate() {
                let colour = if interlaced { screen[row / 2][row % 2] } else { screen[row][usize::from(odd)] };
                assert!(line.iter().all(|&dot| dot == colour), "row {row} of {height}");
            }
            odd = interlaced && !odd;
        }
        assert!(changes.into_iter().chain(within).all(|n| n > 10), "{changes:?}, {within:?}");
        assert!(unseen > 100 && seen > 500, "{unseen}, {seen}");
    }

    #[test]
    fn lines_of_another_width_fill_that_of_the_picture() {
        let mut random = numbers();
        for round in 0..40 {
            let mut vdp = varied(&mut random);
            vdp.set_register(1, 0x54);
            run_to(&mut vdp, 250);
            let widths = if round % 2 == 0 { [0x81, 0x80] } else { [0x80, 0x81] };
            // One that changes its width in the picture, and one that has the second from the start.
            let mut both = [vdp.clone(), vdp];
            for (vdp, width) in both.iter_mut().zip(widths) {
                vdp.set_register(12, width);
                run_to(vdp, 100);
                vdp.set_register(12, widths[1]);
                run_to(vdp, 242);
            }
            let [(changed, wide, _), (whole, other, _)] = both.each_ref().map(|vdp| vdp.renderer.picture());
            assert_eq!([wide, other], if round % 2 == 0 { [320, 256] } else { [256, 320] });
            // The sprites of the first lines were fetched with the other timing.
            for row in 8 + 110..8 + 224 {
                let [changed, whole] = [changed, whole].map(|pixels| &pixels[row * render::STRIDE..]);
                let same = (0..wide).all(|x| changed[x as usize] == whole[(x * other / wide) as usize]);
                assert!(same, "round {round}, row {row}");
            }
        }
    }

    /// What [`Vdp::advance`] does, with each slot on its own and the line drawn up to each byte of a
    /// fill.
    fn advance_by_slots(vdp: &mut Vdp, until: u64, wait: Wait) {
        while vdp.now < until && !vdp.done(wait) {
            let timing = vdp.timing();
            let idle = vdp.waiting == 0 && vdp.reading.is_none() && matches!(vdp.dma, Dma::None | Dma::FillWait);
            if idle || vdp.slot >= timing.slots {
                vdp.pass(until.min(vdp.line_start + LINE));
                continue;
            }
            let time = vdp.line_start + timing.slot_time(vdp.slot);
            if time > until {
                return vdp.pass(until);
            }
            let slot = vdp.slot;
            vdp.slot += 1;
            vdp.now = vdp.now.max(time);
            if timing.free(vdp.blank(), slot) {
                if vdp.waiting == 0 && vdp.dma == Dma::Fill && vdp.code & 0xF == 1 && !vdp.wide() {
                    // Whether the line reads the byte or not.
                    vdp.draw_to(time);
                    vdp.write_vram(vdp.address ^ 1, vdp.fill_byte(), time);
                    vdp.step_address();
                    vdp.count_dma(1);
                } else {
                    vdp.use_slot(time);
                }
            }
            if vdp.dma == Dma::Bus && time >= vdp.dma_ready && vdp.waiting < 4 && !timing.stalls_dma(slot) {
                vdp.fetch(time, &Words);
            }
        }
        vdp.pass(vdp.now);
    }

    /// Memory with a word of its own at each address.
    struct Words;

    impl DmaSource for Words {
        fn read(&self, address: u32) -> u16 {
            ((address >> 1).wrapping_mul(0x6255) ^ address >> 17) as u16
        }
    }

    /// What a program writes to the control port to write, read or have DMA of any kind.
    fn command(mut random: impl FnMut(u32) -> u32) -> [u16; 6] {
        let code = [1, 3, 5, 0, 4, 8, 0x21, 0x21, 0x23, 0x25, 0x30][random(11) as usize];
        let (source, length) = ([0, 0x80, 0xC0][random(3) as usize], random(600));
        let address = random(0x1_0000);
        [
            0x8F00 | [2, 2, 2, 0x80, random(0x100)][random(5) as usize] as u16,
            0x9300 | length as u16 & 0xFF,
            0x9400 | length as u16 >> 8,
            0x9700 | source,
            (code << 14 | address & 0x3FFF) as u16,
            (code << 2 & 0xF0 | address >> 14) as u16,
        ]
    }

    #[test]
    fn events_of_others_leave_the_chip_as_if_it_had_run() {
        let mut random = numbers();
        let (mut left, mut early) = (0, 0);
        for round in 0..200 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(262) as u16);
            let mut on_time = vdp.clone();
            let (mut now, most) = (vdp.now, [448, 3000][random(2) as usize]);
            for step in 0..400 {
                for _ in 0..random(6) {
                    now += u64::from(random(most));
                    vdp.run_events(now, &Words);
                    on_time.run(now, &Words);
                    left += u32::from(vdp.now != on_time.now);
                    let seen = |v: &Vdp| (v.line, v.frames, v.vint, v.hint, v.vint_time, v.hint_time, v.next_event());
                    assert_eq!(seen(&vdp), seen(&on_time), "round {round}, step {step}");
                }
                // The Z80's accesses come later than those of the 68000, and may be of before the event.
                let at = if random(2) == 0 { now - u64::from(random(400)).min(now) } else { now };
                early += u32::from(at < now);
                let which = random(8);
                let (v, words) = (random(0x1_0000) as u16, command(&mut random));
                let done = [&mut vdp, &mut on_time].map(|vdp| match which {
                    0 => (vdp.read_status(at, &Words), 0),
                    1 => (vdp.read_counters(at, &Words), 0),
                    2 => {
                        vdp.settle(&Words);
                        (vdp.status(), 0)
                    }
                    3 if vdp.code & 1 == 0 => vdp.read_data(at, &Words),
                    4 => {
                        words.iter().for_each(|&v| vdp.write_control(at, v, &Words));
                        (0, if vdp.holds_processor() { vdp.run_dma(u64::MAX, &Words) } else { 0 })
                    }
                    _ => (0, vdp.write_data(at, v, &Words)),
                });
                assert_eq!(done[0], done[1], "round {round}, step {step}, access {which}");
                now = now.max(done[0].1);
                if random(8) == 0 {
                    let state = [&mut vdp, &mut on_time].map(|vdp| {
                        vdp.settle(&Words);
                        if vdp.waiting != 0 {
                            // A slot that starts just now is gone or not: no word is ready for it.
                            vdp.slot = vdp.slot.max(vdp.timing().slot_after(vdp.now - vdp.line_start));
                        }
                        postcard::to_allocvec(vdp).unwrap()
                    });
                    assert!(state[0] == state[1], "round {round}, step {step}, after access {which}");
                }
            }
            [&mut vdp, &mut on_time].iter_mut().for_each(|vdp| run_to(vdp, 242));
            assert!(vdp.renderer.picture() == on_time.renderer.picture(), "round {round}");
        }
        assert!(left > 10_000 && early > 10_000, "{left} times left behind, {early} accesses of before");
    }

    #[test]
    fn slots_that_nothing_uses_are_passed_over() {
        let mut random = numbers();
        let (mut held, mut behind) = (0, 0);
        for round in 0..300 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(262) as u16);
            let mut by_slots = vdp.clone();
            let gap = [40, 400, 4000][random(3) as usize];
            for step in 0..300 {
                let now = vdp.now + u64::from(random(gap));
                if vdp.holds_processor() {
                    held += 1;
                    advance_by_slots(&mut by_slots, now, Wait::Dma);
                    let done = [&mut vdp, &mut by_slots].map(|vdp| vdp.run_dma(now, &Words));
                    assert_eq!(done[0], done[1], "round {round}, step {step}");
                    continue;
                }
                advance_by_slots(&mut by_slots, now, Wait::Nothing);
                match random(9) {
                    0..4 => {
                        advance_by_slots(&mut by_slots, u64::MAX, Wait::Room);
                        let v = random(0x1_0000) as u16;
                        let done = [&mut vdp, &mut by_slots].map(|vdp| vdp.write_data(now, v, &Words));
                        assert_eq!(done[0], done[1], "round {round}, step {step}");
                    }
                    4 if vdp.code & 1 == 0 => {
                        if by_slots.read.is_none() {
                            by_slots.reading.get_or_insert(now);
                            advance_by_slots(&mut by_slots, u64::MAX, Wait::Read);
                        }
                        let read = [&mut vdp, &mut by_slots].map(|vdp| vdp.read_data(now, &Words));
                        assert_eq!(read[0], read[1], "round {round}, step {step}");
                    }
                    5 | 6 => {
                        for v in command(&mut random) {
                            [&mut vdp, &mut by_slots].iter_mut().for_each(|vdp| vdp.write_control(now, v, &Words));
                        }
                    }
                    _ => vdp.run(now, &Words),
                }
                let state = |vdp: &Vdp| {
                    let ports = (vdp.address, vdp.code, vdp.regs, vdp.fifo, vdp.waiting, vdp.read, vdp.reading);
                    // A slot that starts just now is of no use to words that wait: they had it, or are not ready.
                    let gone = if vdp.waiting == 0 { 0 } else { vdp.timing().slot_after(vdp.now - vdp.line_start) };
                    (vdp.now, vdp.line, vdp.slot.max(gone), vdp.dma, vdp.vint, vdp.hint, ports)
                };
                // What the rest of the console sees at any time.
                let seen = |vdp: &Vdp| (vdp.due(), vdp.line, vdp.frames, vdp.vint, vdp.hint, vdp.dma);
                assert_eq!(seen(&vdp), seen(&by_slots), "round {round}, step {step}");
                if random(3) != 0 {
                    // It may leave words to later steps.
                    behind += u32::from(vdp.now != by_slots.now);
                    continue;
                }
                vdp.settle(&Words);
                assert_eq!(state(&vdp), state(&by_slots), "round {round}, step {step}");
            }
            vdp.settle(&Words);
            assert!(vdp.vram == by_slots.vram && vdp.cram == by_slots.cram && vdp.vsram == by_slots.vsram);
            [&mut vdp, &mut by_slots].iter_mut().for_each(|vdp| run_to(vdp, 242));
            assert!(vdp.renderer.picture() == by_slots.renderer.picture(), "round {round}");
        }
        assert!(held > 1000 && behind > 1000, "{held} times held by DMA, {behind} times behind");
    }

    #[test]
    fn words_written_over_and_over_leave_what_each_would() {
        let mut random = numbers();
        let (mut repeated, mut declined, mut waited, mut ended) = (0, 0, 0, 0);
        for round in 0..400 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(262) as u16);
            for step in 0..30 {
                let mut now = vdp.now + u64::from(random(LINE as u32));
                if random(3) != 0 {
                    // Mostly to VRAM in steps of 2, but also a fill by DMA that waits for a word, and a read.
                    let code = [1, 1, 1, 1, 1, 1, 3, 5, 0x21, 0, 0][random(11) as usize];
                    let address = near_what_is_read(&vdp, &mut random) & if random(8) == 0 { !0 } else { !1 };
                    let by = [2, 2, 2, 2, 2, 2, 1, 4][random(8) as usize];
                    let command = [code << 14 | address & 0x3FFF, code << 2 & 0xF0 | address >> 14];
                    for v in [0x8F00 | by, 0x9303, 0x9400, 0x9780, command[0], command[1]] {
                        vdp.write_control(now, v as u16, &Words);
                    }
                    if random(4) == 0 {
                        // The first half of a command to write, while a word is still to be read, or once it is.
                        now += u64::from(random(200));
                        vdp.write_control(now, 0x4000 | address as u16 & 0x3FFE, &Words);
                        now += u64::from(random(100));
                    }
                }
                for _ in 0..random(6) {
                    now = vdp.write_data(now, random(0x1_0000) as u16, &Words) + u64::from(random(60));
                }
                if random(3) == 0 {
                    // Up to anywhere, also between the two slots of a word.
                    vdp.run(now, &Words);
                }
                if random(4) == 0 {
                    // The other processor's writes may have come later.
                    now = now.saturating_sub(random(100).into());
                }
                let mut by_words = vdp.clone();
                let words = [[0x2121; 2], [random(0x1_0000) as u16, random(0x1_0000) as u16]][random(2) as usize];
                let (most, gap) = (random(120), [1, 40, 60, 200][random(4) as usize]);
                let repeat = vdp.start_repeat(words, most);
                declined += u32::from(repeat.is_none());
                if let Some(mut repeat) = repeat {
                    let mut count = 0;
                    // At times the loop ends before its next write, or an event of another part comes before that.
                    let (none, events) = (random(8) == 0, random(2) == 0);
                    while !none && let Some(on) = repeat.write(now) {
                        let word = words[count as usize & 1];
                        assert_eq!(on, by_words.write_data(now, word, &Words), "round {round}, step {step}");
                        waited += u32::from(on != now);
                        now = on + u64::from(random(gap));
                        count += 1;
                        if events && now < vdp.next_event() {
                            [&mut vdp, &mut by_words].iter_mut().for_each(|vdp| vdp.run_events(now, &Words));
                        }
                    }
                    assert!(count <= most);
                    ended += u32::from(!none && count < most);
                    repeated += count;
                    vdp.end_repeat(&repeat);
                }
                let used = vdp.slot.checked_sub(1).map_or(0, |slot| vdp.timing().slot_time(slot));
                assert!(vdp.now >= vdp.line_start + used, "round {round}, step {step}");
                let both = [&mut vdp, &mut by_words];
                // What the rest of the console sees at any time.
                let seen = both.map(|vdp| (vdp.due(), vdp.line, vdp.frames, vdp.vint, vdp.hint, vdp.dma, vdp.second));
                assert_eq!(seen[0], seen[1], "round {round}, step {step}");
                if random(2) == 0 {
                    let on = [&mut vdp, &mut by_words].map(|vdp| vdp.write_data(now, 0x1234, &Words));
                    assert_eq!(on[0], on[1], "round {round}, step {step}");
                    now = on[0] + u64::from(random(100));
                }
                let state = [&mut vdp, &mut by_words].map(|vdp| {
                    vdp.run(now, &Words);
                    let ports = (vdp.address, vdp.code, vdp.regs, vdp.fifo, vdp.first, vdp.waiting, vdp.read);
                    (vdp.now, vdp.line, vdp.slot, vdp.dma, vdp.vint, vdp.hint, vdp.reading, ports)
                });
                assert_eq!(state[0], state[1], "round {round}, step {step}");
                assert!(vdp.vram == by_words.vram && vdp.sprite_cache == by_words.sprite_cache, "round {round}");
                if random(4) == 0 {
                    let drawn = [&vdp, &by_words].map(|vdp| {
                        let mut vdp = vdp.clone();
                        run_to(&mut vdp, 242);
                        vdp.renderer.picture().0.to_vec()
                    });
                    assert!(drawn[0] == drawn[1], "round {round}, step {step}");
                }
            }
        }
        let counts = [repeated, declined, waited, ended];
        assert!(counts.iter().all(|&n| n > 1000), "words, times declined, waits, ends of lines: {counts:?}");
    }

    #[test]
    fn dma_takes_the_slots_that_words_before_it_leave() {
        let mut random = numbers();
        for round in 0..6000 {
            // The display on or off, or VRAM of 128 KiB, and 40 cells or 32.
            let mut vdp = chip(&[(1, [0x54, 0x14, 0x14, 0xD4][random(4) as usize]), (12, 0x80 | random(2) as u8)]);
            vdp.renderer.off = true;
            run_to(&mut vdp, [3, 230][random(2) as usize]);
            let mut now = vdp.now + u64::from(random(LINE as u32));
            let command = |vdp: &mut Vdp, now: u64, code: u32, address: u32| {
                vdp.write_control(now, (code << 14 | address & 0x3FFF) as u16, &Words);
                vdp.write_control(now, (code << 2 & 0xF0 | address >> 14) as u16, &Words);
            };
            command(&mut vdp, now, [1, 1, 3, 5][random(4) as usize], random(0x1_0000));
            let gap = [1, 60][random(2) as usize];
            for _ in 0..random(7) {
                now = vdp.write_data(now, random(0x1_0000) as u16, &Words) + u64::from(random(gap));
                if random(6) == 0 {
                    // The next word goes on where this one was, in another memory.
                    let address = vdp.address;
                    command(&mut vdp, now, [1, 3][random(2) as usize], address);
                }
            }
            // Registers written change it.
            let address = [vdp.address, vdp.address, random(0x1_0000)][random(3) as usize];
            let step = [2, 2, 2, 4][random(4) as usize];
            let (length, from) = (1 + random(40) as u8, [0, 0xE0 + random(0x20) as u8][random(2) as usize]);
            for (register, v) in [(15, step), (19, length), (20, 0), (21, from), (22, 0xFF), (23, 0)] {
                vdp.write_control(now, 0x8000 | register << 8 | u16::from(v), &Words);
            }
            command(&mut vdp, now, [0x21, 0x21, 0x23, 0x25][random(4) as usize], address);
            assert!(vdp.holds_processor());
            let mut by_slots = vdp.clone();
            let most = [30, 300, 3000][random(3) as usize];
            while vdp.holds_processor() || vdp.waiting != 0 {
                let until = vdp.now + u64::from(random(most));
                let wait = if vdp.holds_processor() { Wait::Dma } else { Wait::Nothing };
                vdp.advance(until, wait, &Words);
                advance_by_slots(&mut by_slots, until, wait);
                let state = |vdp: &Vdp| (vdp.now, vdp.slot, vdp.dma, vdp.regs, vdp.fifo, vdp.waiting);
                assert_eq!(state(&vdp), state(&by_slots), "round {round}");
            }
            assert!(vdp.vram == by_slots.vram && vdp.cram == by_slots.cram && vdp.vsram == by_slots.vsram);
        }
    }

    #[test]
    fn the_vertical_interrupt_comes_as_the_last_word_leaves_the_fifo() {
        // The first slot that starts after it.
        let slot = H40.slot_after(H40.interrupt_time);
        let mut left = 0;
        for before in 0..200 {
            let mut vdp = chip(&[(1, 0x04)]);
            run_to(&mut vdp, 224);
            let [write, interrupt, end] = [H40.interrupt_time - before, H40.interrupt_time, H40.slot_time(slot)]
                .map(|time| vdp.line_start + time);
            vdp.write_control(write, 0x4000, &Nothing);
            vdp.write_control(write, 0, &Nothing);
            vdp.write_data(write, 0x1234, &Nothing);
            vdp.run(end, &Nothing);
            left += u32::from(vdp.waiting == 0 && vdp.slot == slot + 1);
            assert_eq!((vdp.vint, vdp.vint_time), (true, interrupt), "{before} clocks before");
        }
        assert!(left > 0);
    }

    /// An address in VRAM near the sprites' table, anywhere, or close before what the line shows of a
    /// plane or of the window, or before its horizontal scroll.
    fn near_what_is_read(vdp: &Vdp, mut random: impl FnMut(u32) -> u32) -> u32 {
        let ((window, across), shift) = (vdp.window_map(), vdp.map_size().1);
        let (map, scroll, shift) =
            [(vdp.map_base(0), vdp.vsram[0], shift), (vdp.map_base(1), vdp.vsram[1], shift), (window, 0, across)]
                [random(3) as usize];
        let row = map + ((u32::from(vdp.line + scroll) >> 3 & 31) << shift << 1);
        let near = [0x3F00, row, vdp.scroll_entry()].map(|to| to.saturating_sub(random(0x100)));
        [near[0], near[1], near[2], random(0x1_0000)][random(4) as usize]
    }

    #[test]
    fn dma_shows_in_the_picture_from_its_slots_on() {
        let mut random = numbers();
        for round in 0..400 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(224) as u16);
            for _ in 0..10 {
                let now = vdp.now + u64::from(random(3 * LINE as u32));
                vdp.run(now, &Words);
                let (address, length) = (near_what_is_read(&vdp, &mut random), 1 + random(200));
                for (register, v) in [(15, 2), (19, length as u8), (20, 0), (21, random(0x100) as u8), (23, 0)] {
                    vdp.set_register(register, v);
                }
                let mut by_slots = vdp.clone();
                for (vdp, moves) in [(&mut vdp, true), (&mut by_slots, false)] {
                    vdp.write_control(now, 0x4000 | address as u16 & 0x3FFF, &Words);
                    vdp.write_control(now, 0x80 | (address >> 14) as u16, &Words);
                    if moves {
                        vdp.run_dma(u64::MAX, &Words);
                    } else {
                        advance_by_slots(vdp, u64::MAX, Wait::Dma);
                    }
                }
                [&mut vdp, &mut by_slots].iter_mut().for_each(|vdp| vdp.run(vdp.now + LINE, &Words));
                let status = [&mut vdp, &mut by_slots].map(|vdp| vdp.read_status(vdp.now, &Words));
                assert_eq!(status[0], status[1], "round {round}");
                assert!(vdp.sprite_cache == by_slots.sprite_cache && vdp.vram == by_slots.vram, "round {round}");
                let drawn = [&vdp, &by_slots].map(|vdp| {
                    let mut vdp = vdp.clone();
                    run_to(&mut vdp, 242);
                    vdp.renderer.picture().0.to_vec()
                });
                assert!(drawn[0] == drawn[1], "round {round}");
            }
        }
    }

    #[test]
    fn a_fill_writes_a_byte_in_each_free_slot() {
        let mut random = numbers();
        for round in 0..500 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(262) as u16);
            let now = vdp.now + u64::from(random(LINE as u32));
            let length = [0, 1, random(100), random(0x1_0000), random(0x2000)][random(5) as usize];
            let step = [0, 1, 1, 1, 1, 2, 0x80, random(0x100)][random(8) as usize];
            let address = near_what_is_read(&vdp, &mut random);
            for (register, v) in [(15, step), (19, length & 0xFF), (20, length >> 8), (23, 0x80)] {
                vdp.set_register(register, v as u8);
            }
            vdp.write_control(now, 0x4000 | address as u16 & 0x3FFF, &Nothing);
            vdp.write_control(now, 0x80 | (address >> 14) as u16, &Nothing);
            vdp.write_data(now, 0x2143, &Nothing);
            while vdp.dma == Dma::FillStart {
                vdp.run(vdp.now + 1, &Nothing);
            }
            assert_eq!(vdp.dma, Dma::Fill, "round {round}: nothing is written yet");
            let mut by_slots = vdp.clone();
            let mut picture = vdp.frames;
            // As far as a deadline, or as the processor looks again and again.
            let most = [40, 1000, 3 * LINE as u32][random(3) as usize];
            for step in 0..2000 {
                let until = vdp.now + u64::from(random(most));
                vdp.run(until, &Nothing);
                advance_by_slots(&mut by_slots, until, Wait::Nothing);
                let last = step == 1999 || vdp.dma == Dma::None;
                if last {
                    run_to(&mut vdp, 242);
                    run_to(&mut by_slots, 242);
                }
                // The one draws less at a time than the other: what tells them apart is what is read, and
                // the pictures.
                if last || random(8) == 0 {
                    let status = [&mut vdp, &mut by_slots].map(|vdp| vdp.read_status(vdp.now, &Nothing));
                    assert_eq!(status[0], status[1], "round {round}, line {}, slot {}", vdp.line, vdp.slot);
                }
                let state = |vdp: &Vdp| (vdp.now, vdp.slot, vdp.address, vdp.regs, vdp.dma, vdp.sprite_cache.clone());
                assert!(state(&vdp) == state(&by_slots), "round {round}, line {}, slot {}", vdp.line, vdp.slot);
                assert!(vdp.vram == by_slots.vram, "round {round}, line {}, slot {}", vdp.line, vdp.slot);
                if vdp.frames != picture {
                    picture = vdp.frames;
                    assert!(vdp.renderer.picture() == by_slots.renderer.picture(), "round {round}, frame {picture}");
                }
                if last {
                    break;
                }
            }
        }
    }

    #[test]
    fn what_a_line_does_not_read_changes_without_drawing_it() {
        let mut random = numbers();
        let (mut undrawn, mut ahead) = (0, 0);
        for round in 0..400 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(262) as u16);
            // This one draws what precedes every change.
            let mut drawn = vdp.clone();
            let gap = [40, 400, 4000][random(3) as usize];
            let mut again = None;
            for step in 0..1500 {
                let time = vdp.now + u64::from(random(gap));
                let frame = vdp.frames;
                [&mut vdp, &mut drawn].iter_mut().for_each(|vdp| vdp.run(time, &Nothing));
                if vdp.frames != frame {
                    assert!(vdp.renderer.picture() == drawn.renderer.picture(), "round {round}, step {step}");
                }
                drawn.draw_to(time);
                let v = random(0x100) as u8;
                match random(40) {
                    0 => {
                        [&mut vdp, &mut drawn].iter_mut().for_each(|vdp| vdp.poke(Memory::Vsram, step % 80, v));
                        continue;
                    }
                    1 => {
                        let register = [1, 2, 3, 4, 5, 7, 11, 12, 13, 16, 17, 18][random(12) as usize];
                        let v = if register == 1 { [0x44, 0x04, 0x4C, 0x4C][usize::from(v & 3)] } else { v };
                        [&mut vdp, &mut drawn].iter_mut().for_each(|vdp| vdp.set_register(register, v));
                        continue;
                    }
                    _ => {}
                }
                // Cells of a plane near the beam's line, any tile that such a cell may show, the sprites'
                // table and the scroll, the first tiles, or anything.
                let plane = random(2) as usize;
                let column = if vdp.regs[11] & 4 != 0 { random(20) as usize } else { 0 };
                let y = (u32::from(vdp.line + vdp.vsram[plane + 2 * column]) >> 3) + random(2);
                let row = vdp.map_base(plane) + ((y & 31) << vdp.map_size().1 << 1);
                let cell = (row + 2 * random(64)) & 0xFFFE;
                let shown = (u32::from(vdp.vram[cell as usize] & 7) << 8 | u32::from(vdp.vram[cell as usize + 1])) << 5;
                let places = [
                    cell + random(2),
                    shown + random(32),
                    vdp.sprite_table() + random(160),
                    vdp.scroll_entry() + random(4),
                    random(0x200),
                    random(0x1_0000),
                ];
                let at = again.take().unwrap_or(places[random(6) as usize] & 0xFFFF);
                let word = at & 0xFFFE..(at & 0xFFFE) + 2;
                let reads = vdp.line_reads(word.clone());
                undrawn += u32::from(!vdp.vertical_blank() && !reads);
                ahead += u32::from(reads && !vdp.has_read(word, time));
                let mut writes = vec![(at, v)];
                if random(4) == 0 {
                    // The cell gets to show what was just written, which changes again in the next step.
                    writes.extend([(cell, (at >> 13) as u8), (cell + 1, (at >> 5) as u8)]);
                    again = Some(at);
                }
                for (at, v) in writes {
                    [&mut vdp, &mut drawn].iter_mut().for_each(|vdp| vdp.write_vram(at, v, time));
                }
            }
            [&mut vdp, &mut drawn].iter_mut().for_each(|vdp| run_to(vdp, 242));
            assert!(vdp.renderer.picture() == drawn.renderer.picture(), "round {round}");
            let status = [&mut vdp, &mut drawn].map(|vdp| vdp.read_status(vdp.now, &Nothing));
            assert!(status[0] == status[1] && vdp.vram == drawn.vram, "round {round}");

            // A state is loaded in the middle of another line, which may read what this one does not.
            vdp.renderer.unread = 0..random(0x800);
            let mut loaded = varied(&mut random);
            loaded.resume(vdp.renderer.clone());
            assert_eq!(loaded.renderer.unread, 0..0);
        }
        assert!(undrawn > 100_000 && ahead > 10_000, "{undrawn} without drawing, {ahead} before the line reads them");
    }

    #[test]
    fn a_scroll_that_changes_as_a_line_starts_has_it_read_another_row() {
        let mut vdp = chip(&[]);
        vdp.vram[32..64].fill(0x11);
        vdp.poke(Memory::Cram, 3, 0x0E);
        run_to(&mut vdp, 100);
        // The line shows row 12 of plane A until the scroll changes: the first cell of row 20 is tile 1 for
        // it, and no more once it is read.
        let (start, cell) = (vdp.line_start, 0xC000 + 20 * 128);
        vdp.write_vram(cell + 1, 1, start + 10);
        assert!(!vdp.line_reads(cell..cell + 2));
        vdp.poke(Memory::Vsram, 1, 20 * 8 - 96);
        vdp.write_vram(cell + 1, 0, start + 3000);
        run_to(&mut vdp, 242);
        assert_eq!([99, 100, 101].map(|line| edges(&vdp, line).0), [0, 7, 0]);
    }

    #[test]
    fn the_status_holds_as_long_as_the_chip_says() {
        for round in 0..400_u64 {
            let length = [1, 7, 30, 300][round as usize % 4];
            // The display on or off, 40 cells or 32, and lines around the ends of the picture.
            let (mode, cells) = ([0x74, 0x34][round as usize / 4 % 2], 0x80 | (round as u8 / 8 % 2));
            let mut vdp = chip(&[(1, mode), (12, cells), (15, 1), (23, 0x80)]);
            [vdp.regs[19], vdp.regs[20]] = u16::to_le_bytes(length);
            run_to(&mut vdp, [100, 223, 224, 261][round as usize / 16 % 4]);
            let mut now = vdp.now + round * 7919 % LINE;
            vdp.write_control(now, 0x4000, &Nothing);
            vdp.write_control(now, 0x0080, &Nothing);
            vdp.write_data(now, 0x1200, &Nothing);
            for _ in 0..8 {
                let before = vdp.status();
                for bit in 0..10 {
                    let holds = vdp.status_holds(1 << bit);
                    assert!(holds <= vdp.line_start + LINE);
                    let mut later = vdp.clone();
                    let mut at = |time: u64| {
                        later.run(time, &Nothing);
                        later.status() >> bit & 1
                    };
                    for time in (vdp.now..holds).step_by(41).chain(holds.checked_sub(1)).filter(|&t| t >= vdp.now) {
                        assert_eq!(at(time), before >> bit & 1, "round {round}, bit {bit}, {}", vdp.line);
                    }
                    // It is not shorter than it has to be for what games wait for.
                    if [1, 2, 7].contains(&bit) && vdp.waiting == 0 && holds < vdp.line_start + LINE {
                        assert_ne!(at(holds), before >> bit & 1, "round {round}, bit {bit}, {}", vdp.line);
                    }
                }
                now += 1000;
                vdp.run(now, &Nothing);
            }
        }
    }

    #[test]
    fn the_status_holds_no_longer_than_to_a_write_that_the_chip_is_behind() {
        let mut random = numbers();
        let (mut behind, mut changed) = (0, 0);
        for round in 0..400 {
            let mut vdp = varied(&mut random);
            run_to(&mut vdp, random(262) as u16);
            // The Z80 looks at the chip and writes to it, both of which may be ahead of the 68000.
            let now = vdp.now;
            vdp.read_status(now + u64::from(random(1500)), &Words);
            vdp.write_data(vdp.now + u64::from(random(1500)), random(0x1_0000) as u16, &Words);
            behind += u32::from(vdp.due() > vdp.now);
            let before = vdp.status();
            for time in (now..vdp.line_start + LINE).step_by(67) {
                let differ = vdp.clone().read_status(time, &Words) ^ before;
                changed += u32::from(differ != 0 && time < vdp.now);
                for bit in 0..10 {
                    let holds = time < vdp.status_holds(1 << bit);
                    assert!(!holds || differ >> bit & 1 == 0, "round {round}, bit {bit}, {time} after {now}");
                }
            }
        }
        assert!(behind > 50 && changed > 50, "{behind} behind a write, {changed} reads of before find it");
    }

    /// A line of a chip with sprites of 32 by 32 dots side by side, the first `count` of the
    /// table, after `change` had its way with it at a dot of the line before: whether each shows.
    fn sprites(count: u8, dot: u32, change: impl Fn(&mut Vdp, u64)) -> Vec<bool> {
        let mut vdp = chip(&[(5, 0x60), (13, 0x3F), (2, 0x38), (16, 0)]);
        vdp.vram[0x8000..0x8200].fill(0x11);
        vdp.set_colour(1, 7, 0);
        for i in 0..count {
            let x = 128 + 32 * u16::from(i % 10);
            let link = if i + 1 < count { i + 1 } else { 0 };
            for (at, v) in [0, 228, 0xF, link, 4, 0].into_iter().chain(x.to_be_bytes()).enumerate() {
                vdp.poke(Memory::Vram, 0xC000 + 8 * usize::from(i) + at, v);
            }
        }
        run_to(&mut vdp, 224);
        run_to(&mut vdp, 110);
        let time = vdp.now + H40.dot_time(dot);
        vdp.run(time, &Nothing);
        change(&mut vdp, time);
        run_to(&mut vdp, 224);
        let (pixels, ..) = vdp.renderer.picture();
        (0..usize::from(count)).map(|i| pixels[(111 + 8) * render::STRIDE + 32 * i + 16] != 0).collect()
    }

    #[test]
    fn sprites_are_checked_and_fetched_while_the_line_before_is_drawn() {
        let shown = |count: usize| (0..10).map(|i| i < count).collect::<Vec<_>>();
        assert_eq!(sprites(10, 0, |_, _| {}), shown(10));
        // Two are checked in every slot of two dots, the first ones right before the line.
        let away = |vdp: &mut Vdp, time: u64| {
            for i in 0..10 {
                vdp.write_vram(0xC000 + 8 * i, 1, time);
            }
        };
        assert_eq!(sprites(10, 0, away), shown(0));
        assert_eq!(sprites(10, 4, away), shown(6));
        // 10 of them are fetched in the last 10 of 20 places, 16 dots from each other.
        let empty = |vdp: &mut Vdp, time: u64| {
            for i in 0..10 {
                vdp.write_vram(0xC004 + 8 * i, 3, time);
            }
        };
        assert_eq!(sprites(10, 92 + 160, empty), shown(0));
        assert_eq!(sprites(10, 92 + 160 + 1, empty), shown(0));
        assert_eq!(sprites(10, 92 + 160 + 2, empty), shown(1));
        assert_eq!(sprites(10, 92 + 160 + 16 * 5, empty), shown(5));
    }

    #[test]
    fn a_display_that_is_off_costs_sprites() {
        // Off from the line's right edge on: the 7 tiles before are fetched.
        let off = |vdp: &mut Vdp, _: u64| {
            run_to(vdp, 111);
            vdp.set_register(1, 0x04);
            let on = vdp.line_start + H40.dot_time(90);
            vdp.run(on, &Nothing);
            vdp.set_register(1, 0x44);
        };
        let shown = sprites(10, 0, off);
        assert_eq!(shown, (0..10).map(|i| i < 2).collect::<Vec<_>>(), "4 tiles, and 3 of the next 4");
    }
}
