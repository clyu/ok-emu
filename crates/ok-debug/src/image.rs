//! Images that debug views draw, such as tiles and backgrounds out of video memory.

/// An RGBA8 image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    /// A transparent black image.
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height, rgba: vec![0; (width * height * 4) as usize] }
    }

    /// Set the pixel at (`x`, `y`), opaque.
    pub fn put(&mut self, x: u32, y: u32, [r, g, b]: [u8; 3]) {
        let i = ((y * self.width + x) * 4) as usize;
        self.rgba[i..i + 4].copy_from_slice(&[r, g, b, 0xFF]);
    }

    /// Nearest-neighbour upscale by an integer factor.
    pub fn scaled(&self, k: u32) -> Image {
        if k <= 1 {
            return self.clone();
        }
        let mut out = Image::new(self.width * k, self.height * k);
        for y in 0..out.height {
            for x in 0..out.width {
                let src = (((y / k) * self.width + x / k) * 4) as usize;
                let dst = ((y * out.width + x) * 4) as usize;
                out.rgba[dst..dst + 4].copy_from_slice(&self.rgba[src..src + 4]);
            }
        }
        out
    }

    pub fn to_png(&self) -> std::io::Result<Vec<u8>> {
        ok_run::media::encode_png_rgba(self.width, self.height, &self.rgba)
    }
}
