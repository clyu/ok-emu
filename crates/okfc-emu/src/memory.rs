//! Memory spaces, Cheat-Engine-style value search, and the watch list.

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
    /// Palette RAM, 32 bytes addressed 0-31: address 0 is $3F00 of the ppu space. Each address
    /// reads its own stored byte, so 0x10, 0x14, 0x18 and 0x1C do not show the mirrors that the
    /// ppu space does (writes to them go to 0x00, 0x04, 0x08 and 0x0C).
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

/// Side-effect-free read of one byte.
pub fn peek(nes: &Nes, space: MemSpace, addr: usize) -> u8 {
    match space {
        MemSpace::Cpu => nes.bus.peek(addr as u16),
        MemSpace::Ppu => nes.bus.ppu.peek_vram(&nes.bus.mapper, addr as u16),
        MemSpace::Oam => nes.bus.ppu.oam()[addr & 0xFF],
        MemSpace::Palette => nes.bus.ppu.palette_ram()[addr & 0x1F],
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
            nes.bus.ppu.poke_vram(&mut nes.bus.mapper, 0x3F00 | (addr as u16 & 0x1F), value);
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

/// How a searched/watched value is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    #[default]
    U8,
    I8,
    /// Little-endian 16-bit.
    U16,
    I16,
    /// Two decimal digits in one byte ($42 = 42).
    Bcd,
}

impl ValueType {
    pub fn width(self) -> usize {
        match self {
            ValueType::U16 | ValueType::I16 => 2,
            _ => 1,
        }
    }

    pub fn read(self, nes: &Nes, space: MemSpace, addr: usize) -> i64 {
        let b0 = peek(nes, space, addr);
        match self {
            ValueType::U8 => i64::from(b0),
            ValueType::I8 => i64::from(b0 as i8),
            ValueType::U16 | ValueType::I16 => {
                let w = u16::from_le_bytes([b0, peek(nes, space, (addr + 1) % space.size(nes).max(1))]);
                if self == ValueType::I16 { i64::from(w as i16) } else { i64::from(w) }
            }
            ValueType::Bcd => i64::from((b0 >> 4) * 10 + (b0 & 0x0F)),
        }
    }

    pub fn encode(self, value: i64) -> Vec<u8> {
        match self {
            ValueType::U8 | ValueType::I8 => vec![value as u8],
            ValueType::U16 | ValueType::I16 => (value as u16).to_le_bytes().to_vec(),
            ValueType::Bcd => {
                let v = value.clamp(0, 99) as u8;
                vec![((v / 10) << 4) | (v % 10)]
            }
        }
    }
}

/// Search filters, comparing each candidate's current value with a constant or with its
/// value at the previous step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum Filter {
    Eq(i64),
    Ne(i64),
    Lt(i64),
    Gt(i64),
    Changed,
    Unchanged,
    Increased,
    Decreased,
    IncreasedBy(i64),
    DecreasedBy(i64),
}

impl Filter {
    fn keep(self, now: i64, before: i64) -> bool {
        match self {
            Filter::Eq(v) => now == v,
            Filter::Ne(v) => now != v,
            Filter::Lt(v) => now < v,
            Filter::Gt(v) => now > v,
            Filter::Changed => now != before,
            Filter::Unchanged => now == before,
            Filter::Increased => now > before,
            Filter::Decreased => now < before,
            Filter::IncreasedBy(d) => now - before == d,
            Filter::DecreasedBy(d) => before - now == d,
        }
    }
}

/// One search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub addr: u32,
    pub value: i64,
    pub previous: i64,
}

/// An in-progress value search over a range of an address space.
#[derive(Debug, Clone, Serialize)]
pub struct MemSearch {
    pub space: MemSpace,
    pub ty: ValueType,
    #[serde(skip)]
    candidates: Vec<(u32, i64)>,
}

impl MemSearch {
    /// Start a search over `[start, end]` (default: CPU RAM $0000-$07FF plus PRG-RAM).
    pub fn start(nes: &Nes, space: MemSpace, ty: ValueType, range: Option<(u32, u32)>) -> Self {
        let ranges: Vec<(u32, u32)> = match (range, space) {
            (Some(r), _) => vec![r],
            (None, MemSpace::Cpu) => {
                let mut v = vec![(0x0000, 0x07FF)];
                if nes.bus.arena.region_len(Region::PrgRam) > 0 {
                    v.push((0x6000, 0x7FFF));
                }
                v
            }
            (None, s) => vec![(0, s.size(nes) as u32 - 1)],
        };
        let candidates = ranges
            .into_iter()
            .flat_map(|(a, b)| a..=b.saturating_sub(ty.width() as u32 - 1))
            .map(|a| (a, ty.read(nes, space, a as usize)))
            .collect();
        Self { space, ty, candidates }
    }

    /// Keep the candidates matching `filter`; their current values become the new baseline.
    pub fn filter(&mut self, nes: &Nes, filter: Filter) {
        let (space, ty) = (self.space, self.ty);
        self.candidates.retain_mut(|(addr, before)| {
            let now = ty.read(nes, space, *addr as usize);
            let keep = filter.keep(now, *before);
            *before = now;
            keep
        });
    }

    pub fn count(&self) -> usize {
        self.candidates.len()
    }

    /// Up to `limit` candidates with their current and baseline values.
    pub fn results(&self, nes: &Nes, limit: usize) -> Vec<Candidate> {
        self.candidates
            .iter()
            .take(limit)
            .map(|&(addr, previous)| Candidate { addr, value: self.ty.read(nes, self.space, addr as usize), previous })
            .collect()
    }
}

/// A watched value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    pub id: u32,
    pub label: String,
    pub space: MemSpace,
    pub addr: u32,
    pub ty: ValueType,
    /// Keep the value at this number (re-written every frame).
    pub freeze: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        assert!(Filter::IncreasedBy(2).keep(7, 5));
        assert!(!Filter::Unchanged.keep(1, 2));
        assert!(Filter::Lt(3).keep(2, 9));
    }

    #[test]
    fn bcd_round_trip() {
        assert_eq!(ValueType::Bcd.encode(42), vec![0x42]);
    }
}
