//! Where the 256×240 picture goes inside the output surface.

/// Source picture size.
pub const SOURCE_WIDTH: u32 = 256;
pub const SOURCE_HEIGHT: u32 = 240;
/// NTSC pixel aspect ratio of the NES picture.
pub const NTSC_PAR: f32 = 8.0 / 7.0;
/// Lines hidden at the top and at the bottom by default. NTSC TVs did not show them, and
/// games leave scrolling garbage there (e.g. vertical scrolling with vertical mirroring).
pub const DEFAULT_OVERSCAN: u32 = 8;
/// Upper limit for the overscan crop (keeps at least 176 lines).
pub const MAX_OVERSCAN: u32 = 32;
/// Columns hidden at the left and at the right with the side crop. TVs cut them off too,
/// and games that scroll horizontally with horizontal mirroring show the same nametable
/// column at both edges: they hide the left one with PPUMASK, so the right one shows tiles
/// that belong on the other side (e.g. Super Mario Bros. 3).
pub const SIDE_CROP: u32 = 8;

/// Number of source lines shown with `overscan` lines hidden at the top and the bottom.
pub fn visible_lines(overscan: u32) -> u32 {
    SOURCE_HEIGHT - 2 * overscan.min(MAX_OVERSCAN)
}

/// Number of source columns shown, with or without the [`SIDE_CROP`].
pub fn visible_columns(crop_sides: bool) -> u32 {
    if crop_sides { SOURCE_WIDTH - 2 * SIDE_CROP } else { SOURCE_WIDTH }
}

/// Window size that shows the picture at integer scale `k`.
pub fn window_size(k: u32, ntsc_aspect: bool, overscan: u32, crop_sides: bool) -> (u32, u32) {
    let par = if ntsc_aspect { NTSC_PAR } else { 1.0 };
    ((visible_columns(crop_sides) as f32 * par * k as f32).round() as u32, visible_lines(overscan) * k)
}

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

/// Compute the picture rectangle for an output of `out_w`×`out_h` pixels, with `overscan`
/// lines cropped at the top and at the bottom of the source and, if `crop_sides`,
/// [`SIDE_CROP`] columns at the left and at the right.
pub fn picture_rect(out_w: u32, out_h: u32, scale: Scale, ntsc_aspect: bool, overscan: u32, crop_sides: bool) -> Rect {
    let (ow, oh) = (out_w as f32, out_h as f32);
    let par = if ntsc_aspect { NTSC_PAR } else { 1.0 };
    let src_w = visible_columns(crop_sides) as f32 * par;
    let src_h = visible_lines(overscan) as f32;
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
        let r = picture_rect(1920, 1080, Scale::Integer, false, 0, false);
        assert_eq!((r.width, r.height), (1024.0, 960.0));
        assert_eq!((r.x, r.y), (448.0, 60.0));
    }

    #[test]
    fn fit_with_ntsc_par() {
        let r = picture_rect(1920, 1080, Scale::Fit, true, 0, false);
        assert_eq!(r.height, 1080.0);
        assert!((r.width - 1316.6).abs() < 1.0);
    }

    #[test]
    fn tiny_outputs_never_vanish() {
        let r = picture_rect(10, 10, Scale::Integer, true, 0, false);
        assert!(r.width >= 1.0 && r.height >= 1.0);
    }

    #[test]
    fn stretch_fills() {
        let r = picture_rect(640, 480, Scale::Stretch, true, 0, false);
        assert_eq!((r.x, r.y, r.width, r.height), (0.0, 0.0, 640.0, 480.0));
    }

    #[test]
    fn overscan_crops_the_source() {
        assert_eq!(visible_lines(8), 224);
        assert_eq!(visible_lines(1000), SOURCE_HEIGHT - 2 * MAX_OVERSCAN);
        // 224 lines fit 4x into 1080 (896), unlike the full 240 lines.
        let r = picture_rect(1920, 1080, Scale::Integer, false, 8, false);
        assert_eq!((r.width, r.height), (1024.0, 896.0));
        assert_eq!(window_size(3, true, 8, false), (878, 672));
        assert_eq!(window_size(3, true, 0, false), (878, 720));
    }

    #[test]
    fn side_crop_narrows_the_source() {
        assert_eq!(visible_columns(false), 256);
        assert_eq!(visible_columns(true), 240);
        let r = picture_rect(1920, 1080, Scale::Integer, false, 8, true);
        assert_eq!((r.width, r.height), (960.0, 896.0));
        assert_eq!((r.x, r.y), (480.0, 92.0));
        // 240 columns at 8:7 and 3x: 822.86 pixels.
        assert_eq!(window_size(3, true, 8, true), (823, 672));
        assert_eq!(window_size(2, false, 0, true), (480, 480));
    }
}
