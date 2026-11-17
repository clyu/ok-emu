//! The part of the 256×240 picture that the window shows, and the shape of its pixels.

use ok_gfx::View;
use okfc_core::ppu::{HEIGHT, WIDTH};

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

/// Number of lines shown with `overscan` lines hidden at the top and the bottom.
pub fn visible_lines(overscan: u32) -> u32 {
    HEIGHT as u32 - 2 * overscan.min(MAX_OVERSCAN)
}

/// Number of columns shown, with or without the [`SIDE_CROP`].
pub fn visible_columns(crop_sides: bool) -> u32 {
    if crop_sides { WIDTH as u32 - 2 * SIDE_CROP } else { WIDTH as u32 }
}

/// The picture with `overscan` lines cropped at the top and at the bottom and, if
/// `crop_sides`, [`SIDE_CROP`] columns at the left and at the right, in NTSC pixels.
pub fn view(overscan: u32, crop_sides: bool) -> View {
    View {
        x: if crop_sides { SIDE_CROP } else { 0 },
        y: overscan.min(MAX_OVERSCAN),
        width: visible_columns(crop_sides),
        height: visible_lines(overscan),
        pixel_aspect: NTSC_PAR,
    }
}

#[cfg(test)]
mod tests {
    use ok_gfx::{Scale, picture_rect, window_size};

    use super::*;

    /// `view` with square pixels.
    fn square(overscan: u32, crop_sides: bool) -> View {
        View { pixel_aspect: 1.0, ..view(overscan, crop_sides) }
    }

    #[test]
    fn overscan_crops_the_source() {
        assert_eq!(visible_lines(8), 224);
        assert_eq!(visible_lines(1000), HEIGHT as u32 - 2 * MAX_OVERSCAN);
        assert_eq!(view(1000, false).y, MAX_OVERSCAN);
        // 224 lines fit 4x into 1080 (896), unlike the full 240 lines.
        let r = picture_rect(1920, 1080, Scale::Integer, &square(8, false));
        assert_eq!((r.width, r.height), (1024.0, 896.0));
        assert_eq!(window_size(3, &view(8, false)), (878, 672));
        assert_eq!(window_size(3, &view(0, false)), (878, 720));
    }

    #[test]
    fn side_crop_narrows_the_source() {
        assert_eq!(visible_columns(false), 256);
        assert_eq!(visible_columns(true), 240);
        let r = picture_rect(1920, 1080, Scale::Integer, &square(8, true));
        assert_eq!((r.width, r.height), (960.0, 896.0));
        assert_eq!((r.x, r.y), (480.0, 92.0));
        // 240 columns at 8:7 and 3x: 822.86 pixels.
        assert_eq!(window_size(3, &view(8, true)), (823, 672));
        assert_eq!(window_size(2, &square(0, true)), (480, 480));
    }

    #[test]
    fn the_default_view_hides_what_tvs_hid() {
        assert_eq!(view(DEFAULT_OVERSCAN, true), View { x: 8, y: 8, width: 240, height: 224, pixel_aspect: NTSC_PAR });
    }
}
