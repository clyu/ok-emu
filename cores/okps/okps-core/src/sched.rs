//! What happens at a time of its own: each kind of event has one next time, and the processor
//! runs until the first of them.

use serde::{Deserialize, Serialize};

/// The kinds of events, in the order in which those of one moment happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Event {
    /// A line of the picture starts.
    Line,
    /// Horizontal blanking starts or ends, while a timer goes by it.
    Blanking,
    Timer0,
    Timer1,
    Timer2,
    /// The DMA channels move their next blocks, or finish.
    Dma,
    /// The CD-ROM controller answers or reads on.
    Cdrom,
    /// The serial port is done with a byte, or a device acknowledges it.
    Sio,
    /// The SPU makes samples, while it may request an interrupt at any.
    Spu,
}

/// How many kinds there are.
const KINDS: usize = Event::Spu as usize + 1;

/// All kinds, in their order.
pub const EVENTS: [Event; KINDS] = [
    Event::Line,
    Event::Blanking,
    Event::Timer0,
    Event::Timer1,
    Event::Timer2,
    Event::Dma,
    Event::Cdrom,
    Event::Sio,
    Event::Spu,
];

/// No time: the event does not happen as things are.
pub const NEVER: u64 = u64::MAX;

/// The next time of each kind of event, in cycles of the processor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scheduler {
    times: [u64; KINDS],
    /// The first of them.
    deadline: u64,
}

impl Default for Scheduler {
    fn default() -> Self {
        Self { times: [NEVER; KINDS], deadline: NEVER }
    }
}

impl Scheduler {
    #[inline(always)]
    pub fn deadline(&self) -> u64 {
        self.deadline
    }

    /// The offset of the deadline in the structure, for compiled code.
    pub const DEADLINE_OFFSET: usize = std::mem::offset_of!(Scheduler, deadline);

    /// The next time of `event`.
    pub fn time(&self, event: Event) -> u64 {
        self.times[event as usize]
    }

    /// Have `event` happen at `time` instead of when it would have.
    #[inline]
    pub fn set(&mut self, event: Event, time: u64) {
        self.times[event as usize] = time;
        self.deadline = self.times.iter().copied().min().expect("there are events");
    }

    /// Whether `event` is due at `now`; it then has no next time until it is set.
    #[inline]
    pub fn take(&mut self, event: Event, now: u64) -> bool {
        let due = self.times[event as usize] <= now;
        if due {
            self.set(event, NEVER);
        }
        due
    }
}

/// The interrupt controller.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Irq {
    /// Requests not yet acknowledged, by the numbers of [`Line`],
    pub status: u32,
    /// and those that reach the processor.
    pub mask: u32,
}

/// The sources of interrupts, by their bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Line {
    VBlank = 0,
    Gpu = 1,
    Cdrom = 2,
    Dma = 3,
    Timer0 = 4,
    Timer1 = 5,
    Timer2 = 6,
    Controllers = 7,
    Serial = 8,
    Spu = 9,
    Expansion = 10,
}

impl Irq {
    /// The source's request changes from false to true.
    #[inline]
    pub fn raise(&mut self, line: Line) {
        self.status |= 1 << line as u32;
    }

    /// Whether the processor is asked to take an interrupt.
    #[inline(always)]
    pub fn pending(&self) -> bool {
        self.status & self.mask != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deadline_is_the_first_event_s() {
        let mut s = Scheduler::default();
        s.set(Event::Dma, 50);
        s.set(Event::Line, 70);
        assert_eq!(s.deadline(), 50);
        assert!(!s.take(Event::Dma, 49) && s.take(Event::Dma, 50) && !s.take(Event::Dma, 50));
        assert_eq!(s.deadline(), 70);
    }
}
