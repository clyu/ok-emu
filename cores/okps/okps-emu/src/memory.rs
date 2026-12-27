//! The console's memory spaces, which the debugger reads and writes, and which value searches
//! and watched values (ok-debug's) cover.

use okps_core::arena::{RAM_SIZE, SCRATCHPAD_SIZE};
use okps_core::bus::ROM_SIZE;
use okps_core::cpu::exec::{Bus as _, Size};
use okps_core::system::PlayStation;
use okps_core::{gpu, memcard, spu};
use serde::{Deserialize, Serialize};

/// The memory spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemSpace {
    /// The processor's 32-bit address space. Reads have no effects (0 where nothing answers); writes
    /// go to the memory there (the BIOS's too), or to the register as the processor's would, four
    /// bytes at a multiple of four as a word, two at an even address as a halfword.
    #[default]
    Cpu,
    /// The 2 MiB of RAM ($80000000-$801FFFFF of the cpu space).
    Ram,
    /// The scratchpad's 1 KiB ($1F800000-$1F8003FF of the cpu space).
    Scratchpad,
    /// The GPU's 1 MiB of VRAM: 512 lines of 1024 dots, a halfword each.
    Vram,
    /// The SPU's 512 KiB of RAM.
    SpuRam,
    /// The BIOS's 512 KiB of ROM.
    Bios,
    /// The memory card in slot 1, and the one in slot 2.
    Card1,
    Card2,
}

impl MemSpace {
    pub fn size(self, console: &PlayStation) -> usize {
        let card = |n: usize| if console.bus.controllers.cards[n].is_some() { memcard::SIZE } else { 0 };
        match self {
            MemSpace::Cpu => 1 << 32,
            MemSpace::Ram => RAM_SIZE,
            MemSpace::Scratchpad => SCRATCHPAD_SIZE,
            MemSpace::Vram => 2 * gpu::WIDTH * gpu::HEIGHT,
            MemSpace::SpuRam => 2 * spu::RAM_SIZE,
            MemSpace::Bios => ROM_SIZE,
            MemSpace::Card1 => card(0),
            MemSpace::Card2 => card(1),
        }
    }
}

/// The byte `addr` of halfwords.
fn byte(halfwords: &[u16], addr: usize) -> u8 {
    halfwords[addr / 2].to_le_bytes()[addr & 1]
}

fn set_byte(halfwords: &mut [u16], addr: usize, v: u8) {
    let mut bytes = halfwords[addr / 2].to_le_bytes();
    bytes[addr & 1] = v;
    halfwords[addr / 2] = u16::from_le_bytes(bytes);
}

/// Reads a byte without effects; of the SPU's RAM as the SPU left it when it last ran.
pub fn peek(console: &PlayStation, space: MemSpace, addr: usize) -> u8 {
    let bus = &console.bus;
    let card = |n: usize| bus.controllers.cards[n].as_ref().map_or(0, |card| card.data[addr]);
    match space {
        MemSpace::Cpu => bus.peek(addr as u32).unwrap_or(0),
        MemSpace::Ram => bus.arena.ram()[addr],
        MemSpace::Scratchpad => bus.arena.scratchpad()[addr],
        MemSpace::Vram => byte(&bus.gpu.vram[..], addr),
        MemSpace::SpuRam => byte(&bus.spu.ram()[..], addr),
        MemSpace::Bios => bus.rom()[addr],
        MemSpace::Card1 => card(0),
        MemSpace::Card2 => card(1),
    }
}

/// Writes bytes from `addr` on, all of them in the space.
pub fn poke(console: &mut PlayStation, space: MemSpace, addr: usize, data: &[u8]) {
    match space {
        MemSpace::Cpu => return poke_cpu(console, addr as u32, data),
        // By way of the bus, which notes changes of compiled code.
        MemSpace::Ram => return poke_cpu(console, 0x8000_0000 + addr as u32, data),
        MemSpace::Scratchpad => return poke_cpu(console, 0x1F80_0000 + addr as u32, data),
        MemSpace::Bios => return poke_cpu(console, 0x9FC0_0000 + addr as u32, data),
        _ => {}
    }
    let bus = &mut console.bus;
    for (i, &v) in data.iter().enumerate() {
        let at = addr + i;
        match space {
            MemSpace::Vram => set_byte(&mut bus.gpu.vram[..], at, v),
            MemSpace::SpuRam => set_byte(&mut bus.spu.ram_mut()[..], at, v),
            _ => {
                if let Some(card) = &mut bus.controllers.cards[usize::from(space == MemSpace::Card2)] {
                    card.data[at] = v;
                }
            }
        }
    }
}

fn poke_cpu(console: &mut PlayStation, addr: u32, data: &[u8]) {
    let bus = &mut console.bus;
    // An access takes the processor time, which this is not to take.
    let clock = bus.clock;
    let mut rest = data;
    let mut at = addr;
    while let [first, ..] = *rest {
        let mut n = 1;
        if !bus.poke(at, first) {
            let size = match rest.len() {
                4.. if at.is_multiple_of(4) => Size::Word,
                2.. if at.is_multiple_of(2) => Size::Half,
                _ => Size::Byte,
            };
            n = size as usize;
            let mut word = [0; 4];
            word[..n].copy_from_slice(&rest[..n]);
            // Where nothing answers, nothing changes.
            _ = bus.write(at, size, u32::from_le_bytes(word));
        }
        rest = &rest[n..];
        at = at.wrapping_add(n as u32);
    }
    bus.clock = clock;
}

/// One memory space of a console, as searches and watches read it.
#[derive(Debug, Clone, Copy)]
pub struct Space<'a>(pub &'a PlayStation, pub MemSpace);

impl ok_debug::Memory for Space<'_> {
    fn size(&self) -> usize {
        self.1.size(self.0)
    }

    fn peek(&self, addr: usize) -> u8 {
        peek(self.0, self.1, addr)
    }
}

/// A value search in the console's memory.
pub type MemSearch = ok_debug::MemSearch<MemSpace>;

/// A watched value in the console's memory.
pub type Watch = ok_debug::Watch<MemSpace>;

/// The addresses a search covers by default: RAM and the scratchpad in the cpu space, the whole of
/// another.
pub fn search_ranges(console: &PlayStation, space: MemSpace) -> Vec<(u32, u32)> {
    match (space, space.size(console)) {
        (MemSpace::Cpu, _) => vec![(0x8000_0000, 0x801F_FFFF), (0x1F80_0000, 0x1F80_03FF)],
        (_, 0) => Vec::new(),
        (_, n) => vec![(0, n as u32 - 1)],
    }
}
