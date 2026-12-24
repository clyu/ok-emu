//! The S-CPU's address space in host memory: WRAM, ROM and SRAM in [`ok_vmem::arena`]'s fastmem
//! arena, whose documentation says how accesses go.
//!
//! ROM is read-only, WRAM and SRAM read-write. Pages of the S-CPU's and the PPU's registers, of
//! open bus, and of SRAM too small to fill a page go the slow way.
//!
//! The layout is built once, and pages change where the cartridge maps banks of ROM otherwise
//! (the SA-1's Super MMC, the SPC7110's and the S-DD1's banks), for a debugger watchpoint or a
//! frozen value (the page goes the slow way) and for a cheat that patches ROM (the page maps a
//! patched copy).

use std::io;

pub use ok_vmem::arena::{ATTR_READ, ATTR_WRITE, PAGE_SHIFT, PAGE_SIZE, PAGES};

/// Pages of a bank.
pub const BANK_PAGES: usize = PAGES >> 8;

/// WRAM: 128 KiB.
pub const WRAM_SIZE: usize = 0x2_0000;
/// What every byte of WRAM holds at power-on; the reset button leaves WRAM as it is. WRAM is
/// DRAM, and nothing sets what it holds at power-on: it differs from one console to another
/// and from one power-on to the next. A fixed value keeps runs reproducible (input movies,
/// `--hash`, `lockstep`). Games that keep values in WRAM across a reset check them and fall
/// back to defaults when they are out of range, as garbage almost always is. Zeros are often
/// in range: Super Mario Kart's title menu then starts on 2P GAME rather than 1P GAME (it
/// keeps the choice in the word at $2E, $0000 for 2P GAME, and puts 1P GAME's $0002 there
/// only when the word is above $0005). 0x55 in every byte seldom is.
pub const WRAM_POWER_ON: u8 = 0x55;
/// Copies of ROM pages that cheats patch, at most.
pub const PATCH_PAGES: usize = 64;

/// The memories in the arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    Wram,
    Rom,
    Sram,
    /// Copies of ROM pages with a cheat's bytes in them.
    Patch,
}

impl ok_vmem::arena::Region for Region {
    #[inline(always)]
    fn index(self) -> usize {
        self as usize
    }
}

/// The S-CPU's fastmem arena.
pub type Arena = ok_vmem::arena::Arena<Region, 4>;

/// An arena for `rom_size` bytes of ROM and `sram_size` of SRAM, all of it unmapped.
pub fn new(rom_size: usize, sram_size: usize) -> io::Result<Arena> {
    Arena::new("oksfc-fastmem", [WRAM_SIZE, rom_size, sram_size, PATCH_PAGES * PAGE_SIZE])
}
