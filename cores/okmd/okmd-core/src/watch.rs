//! Accesses that a debugger watches: the bus notes those of the 68000 and of the Z80 through
//! its window to the addresses given, and the debugger takes them after each instruction.
//!
//! Work RAM repeats every 64 KiB from $E00000 on: an address there is the same byte as in the
//! last 64 KiB, which [`canonical`] gives, and a watch of either sees the accesses through the
//! other.

use serde::Serialize;

use crate::arena::RAM_START;

/// `addr` with an address of work RAM moved to its last appearance.
pub fn canonical(addr: u32) -> u32 {
    if addr >= RAM_START { addr | 0xFF_0000 } else { addr }
}

/// An access that a watch saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WatchHit {
    /// The address on the bus.
    pub addr: u32,
    /// The byte, or the word.
    pub value: u16,
    /// 1 or 2.
    pub bytes: u8,
    pub write: bool,
    /// The line of the picture.
    pub line: u16,
}

/// Ranges of addresses whose reads or writes are watched.
#[derive(Debug, Clone, Default)]
pub struct BusWatch {
    /// First and last address (canonical), reads, writes.
    ranges: Vec<(u32, u32, bool, bool)>,
    /// The accesses seen since they were taken.
    pub hits: Vec<WatchHit>,
}

impl BusWatch {
    /// Watch `[first, last]` (24-bit addresses) for reads and/or writes.
    pub fn add(&mut self, first: u32, last: u32, read: bool, write: bool) {
        self.ranges.push((canonical(first), canonical(last), read, write));
    }

    /// The ranges, as their pages are to go the slow way.
    pub fn ranges(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.ranges.iter().map(|&(first, last, ..)| (first, last))
    }

    /// Whether an access of `bytes` bytes at `addr` is watched.
    pub fn watches(&self, addr: u32, bytes: u32, write: bool) -> bool {
        let a = canonical(addr);
        self.ranges.iter().any(|&(first, last, r, w)| first < a + bytes && a <= last && if write { w } else { r })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_is_watched_wherever_it_repeats() {
        let mut w = BusWatch::default();
        w.add(0xFF_0011, 0xFF_0011, false, true);
        assert!(w.watches(0xE0_0011, 1, true) && w.watches(0xFF_0010, 2, true));
        assert!(!w.watches(0xFF_0010, 1, true) && !w.watches(0xFF_0011, 1, false));
        assert!(!w.watches(0x00_0011, 1, true));
    }
}
