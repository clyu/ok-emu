//! The console's memory spaces, which the debugger reads and writes, and which value searches
//! and watched values (ok-debug's) cover.

use oksfc_core::Snes;
use oksfc_core::arena::Region;
use oksfc_core::cart::CartTarget;
use serde::{Deserialize, Serialize};

/// The memory spaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemSpace {
    /// The S-CPU's 24-bit address space. Reads have no effects (the registers read as the
    /// open bus); writes go to the memory there (ROM too), or to the register as the
    /// processor's would.
    #[default]
    Cpu,
    /// The 128 KiB of WRAM ($7E:0000-$7F:FFFF of the cpu space).
    Wram,
    /// The cartridge's SRAM.
    Sram,
    /// The cartridge's ROM, by offset in the image.
    Rom,
    /// The PPU's 64 KiB of VRAM, by byte: word n is bytes 2n (low) and 2n + 1.
    Vram,
    /// The 256 colours, 512 bytes: colour n is bytes 2n and 2n + 1 (BGR555).
    Cgram,
    /// The sprite table, 544 bytes.
    Oam,
    /// The S-SMP's 64 KiB of RAM (without the IPL ROM over its last 64 bytes).
    Aram,
    /// The S-DSP's 128 registers.
    Dsp,
}

impl MemSpace {
    pub fn size(self, snes: &Snes) -> usize {
        match self {
            MemSpace::Cpu => 0x100_0000,
            MemSpace::Wram => snes.bus.arena.region_len(Region::Wram),
            MemSpace::Sram => snes.bus.arena.region_len(Region::Sram),
            MemSpace::Rom => snes.bus.arena.region_len(Region::Rom),
            MemSpace::Vram => 0x1_0000,
            MemSpace::Cgram => 512,
            MemSpace::Oam => 544,
            MemSpace::Aram => 0x1_0000,
            MemSpace::Dsp => 128,
        }
    }
}

/// The byte of a memory of words.
fn word_byte(words: &[u16], addr: usize) -> u8 {
    (words[addr / 2] >> (8 * (addr & 1))) as u8
}

fn set_word_byte(words: &mut [u16], addr: usize, value: u8) {
    let shift = 8 * (addr & 1);
    let w = &mut words[addr / 2];
    *w = (*w & !(0xFF << shift)) | u16::from(value) << shift;
}

/// Read a byte without effects.
pub fn peek(snes: &Snes, space: MemSpace, addr: usize) -> u8 {
    let (bus, ppu) = (&snes.bus, &snes.bus.ppu);
    match space {
        MemSpace::Cpu => bus.peek(addr as u32 & 0xFF_FFFF),
        MemSpace::Wram => bus.arena.region(Region::Wram)[addr],
        MemSpace::Sram => bus.arena.region(Region::Sram)[addr],
        MemSpace::Rom => bus.arena.region(Region::Rom)[addr],
        MemSpace::Vram => word_byte(&ppu.vram[..], addr),
        MemSpace::Cgram => word_byte(&ppu.cgram[..], addr),
        MemSpace::Oam => ppu.oam[addr],
        MemSpace::Aram => bus.apu.mem.ram[addr],
        MemSpace::Dsp => bus.apu.mem.dsp.regs[addr],
    }
}

/// Write a byte; whether ROM changed (code compiled from it is stale).
pub fn poke(snes: &mut Snes, space: MemSpace, addr: usize, value: u8) -> bool {
    let bus = &mut snes.bus;
    match space {
        MemSpace::Cpu => {
            let a = addr as u32 & 0xFF_FFFF;
            if let Some(CartTarget::Rom(o)) = bus.board.target(a) {
                bus.arena.region_mut(Region::Rom)[o] = value;
                return true;
            }
            match bus.arena.resolve(a) {
                Some((region, o)) => bus.arena.region_mut(region)[o] = value,
                None => bus.write_access(a, value),
            }
            false
        }
        MemSpace::Wram => {
            bus.arena.region_mut(Region::Wram)[addr] = value;
            false
        }
        MemSpace::Sram => {
            bus.arena.region_mut(Region::Sram)[addr] = value;
            false
        }
        MemSpace::Rom => {
            bus.arena.region_mut(Region::Rom)[addr] = value;
            true
        }
        MemSpace::Vram => {
            set_word_byte(&mut bus.ppu.vram[..], addr, value);
            false
        }
        MemSpace::Cgram => {
            // Colours have 15 bits.
            let value = if addr & 1 == 1 { value & 0x7F } else { value };
            set_word_byte(&mut bus.ppu.cgram[..], addr, value);
            false
        }
        MemSpace::Oam => {
            bus.ppu.oam[addr] = value;
            false
        }
        MemSpace::Aram => {
            bus.apu.mem.ram[addr] = value;
            false
        }
        MemSpace::Dsp => {
            bus.apu.mem.dsp.regs[addr] = value;
            false
        }
    }
}

/// One memory space of a console, as searches and watches read it.
#[derive(Debug, Clone, Copy)]
pub struct Space<'a>(pub &'a Snes, pub MemSpace);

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

/// The addresses a search covers by default: WRAM in the cpu space, the whole of another.
pub fn search_ranges(snes: &Snes, space: MemSpace) -> Vec<(u32, u32)> {
    match space {
        MemSpace::Cpu => vec![(0x7E_0000, 0x7F_FFFF)],
        s => match s.size(snes) {
            0 => Vec::new(),
            n => vec![(0, n as u32 - 1)],
        },
    }
}
