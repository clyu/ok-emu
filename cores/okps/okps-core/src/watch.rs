//! Accesses that a debugger watches: the bus notes those of the processor to the addresses given,
//! and the debugger takes them after each instruction.
//!
//! RAM and the scratchpad are the same bytes in each segment of the address space, and RAM repeats
//! up to 8 MiB: [`canonical`] gives one address for each byte, and a watch of any sees the accesses
//! through all.

use serde::Serialize;

use crate::arena::RAM_SIZE;

/// The physical address of `addr`, of RAM's repetitions the first.
pub fn canonical(addr: u32) -> u32 {
    if addr >= 0xC000_0000 {
        return addr;
    }
    let addr = addr & 0x1FFF_FFFF;
    if addr < 0x80_0000 { addr & (RAM_SIZE as u32 - 1) } else { addr }
}

/// An access that a watch saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WatchHit {
    /// The address that the program used.
    pub addr: u32,
    pub value: u32,
    /// 1, 2 or 4.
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
    /// Watch `[first, last]` for reads and/or writes.
    pub fn add(&mut self, first: u32, last: u32, read: bool, write: bool) {
        self.ranges.push((canonical(first), canonical(last), read, write));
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
        w.add(0x8000_1002, 0x8000_1002, false, true);
        assert!(w.watches(0x1000, 4, true) && w.watches(0xA020_1002, 1, true));
        assert!(!w.watches(0x1000, 2, true) && !w.watches(0x1002, 1, false));
        assert!(!w.watches(0x1F80_1002, 1, true));
    }
}
