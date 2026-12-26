//! Event scheduler.
//!
//! Hardware that is emulated lazily (PPU, APU, mapper IRQ counters) registers the master-clock
//! time of its next externally visible event here: NMI, IRQs, DMA, end of frame. The CPU side
//! checks a single cached deadline per cycle; the JIT uses the same deadline as its cycle
//! budget, so the only events that a compiled block meets are those that the access at its end
//! brings about, such as those that come during the OAM DMA that it starts.

use serde::{Deserialize, Serialize};

/// Kinds of scheduled events. Each kind has at most one pending occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum EventKind {
    /// PPU vblank start (NMI, end of frame), vblank end, or the dot at which a mapper's
    /// A12-clocked IRQ fires.
    Ppu = 0,
    /// APU frame IRQ or DMC DMA.
    Apu = 1,
    /// The IRQ of a cartridge counter clocked by the CPU (Bandai FCG, Namco 163).
    Mapper = 2,
}

impl EventKind {
    /// Number of event kinds.
    pub const COUNT: usize = 3;
    const ALL: [EventKind; Self::COUNT] = [EventKind::Ppu, EventKind::Apu, EventKind::Mapper];
}

/// Time value meaning "not scheduled".
pub const NEVER: u64 = u64::MAX;

/// A tiny fixed-size priority queue keyed by event kind.
///
/// Save states store the PPU and APU events only, in the layout they had before the mapper
/// event existed: its time follows from the board's state, so the console reschedules it
/// after a load, and older states still load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredScheduler", into = "StoredScheduler")]
pub struct Scheduler {
    times: [u64; EventKind::COUNT],
    next_time: u64,
}

/// The stored part of a [`Scheduler`].
#[derive(Serialize, Deserialize)]
struct StoredScheduler {
    /// PPU and APU event times.
    times: [u64; 2],
    /// The earlier of the two (kept for the layout; recomputed on load).
    next_time: u64,
}

impl From<Scheduler> for StoredScheduler {
    fn from(s: Scheduler) -> Self {
        let times = [s.times[EventKind::Ppu as usize], s.times[EventKind::Apu as usize]];
        Self { times, next_time: times[0].min(times[1]) }
    }
}

impl From<StoredScheduler> for Scheduler {
    fn from(s: StoredScheduler) -> Self {
        let mut sched = Scheduler::new();
        sched.times[EventKind::Ppu as usize] = s.times[0];
        sched.times[EventKind::Apu as usize] = s.times[1];
        sched.recompute();
        sched
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl Scheduler {
    pub const fn new() -> Self {
        Self { times: [NEVER; EventKind::COUNT], next_time: NEVER }
    }

    /// Schedule (or reschedule) `kind` at master time `at`.
    pub fn schedule(&mut self, kind: EventKind, at: u64) {
        self.times[kind as usize] = at;
        self.recompute();
    }

    /// Cancel a pending event.
    pub fn cancel(&mut self, kind: EventKind) {
        self.times[kind as usize] = NEVER;
        self.recompute();
    }

    /// Master time at which `kind` fires, if scheduled.
    pub fn time_of(&self, kind: EventKind) -> Option<u64> {
        let t = self.times[kind as usize];
        (t != NEVER).then_some(t)
    }

    /// Earliest pending event time (`NEVER` if none).
    #[inline(always)]
    pub fn next_time(&self) -> u64 {
        self.next_time
    }

    /// Remove and return the earliest event due at or before `now`.
    pub fn pop_due(&mut self, now: u64) -> Option<(EventKind, u64)> {
        if self.next_time > now {
            return None;
        }
        let (idx, &t) = self.times.iter().enumerate().min_by_key(|&(_, &t)| t)?;
        self.times[idx] = NEVER;
        self.recompute();
        Some((EventKind::ALL[idx], t))
    }

    fn recompute(&mut self) {
        self.next_time = self.times.iter().copied().min().unwrap_or(NEVER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_and_pop() {
        let mut s = Scheduler::new();
        assert_eq!(s.next_time(), NEVER);
        s.schedule(EventKind::Ppu, 100);
        s.schedule(EventKind::Apu, 50);
        assert_eq!(s.next_time(), 50);
        assert_eq!(s.pop_due(49), None);
        assert_eq!(s.pop_due(100), Some((EventKind::Apu, 50)));
        assert_eq!(s.pop_due(100), Some((EventKind::Ppu, 100)));
        assert_eq!(s.next_time(), NEVER);
        s.schedule(EventKind::Ppu, 5);
        s.cancel(EventKind::Ppu);
        assert_eq!(s.pop_due(u64::MAX - 1), None);
    }

    #[test]
    fn stored_layout_leaves_out_the_mapper_event() {
        let mut s = Scheduler::new();
        s.schedule(EventKind::Ppu, 300);
        s.schedule(EventKind::Apu, 200);
        s.schedule(EventKind::Mapper, 100);
        // Two event times and the earlier of them, as before the mapper event existed.
        let bytes = postcard::to_allocvec(&s).unwrap();
        assert_eq!(bytes, postcard::to_allocvec(&(300u64, 200u64, 200u64)).unwrap());
        let loaded: Scheduler = postcard::from_bytes(&bytes).unwrap();
        assert_eq!((loaded.time_of(EventKind::Mapper), loaded.next_time()), (None, 200));
        assert_eq!(loaded.time_of(EventKind::Ppu), Some(300));
    }
}
