//! Pictures of the PPU's memories for the debugger: VRAM as tiles, CGRAM's colours.

use ok_debug::image::Image;
use oksfc_core::Snes;

/// A BGR555 colour as 8 bits a channel.
pub fn rgb(c: u16) -> [u8; 3] {
    let channel = |shift: u16| {
        let v = (c >> shift & 0x1F) as u8;
        v << 3 | v >> 2
    };
    [channel(0), channel(5), channel(10)]
}

/// `count` tiles of `bpp` bits per dot from VRAM word `address`, 16 to a row, in the colours
/// of CGRAM from `colours` on (8-bit tiles: all 256).
pub fn tiles(snes: &Snes, bpp: u16, address: u16, count: u32, colours: u16) -> Image {
    let rows = count.div_ceil(16).max(1);
    let mut img = Image::new(128, rows * 8);
    let ppu = &snes.bus.ppu;
    let words = bpp * 4;
    for t in 0..count {
        let base = address.wrapping_add((t as u16).wrapping_mul(words));
        for row in 0..8u16 {
            for x in 0..8u32 {
                let mut c = 0u16;
                for pair in 0..bpp / 2 {
                    let w = ppu.vram[usize::from(base.wrapping_add(row + 8 * pair) & 0x7FFF)];
                    let bit = 7 - x;
                    c |= ((w >> bit & 1) | (w >> (8 + bit) & 1) << 1) << (2 * pair);
                }
                let colour = ppu.cgram[usize::from(colours.wrapping_add(c) & 0xFF)];
                img.put(t % 16 * 8 + x, t / 16 * 8 + u32::from(row), rgb(colour));
            }
        }
    }
    img
}

/// The 256 colours of CGRAM, 16 to a row, each a square of 8 dots.
pub fn palette(snes: &Snes) -> Image {
    let mut img = Image::new(128, 128);
    for (i, &c) in snes.bus.ppu.cgram.iter().enumerate() {
        let (x0, y0) = (i as u32 % 16 * 8, i as u32 / 16 * 8);
        for y in y0..y0 + 8 {
            for x in x0..x0 + 8 {
                img.put(x, y, rgb(c));
            }
        }
    }
    img
}
