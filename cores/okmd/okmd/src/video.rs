//! The part of the picture that the window shows, and the shape of its pixels.

use ok_gfx::View;
use okmd_core::vdp::render::{ROWS, STRIDE};

/// Aspect ratio of the pixels of a line of 320, on a television with 60 frames a second.
pub const PIXEL_ASPECT: f32 = 32.0 / 35.0;

/// The 224 lines in the middle of the picture, or with `overscan` all of it.
pub fn view(overscan: bool) -> View {
    let height = if overscan { ROWS as u32 } else { 224 };
    View { x: 0, y: (ROWS as u32 - height) / 2, width: STRIDE as u32, height, pixel_aspect: PIXEL_ASPECT }
}

#[cfg(test)]
mod tests {
    use ok_gfx::window_size;

    use super::*;

    #[test]
    fn the_view_shows_the_lines_games_draw() {
        assert_eq!(view(false), View { x: 0, y: 8, width: 320, height: 224, pixel_aspect: PIXEL_ASPECT });
        assert_eq!((view(true).y, view(true).height), (0, 240));
        // 320 columns at 32:35 and 3x: 877.7 pixels.
        assert_eq!(window_size(3, &view(false)), (878, 672));
    }
}
