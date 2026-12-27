//! Main RAM and the scratchpad in host memory.
//!
//! The 2 MiB of RAM are one shared memory object, which is mapped at its addresses in a reserved
//! range of 4 GiB: at the start of KUSEG, KSEG0 and KSEG1. Compiled code reaches RAM with a plain
//! load or store at `base + address` there; an access to anything else (the scratchpad, whose
//! accesses take another time, ROM, registers, RAM's repetitions up to 8 MiB) faults, and goes the
//! slow way. So does one whose register and displacement add up to less than 0 or more than 4 GiB,
//! which the processor's addresses wrap around at: there is a guard ([`GUARD`]) on either side.
//!
//! RAM that code was fetched from is watched, 64 bytes at a time ([`Arena::mark_code`]): its pages
//! are read-only for compiled code, so that writes to them fault too, and every other writer asks
//! [`Arena::is_code`]. What a write changes there may be in the instruction cache or in compiled
//! blocks, which the bus sees to.

use std::io;
use std::ops::Range;

use ok_vmem::{Mapping, Prot, Reservation, SharedMemory};

/// Main RAM: 2 MiB.
pub const RAM_SIZE: usize = 0x20_0000;
/// The scratchpad: 1 KiB.
pub const SCRATCHPAD_SIZE: usize = 0x400;
/// The addresses at which RAM starts in the address space.
pub const RAM_VIEWS: [usize; 3] = [0, 0x8000_0000, 0xA000_0000];

pub const PAGE_SHIFT: u32 = 12;
pub const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
/// What is reserved before and after the 4 GiB, which no displacement reaches past.
pub const GUARD: usize = 0x1_0000;
/// Pages of RAM.
pub const PAGES: usize = RAM_SIZE / PAGE_SIZE;
/// Log2 of the bytes that a bit of [`Arena::code_ptr`]'s words stands for.
pub const GRANULE_SHIFT: u32 = 6;

/// The memories, and RAM's views in the address space.
#[derive(Debug)]
pub struct Arena {
    _mem: SharedMemory,
    /// RAM, always writable, for everything but compiled code.
    ram: Mapping,
    space: Reservation,
    scratchpad: Box<[u8; SCRATCHPAD_SIZE]>,
    /// For each page of RAM, a bit for every 64 bytes that code was fetched from.
    code: Box<[u64; PAGES]>,
    /// The pages that are read-only in the views.
    protected: Box<[bool; PAGES]>,
}

impl Arena {
    pub fn new() -> io::Result<Self> {
        let mem = SharedMemory::new("okps-ram", RAM_SIZE)?;
        let ram = mem.map(0, RAM_SIZE, Prot::ReadWrite)?;
        let space = Reservation::new((1 << 32) + 2 * GUARD)?;
        for view in RAM_VIEWS {
            space.map_shared(GUARD + view, &mem, 0, RAM_SIZE, Prot::ReadWrite)?;
        }
        Ok(Self {
            _mem: mem,
            ram,
            space,
            scratchpad: Box::new([0; SCRATCHPAD_SIZE]),
            code: Box::new([0; PAGES]),
            protected: Box::new([false; PAGES]),
        })
    }

    /// The host address of guest address 0.
    pub fn base(&self) -> *mut u8 {
        // SAFETY: the reservation starts with the guard.
        unsafe { self.space.as_ptr().add(GUARD) }
    }

    /// The host address of RAM where it is always writable.
    pub fn ram_ptr(&self) -> *mut u8 {
        self.ram.as_ptr()
    }

    pub fn scratchpad_ptr(&mut self) -> *mut u8 {
        self.scratchpad.as_mut_ptr()
    }

    /// The words of [`Arena::is_code`], one for each page.
    pub fn code_ptr(&self) -> *const u64 {
        self.code.as_ptr()
    }

    #[inline(always)]
    pub fn ram(&self) -> &[u8; RAM_SIZE] {
        // SAFETY: the mapping has this size and stays for as long as `self`; the guest's views are
        // only written by compiled code, which has the console to itself while it runs.
        unsafe { &*self.ram.as_ptr().cast() }
    }

    /// RAM to write. Writes to code need [`Arena::is_code`] asked before.
    #[inline(always)]
    pub fn ram_mut(&mut self) -> &mut [u8; RAM_SIZE] {
        // SAFETY: as in `ram`, and `&mut self` keeps other references out.
        unsafe { &mut *self.ram.as_ptr().cast() }
    }

    #[inline(always)]
    pub fn scratchpad(&self) -> &[u8; SCRATCHPAD_SIZE] {
        &self.scratchpad
    }

    #[inline(always)]
    pub fn scratchpad_mut(&mut self) -> &mut [u8; SCRATCHPAD_SIZE] {
        &mut self.scratchpad
    }

    /// Whether code was fetched from the 64 bytes at `offset` of RAM since they were last written.
    #[inline(always)]
    pub fn is_code(&self, offset: usize) -> bool {
        self.code[offset >> PAGE_SHIFT] >> (offset >> GRANULE_SHIFT & 63) & 1 != 0
    }

    /// [`Arena::is_code`] of any of the bytes at `offsets`, which are some.
    #[inline]
    pub fn has_code(&self, offsets: Range<usize>) -> bool {
        let (first, last) = (offsets.start >> GRANULE_SHIFT, (offsets.end - 1) >> GRANULE_SHIFT);
        let (from, to) = (u64::MAX << (first & 63), u64::MAX >> (63 - (last & 63)));
        let (first, last) = (first / 64, last / 64);
        if first == last {
            return self.code[first] & from & to != 0;
        }
        self.code[first] & from != 0 || self.code[last] & to != 0 || self.code[first + 1..last].iter().any(|&v| v != 0)
    }

    /// Code is fetched from the 64 bytes at `offset` of RAM.
    #[inline(always)]
    pub fn mark_code(&mut self, offset: usize) {
        let (page, bit) = (offset >> PAGE_SHIFT, 1 << (offset >> GRANULE_SHIFT & 63));
        if self.code[page] & bit == 0 {
            self.code[page] |= bit;
            if !self.protected[page] {
                self.protect(page);
            }
        }
    }

    #[cold]
    fn protect(&mut self, page: usize) {
        for view in RAM_VIEWS {
            let at = GUARD + view + page * PAGE_SIZE;
            self.space.protect(at, PAGE_SIZE, Prot::Read).expect("a view of RAM can be protected");
        }
        self.protected[page] = true;
    }

    /// What was made of the code in the 64 bytes at `offset` of RAM is gone.
    pub fn forget_code(&mut self, offset: usize) {
        self.code[offset >> PAGE_SHIFT] &= !(1 << (offset >> GRANULE_SHIFT & 63));
    }

    /// What was made of any code is gone: all of RAM is writable again.
    pub fn forget_all_code(&mut self) {
        self.code.fill(0);
        for page in 0..PAGES {
            if std::mem::take(&mut self.protected[page]) {
                for view in RAM_VIEWS {
                    let at = GUARD + view + page * PAGE_SIZE;
                    self.space.protect(at, PAGE_SIZE, Prot::ReadWrite).expect("a view of RAM can be protected");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn code_is_found_among_bytes() {
        let mut rng = Rng(1);
        let mut arena = Arena::new().unwrap();
        let mut found = 0;
        for _ in 0..4000 {
            // Among some pages, the last ones too.
            let mut offset = || (RAM_SIZE - 0x4000) + rng.next() as usize % 0x4000;
            let (marked, forgotten, a, b) = (offset(), offset(), offset(), offset());
            arena.mark_code(marked);
            arena.forget_code(forgotten);
            let near = a + 1 + b % 200;
            for end in [a.max(b) + 1, near.min(RAM_SIZE)] {
                let start = a.min(end - 1);
                let expected = (start..end).any(|at| arena.is_code(at));
                assert_eq!(arena.has_code(start..end), expected, "{start:X}..{end:X}");
                found += u32::from(expected);
            }
            if marked % 64 == 0 {
                arena.forget_all_code();
            }
        }
        assert!((1000..7000).contains(&found), "{found}");
    }

    #[test]
    fn views_show_ram() {
        let mut arena = Arena::new().unwrap();
        arena.ram_mut()[0x12_3456] = 0xAB;
        for view in RAM_VIEWS {
            // SAFETY: the views are mapped and readable.
            assert_eq!(unsafe { arena.base().add(view + 0x12_3456).read() }, 0xAB);
        }
    }

    #[test]
    fn code_is_marked_by_64_bytes() {
        let mut arena = Arena::new().unwrap();
        arena.mark_code(0x1048);
        assert!(arena.is_code(0x1040) && arena.is_code(0x107F));
        assert!(!arena.is_code(0x103F) && !arena.is_code(0x1080));
        arena.forget_code(0x1040);
        assert!(!arena.is_code(0x1048));
        arena.mark_code(0x1048);
        arena.forget_all_code();
        assert!(!arena.is_code(0x1048));
        // SAFETY: the page is writable again in every view.
        unsafe { arena.base().add(0x8000_1048).write(7) };
        assert_eq!(arena.ram()[0x1048], 7);
    }
}
