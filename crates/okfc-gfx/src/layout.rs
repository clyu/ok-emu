//! Where the 256×240 picture goes inside the output surface.

/// Source picture size.
pub const SOURCE_WIDTH: u32 = 256;
pub const SOURCE_HEIGHT: u32 = 240;
/// NTSC pixel aspect ratio of the NES picture.
pub const NTSC_PAR: f32 = 8.0 / 7.0;

/// How the picture is scaled to the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scale {
    /// Largest integer multiple of the (aspect-corrected) height that fits.
    Integer,
    /// Largest size that fits, keeping the aspect ratio.
    #[default]
    Fit,
    /// Fill the whole output.
    Stretch,
}

/// Viewport rectangle in output pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Compute the picture rectangle for an output of `out_w`×`out_h` pixels.
pub fn picture_rect(out_w: u32, out_h: u32, scale: Scale, ntsc_aspect: bool) -> Rect {
    let (ow, oh) = (out_w as f32, out_h as f32);
    let par = if ntsc_aspect { NTSC_PAR } else { 1.0 };
    let src_w = SOURCE_WIDTH as f32 * par;
    let src_h = SOURCE_HEIGHT as f32;
    let (w, h) = match scale {
        Scale::Stretch => (ow, oh),
        Scale::Fit => {
            let s = (ow / src_w).min(oh / src_h);
            (src_w * s, src_h * s)
        }
        Scale::Integer => {
            let k = (oh / src_h).floor().min((ow / src_w).floor()).max(1.0);
            (src_w * k, src_h * k)
        }
    };
    let (w, h) = (w.round().max(1.0), h.round().max(1.0));
    Rect { x: ((ow - w) / 2.0).floor(), y: ((oh - h) / 2.0).floor(), width: w, height: h }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_scaling_without_par() {
        let r = picture_rect(1920, 1080, Scale::Integer, false);
        assert_eq!((r.width, r.height), (1024.0, 960.0));
        assert_eq!((r.x, r.y), (448.0, 60.0));
    }

    #[test]
    fn fit_with_ntsc_par() {
        let r = picture_rect(1920, 1080, Scale::Fit, true);
        assert_eq!(r.height, 1080.0);
        assert!((r.width - 1316.6).abs() < 1.0);
    }

    #[test]
    fn tiny_outputs_never_vanish() {
        let r = picture_rect(10, 10, Scale::Integer, true);
        assert!(r.width >= 1.0 && r.height >= 1.0);
    }

    #[test]
    fn stretch_fills() {
        let r = picture_rect(640, 480, Scale::Stretch, true);
        assert_eq!((r.x, r.y, r.width, r.height), (0.0, 0.0, 640.0, 480.0));
    }
}
