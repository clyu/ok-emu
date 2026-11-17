//! The part of the picture that the window shows, and the shape of its pixels.

use ok_gfx::View;
use oksfc_core::ppu::WIDTH;

/// NTSC pixel aspect ratio of the 256-dot picture.
pub const PIXEL_ASPECT: f32 = 8.0 / 7.0;

/// Lines 1-224 of the picture, or with `overscan` 1-239 (line 0 is never drawn).
pub fn view(overscan: bool) -> View {
    View { x: 0, y: 1, width: WIDTH as u32, height: if overscan { 239 } else { 224 }, pixel_aspect: PIXEL_ASPECT }
}

#[cfg(test)]
mod tests {
    use ok_gfx::window_size;

    use super::*;

    #[test]
    fn the_view_shows_the_lines_games_draw() {
        assert_eq!(view(false), View { x: 0, y: 1, width: 256, height: 224, pixel_aspect: PIXEL_ASPECT });
        assert_eq!(view(true).height, 239);
        // 256 columns at 8:7 and 3x: 877.7 pixels.
        assert_eq!(window_size(3, &view(false)), (878, 672));
    }
}
