//! The console's memory spaces, which the debugger reads and writes, and which value searches
//! and watched values (ok-debug's) cover.

use oksfc_core::Snes;
use oksfc_core::arena::Region;
use oksfc_core::cart::CartTarget;
use oksfc_core::sa1::IRAM_SIZE;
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
    /// The cartridge's SRAM, or the SA-1's BW-RAM.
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
    /// The SA-1's 2 KiB of I-RAM, on a cartridge with one.
    Iram,
    /// The SA-1's 24-bit address space, on a cartridge with one: I-RAM at $0000-$07FF, the
    /// bitmap view of BW-RAM in banks $60-$6F. Reads have no effects (its registers read as
    /// the open bus); writes go to the memory there (ROM too), not to its registers.
    Sa1,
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
            MemSpace::Iram => snes.bus.sa1.as_ref().map_or(0, |_| IRAM_SIZE),
            MemSpace::Sa1 => snes.bus.sa1.as_ref().map_or(0, |_| 0x100_0000),
        }
    }
}

/// The byte of a memory of words.
fn word_byte(words: &[u16], addr: usize) -> u8 {
    (words[addr / 2] >> (8 * (addr & 1))) as u8
}

/// Word `w` with its byte of byte address `addr` made `value`.
fn with_byte(w: u16, addr: usize, value: u8) -> u16 {
    let shift = 8 * (addr & 1);
    (w & !(0xFF << shift)) | u16::from(value) << shift
}

fn set_word_byte(words: &mut [u16], addr: usize, value: u8) {
    words[addr / 2] = with_byte(words[addr / 2], addr, value);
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
        MemSpace::Iram => bus.sa1.as_ref().map_or(0, |s| s.iram[addr]),
        MemSpace::Sa1 => bus.sa1_space_peek(addr as u32 & 0xFF_FFFF).unwrap_or(0),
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
            let vram = &mut bus.ppu.vram;
            vram.set(addr / 2, with_byte(vram[addr / 2], addr, value));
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
        MemSpace::Iram => {
            if let Some(s) = bus.sa1.as_deref_mut() {
                s.iram[addr] = value;
            }
            false
        }
        MemSpace::Sa1 => bus.sa1_space_poke(addr as u32 & 0xFF_FFFF, value),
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

/// The addresses a search covers by default: WRAM in the cpu space, I-RAM and BW-RAM in the
/// SA-1's, the whole of another.
pub fn search_ranges(snes: &Snes, space: MemSpace) -> Vec<(u32, u32)> {
    match space {
        MemSpace::Cpu => vec![(0x7E_0000, 0x7F_FFFF)],
        // I-RAM and BW-RAM.
        MemSpace::Sa1 if snes.bus.sa1.is_some() => {
            let bwram = snes.bus.arena.region_len(Region::Sram).min(0x10_0000) as u32;
            let mut ranges = vec![(0, IRAM_SIZE as u32 - 1)];
            if bwram > 0 {
                ranges.push((0x40_0000, 0x40_0000 + bwram - 1));
            }
            ranges
        }
        s => match s.size(snes) {
            0 => Vec::new(),
            n => vec![(0, n as u32 - 1)],
        },
    }
}
