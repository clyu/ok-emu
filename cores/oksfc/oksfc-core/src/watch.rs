//! Accesses that a debugger watches: the bus notes those of the S-CPU and of DMA to the
//! addresses given, and the debugger takes them after each instruction.
//!
//! The first 8 KiB of WRAM appear in the system banks too ($00-$3F and $80-$BF at
//! $0000-$1FFF): an address there is the same byte as in bank $7E, which [`canonical`] gives,
//! and a watch of either sees the accesses through the other.

use serde::Serialize;

/// `addr` with an address of the first 8 KiB of WRAM in the system banks moved to bank $7E.
pub fn canonical(addr: u32) -> u32 {
    if addr & 0x40_0000 == 0 && addr & 0xFFFF < 0x2000 { 0x7E_0000 | addr & 0x1FFF } else { addr }
}

/// An access that a watch saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WatchHit {
    /// The address on the bus.
    pub addr: u32,
    pub value: u8,
    pub write: bool,
    /// Where the picture was: the line, and the master cycle in it.
    pub v: u16,
    pub h: u64,
}

/// Ranges of addresses whose reads or writes are watched.
#[derive(Debug, Clone, Default)]
pub struct BusWatch {
    /// First and last address (canonical), reads, writes.
    ranges: Vec<(u32, u32, bool, bool)>,
    /// The last access seen since it was taken.
    pub hit: Option<WatchHit>,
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

    /// Whether an access of `addr` is watched.
    #[inline]
    pub fn watches(&self, addr: u32, write: bool) -> bool {
        let a = canonical(addr);
        self.ranges.iter().any(|&(first, last, r, w)| (first..=last).contains(&a) && if write { w } else { r })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_wram_is_watched_through_every_bank() {
        let mut w = BusWatch::default();
        w.add(0x00_0010, 0x00_0011, false, true);
        assert!(w.watches(0x7E_0010, true) && w.watches(0x80_0011, true) && w.watches(0x3F_0010, true));
        assert!(!w.watches(0x7E_0010, false), "writes only");
        assert!(!w.watches(0x40_0010, true), "bank $40 has no WRAM");
        assert_eq!(canonical(0x7F_0010), 0x7F_0010);
    }
}
