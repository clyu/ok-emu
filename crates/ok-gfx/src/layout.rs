//! Where the picture goes inside the output surface.

/// The part of the source picture that is shown, and the shape of its pixels. Consoles drew
/// more than their displays showed, and few of them with square pixels, so each core gives
/// its own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    /// First column and line shown.
    pub x: u32,
    pub y: u32,
    /// Columns and lines shown.
    pub width: u32,
    pub height: u32,
    /// Width of a pixel over its height on the console's display (1.0: square pixels).
    pub pixel_aspect: f32,
}

impl View {
    /// All of a `width`×`height` picture, with square pixels.
    pub fn full(width: u32, height: u32) -> Self {
        Self { x: 0, y: 0, width, height, pixel_aspect: 1.0 }
    }
}

/// Window size that shows `view` at integer scale `k`.
pub fn window_size(k: u32, view: &View) -> (u32, u32) {
    ((view.width as f32 * view.pixel_aspect * k as f32).round() as u32, view.height * k)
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

/// Compute the rectangle that `view` takes in an output of `out_w`×`out_h` pixels.
pub fn picture_rect(out_w: u32, out_h: u32, scale: Scale, view: &View) -> Rect {
    let (ow, oh) = (out_w as f32, out_h as f32);
    let src_w = view.width as f32 * view.pixel_aspect;
    let src_h = view.height as f32;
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

/// The point of the source picture that output pixel (`x`, `y`) shows when `view` takes
/// `rect`, in the source's pixels, or None outside `rect`.
pub fn picture_point(rect: &Rect, view: &View, x: f32, y: f32) -> Option<(f32, f32)> {
    let (u, v) = ((x - rect.x) / rect.width, (y - rect.y) / rect.height);
    ((0.0..1.0).contains(&u) && (0.0..1.0).contains(&v))
        .then_some((view.x as f32 + u * view.width as f32, view.y as f32 + v * view.height as f32))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 256×240 picture, whole, with pixels 8:7 wide if `wide`.
    fn view(wide: bool) -> View {
        View { pixel_aspect: if wide { 8.0 / 7.0 } else { 1.0 }, ..View::full(256, 240) }
    }

    #[test]
    fn integer_scaling_with_square_pixels() {
        let r = picture_rect(1920, 1080, Scale::Integer, &view(false));
        assert_eq!((r.width, r.height), (1024.0, 960.0));
        assert_eq!((r.x, r.y), (448.0, 60.0));
    }

    #[test]
    fn fit_with_wide_pixels() {
        let r = picture_rect(1920, 1080, Scale::Fit, &view(true));
        assert_eq!(r.height, 1080.0);
        assert!((r.width - 1316.6).abs() < 1.0);
    }

    #[test]
    fn tiny_outputs_never_vanish() {
        let r = picture_rect(10, 10, Scale::Integer, &view(true));
        assert!(r.width >= 1.0 && r.height >= 1.0);
    }

    #[test]
    fn stretch_fills() {
        let r = picture_rect(640, 480, Scale::Stretch, &view(true));
        assert_eq!((r.x, r.y, r.width, r.height), (0.0, 0.0, 640.0, 480.0));
    }

    #[test]
    fn output_pixels_show_points_of_the_view() {
        let lines = View { y: 8, height: 224, ..view(false) };
        // 1024×896 at (448, 92).
        let r = picture_rect(1920, 1080, Scale::Integer, &lines);
        assert_eq!(picture_point(&r, &lines, 448.0, 92.0), Some((0.0, 8.0)));
        assert_eq!(picture_point(&r, &lines, 448.0 + 4.0 * 10.5, 92.0 + 4.0 * 100.25), Some((10.5, 108.25)));
        assert_eq!(picture_point(&r, &lines, 447.0, 500.0), None, "left of the picture");
        assert_eq!(picture_point(&r, &lines, 1000.0, 92.0 + 896.0), None, "below it");
    }

    #[test]
    fn a_cropped_view_scales_by_what_it_shows() {
        // 224 lines fit 4x into 1080 (896), unlike the full 240 lines.
        let lines = View { y: 8, height: 224, ..view(false) };
        let r = picture_rect(1920, 1080, Scale::Integer, &lines);
        assert_eq!((r.width, r.height), (1024.0, 896.0));
        assert_eq!(window_size(3, &View { pixel_aspect: 8.0 / 7.0, ..lines }), (878, 672));
        assert_eq!(window_size(3, &view(true)), (878, 720));

        let both = View { x: 8, y: 8, width: 240, height: 224, pixel_aspect: 1.0 };
        let r = picture_rect(1920, 1080, Scale::Integer, &both);
        assert_eq!((r.width, r.height), (960.0, 896.0));
        assert_eq!((r.x, r.y), (480.0, 92.0));
        // 240 columns at 8:7 and 3x: 822.86 pixels.
        assert_eq!(window_size(3, &View { pixel_aspect: 8.0 / 7.0, ..both }), (823, 672));
        assert_eq!(window_size(2, &View { x: 8, width: 240, ..view(false) }), (480, 480));
    }
}
