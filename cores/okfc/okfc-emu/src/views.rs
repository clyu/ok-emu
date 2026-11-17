//! Debug views of PPU memory: pattern tables and nametables, as RGBA images.

pub use ok_debug::Image;
use okfc_core::Nes;

/// Reads PPU memory and maps pixels to colors.
struct Painter<'a> {
    nes: &'a Nes,
    pal: &'a [[u8; 3]],
}

impl Painter<'_> {
    fn vram(&self, addr: u16) -> u8 {
        self.nes.bus.ppu.peek_vram(&self.nes.bus.mapper, addr)
    }

    /// Color of pixel value `px` (0-3) in palette `palette` (0-3 background, 4-7 sprites).
    fn color(&self, palette: u8, px: u8) -> [u8; 3] {
        let index = if px == 0 { 0x3F00 } else { 0x3F00 + u16::from(palette & 7) * 4 + u16::from(px) };
        self.pal[usize::from(self.vram(index) & 0x3F)]
    }

    /// Draw tile `tile` of the pattern table at `base` with its top-left corner at `at`.
    fn tile(&self, img: &mut Image, base: u16, tile: u8, palette: u8, (x, y): (u32, u32)) {
        let addr = base + u16::from(tile) * 16;
        for row in 0..8u16 {
            let lo = self.vram(addr + row);
            let hi = self.vram(addr + row + 8);
            for col in 0..8u32 {
                let bit = 7 - col;
                let px = ((lo >> bit) & 1) | (((hi >> bit) & 1) << 1);
                img.put(x + col, y + u32::from(row), self.color(palette, px));
            }
        }
    }
}

/// Both pattern tables ($0000 left, $1000 right) as a 256×128 image drawn with `palette`.
pub fn pattern_tables(nes: &Nes, pal: &[[u8; 3]], palette: u8) -> Image {
    let p = Painter { nes, pal };
    let mut img = Image::new(256, 128);
    for table in 0..2u16 {
        for tile in 0..=255u8 {
            let x = u32::from(table) * 128 + u32::from(tile % 16) * 8;
            let y = u32::from(tile / 16) * 8;
            p.tile(&mut img, table * 0x1000, tile, palette, (x, y));
        }
    }
    img
}

/// The four nametables as the PPU addresses them (mirroring applied), 512×480, using the
/// background pattern table selected in PPUCTRL.
pub fn nametables(nes: &Nes, pal: &[[u8; 3]]) -> Image {
    let p = Painter { nes, pal };
    let mut img = Image::new(512, 480);
    let pattern = if nes.bus.ppu.ctrl & 0x10 != 0 { 0x1000 } else { 0x0000 };
    for nt in 0..4u16 {
        let base = 0x2000 + nt * 0x400;
        for ty in 0..30u16 {
            for tx in 0..32u16 {
                let tile = p.vram(base + ty * 32 + tx);
                let attr = p.vram(base + 0x3C0 + (ty / 4) * 8 + tx / 4);
                let shift = ((ty % 4) / 2) * 4 + ((tx % 4) / 2) * 2;
                let palette = (attr >> shift) & 3;
                let at = (u32::from(nt % 2) * 256 + u32::from(tx) * 8, u32::from(nt / 2) * 240 + u32::from(ty) * 8);
                p.tile(&mut img, pattern, tile, palette, at);
            }
        }
    }
    img
}
