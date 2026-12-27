//! Screenshot and audio file encoding.

use std::io::{self, Write};

use ok_api::{Picture, Video};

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

/// Encode a machine's picture as a PNG image of its size, in the colours of `video`.
pub fn picture_to_png(video: &Video, picture: Picture<'_>) -> io::Result<Vec<u8>> {
    encode_png_rgba(picture.width, picture.height, &video.rgba(picture))
}

/// Streaming writer for 16-bit PCM WAV files.
#[derive(Debug)]
pub struct WavWriter<W: Write + io::Seek> {
    out: W,
    samples: u32,
}

impl<W: Write + io::Seek> WavWriter<W> {
    /// Write a placeholder header for `channels` channels, whose samples alternate; it is
    /// finalized by [`WavWriter::finish`].
    pub fn new(mut out: W, sample_rate: u32, channels: u16) -> io::Result<Self> {
        let mut h = Vec::with_capacity(44);
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"WAVEfmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&1u16.to_le_bytes()); // PCM
        h.extend_from_slice(&channels.to_le_bytes());
        h.extend_from_slice(&sample_rate.to_le_bytes());
        h.extend_from_slice(&(sample_rate * 2 * u32::from(channels)).to_le_bytes());
        h.extend_from_slice(&(2 * channels).to_le_bytes());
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
        let mut w = WavWriter::new(io::Cursor::new(Vec::new()), 48_000, 1).unwrap();
        w.write(&[0.0, 0.5, -0.5]).unwrap();
        let bytes = w.finish().unwrap().into_inner();
        assert_eq!(bytes.len(), 44 + 6);
        assert_eq!(&bytes[4..8], &(36u32 + 6).to_le_bytes());
        assert_eq!(&bytes[22..24], &1u16.to_le_bytes(), "mono");
        assert_eq!(&bytes[28..36], &[0x00, 0x77, 0x01, 0x00, 2, 0, 16, 0], "96000 bytes a second, 2 a sample");
        assert_eq!(&bytes[40..44], &6u32.to_le_bytes());
    }

    #[test]
    fn png_signature() {
        let video =
            Video { width: 4, height: 2, max_scale: [2, 1], palette: vec![[1, 2, 3]; 0x40], ..Video::default() };
        let png = picture_to_png(&video, Picture::packed(&[0x30u16; 16], 8, 2)).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[16..24], [0, 0, 0, 8, 0, 0, 0, 2], "the picture's size, not the usual one");
    }
}
