//! Pictures of the PPU's memories for the debugger: VRAM as tiles, a BG's whole tilemap,
//! CGRAM's colours.

use ok_debug::image::Image;
use oksfc_core::Snes;
use oksfc_core::ppu::Ppu;
use oksfc_core::ppu::render::{bg_format, direct_colour, map_address};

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
                let c = tile_dot(ppu, base, bpp, row, x);
                let colour = ppu.cgram[usize::from(colours.wrapping_add(c) & 0xFF)];
                img.put(t % 16 * 8 + x, t / 16 * 8 + u32::from(row), rgb(colour));
            }
        }
    }
    img
}

/// Dot `x` (0 the left) of row `row` of the tile of `bpp` bits per dot at VRAM word `base`.
fn tile_dot(ppu: &Ppu, base: u16, bpp: u16, row: u16, x: u32) -> u16 {
    let bit = 7 - x;
    (0..bpp / 2).fold(0, |c, pair| {
        let w = ppu.vram[usize::from(base.wrapping_add(row + 8 * pair) & 0x7FFF)];
        c | ((w >> bit & 1) | (w >> (8 + bit) & 1) << 1) << (2 * pair)
    })
}

/// BG `bg` (0 for BG1) as the PPU's registers set it up: its whole tilemap, up to 64 × 64
/// tiles of 16 × 16 dots, without offset-per-tile; in mode 7 the 1024 × 1024 field, of BG1,
/// or with EXTBG of BG2. Transparent dots show CGRAM's colour 0. `None` if the mode has no
/// such BG.
pub fn bg_layer(snes: &Snes, bg: usize) -> Option<Image> {
    let ppu = &snes.bus.ppu;
    let r = &ppu.r;
    let mode = r.bgmode & 7;
    let backdrop = rgb(ppu.cgram[0]);
    if mode == 7 {
        let extbg = match bg {
            0 => false,
            1 if r.setini & 0x40 != 0 => true,
            _ => return None,
        };
        let direct = !extbg && r.cgwsel & 1 != 0;
        let mut img = Image::new(1024, 1024);
        for y in 0..1024usize {
            for x in 0..1024usize {
                let tile = usize::from(ppu.vram[(y >> 3) * 128 + (x >> 3)] as u8);
                let dot = (ppu.vram[tile * 64 + (y & 7) * 8 + (x & 7)] >> 8) as u8;
                let c = u16::from(if extbg { dot & 0x7F } else { dot });
                let colour = match c {
                    0 => backdrop,
                    _ if direct => rgb(direct_colour(c, 0)),
                    _ => rgb(ppu.cgram[usize::from(c)]),
                };
                img.put(x as u32, y as u32, colour);
            }
        }
        return Some(img);
    }
    let (bpp, palette) = bg_format(mode, bg)?;
    let direct = bpp == 8 && r.cgwsel & 1 != 0;
    let sc = r.bgsc[bg];
    let (map, wide, tall) = (u16::from(sc & 0xFC) << 8, sc & 1 != 0, sc & 2 != 0);
    let chr = u16::from(r.nba[bg / 2] >> (4 * (bg & 1)) & 0x0F) << 12;
    // The hi-res modes' tiles are 16 dots wide; the tile size makes them 16 high.
    let tall_tiles = r.bgmode & (0x10 << bg) != 0;
    let wide_tiles = tall_tiles || matches!(mode, 5 | 6);
    let (tw, th) = (if wide_tiles { 16 } else { 8 }, if tall_tiles { 16 } else { 8 });
    let (cols, rows) = (if wide { 64 } else { 32 }, if tall { 64 } else { 32 });
    let mut img = Image::new(cols * tw, rows * th);
    for ty in 0..rows {
        for tx in 0..cols {
            let entry = ppu.vram[usize::from(map_address(map, wide, tall, tx as u16, ty as u16))];
            let (hflip, vflip) = (entry & 0x4000 != 0, entry & 0x8000 != 0);
            let pal = entry >> 10 & 7;
            for y in 0..th {
                for x in 0..tw {
                    // A tile of 16 dots is four of 8: n, n + 1 to its right, n + 16 below.
                    let (sx, sy) = (if hflip { tw - 1 - x } else { x }, if vflip { th - 1 - y } else { y });
                    let tile = (entry & 0x3FF) + (sx >> 3) as u16 + 16 * (sy >> 3) as u16;
                    let base = chr.wrapping_add(tile.wrapping_mul(bpp * 4));
                    let c = tile_dot(ppu, base, bpp, (sy & 7) as u16, sx & 7);
                    let colour = match c {
                        0 => backdrop,
                        _ if direct => rgb(direct_colour(c, pal)),
                        _ => rgb(ppu.cgram[usize::from((palette + (pal << bpp) + c) & 0xFF)]),
                    };
                    img.put(tx * tw + x, ty * th + y, colour);
                }
            }
        }
    }
    Some(img)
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
