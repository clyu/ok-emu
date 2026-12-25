//! Pictures of the VDP's memories for the debugger: VRAM as tiles, a plane's whole map, CRAM's
//! colours.

use ok_debug::image::Image;
use okmd_core::vdp::Vdp;
use okmd_core::vdp::render::{HIGHLIGHT, SHADOW};

/// The levels that a channel's 3 bits give, of 255: normal, shadowed and highlighted, as TmEE
/// measured them (<https://gendev.spritesmind.net/forum/viewtopic.php?t=2188>).
const LEVELS: [[u8; 8]; 3] = [
    [0, 52, 87, 116, 144, 172, 206, 255],
    [0, 29, 52, 70, 87, 101, 116, 130],
    [130, 144, 158, 172, 187, 206, 228, 255],
];

/// The value of a pixel, or a colour of CRAM, as 8 bits a channel.
pub fn rgb(pixel: u16) -> [u8; 3] {
    let levels = &LEVELS[if pixel & SHADOW != 0 {
        1
    } else if pixel & HIGHLIGHT != 0 {
        2
    } else {
        0
    }];
    [0, 3, 6].map(|shift| levels[usize::from(pixel >> shift & 7)])
}

/// A plane of the VDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Plane {
    A,
    B,
    Window,
}

/// Dot `x` of row `row` of the tile at byte `address` of VRAM.
fn tile_dot(vdp: &Vdp, address: usize, row: usize, x: usize) -> u8 {
    let byte = vdp.vram[(address + 4 * row + x / 2) & 0xFFFF];
    if x & 1 == 0 { byte >> 4 } else { byte & 0xF }
}

/// `count` tiles from byte `address` of VRAM, 16 to a row, in the colours of `palette` (0-3).
pub fn tiles(vdp: &Vdp, address: usize, count: usize, palette: usize) -> Image {
    let mut img = Image::new(128, count.div_ceil(16).max(1) as u32 * 8);
    for t in 0..count {
        for (row, x) in (0..8).flat_map(|row| (0..8).map(move |x| (row, x))) {
            let dot = usize::from(tile_dot(vdp, address + 32 * t, row, x));
            let colour = vdp.cram[16 * (palette & 3) + dot];
            img.put((t % 16 * 8 + x) as u32, (t / 16 * 8 + row) as u32, rgb(colour));
        }
    }
    img
}

/// A plane as the VDP's registers set it up: its whole map, unscrolled. Transparent dots show the
/// background colour.
pub fn plane(vdp: &Vdp, plane: Plane) -> Image {
    let r = &vdp.regs;
    let tall = r[12] >> 1 & 3 == 3;
    let height = if tall { 16 } else { 8 };
    let cells = |size: u8| if size & 3 == 3 { 128 } else { 32 << (size & 1) };
    let (map, across, down) = match plane {
        Plane::A => (usize::from(r[2] & 0x38) << 10, cells(r[16]), cells(r[16] >> 4)),
        Plane::B => (usize::from(r[4] & 7) << 13, cells(r[16]), cells(r[16] >> 4)),
        Plane::Window if vdp.h40() => (usize::from(r[3] & 0x3C) << 10, 64, 32),
        Plane::Window => (usize::from(r[3] & 0x3E) << 10, 32, 32),
    };
    // A map has 8 KiB at most.
    let down = down.min(4096 / across);
    let background = rgb(vdp.cram[usize::from(r[7] & 0x3F)]);
    let mut img = Image::new(8 * across as u32, (height * down) as u32);
    for (ty, tx) in (0..down).flat_map(|ty| (0..across).map(move |tx| (ty, tx))) {
        let at = (map + 2 * (ty * across + tx)) & 0xFFFE;
        let entry = u16::from_be_bytes([vdp.vram[at], vdp.vram[at + 1]]);
        let palette = 16 * usize::from(entry >> 13 & 3);
        let tile = usize::from(entry & 0x7FF) * 4 * height;
        for (y, x) in (0..height).flat_map(|y| (0..8).map(move |x| (y, x))) {
            let from_x = if entry & 0x800 != 0 { 7 - x } else { x };
            let from_y = if entry & 0x1000 != 0 { height - 1 - y } else { y };
            let dot = usize::from(tile_dot(vdp, tile, from_y, from_x));
            let colour = if dot == 0 { background } else { rgb(vdp.cram[palette + dot]) };
            img.put((8 * tx + x) as u32, (height * ty + y) as u32, colour);
        }
    }
    img
}

/// The 64 colours of CRAM, a palette to a row, each a square of 8 dots.
pub fn palette(vdp: &Vdp) -> Image {
    let mut img = Image::new(128, 32);
    for (i, &colour) in vdp.cram.iter().enumerate() {
        for (y, x) in (0..8).flat_map(|y| (0..8).map(move |x| (y, x))) {
            img.put((i % 16 * 8 + x) as u32, (i / 16 * 8 + y) as u32, rgb(colour));
        }
    }
    img
}
