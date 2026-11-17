//! The console's memory spaces, which the debugger reads and writes, and which value searches
//! and watched values (ok-debug's) cover.

use okfc_core::Nes;
use okfc_core::arena::Region;
use serde::{Deserialize, Serialize};

/// Address spaces the debugger can read and write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemSpace {
    /// CPU address space ($0000-$FFFF). Reads never have side effects; writes to RAM/ROM
    /// patch memory directly, writes to I/O registers are real bus writes.
    #[default]
    Cpu,
    /// PPU address space ($0000-$3FFF) as the PPU bus sees it, through the mapper: $0000-$1FFF
    /// is the pattern memory as currently banked (writes to CHR-ROM are ignored), $2000-$3EFF
    /// the nametables as the board's mirroring places them, $3F00-$3FFF the palette, repeated
    /// every 32 bytes ($3F10, $3F14, $3F18 and $3F1C are the entries at $3F00, $3F04, $3F08
    /// and $3F0C).
    Ppu,
    /// Sprite memory (256 bytes, addressed 0-255).
    Oam,
    /// Palette RAM, 32 bytes addressed 0-31: address 0 is $3F00 of the ppu space, mapped as the
    /// PPU does, so 0x10, 0x14, 0x18 and 0x1C are the entries at 0x00, 0x04, 0x08 and 0x0C, for
    /// reads and writes alike.
    Palette,
    /// PRG-ROM image (offsets).
    PrgRom,
    /// CHR memory (offsets).
    Chr,
}

impl MemSpace {
    pub fn size(self, nes: &Nes) -> usize {
        match self {
            MemSpace::Cpu => 0x10000,
            MemSpace::Ppu => 0x4000,
            MemSpace::Oam => 256,
            MemSpace::Palette => 32,
            MemSpace::PrgRom => nes.bus.arena.region_len(Region::PrgRom),
            MemSpace::Chr => nes.bus.mapper.chr_len(),
        }
    }
}

/// Address in the PPU space of offset `offset` (0-31) of the palette space. Reads and writes of
/// the palette space both go to the PPU bus there, so they fold the mirrors $3F10, $3F14, $3F18
/// and $3F1C onto $3F00, $3F04, $3F08 and $3F0C as the PPU does.
fn palette_bus_addr(offset: usize) -> u16 {
    0x3F00 | (offset as u16 & 0x1F)
}

/// Side-effect-free read of one byte.
pub fn peek(nes: &Nes, space: MemSpace, addr: usize) -> u8 {
    match space {
        MemSpace::Cpu => nes.bus.peek(addr as u16),
        MemSpace::Ppu => nes.bus.ppu.peek_vram(&nes.bus.mapper, addr as u16),
        MemSpace::Oam => nes.bus.ppu.oam()[addr & 0xFF],
        MemSpace::Palette => nes.bus.ppu.peek_vram(&nes.bus.mapper, palette_bus_addr(addr)),
        MemSpace::PrgRom => nes.bus.arena.region_read(Region::PrgRom, addr),
        MemSpace::Chr => nes.bus.mapper.chr_peek(addr),
    }
}

/// Write one byte. Returns true if executable memory (ROM) changed.
pub fn poke(nes: &mut Nes, space: MemSpace, addr: usize, value: u8) -> bool {
    match space {
        MemSpace::Cpu => {
            let a = addr as u16;
            if (0x2000..0x4020).contains(&a) {
                nes.bus.write_access(a, value);
                false
            } else {
                let rom = nes.bus.arena.resolve(a).is_some_and(|(r, _)| r == Region::PrgRom);
                nes.bus.arena.poke(a, value);
                rom
            }
        }
        MemSpace::Ppu => {
            nes.bus.ppu.poke_vram(&mut nes.bus.mapper, addr as u16, value);
            false
        }
        MemSpace::Oam => {
            nes.bus.ppu.poke_oam(addr as u8, value);
            false
        }
        MemSpace::Palette => {
            nes.bus.ppu.poke_vram(&mut nes.bus.mapper, palette_bus_addr(addr), value);
            false
        }
        MemSpace::PrgRom => {
            nes.bus.arena.region_write(Region::PrgRom, addr, value);
            true
        }
        MemSpace::Chr => {
            nes.bus.mapper.chr_poke(addr, value);
            nes.bus.ppu.forget_status_forecast();
            false
        }
    }
}

/// One memory space of a console, as searches and watches read it.
#[derive(Debug, Clone, Copy)]
pub struct Space<'a>(pub &'a Nes, pub MemSpace);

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

/// The ranges a search covers by default: CPU RAM $0000-$07FF plus PRG-RAM in the CPU space,
/// the whole of another space.
pub fn search_ranges(nes: &Nes, space: MemSpace) -> Vec<(u32, u32)> {
    match space {
        MemSpace::Cpu => {
            let mut v = vec![(0x0000, 0x07FF)];
            if nes.bus.arena.region_len(Region::PrgRam) > 0 {
                v.push((0x6000, 0x7FFF));
            }
            v
        }
        s => vec![(0, s.size(nes) as u32 - 1)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use okfc_core::cart::Cartridge;

    /// An NROM console with 16 KiB of PRG-ROM and 8 KiB of CHR-ROM, all zeroes.
    fn nes() -> Nes {
        let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
        img.resize(16 + 0x4000 + 0x2000, 0);
        Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap()
    }

    /// The palette space maps $10, $14, $18 and $1C to $00, $04, $08 and $0C for reads and for
    /// writes, as the PPU does, so one address never shows a value the other does not.
    #[test]
    fn palette_space_mirrors_like_the_ppu() {
        let mut nes = nes();
        for (n, (mirror, entry)) in [(0x00, 0x10), (0x04, 0x14), (0x08, 0x18), (0x0C, 0x1C)].into_iter().enumerate() {
            let n = n as u8;
            // A write at the mirror shows at the entry, and the other way round.
            poke(&mut nes, MemSpace::Palette, entry, 0x11 + n);
            assert_eq!(peek(&nes, MemSpace::Palette, entry), 0x11 + n, "read ${entry:02X} after write");
            assert_eq!(
                peek(&nes, MemSpace::Palette, mirror),
                0x11 + n,
                "read ${mirror:02X} after write at ${entry:02X}"
            );
            poke(&mut nes, MemSpace::Palette, mirror, 0x21 + n);
            assert_eq!(
                peek(&nes, MemSpace::Palette, entry),
                0x21 + n,
                "read ${entry:02X} after write at ${mirror:02X}"
            );
            assert_eq!(peek(&nes, MemSpace::Palette, mirror), 0x21 + n, "read ${mirror:02X} after write");
            // The PPU bus sees the same byte at $3F10 and the like.
            assert_eq!(peek(&nes, MemSpace::Ppu, 0x3F00 + entry), 0x21 + n, "ppu space ${entry:02X}");
        }
        // The other entries do not alias: each one holds its own byte.
        for i in (0..32).filter(|i| i & 3 != 0) {
            poke(&mut nes, MemSpace::Palette, i, 0x20 + i as u8);
        }
        for i in (0..32).filter(|i| i & 3 != 0) {
            assert_eq!(peek(&nes, MemSpace::Palette, i), 0x20 + i as u8, "entry ${i:02X}");
        }
        // Every offset reads what the PPU space holds at $3F00 plus the offset.
        for i in 0..32 {
            assert_eq!(peek(&nes, MemSpace::Palette, i), peek(&nes, MemSpace::Ppu, 0x3F00 + i), "offset ${i:02X}");
        }
    }
}
