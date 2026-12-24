//! The 68000's address space in host memory: work RAM and ROM in [`ok_vmem::arena`]'s fastmem
//! arena, whose documentation says how accesses go. The memories hold the bytes in the order of
//! their addresses, words with the high byte first.
//!
//! ROM is read-only, and appears again after its end up to the next power of two. Work RAM is
//! read-write and fills the space from $E00000 on, 64 KiB at a time. The registers, the Z80's
//! side, open bus and a cartridge's SRAM, of which most have a byte in every other address, go
//! the slow way.
//!
//! Pages change where a cartridge switches banks of ROM, for a debugger watchpoint (the page
//! goes the slow way) and for a cheat that patches ROM (the page maps a patched copy).

use std::io;

pub use ok_vmem::arena::{ATTR_READ, ATTR_WRITE, PAGE_SHIFT, PAGE_SIZE, PAGES};

/// Work RAM: 64 KiB.
pub const RAM_SIZE: usize = 0x1_0000;
/// The first address of work RAM, which repeats from here to the end of the space.
pub const RAM_START: u32 = 0xE0_0000;
/// Copies of ROM pages that cheats patch, at most.
pub const PATCH_PAGES: usize = 64;

/// The memories in the arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    Ram,
    Rom,
    /// Copies of ROM pages with a cheat's bytes in them.
    Patch,
}

impl ok_vmem::arena::Region for Region {
    #[inline(always)]
    fn index(self) -> usize {
        self as usize
    }
}

/// The 68000's fastmem arena.
pub type Arena = ok_vmem::arena::Arena<Region, 3>;

/// An arena for `rom_size` bytes of ROM, with work RAM mapped and nothing else.
pub fn new(rom_size: usize) -> io::Result<Arena> {
    let mut arena = Arena::wide("okmd-fastmem", [RAM_SIZE, rom_size, PATCH_PAGES * PAGE_SIZE])?;
    let bank = RAM_SIZE / PAGE_SIZE;
    for first in (RAM_START as usize / PAGE_SIZE..PAGES).step_by(bank) {
        arena.map_run(first, bank, Some((Region::Ram, 0)), true)?;
    }
    Ok(arena)
}
