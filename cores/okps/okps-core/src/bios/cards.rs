//! What memory cards do, as the original's handler of interrupts has them do it.
//!
//! A frame of 128 bytes goes through the controllers' interface. A vertical blanking sends its first byte to the slot
//! whose turn it is, so that each slot has every other one, and the interrupt at which the card acknowledges a byte
//! sends the next. Most of a frame's bytes come before anything else that the handler does, as they are quick to
//! handle. So a frame is there about half a field after its start, which is when its events come, and has taken a part
//! of the program's time. A card that does not answer is given up at the next vertical blanking.
//!
//! Functions that work in the background only say what a card is to do. Those that wait have it do the frames one after
//! another that the original's do, and then the whole work at once. Both the frames and the times were measured with
//! the original.

use super::files::DIRECTORY_FRAMES;
use super::{Kernel, var};
use crate::memcard::{FRAME, MemoryCard};
use crate::sched::Line;

/// The frame that a card is written to only to have it no longer be new.
pub const FRAME_WITHOUT_USE: u32 = 0x3F;

/// The frame that the original reads and writes where a file has none, behind its end.
const FRAME_BEHIND: u32 = 0x24;

/// Classes and specs of events.
const HARDWARE: u32 = 0xF000_0011;
const SOFTWARE: u32 = 0xF400_0001;
pub const DONE: u32 = 0x0004;
pub const TIMEOUT: u32 = 0x0100;
pub const NEW: u32 = 0x2000;
const ERROR: u32 = 0x8000;

/// What a card does, for [`var::CARD_STATUS`].
pub mod status {
    pub const READY: u32 = 0x01;
    pub const READS: u32 = 0x02;
    pub const WRITES: u32 = 0x04;
    pub const ANSWERS: u32 = 0x08;
    pub const MISSING: u32 = 0x11;
    pub const FAILED: u32 = 0x21;
}

/// What is sent to a card for each frame of its work, and how.
pub mod command {
    pub const KIND: u32 = 3;
    /// Nothing is: the frame only takes its time. States of before there were others have this.
    pub const NOTHING: u32 = 0;
    /// The start of a frame's reading, at which the card says whether it is new.
    pub const ASK: u32 = 1;
    pub const READ: u32 = 2;
    pub const WRITE: u32 = 3;
    /// The card may be new.
    pub const NEW_TOO: u32 = 1 << 2;
    /// The first frame is given by the first block of a file and by its place in that.
    pub const OF_FILE: u32 = 1 << 3;
    /// It is what tells what is on the card, which ends with the first frame of one that is not formatted.
    pub const DIRECTORY: u32 = 1 << 4;
    /// The frame gets what the card's first one has.
    pub const LIKE_FIRST: u32 = 1 << 5;
}
use command::{ASK, KIND, NOTHING, READ, WRITE};

/// What a card does in the background, as it is in RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Work {
    /// The frames that are still to come, 0 for nothing. An event of the hardware tells of each,
    pub frames: u32,
    /// with this spec for the last one if nothing is sent. Else that is how it went.
    pub hardware: u32,
    /// One of the software then comes too, unless this is 0,
    pub software: u32,
    /// and one of the file with this number, unless that is 0.
    pub file: u32,
    /// What is sent, as in [`command`].
    pub command: u32,
    /// The next frame is this one and as many further as `place` says, or as many into the file with this first block.
    pub first: u32,
    pub place: u32,
    /// Where in memory the frame's data is. If this is 0, what is read goes nowhere, and what is written is what the
    /// card has there.
    pub memory: u32,
}

impl Work {
    /// Work with `frames` frames from `first` on, of which only the hardware's events tell.
    pub fn new(command: u32, first: u32, frames: u32) -> Self {
        Self { frames, hardware: DONE, command, first, ..Self::default() }
    }

    /// The same with an event of the software at its end.
    pub fn told(self) -> Self {
        Self { software: DONE, ..self }
    }

    /// The same with the frames' data at `memory`. Programs also give the address 0, which stands for nowhere here.
    pub fn at(self, memory: u32) -> Self {
        Self { memory: if memory == 0 { 0x8000_0000 } else { memory }, ..self }
    }

    /// What is sent for the next frame. Writing a file ends with a question to the card.
    fn kind(&self) -> u32 {
        match self.command & KIND {
            WRITE if self.command & command::OF_FILE != 0 && self.frames == 1 => ASK,
            kind => kind,
        }
    }
}

/// Bits of the interface's control register: the port's lines are driven, and with the others, bytes are sent and their
/// acknowledgements interrupt.
const DRIVEN: u16 = 0x0002;
const SELECTED: u16 = 0x1003;
const ACKNOWLEDGE: u16 = 0x0010;
const RESET: u16 = 0x0040;
const PORT_2: u16 = 0x2000;
/// Bits of its status: a byte came, and the acknowledgement's line is low.
const HAS_BYTE: u32 = 0x0002;
const ACKNOWLEDGES: u32 = 0x0080;
/// What its mode and rate are for controllers and cards.
const MODE: u16 = 0x000D;
const RATE: u16 = 0x0088;

/// Cycles from an interrupt's handler here to where the original's sends the next byte, and what it takes in all, for a
/// frame that is read and for one that is written. A byte of the data is less work than one of the others.
const SENDS: [(u64, i32); 2] = [(45, 690), (6, 660)];
const SENDS_DATA: [(u64, i32); 2] = [(38, 136), (34, 131)];
/// What a vertical blanking's handler takes to start a frame.
const STARTS: (u64, i32) = (500, 700);
/// Instructions from ROM and other cycles that the end of a frame takes beside its last byte, and one that is given up,
const ENDS: (u32, i32) = (33, 290);
const GIVES_UP: (u32, i32) = (33, 567);
/// that telling so with an event of the software takes, if it went well and if not,
const TELLS: (u32, i32) = (41, 46);
const TELLS_FAILURE: (u32, i32) = (25, 139);
/// that the end of a file takes beside that, and what is done with a frame of one, if there is another and if not,
const TELLS_FILE: (u32, i32) = (20, 0);
const GOES_ON: (u32, i32) = (232, 456);
const GOES_ON_NOT: (u32, i32) = (56, 269);
/// and what is done with a frame of the directory: the first one, those of the blocks up to the last block's, and those
/// that say which frames do not work, up to the last.
const DIRECTORYS: [(u32, u32, i32); 5] =
    [(0, 2328, 4600), (14, 845, 1125), (15, 1673, 2325), (34, 676, 821), (35, 653, 589)];

/// What a function that waited for a card takes until it goes on, if that went well and if not.
const HEARS: (u32, i32) = (100, 3400);
const HEARS_FAILURE: (u32, i32) = (100, 1700);

/// Where in a work's command the place of the card in an adapter for several is.
const PLACE: u32 = 8;

const INTERRUPT: u32 = 1 << Line::Controllers as u32;

/// What came of a byte that a card acknowledged.
enum Next {
    Send(u8),
    /// It is the frame's last byte, which no acknowledgement follows.
    SendLast(u8),
    /// The frame is over, with this spec for its events.
    End(u32),
}

impl Kernel<'_> {
    pub(super) fn card(&mut self, port: u32) -> Option<&mut MemoryCard> {
        self.board.controllers.cards.get_mut((port >> 4) as usize)?.as_mut().filter(|_| port & 0xF == 0)
    }

    fn work_at(slot: u32) -> [u32; 8] {
        std::array::from_fn(|i| {
            let i = i as u32;
            if i < 4 { var::CARD_WORK + 16 * slot + 4 * i } else { var::CARD_FRAMES + 16 * slot + 4 * (i - 4) }
        })
    }

    fn work(&mut self, slot: u32) -> Work {
        let [frames, hardware, software, file, command, first, place, memory] =
            Self::work_at(slot).map(|at| self.word(at));
        Work { frames, hardware, software, file, command, first, place, memory }
    }

    fn set_work(&mut self, slot: u32, work: Work) {
        let Work { frames, hardware, software, file, command, first, place, memory } = work;
        for (at, v) in
            Self::work_at(slot).into_iter().zip([frames, hardware, software, file, command, first, place, memory])
        {
            self.set_word(at, v);
        }
    }

    /// Whether the card still works in the background, which lets it do nothing else.
    pub(super) fn card_works(&mut self, port: u32) -> bool {
        self.word(var::CARD_WORK + 16 * (port >> 4 & 1)) != 0
    }

    pub(super) fn start_work(&mut self, port: u32, work: Work) {
        let slot = port >> 4 & 1;
        self.set_status(slot, work.kind());
        self.set_work(slot, Work { command: work.command | (port & 0xF) << PLACE, ..work });
    }

    fn set_status(&mut self, slot: u32, kind: u32) {
        let doing = match kind {
            READ => status::READS,
            WRITE => status::WRITES,
            _ => status::ANSWERS,
        };
        self.set_word(var::CARD_STATUS + 4 * slot, doing);
    }

    // ------------------------------------------------------------------ frames

    /// Goes on with what the cards do in the background at a vertical blanking, at which the other slot has its turn. A
    /// frame that is still under way was not answered. The interface's events of before are forgotten.
    pub(super) fn give_card_its_turn(&mut self) {
        if self.word(var::NO_CARDS) == 0 {
            self.forget_events(HARDWARE);
        }
        if self.word(var::CARD_STEP) != 0 {
            self.control_port(RESET);
            self.takes(GIVES_UP.0, GIVES_UP.1);
            return self.end_frame(TIMEOUT);
        }
        let slot = self.word(var::CARD_TURN) & 1 ^ 1;
        self.set_word(var::CARD_TURN, slot);
        let work = self.work(slot);
        if work.frames == 0 {
            return;
        }
        if work.command & KIND == NOTHING {
            return self.end_frame(if work.frames == 1 { work.hardware } else { DONE });
        }
        self.set_status(slot, work.kind());
        // The controllers were asked before.
        self.pass(self.time + STARTS.0, false);
        self.takes(0, STARTS.1);
        let was_masked = self.board.irq.mask & INTERRUPT == 0;
        self.set_word(var::CARD_MASKED, was_masked.into());
        self.set_word(var::CARD_SUM, 0);
        self.board.controllers.write_mode(MODE);
        self.board.controllers.write_baud(RATE);
        self.control_port(DRIVEN);
        self.control_port(SELECTED);
        while self.board.controllers.status(self.board.clock) & HAS_BYTE != 0 {
            _ = self.board.controllers.read_data();
        }
        self.send(0, 0x81 + (work.command >> PLACE & 0xF) as u8);
    }

    /// Writes the interface's control register, with the port of the slot whose turn it is.
    fn control_port(&mut self, v: u16) {
        let port = if self.word(var::CARD_TURN) & 1 != 0 && v & DRIVEN != 0 { PORT_2 } else { 0 };
        let board = &mut *self.board;
        board.controllers.write_control(v | port, board.clock, &mut board.irq, &mut board.sched);
    }

    /// Sends byte `step` of a frame, whose acknowledgement is awaited.
    fn send(&mut self, step: u32, v: u8) {
        let board = &mut *self.board;
        board.controllers.write_data(v, board.clock, &mut board.irq, &mut board.sched);
        self.control_port(SELECTED | ACKNOWLEDGE);
        self.board.irq.status &= !INTERRUPT;
        self.board.irq.mask |= INTERRUPT;
        self.set_word(var::CARD_STEP, step + 1);
    }

    fn is_acknowledged(&mut self) -> bool {
        self.is_due(INTERRUPT) && self.word(var::CARD_STEP) != 0
    }

    /// Whether the interrupt that comes is that of a byte of a frame's data, before which nothing else is done.
    pub(super) fn has_data_byte(&mut self) -> bool {
        if !self.is_acknowledged() {
            return false;
        }
        let work = self.work_of_turn();
        let data = if work.kind() == READ { 11..138 } else { 6..134 };
        work.kind() != ASK && data.contains(&self.word(var::CARD_STEP))
    }

    fn work_of_turn(&mut self) -> Work {
        let slot = self.word(var::CARD_TURN) & 1;
        self.work(slot)
    }

    /// Handles the interrupt of a byte of a frame's data.
    pub(super) fn exchange_data(&mut self) {
        self.exchange(SENDS_DATA);
    }

    /// Handles the interrupt of another byte, if it is one: whether that ended the frame, which events tell.
    pub(super) fn exchange_byte(&mut self) -> bool {
        let is_acknowledged = self.is_acknowledged();
        if is_acknowledged {
            self.exchange(SENDS);
        }
        is_acknowledged && self.word(var::CARD_STEP) == 0
    }

    /// Takes the answer to a byte that the card acknowledged, and sends the next.
    fn exchange(&mut self, times: [(u64, i32); 2]) {
        let work = self.work_of_turn();
        let (sends, takes) = times[usize::from(work.kind() == WRITE)];
        self.takes(0, takes);
        self.pass(sends, false);
        // The original only comes here when the card has ended its acknowledgement, during which the interface keeps
        // its interrupt. Here one may have come right before.
        while self.board.controllers.status(self.board.clock) & ACKNOWLEDGES != 0 {
            self.pass(10, false);
        }
        let step = self.word(var::CARD_STEP);
        let answer = self.board.controllers.read_data() as u8;
        match self.next_byte(work, step, answer) {
            Next::Send(v) => self.send(step, v),
            Next::SendLast(v) => {
                self.send(step, v);
                // Eight bits, and until the handler sees that they are there.
                let wait = 8 * RATE + 20;
                self.takes(0, wait.into());
                self.pass(wait.into(), false);
                let answer = self.board.controllers.read_data() as u8;
                self.takes(ENDS.0, ENDS.1);
                self.end_frame(if answer == b'G' { DONE } else { ERROR });
            }
            Next::End(result) => {
                self.takes(ENDS.0, ENDS.1);
                self.end_frame(result);
            }
        }
    }

    /// What follows the first `step` bytes of a frame, the last of which was answered with `answer`.
    fn next_byte(&mut self, work: Work, step: u32, answer: u8) -> Next {
        use Next::{End, Send, SendLast};
        let kind = work.kind();
        let sector = self.frame_of(work);
        let expect = |wanted: u8, next: Next| if answer == wanted { next } else { End(ERROR) };
        match step {
            1 => Send(if kind == WRITE { b'W' } else { b'R' }),
            2 if answer & 8 != 0 && work.command & command::NEW_TOO == 0 => End(NEW),
            2 => Send(0),
            3 if kind == ASK => expect(0x5A, End(DONE)),
            3 => expect(0x5A, Send(0)),
            4 => expect(0x5D, Send((sector >> 8) as u8)),
            5 => Send(sector as u8),
            6..134 if kind == WRITE => {
                let i = step - 6;
                let v = match work.memory {
                    0 if work.command & command::LIKE_FIRST != 0 => self.own_byte(0, i),
                    0 => self.own_byte(sector, i),
                    memory => self.byte(memory.wrapping_add(i)),
                };
                self.add_to_sum(v);
                Send(v)
            }
            134 if kind == WRITE => {
                let sum = self.word(var::CARD_SUM) as u8 ^ (sector >> 8) as u8 ^ sector as u8;
                Send(sum)
            }
            135 if kind == WRITE => Send(0),
            136 if kind == WRITE => expect(0x5C, Send(0)),
            137 if kind == WRITE => expect(0x5D, SendLast(0)),
            6 => Send(0),
            7 => expect(0x5C, Send(0)),
            8 => expect(0x5D, Send(0)),
            9 => expect((sector >> 8) as u8, Send(0)),
            10 => expect(sector as u8, Send(0)),
            11..139 => {
                self.add_to_sum(answer);
                if work.memory != 0 {
                    self.set_byte(work.memory.wrapping_add(step - 11), answer);
                }
                Send(0)
            }
            _ => {
                let sum = self.word(var::CARD_SUM) as u8 ^ (sector >> 8) as u8 ^ sector as u8;
                expect(sum, SendLast(0))
            }
        }
    }

    fn add_to_sum(&mut self, v: u8) {
        let sum = self.word(var::CARD_SUM) ^ u32::from(v);
        self.set_word(var::CARD_SUM, sum);
    }

    /// A byte that the card has in a frame.
    fn own_byte(&mut self, sector: u32, i: u32) -> u8 {
        let port = (self.word(var::CARD_TURN) & 1) << 4;
        self.card(port).and_then(|card| card.data.get(sector as usize * FRAME + i as usize)).copied().unwrap_or(0)
    }

    /// The number on the card of the next frame of `work`.
    fn frame_of(&mut self, work: Work) -> u32 {
        if work.command & command::OF_FILE == 0 {
            return work.first.wrapping_add(work.place);
        }
        let port = (self.word(var::CARD_TURN) & 1) << 4;
        self.card(port).and_then(|card| card.frame_of_file(work.first, work.place)).unwrap_or(FRAME_BEHIND)
    }

    /// The frame of the slot whose turn it is has ended, or the time of one that is not sent: tells so.
    fn end_frame(&mut self, result: u32) {
        let slot = self.word(var::CARD_TURN) & 1;
        if self.word(var::CARD_STEP) != 0 {
            self.control_port(0);
            self.board.irq.status &= !INTERRUPT;
            if self.word(var::CARD_MASKED) != 0 {
                self.board.irq.mask &= !INTERRUPT;
            }
            self.set_word(var::CARD_STEP, 0);
        }
        self.set_word(var::CARD_PORT, slot << 4);

        let mut work = self.work(slot);
        let kind = work.kind();
        let is_sent = kind != NOTHING;
        let mut told = if is_sent { result } else { work.software };
        work.frames = work.frames.saturating_sub(1);
        // What the original does with the frame.
        let mut takes = (0, 0);
        if is_sent && result != DONE {
            work.frames = 0;
        } else if is_sent && work.command & command::DIRECTORY != 0 {
            if self.card(slot << 4).is_some_and(|card| card.is_formatted()) {
                let kind = DIRECTORYS.iter().find(|kind| work.place <= kind.0);
                takes = kind.map_or((0, 0), |&(_, rom, cycles)| (rom, cycles));
            } else {
                (work.frames, told) = (0, NEW);
            }
        } else if is_sent && work.file != 0 && work.frames != 0 {
            // The original leaves out the last one.
            let goes_on = work.frames > 1 || work.command & KIND != WRITE;
            if goes_on {
                self.move_position(work.file);
            }
            takes = if goes_on { GOES_ON } else { GOES_ON_NOT };
        }
        self.takes(takes.0, takes.1);
        work.place = work.place.wrapping_add(1);
        if work.memory != 0 {
            work.memory = work.memory.wrapping_add(FRAME as u32);
        }
        self.set_work(slot, work);
        if work.frames != 0 {
            return self.post(HARDWARE, DONE);
        }
        self.set_word(var::CARD_RESULT, result);
        let status = match result {
            TIMEOUT => status::MISSING,
            ERROR => status::FAILED,
            _ => status::READY,
        };
        self.set_word(var::CARD_STATUS + 4 * slot, status);
        let of_file = (work.file != 0 && result == DONE).then_some((work.file, DONE));
        let of_software = (work.software != 0).then_some((SOFTWARE, told));
        for (is_told, (rom, cycles)) in [
            (is_sent && of_file.is_some(), TELLS_FILE),
            (is_sent && of_software.is_some(), if told == DONE { TELLS } else { TELLS_FAILURE }),
        ] {
            if is_told {
                self.takes(rom, cycles);
            }
        }
        let events = if kind == READ { [of_software, of_file] } else { [of_file, of_software] };
        for (class, spec) in events.into_iter().flatten().chain([(HARDWARE, result)]) {
            self.post(class, spec);
        }
    }

    /// Takes back the events that the program has not seen yet.
    fn forget_events(&mut self, class: u32) {
        for spec in [DONE, TIMEOUT, NEW, ERROR] {
            self.take_back(class, spec);
        }
    }

    /// A function for files of cards starts, unless it runs again: those of before are forgotten.
    pub(super) fn start_card_function(&mut self) {
        if self.word(var::CARD_WAIT) == 0 {
            self.forget_events(SOFTWARE);
        }
    }

    // ------------------------------------------------------------------ functions that wait

    /// Has the card in `port` do `works` one after another, for a function that waits for them and runs again every few
    /// cycles until they are done: how that went, by the spec of the last one's event, or the first one's that failed.
    /// The function must ask for the same ones each time.
    pub(super) fn wait_for_works(&mut self, port: u32, works: &[Work], up_to_error: bool) -> Option<u32> {
        let started = self.word(var::CARD_WAIT);
        if self.busy_until() != 0 || started == 0 && !self.hears_vertical_blankings() {
            // The original would wait forever.
            let frames: u32 = works.iter().map(|work| work.frames).sum();
            let has_card = self.card(port).is_some();
            return (!self.waits_for_fields(2 * frames)).then_some(if has_card { DONE } else { TIMEOUT });
        }
        if started != 0 {
            if self.card_works(port) {
                return None;
            }
            let result = self.word(var::CARD_RESULT);
            // A card that is new is asked first, and then only what there is on it.
            let failed = result != DONE && !(started == 1 && result == NEW && works[0].kind() == ASK);
            if failed && up_to_error || started as usize >= works.len() {
                self.set_word(var::CARD_WAIT, 0);
                let (rom, cycles) = if result == DONE { HEARS } else { HEARS_FAILURE };
                self.takes(rom, cycles);
                return Some(result);
            }
        }
        // One that it still does in the background comes first.
        if self.card_works(port) {
            return None;
        }
        self.forget_events(HARDWARE);
        self.start_work(port, works[started as usize]);
        self.set_word(var::CARD_WAIT, started + 1);
        self.set_word(var::CARD_WAIT_PORT, port);
        None
    }

    /// Whether the works that a function waits for are not done yet.
    pub(super) fn waits_for_works(&mut self) -> bool {
        let port = self.word(var::CARD_WAIT_PORT);
        self.word(var::CARD_WAIT) != 0 && self.card_works(port)
    }

    fn hears_vertical_blankings(&mut self) -> bool {
        let line = 1 << Line::VBlank as u32;
        self.cpu.cop0.sr & 0x401 == 0x401
            && self.board.irq.mask & line != 0
            && self.word(var::PADS_STARTED) != 0
            && self.word(var::NO_CARDS) == 0
    }

    /// The works with which a function that waits learns what is on a card: one that was read before only has its first
    /// frame looked at. One that is new is read as a whole, of which a frame is written, after which it no longer is.
    pub(super) fn works_to_look(&mut self, port: u32) -> Vec<Work> {
        let first = Work::new(READ | command::NEW_TOO, 0, 1);
        // What the card is at the start counts.
        let was_new = match self.word(var::CARD_WAIT) {
            0 => {
                let is_new = self.card(port).is_some_and(|card| card.is_new());
                self.set_word(var::CARD_WAS_NEW, is_new.into());
                is_new
            }
            _ => self.word(var::CARD_WAS_NEW) != 0,
        };
        let mut works = if was_new { vec![Work::new(ASK, 0, 1), first] } else { vec![first] };
        if was_new && self.card(port).is_some_and(|card| card.is_formatted()) {
            works.extend(Self::works_to_load());
        }
        works
    }

    /// Those that follow the first frame where a card's directory is read.
    pub(super) fn works_to_load() -> [Work; 2] {
        [
            Work::new(WRITE | command::NEW_TOO | command::LIKE_FIRST, FRAME_WITHOUT_USE, 1),
            Work::new(READ, 1, DIRECTORY_FRAMES - 1),
        ]
    }

    /// Those that change the directory's frames of a file's `blocks`: the first one's at last, and the card is asked
    /// before that and after.
    pub(super) fn works_to_change(blocks: &[usize]) -> Vec<Work> {
        let Some((&first, others)) = blocks.split_first() else { return Vec::new() };
        let entry = |block: usize| Work::new(WRITE, block as u32 + 1, 1);
        let ask = Work::new(ASK, 0, 1);
        others.iter().map(|&block| entry(block)).chain([ask, entry(first), ask]).collect()
    }
}
