//! The console's memory spaces, which the debugger reads and writes, and which value searches
//! and watched values (ok-debug's) cover.

use okmd_core::arena::{RAM_SIZE, Region};
use okmd_core::m68k::Bus as _;
use okmd_core::system::MegaDrive;
use okmd_core::vdp::{Memory as VdpMemory, VRAM_SIZE};
use serde::{Deserialize, Serialize};

/// The memory spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemSpace {
    /// The 68000's 24-bit address space. Reads have no effects (0 where nothing answers, as at the
    /// VDP's ports); writes go to the memory there (ROM too), or to the register as the
    /// processor's would, two bytes at an even address as a word.
    #[default]
    Cpu,
    /// The 64 KiB of work RAM ($FF0000-$FFFFFF of the cpu space).
    Ram,
    /// The cartridge's SRAM, from its first address to its last: one on half of the bus has $FF in
    /// every other byte.
    Sram,
    /// The cartridge's ROM, by offset in the image.
    Rom,
    /// The VDP's 64 KiB of VRAM.
    Vram,
    /// The 64 colours, a word each: 0000 bbb0 ggg0 rrr0.
    Cram,
    /// The vertical scroll, 40 words: planes A and B in turn.
    Vsram,
    /// The Z80's 8 KiB of RAM ($A00000-$A01FFF of the cpu space). The Z80 may be up to a line
    /// behind the 68000 where execution stopped within a frame.
    Z80Ram,
}

impl MemSpace {
    pub fn size(self, console: &MegaDrive) -> usize {
        match self {
            MemSpace::Cpu => 0x100_0000,
            MemSpace::Ram => RAM_SIZE,
            MemSpace::Sram => console.bus.board.sram_bytes.len(),
            MemSpace::Rom => console.bus.arena.region_len(Region::Rom),
            MemSpace::Vram => VRAM_SIZE,
            MemSpace::Cram => 128,
            MemSpace::Vsram => 80,
            MemSpace::Z80Ram => console.bus.sub.ram().len(),
        }
    }
}

/// Read a byte without effects.
pub fn peek(console: &MegaDrive, space: MemSpace, addr: usize) -> u8 {
    let bus = &console.bus;
    match space {
        MemSpace::Cpu => bus.peek(addr as u32).unwrap_or(0),
        MemSpace::Ram => bus.arena.region(Region::Ram)[addr],
        MemSpace::Sram => bus.board.sram_bytes[addr],
        MemSpace::Rom => bus.arena.region(Region::Rom)[addr],
        MemSpace::Vram => bus.vdp.peek(VdpMemory::Vram, addr),
        MemSpace::Cram => bus.vdp.peek(VdpMemory::Cram, addr),
        MemSpace::Vsram => bus.vdp.peek(VdpMemory::Vsram, addr),
        MemSpace::Z80Ram => bus.sub.ram()[addr],
    }
}

/// Write bytes from `addr` on; whether ROM changed (its patched pages and code compiled from it
/// are stale).
pub fn poke(console: &mut MegaDrive, space: MemSpace, addr: usize, data: &[u8]) -> bool {
    let bus = &mut console.bus;
    match space {
        MemSpace::Cpu => return poke_cpu(console, addr as u32, data),
        MemSpace::Ram => bus.arena.region_mut(Region::Ram)[addr..addr + data.len()].copy_from_slice(data),
        MemSpace::Sram => bus.board.sram_bytes[addr..addr + data.len()].copy_from_slice(data),
        MemSpace::Rom => {
            bus.arena.region_mut(Region::Rom)[addr..addr + data.len()].copy_from_slice(data);
            return true;
        }
        MemSpace::Z80Ram => bus.sub.ram_mut()[addr..addr + data.len()].copy_from_slice(data),
        MemSpace::Vram | MemSpace::Cram | MemSpace::Vsram => {
            let memory = match space {
                MemSpace::Vram => VdpMemory::Vram,
                MemSpace::Cram => VdpMemory::Cram,
                _ => VdpMemory::Vsram,
            };
            for (i, &v) in data.iter().enumerate() {
                bus.vdp.poke(memory, addr + i, v);
            }
        }
    }
    false
}

fn poke_cpu(console: &mut MegaDrive, addr: u32, data: &[u8]) -> bool {
    let bus = &mut console.bus;
    let mut rom_changed = false;
    let mut i = 0;
    while i < data.len() {
        let at = addr + i as u32;
        if let Some(offset) = bus.rom_offset(at) {
            if let Some(byte) = bus.arena.region_mut(Region::Rom).get_mut(offset) {
                *byte = data[i];
                rom_changed = true;
            }
        } else if !bus.poke(at, data[i]) {
            if at & 1 == 0 && i + 1 < data.len() {
                bus.write16(at, u16::from_be_bytes([data[i], data[i + 1]]));
                i += 1;
            } else {
                bus.write8(at, data[i]);
            }
        }
        i += 1;
    }
    rom_changed
}

/// One memory space of a console, as searches and watches read it.
#[derive(Debug, Clone, Copy)]
pub struct Space<'a>(pub &'a MegaDrive, pub MemSpace);

impl ok_debug::Memory for Space<'_> {
    fn size(&self) -> usize {
        self.1.size(self.0)
    }

    fn peek(&self, addr: usize) -> u8 {
        peek(self.0, self.1, addr)
    }

    fn big_endian(&self) -> bool {
        self.1 != MemSpace::Z80Ram
    }
}

/// A value search in the console's memory.
pub type MemSearch = ok_debug::MemSearch<MemSpace>;

/// A watched value in the console's memory.
pub type Watch = ok_debug::Watch<MemSpace>;

/// The addresses a search covers by default: work RAM in the cpu space, the whole of another.
pub fn search_ranges(console: &MegaDrive, space: MemSpace) -> Vec<(u32, u32)> {
    match (space, space.size(console)) {
        (MemSpace::Cpu, _) => vec![(0xFF_0000, 0xFF_FFFF)],
        (_, 0) => Vec::new(),
        (_, n) => vec![(0, n as u32 - 1)],
    }
}
