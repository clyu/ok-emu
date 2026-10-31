//! Screenshot and audio file encoding.

use std::io::{self, Write};

use okfc_core::palette;
use okfc_core::ppu::{HEIGHT, WIDTH};

/// Encode RGBA8 pixels as a PNG image.
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(io::Error::other)?;
        writer.write_image_data(rgba).map_err(io::Error::other)?;
    }
    Ok(out)
}

/// Encode a PPU frame (9-bit pixels) as a 256×240 PNG using `pal`.
pub fn frame_to_png(frame: &[u16], pal: &[[u8; 3]]) -> io::Result<Vec<u8>> {
    let rgba = palette::frame_to_rgba(frame, pal);
    encode_png_rgba(WIDTH as u32, HEIGHT as u32, &rgba)
}

/// Streaming writer for 16-bit mono PCM WAV files.
#[derive(Debug)]
pub struct WavWriter<W: Write + io::Seek> {
    out: W,
    samples: u32,
}

impl<W: Write + io::Seek> WavWriter<W> {
    /// Write a placeholder header; it is finalized by [`WavWriter::finish`].
    pub fn new(mut out: W, sample_rate: u32) -> io::Result<Self> {
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&1u16.to_le_bytes()); // mono
        h.extend_from_slice(&sample_rate.to_le_bytes());
        h.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        h.extend_from_slice(&2u16.to_le_bytes());
        h.extend_from_slice(&16u16.to_le_bytes());
        h.extend_from_slice(b"data");
        h.extend_from_slice(&0u32.to_le_bytes());
        out.write_all(&h)?;
        Ok(Self { out, samples: 0 })
    }

    /// Append floating-point samples (nominal range ±1.0).
    pub fn write(&mut self, samples: &[f32]) -> io::Result<()> {
        let mut buf = Vec::with_capacity(samples.len() * 2);
        for &s in samples {
            let v = (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
            buf.extend_from_slice(&v.to_le_bytes());
        }
        self.samples += samples.len() as u32;
        self.out.write_all(&buf)
    }

    /// Patch the RIFF/data sizes and flush.
    pub fn finish(mut self) -> io::Result<W> {
        let data = self.samples * 2;
        self.out.seek(io::SeekFrom::Start(4))?;
        self.out.write_all(&(36 + data).to_le_bytes())?;
        self.out.seek(io::SeekFrom::Start(40))?;
        self.out.write_all(&data.to_le_bytes())?;
        self.out.flush()?;
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_sizes() {
        let mut w = WavWriter::new(io::Cursor::new(Vec::new()), 48_000).unwrap();
        w.write(&[0.0, 0.5, -0.5]).unwrap();
        let bytes = w.finish().unwrap().into_inner();
        assert_eq!(bytes.len(), 44 + 6);
        assert_eq!(&bytes[4..8], &(36u32 + 6).to_le_bytes());
        assert_eq!(&bytes[40..44], &6u32.to_le_bytes());
    }

    #[test]
    fn png_signature() {
        let frame = vec![0x30u16; WIDTH * HEIGHT];
        let pal = palette::generate(&palette::PaletteParams::default());
        let png = frame_to_png(&frame, &pal).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }
}
