//! The three timers.
//!
//! A timer is left behind until something needs its count: a read or write of its registers, an
//! interrupt that it requests, or a blanking that it goes by.

use serde::{Deserialize, Serialize};

use crate::gpu::timing::Video;
use crate::sched::{Event, Irq, Line, NEVER, Scheduler};

/// Bits of the mode register.
mod mode {
    pub const SYNC: u16 = 1;
    pub const RESET_AT_TARGET: u16 = 1 << 3;
    pub const IRQ_AT_TARGET: u16 = 1 << 4;
    pub const IRQ_AT_MAX: u16 = 1 << 5;
    pub const REPEAT: u16 = 1 << 6;
    pub const TOGGLE: u16 = 1 << 7;
    pub const SOURCE: u16 = 1 << 8;
    pub const EIGHTH: u16 = 1 << 9;
    /// 0 while it requests an interrupt.
    pub const NO_REQUEST: u16 = 1 << 10;
    pub const REACHED_TARGET: u16 = 1 << 11;
    pub const REACHED_MAX: u16 = 1 << 12;
    pub const WRITABLE: u16 = 0x3FF;
}

const MAX: u32 = 0xFFFF;

/// What a timer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Cycles,
    Eighths,
    Dots,
    Blankings,
}

impl Source {
    /// Blankings or dots that the picture has had, for what counts them.
    fn passed(self, a: &Around<'_>) -> u64 {
        match self {
            Self::Cycles | Self::Eighths => 0,
            Self::Dots => a.video.dots(a.now),
            Self::Blankings => a.video.hblanks(a.now),
        }
    }
}

/// A timer.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Timer {
    mode: u16,
    target: u32,
    count: u32,
    /// The cycle that the count is of,
    at: u64,
    /// the cycles of the next eight that had passed then,
    part: u64,
    /// the blankings or dots of the picture that had passed,
    passed: u64,
    /// and the cycles for which the count stays after it was set.
    hold: u64,
    /// It requested an interrupt since its mode was written.
    requested: bool,
    /// It waits for the first blanking (synchronization mode 3).
    waiting: bool,
}

impl Timer {
    fn source(&self, n: usize) -> Source {
        match n {
            0 if self.mode & mode::SOURCE != 0 => Source::Dots,
            1 if self.mode & mode::SOURCE != 0 => Source::Blankings,
            2 if self.mode & mode::EIGHTH != 0 => Source::Eighths,
            _ => Source::Cycles,
        }
    }

    /// Whether it counts, `blank` saying whether the blanking that it goes by is on.
    fn counts(&self, n: usize, blank: bool) -> bool {
        if self.mode & mode::SYNC == 0 {
            return true;
        }
        let how = self.mode >> 1 & 3;
        match (n, how) {
            (2, 0 | 3) => false,
            (2, _) | (_, 1) => true,
            (_, 0) => !blank,
            (_, 2) => blank,
            _ => !self.waiting,
        }
    }

    /// Requests an interrupt, if it has not or may again.
    fn request(&mut self, n: usize, irq: &mut Irq) {
        if self.requested && self.mode & mode::REPEAT == 0 {
            return;
        }
        self.requested = true;
        if self.mode & mode::TOGGLE != 0 {
            self.mode ^= mode::NO_REQUEST;
            if self.mode & mode::NO_REQUEST != 0 {
                return;
            }
        }
        irq.raise([Line::Timer0, Line::Timer1, Line::Timer2][n]);
    }

    /// Counts `steps`. A count of the processor's own cycles shows the target for one and 0 for
    /// two; another shows the target for a moment that is no step.
    fn step(&mut self, n: usize, mut steps: u64, irq: &mut Irq) {
        let slow = self.source(n) != Source::Cycles;
        let resets = self.mode & mode::RESET_AT_TARGET != 0;
        let period = u64::from(self.target) + if slow { 0 } else { 2 };
        while steps > 0 {
            if resets && self.count <= self.target && steps > 2 * period {
                // Once around sets all flags; what is left of whole rounds changes nothing, as an
                // interrupt is requested at its own time.
                let rounds = if period == 0 { steps } else { steps / period - 1 };
                self.mode |= mode::REACHED_TARGET;
                if period == 0 {
                    self.count = 0;
                    if self.mode & mode::IRQ_AT_TARGET != 0 {
                        self.request(n, irq);
                    }
                    return;
                }
                steps -= rounds * period;
            }
            if self.hold > 0 {
                let held = self.hold.min(steps);
                self.hold -= held;
                steps -= held;
                continue;
            }
            if self.count == MAX || resets && !slow && self.count == self.target {
                self.hold = u64::from(self.count == self.target && resets && !slow);
                self.count = 0;
                steps -= 1;
                continue;
            }
            let next = if self.count < self.target { self.target } else { MAX };
            let left = u64::from(next - self.count);
            if left > steps {
                self.count += steps as u32;
                return;
            }
            self.count = next;
            steps -= left;
            if next == self.target {
                self.mode |= mode::REACHED_TARGET;
                if self.mode & mode::IRQ_AT_TARGET != 0 {
                    self.request(n, irq);
                }
                if resets && slow {
                    self.count = 0;
                }
            }
            if next == MAX {
                self.mode |= mode::REACHED_MAX;
                if self.mode & mode::IRQ_AT_MAX != 0 {
                    self.request(n, irq);
                }
            }
        }
    }

    /// Steps until it next requests an interrupt, as it counts now.
    fn steps_to_request(&self, n: usize) -> Option<u64> {
        if self.requested && self.mode & mode::REPEAT == 0 {
            return None;
        }
        let slow = self.source(n) != Source::Cycles;
        let resets = self.mode & mode::RESET_AT_TARGET != 0;
        let (count, target) = (u64::from(self.count), u64::from(self.target));
        let max = u64::from(MAX);
        let mut first = None;
        let mut at = |steps: u64| first = Some(first.map_or(steps, |f: u64| f.min(steps)));
        if self.mode & mode::IRQ_AT_TARGET != 0 {
            at(match count {
                _ if count < target => self.hold + target - count,
                _ if resets && !slow && count == target => 2 + target,
                // Up to the end, and around.
                _ => self.hold + max - count + 1 + target,
            });
        }
        if self.mode & mode::IRQ_AT_MAX != 0 && (!resets || count > target || target == max) {
            at(self.hold + if count == max { max + 1 } else { max - count });
        }
        first.map(|steps| steps.max(1))
    }
}

/// The three of them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Timers {
    timers: [Timer; 3],
}

/// What the timers go by and work on.
#[derive(Debug)]
pub struct Around<'a> {
    pub now: u64,
    pub video: &'a Video,
    pub irq: &'a mut Irq,
    pub sched: &'a mut Scheduler,
}

impl Timers {
    /// Whether one goes by horizontal blanking, so that it has to be told when that changes.
    pub fn need_blankings(&self) -> bool {
        self.timers[0].mode & mode::SYNC != 0
    }

    /// The blanking that timer `n` goes by.
    fn blank(n: usize, now: u64, video: &Video) -> bool {
        match n {
            0 => video.hblank(now),
            1 => video.vblank(),
            _ => false,
        }
    }

    /// Brings timer `n` up to now. The blanking that it goes by has not changed since it was last.
    fn run(&mut self, n: usize, blank: bool, a: &mut Around<'_>) {
        let t = &mut self.timers[n];
        let cycles = a.now - t.at;
        let counts = t.counts(n, blank);
        t.at = a.now;
        let steps = match t.source(n) {
            Source::Cycles => cycles,
            Source::Eighths => {
                let all = t.part + cycles;
                t.part = all % 8;
                all / 8
            }
            source => {
                let count = source.passed(a);
                count - std::mem::replace(&mut t.passed, count)
            }
        };
        if counts && steps > 0 {
            t.step(n, steps, a.irq);
        }
    }

    /// Sets when timer `n` next requests an interrupt.
    fn schedule(&self, n: usize, blank: bool, a: &mut Around<'_>) {
        let t = &self.timers[n];
        let at = match t.steps_to_request(n).filter(|_| t.counts(n, blank)) {
            None => NEVER,
            Some(steps) => match t.source(n) {
                Source::Cycles => a.now + steps,
                Source::Eighths => a.now + 8 * steps - t.part,
                Source::Dots => a.video.dot_time(t.passed + steps),
                Source::Blankings => a.video.hblank_time(t.passed + steps),
            },
        };
        a.sched.set([Event::Timer0, Event::Timer1, Event::Timer2][n], at);
    }

    /// Timer `n`'s event: its interrupt is due.
    pub fn event(&mut self, n: usize, mut a: Around<'_>) {
        let blank = Self::blank(n, a.now, a.video);
        self.run(n, blank, &mut a);
        self.schedule(n, blank, &mut a);
    }

    /// Timer `n` up to now, before what it goes by changes at this moment: `was` says whether the
    /// blanking was on until now.
    pub fn before_change(&mut self, n: usize, was: bool, mut a: Around<'_>) {
        self.run(n, was, &mut a);
    }

    /// The blanking that timer `n` goes by has started, or ended, at this moment.
    pub fn blanking(&mut self, n: usize, mut a: Around<'_>) {
        let blank = Self::blank(n, a.now, a.video);
        let t = &mut self.timers[n];
        if t.mode & mode::SYNC != 0 && blank {
            match t.mode >> 1 & 3 {
                1 | 2 => {
                    t.count = 0;
                    t.hold = 0;
                }
                3 => t.waiting = false,
                _ => {}
            }
        }
        self.schedule(n, blank, &mut a);
    }

    /// All timers up to now, before the video mode changes,
    pub fn before_mode(&mut self, mut a: Around<'_>) {
        for n in 0..3 {
            let blank = Self::blank(n, a.now, a.video);
            self.run(n, blank, &mut a);
        }
    }

    /// and after it did.
    pub fn after_mode(&mut self, mut a: Around<'_>) {
        for n in 0..3 {
            self.timers[n].passed = self.timers[n].source(n).passed(&a);
            let blank = Self::blank(n, a.now, a.video);
            self.schedule(n, blank, &mut a);
        }
    }

    /// Reads register `register` (0 the count, 1 the mode, 2 the target) of timer `n`.
    pub fn read(&mut self, n: usize, register: u32, mut a: Around<'_>) -> u32 {
        let blank = Self::blank(n, a.now, a.video);
        self.run(n, blank, &mut a);
        let t = &mut self.timers[n];
        match register {
            0 => t.count,
            1 => {
                let v = t.mode;
                t.mode &= !(mode::REACHED_TARGET | mode::REACHED_MAX);
                u32::from(v)
            }
            2 => t.target,
            _ => 0,
        }
    }

    /// From when on a read of timer 1 may give another count than the last one, if it counts the lines'
    /// horizontal blankings. A read does nothing else then than the start of the next line, which has the
    /// timer count up to it.
    pub fn steady_until(&self, video: &Video) -> Option<u64> {
        let t = &self.timers[1];
        (t.source(1) == Source::Blankings).then(|| video.hblank_time(t.passed + 1))
    }

    /// What a read would give, without its effects and as of the last time the timer was run.
    pub fn peek(&self, n: usize, register: u32) -> u32 {
        let t = &self.timers[n];
        [t.count, u32::from(t.mode), t.target, 0][register as usize & 3]
    }

    pub fn write(&mut self, n: usize, register: u32, v: u32, mut a: Around<'_>) {
        let blank = Self::blank(n, a.now, a.video);
        self.run(n, blank, &mut a);
        let t = &mut self.timers[n];
        match register {
            0 => {
                t.count = v & MAX;
                t.hold = 1;
            }
            1 => {
                t.mode = v as u16 & mode::WRITABLE | mode::NO_REQUEST;
                t.count = 0;
                t.hold = 1;
                t.part = 0;
                t.passed = t.source(n).passed(&a);
                t.requested = false;
                t.waiting = true;
            }
            2 => t.target = v & MAX,
            _ => {}
        }
        if t.source(n) != Source::Cycles {
            t.hold = 0;
        }
        self.schedule(n, blank, &mut a);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        timers: Timers,
        video: Video,
        irq: Irq,
        sched: Scheduler,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                timers: Timers::default(),
                video: Video::new(false),
                irq: Irq::default(),
                sched: Scheduler::default(),
            }
        }

        fn at(&mut self, now: u64) -> (&mut Timers, Around<'_>) {
            (&mut self.timers, Around { now, video: &self.video, irq: &mut self.irq, sched: &mut self.sched })
        }
    }

    #[test]
    fn a_target_of_1_resets_every_third_cycle() {
        let mut rig = Rig::new();
        let (t, a) = rig.at(0);
        t.write(2, 2, 1, a);
        let (t, a) = rig.at(0);
        t.write(2, 1, 8, a);
        let counts: Vec<u32> = (0..6)
            .map(|now| {
                let (t, a) = rig.at(now);
                t.read(2, 0, a)
            })
            .collect();
        assert_eq!(counts, [0, 0, 1, 0, 0, 1]);
    }

    #[test]
    fn interrupts_come_when_they_were_scheduled_for() {
        for (register, value, first, second) in [
            // At the target, over and over: 1000 cycles after a cycle of rest, then each 1002.
            (1000, 0x58, 1001, 2003),
            // At the target without a reset.
            (1000, 0x50, 1001, 1001 + 0x1_0000),
            // At the end.
            (1000, 0x60, 0x1_0000, 0x2_0000),
            // By eight cycles.
            (100, 0x258, 800, 1600),
        ] {
            let mut rig = Rig::new();
            let (t, a) = rig.at(0);
            t.write(2, 2, register, a);
            let (t, a) = rig.at(0);
            t.write(2, 1, value, a);
            for due in [first, second] {
                assert_eq!(rig.sched.deadline(), due, "mode {value:X}");
                assert!(rig.sched.take(Event::Timer2, due) && !rig.irq.pending());
                rig.irq.mask = 0;
                rig.irq.status = 0;
                let (t, a) = rig.at(due);
                t.event(2, a);
                assert_eq!(rig.irq.status, 1 << 6, "mode {value:X}");
            }
        }
    }

    #[test]
    fn one_shots_request_once() {
        let mut rig = Rig::new();
        let (t, a) = rig.at(0);
        t.write(0, 2, 10, a);
        let (t, a) = rig.at(0);
        t.write(0, 1, 0x18, a);
        let (t, a) = rig.at(11);
        t.event(0, a);
        assert_eq!((rig.irq.status, rig.sched.deadline()), (1 << 4, NEVER));
        let (t, a) = rig.at(20);
        assert_eq!(t.read(0, 1, a) & 0x1C00, 0xC00, "no request now, and the target was reached");
        let (t, a) = rig.at(20);
        assert_eq!(t.read(0, 1, a) & 0x1C00, 0x400, "which reading forgets");
    }
}
