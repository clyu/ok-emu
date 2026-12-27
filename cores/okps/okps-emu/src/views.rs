//! Pictures of VRAM for the debugger.

use ok_debug::image::Image;
use okps_core::gpu::{Gpu, HEIGHT, WIDTH};

/// A colour of 15 bits, red in the low ones, as 8 bits a channel.
pub fn rgb(colour: u16) -> [u8; 3] {
    [0, 5, 10].map(|shift| {
        let v = (colour >> shift & 0x1F) as u8;
        v << 3 | v >> 2
    })
}

/// How the dots of a part of VRAM are kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub enum Dots {
    /// Colours of 15 bits, a halfword each.
    #[default]
    #[serde(rename = "15")]
    Direct,
    /// Colours of 24 bits, three bytes each.
    #[serde(rename = "24")]
    Deep,
    /// Texels of 8 bits, two in a halfword, which a palette of 256 colours gives colours.
    #[serde(rename = "8")]
    Byte,
    /// Texels of 4 bits, four in a halfword, and a palette of 16 colours.
    #[serde(rename = "4")]
    Nibble,
}

/// `width`×`height` dots of VRAM from halfword `x` of line `y` on. The palette of texels is at
/// `palette`, the halfword and the line of its first colour; without one they are shades of grey.
pub fn vram(
    gpu: &Gpu,
    (x, y): (u32, u32),
    (width, height): (u32, u32),
    dots: Dots,
    palette: Option<(u32, u32)>,
) -> Image {
    let at = |x: u32, y: u32| gpu.vram[y as usize % HEIGHT * WIDTH + x as usize % WIDTH];
    let texel = |v: u32, shades: u32| match palette {
        Some((px, py)) => rgb(at(px + v, py)),
        None => [(v * 255 / shades) as u8; 3],
    };
    let mut img = Image::new(width.max(1), height.max(1));
    for (dx, dy) in (0..height).flat_map(|dy| (0..width).map(move |dx| (dx, dy))) {
        let line = y + dy;
        let colour = match dots {
            Dots::Direct => rgb(at(x + dx, line)),
            Dots::Deep => [0, 1, 2].map(|i| {
                let byte = 3 * dx + i;
                at(x + byte / 2, line).to_le_bytes()[byte as usize & 1]
            }),
            Dots::Byte => texel((at(x + dx / 2, line) >> (8 * (dx & 1)) & 0xFF).into(), 255),
            Dots::Nibble => texel((at(x + dx / 4, line) >> (4 * (dx & 3)) & 0xF).into(), 15),
        };
        img.put(dx, dy, colour);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dots_of_each_kind() {
        let mut gpu = Gpu::new(false);
        gpu.vram[WIDTH..][..3].copy_from_slice(&[0x7C1F, 0x3412, 0x0056]);
        gpu.vram[2 * WIDTH + 0x12] = 0x001F;
        gpu.vram[2 * WIDTH + 2] = 0x03E0;
        let pixel = |img: &Image, x: usize| <[u8; 3]>::try_from(&img.rgba[4 * x..][..3]).unwrap();
        assert_eq!(pixel(&vram(&gpu, (0, 1), (1, 1), Dots::Direct, None), 0), [255, 0, 255]);
        assert_eq!(pixel(&vram(&gpu, (1, 1), (1, 1), Dots::Deep, None), 0), [0x12, 0x34, 0x56]);
        assert_eq!(pixel(&vram(&gpu, (1, 1), (2, 1), Dots::Byte, Some((0, 2))), 0), [255, 0, 0]);
        assert_eq!(pixel(&vram(&gpu, (1, 1), (4, 1), Dots::Nibble, Some((0, 2))), 0), [0, 255, 0]);
        assert_eq!(pixel(&vram(&gpu, (1, 1), (4, 1), Dots::Nibble, None), 3), [51; 3]);
    }
}
