//! NTSC palette generation.
//!
//! Colours are derived by simulating the 2C02 composite signal and an ideal NTSC decoder,
//! following the algorithm published by Bisqwit on the nesdev wiki ("NTSC video"). The result
//! covers all 512 combinations of 6-bit colour index and 3 emphasis bits, matching the pixel
//! format produced by the PPU.

/// Number of palette entries (64 colours × 8 emphasis combinations).
pub const ENTRIES: usize = 512;

/// Decoder settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaletteParams {
    /// Factor on the chroma as a TV decodes it.
    pub saturation: f32,
    /// Hue rotation in degrees.
    pub hue: f32,
    pub contrast: f32,
    pub brightness: f32,
    /// Gamma of the display the palette is made for. The composite signal is made for a
    /// receiver gamma of 2.2, as NTSC has it, so 2.2 keeps the decoded values as they are,
    /// which is what an sRGB display (the window's, a PNG's) needs; less darkens the middle
    /// tones.
    pub gamma: f32,
}

impl Default for PaletteParams {
    fn default() -> Self {
        Self { saturation: 1.0, hue: 0.0, contrast: 1.0, brightness: 1.0, gamma: 2.2 }
    }
}

/// Generate the 512-entry RGB palette.
pub fn generate(params: &PaletteParams) -> Vec<[u8; 3]> {
    const BLACK: f32 = 0.518;
    const WHITE: f32 = 1.962;
    const ATTENUATION: f32 = 0.746;
    const LEVELS: [f32; 8] = [0.350, 0.518, 0.962, 1.550, 1.094, 1.506, 1.962, 1.962];
    // The sums below give half the chroma's amplitude, as the mean of cos² is 1/2; and a TV
    // scales chroma so that the colour burst has the 40 IRE peak to peak of SMPTE 170M, where
    // the 2C02's swings from -23 to 30 IRE (nesdev wiki, "NTSC video").
    const CHROMA_GAIN: f32 = 2.0 * 40.0 / (30.0 - -23.0);
    let wave = |phase: i32, color: i32| (color + phase + 8) % 12 < 6;
    let hue = params.hue.to_radians();

    (0..ENTRIES)
        .map(|pixel| {
            let pixel = pixel as i32;
            let color = pixel & 0x0F;
            let level = if color < 0x0E { (pixel >> 4) & 3 } else { 1 };
            let lo_hi = [
                LEVELS[(level + if color == 0x0 { 4 } else { 0 }) as usize],
                LEVELS[(level + if color < 0x0D { 4 } else { 0 }) as usize],
            ];
            let (mut y, mut i, mut q) = (0.0f32, 0.0f32, 0.0f32);
            for p in 0..12 {
                let mut spot = lo_hi[usize::from(wave(p, color))];
                if (pixel & 0x40 != 0 && wave(p, 12))
                    || (pixel & 0x80 != 0 && wave(p, 4))
                    || (pixel & 0x100 != 0 && wave(p, 8))
                {
                    spot *= ATTENUATION;
                }
                let v = (spot - BLACK) / (WHITE - BLACK) / 12.0;
                let angle = std::f32::consts::PI * p as f32 / 6.0 + hue;
                y += v;
                i += v * angle.cos();
                q += v * angle.sin();
            }
            i *= CHROMA_GAIN * params.saturation;
            q *= CHROMA_GAIN * params.saturation;
            y = y * params.contrast + (params.brightness - 1.0);
            let gamma_fix = |f: f32| if f <= 0.0 { 0.0 } else { f.powf(2.2 / params.gamma) };
            let to_u8 = |f: f32| (255.95 * gamma_fix(f)).clamp(0.0, 255.0) as u8;
            [
                to_u8(y + 0.946_882 * i + 0.623_557 * q),
                to_u8(y - 0.274_788 * i - 0.635_691 * q),
                to_u8(y - 1.108_545 * i + 1.709_007 * q),
            ]
        })
        .collect()
}

/// Convert a PPU frame (9-bit pixels) to packed RGBA8.
pub fn frame_to_rgba(frame: &[u16], palette: &[[u8; 3]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(frame.len() * 4);
    for &px in frame {
        let [r, g, b] = palette[usize::from(px) & (ENTRIES - 1)];
        out.extend_from_slice(&[r, g, b, 0xFF]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sane_reference_colours() {
        let pal = generate(&PaletteParams::default());
        assert_eq!(pal.len(), ENTRIES);
        // $0F is black, $30 is (near) white, $16 is reddish, $1A is greenish, $12 is bluish.
        assert_eq!(pal[0x0F], [0, 0, 0]);
        assert!(pal[0x30].iter().all(|&c| c > 230));
        let [r, g, b] = pal[0x16];
        assert!(r > g && r > b);
        let [r, g, b] = pal[0x1A];
        assert!(g > r && g > b);
        let [r, g, b] = pal[0x12];
        assert!(b > r && b > g);
        // Greys keep their luma: $00 is (1.094 - 0.518) / (1.962 - 0.518) of white.
        assert_eq!(pal[0x00], [102, 102, 102]);
        // Saturated colours come out as in the 2C02G palette that the nesdev wiki decodes
        // ("PPU palettes", without setup), which adds a hue shift growing with the row.
        for (index, wiki) in [
            (0x02, [0x19, 0x04, 0xAC]),
            (0x16, [0xA9, 0x27, 0x04]),
            (0x1A, [0x00, 0x89, 0x00]),
            (0x21, [0x57, 0xA5, 0xFF]),
            (0x2A, [0x56, 0xD5, 0x22]),
        ] {
            let off = pal[index].iter().zip(wiki).map(|(&a, b)| a.abs_diff(b)).max().unwrap();
            assert!(off <= 32, "${index:02X}: {:?}, wiki {wiki:?}", pal[index]);
        }
        // Emphasis darkens.
        let sum = |c: [u8; 3]| c.iter().map(|&v| u32::from(v)).sum::<u32>();
        assert!(sum(pal[0x30 | 0x1C0]) < sum(pal[0x30]));
    }
}
