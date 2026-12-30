//! The Z80 ahead of a 68000 that only waits: it runs up to the VDP's next event at once, and the
//! console's events up to there are gone past without a look at anything else.
//!
//! While the Z80 plays samples an event comes every 64 cycles, for the 68000 to lose the cycles of
//! the accesses through the window near where they are ([`Sub::adapt`]). A 68000 in a loop that only
//! reads memory reaches nothing that the Z80 does, and neither does the VDP up to its next event. So
//! all that such events do is count: each has the accesses of the instructions that the Z80 starts
//! before it. In Mega Turrican they were 970 of a frame's 1480, and took an eighth of its time.
//!
//! The Z80 may still reach for the VDP or write to the 68000's memory. Both are then brought to the
//! event which has that instruction, before it goes on ([`Bus::join`]), and the Z80 stops after it.

use super::STEP;
use crate::arena::Arena;
use crate::bus::Bus;
use crate::clock::CPU_DIVIDER;

/// The instructions of a loop that [`Bus::skip_polling_loop`] goes on with, at most.
pub const MOST_POLLING: usize = 8;

/// Where the 68000 is in a loop that only reads memory.
#[derive(Debug, Clone, Copy)]
struct Polling {
    /// The cycles from the start of an iteration to each of its `count` instructions,
    starts: [u32; MOST_POLLING],
    count: usize,
    iteration: u32,
    /// and 2^32 divided by those of all, rounded up: a division took a third of the time of an event
    /// that is gone past.
    inverse: u64,
    /// The iterations done, and the cycles from the start of the next one to the next instruction.
    times: u64,
    at: u32,
}

impl Polling {
    fn new(cycles: &[u32]) -> Self {
        let iteration: u32 = cycles.iter().sum();
        let (mut starts, mut start) = ([0; MOST_POLLING], 0);
        for (to, cycles) in starts.iter_mut().zip(cycles) {
            *to = start;
            start += cycles;
        }
        let inverse = (1_u64 << 32).div_ceil(iteration.into());
        Self { starts, count: cycles.len(), iteration, inverse, times: 0, at: 0 }
    }

    /// Goes on from the cycle `clock` to the first instruction from `deadline` on, which is no more than
    /// [`STEP`] later, and gives its cycle.
    #[inline]
    fn pass(&mut self, clock: u64, deadline: u64) -> u64 {
        let left = deadline.saturating_sub(clock) as u32;
        let to = self.at + left;
        debug_assert!(to < 0x1_0000 && self.iteration < 0x1_0000, "the inverse is exact for these");
        let times = ((u64::from(to) * self.inverse) >> 32) as u32;
        let rest = to - times * self.iteration;
        // The first one from there on, without a branch that depends on it.
        let starts = self.starts[..self.count].iter().rev();
        let next = starts.fold(self.iteration, |next, &start| if start >= rest { start } else { next });
        let over = next == self.iteration;
        self.times += u64::from(times) + u64::from(over);
        self.at = if over { 0 } else { next };
        clock + u64::from(left + next - rest)
    }

    /// The instructions done, and how many of them are of the iteration that the loop is in.
    fn done(&self) -> (u64, usize) {
        let at = self.starts[..self.count].iter().filter(|&&s| s < self.at).count();
        (self.times * self.count as u64 + at as u64, at)
    }
}

/// The 68000 while the Z80 runs ahead of it. The bus has the cycle of the next event, which waits for the
/// Z80 to come there.
#[derive(Debug)]
pub(crate) struct Ahead {
    polling: Polling,
    /// The master clock of the VDP's next event.
    vdp: u64,
    /// The master clock after the Z80's last access from [`super::SHARED`] on: the others do not wait.
    accessed: u64,
    /// The master clock of the next event, if that has begun for something that the Z80 does.
    joined: Option<u64>,
}

/// How far [`Bus::skip_polling_loop`] went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollingSkip {
    /// The instructions that it went past,
    pub done: u64,
    /// and how many of them are of the iteration that the loop is in: 0 at its start.
    pub at: usize,
}

impl Bus {
    /// Goes on with a loop of the 68000 that is at its start, only reads memory and leaves the registers
    /// as they are, each of its instructions, [`MOST_POLLING`] at most, taking `cycles`: up to the event
    /// that brings an interrupt above `mask`, the end of the frame, or a change of the memory after which
    /// it is not `alike`.
    pub fn skip_polling_loop(&mut self, cycles: &[u32], mask: u8, alike: impl Fn(&Arena) -> bool) -> PollingSkip {
        let frame = self.vdp.frames;
        let mut polling = Polling::new(cycles);
        loop {
            self.clock = polling.pass(self.clock, self.deadline);
            // Without the Z80's accesses the next event is the VDP's, or near it.
            if self.sub.step == STEP || !self.run_ahead(&mut polling) {
                self.events();
            }
            if self.irq > mask || self.vdp.frames != frame || !alike(&self.arena) {
                let (done, at) = polling.done();
                return PollingSkip { done, at };
            }
        }
    }

    /// An event is due while the 68000 is in the loop `polling`. Has the Z80 run up to the VDP's next event,
    /// goes past all before that, and runs it, or the one in which the Z80 did something that the 68000 or
    /// the VDP may notice. Gives whether it could: with nothing done if not.
    fn run_ahead(&mut self, polling: &mut Polling) -> bool {
        let vdp = self.vdp.next_event();
        // An interrupt that the VDP requests is seen some cycles later, and a watch tells the VDP's line.
        if self.now() >= vdp || self.watched() || self.vdp.interrupt(u64::MAX) != self.irq {
            return false;
        }
        self.take_stolen();
        self.ahead = Some(Ahead { polling: *polling, vdp, accessed: 0, joined: None });
        self.run_sub(vdp);
        self.sub.leave = false;
        self.pass_events(self.sub.time);
        let Some(ahead) = self.ahead.take() else { return true };
        *polling = ahead.polling;
        match ahead.joined {
            Some(now) => self.end_event(now),
            None => self.event(),
        }
        if self.clock >= self.deadline {
            self.events();
        }
        true
    }

    /// While the Z80 runs ahead, before its instruction that starts at the master clock `start`, or goes on
    /// there: goes past the events that come before that.
    #[inline]
    pub(super) fn pass_events(&mut self, start: u64) {
        while let Some(ahead) = &mut self.ahead
            && ahead.joined.is_none()
            && self.clock * CPU_DIVIDER <= start
            && self.clock * CPU_DIVIDER < ahead.vdp
        {
            let vdp = ahead.vdp.div_ceil(CPU_DIVIDER);
            self.clock += self.sub.lose_for_window();
            self.sub.adapt(self.clock);
            self.deadline = vdp.min(self.clock + self.sub.step);
            self.clock = ahead.polling.pass(self.clock, self.deadline);
            self.take_stolen();
        }
    }

    /// The same before an access from [`super::SHARED`] on, for an [`super::Engine`]: `start` is later than
    /// the instruction's by what it has waited for others already.
    #[inline]
    pub(super) fn pass_events_before_access(&mut self, start: u64) {
        // An instruction starts no sooner than an access of the one before it ends.
        if self.ahead.as_ref().is_some_and(|ahead| start >= ahead.accessed) {
            self.pass_events(start);
        }
    }

    /// After such an access.
    #[inline]
    pub(super) fn accessed(&mut self) {
        if let Some(ahead) = &mut self.ahead {
            ahead.accessed = self.sub.time;
        }
    }

    /// Before the Z80 does something that the 68000 or the VDP may notice: if it is ahead of them, begins
    /// the event which has its instruction, and has it stop after that.
    #[inline]
    pub(crate) fn join(&mut self) {
        let now = self.now();
        if let Some(ahead) = &mut self.ahead
            && ahead.joined.is_none()
        {
            ahead.joined = Some(now);
            self.sub.leave = true;
            self.begin_event(now);
        }
    }
}
