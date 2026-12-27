//! Offscreen rendering on whatever Vulkan device is available (llvmpipe in CI): the GPU
//! palette decode + nearest scaling must reproduce the CPU conversion exactly.

use ok_gfx::{Filter, Frame, Renderer, RendererConfig, Scale, Source, View};

const SOURCE: Source = Source::new(256, 240);

fn palette() -> Vec<[u8; 3]> {
    (0..512u32).map(|i| [(i * 7) as u8, (i * 13 + 5) as u8, (i * 31 + 9) as u8]).collect()
}

fn frame() -> Vec<u16> {
    (0..256 * 240u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 23) as u16 & 0x1FF).collect()
}

/// A frame of the palette's colours.
fn shallow(pixels: &[u16], width: u32, height: u32) -> Frame<'_> {
    Frame { pixels, width, height, deep: false }
}

/// A renderer of the whole 256×240 source, with pixels 8:7 wide if `wide`.
fn renderer(w: u32, h: u32, filter: Filter, scale: Scale, wide: bool) -> Option<Renderer> {
    let view = View { pixel_aspect: if wide { 8.0 / 7.0 } else { 1.0 }, ..View::full(256, 240) };
    renderer_with(w, h, SOURCE, RendererConfig { filter, scale, ..RendererConfig::new(view) })
}

fn renderer_with(w: u32, h: u32, source: Source, config: RendererConfig) -> Option<Renderer> {
    match Renderer::new_offscreen(w, h, source, config) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("skipping: no usable Vulkan device ({e})");
            None
        }
    }
}

#[test]
fn identity_scale_is_pixel_exact() {
    let Some(mut r) = renderer(256, 240, Filter::Nearest, Scale::Stretch, false) else { return };
    eprintln!("device: {}", r.device_name());
    assert_eq!(r.present_mode(), None, "offscreen rendering has no swapchain");
    let pal = palette();
    r.set_palette(&pal);
    let frame = frame();
    // Draw a few times to exercise both frames in flight.
    for _ in 0..3 {
        r.draw(shallow(&frame, 256, 240)).unwrap();
    }
    let rgba = r.read_offscreen().unwrap();
    for (i, &px) in frame.iter().enumerate() {
        let [cr, cg, cb] = pal[usize::from(px)];
        let got = &rgba[i * 4..i * 4 + 4];
        assert_eq!(got, [cr, cg, cb, 0xFF], "pixel {} ({}, {})", i, i % 256, i / 256);
    }
}

#[test]
fn integer_scale_with_letterbox() {
    let Some(mut r) = renderer(600, 500, Filter::Nearest, Scale::Integer, false) else { return };
    let pal = palette();
    r.set_palette(&pal);
    let frame = frame();
    r.draw(shallow(&frame, 256, 240)).unwrap();
    let rgba = r.read_offscreen().unwrap();
    // 2x scale: 512x480 centred in 600x500 → offset (44, 10).
    let at = |x: usize, y: usize| &rgba[(y * 600 + x) * 4..(y * 600 + x) * 4 + 4];
    assert_eq!(at(0, 0), [0, 0, 0, 255], "letterbox must be black");
    assert_eq!(at(599, 499), [0, 0, 0, 255]);
    for &(sx, sy) in &[(0usize, 0usize), (255, 239), (100, 37), (17, 200)] {
        let [cr, cg, cb] = pal[usize::from(frame[sy * 256 + sx])];
        for (dx, dy) in [(0, 0), (1, 1)] {
            assert_eq!(at(44 + sx * 2 + dx, 10 + sy * 2 + dy), [cr, cg, cb, 255], "source ({sx}, {sy})");
        }
    }
}

#[test]
fn sharp_bilinear_with_wide_pixels_renders() {
    let Some(mut r) = renderer(1280, 960, Filter::SharpBilinear, Scale::Fit, true) else { return };
    r.set_palette(&palette());
    let frame = vec![0x30u16; 256 * 240];
    r.draw(shallow(&frame, 256, 240)).unwrap();
    let rgba = r.read_offscreen().unwrap();
    // A uniform frame stays uniform inside the picture area; the sides are letterboxed.
    let center = &rgba[(480 * 1280 + 640) * 4..(480 * 1280 + 640) * 4 + 4];
    let p = palette()[0x30];
    assert_eq!(center, [p[0], p[1], p[2], 255]);
    assert_eq!(&rgba[(480 * 1280) * 4..(480 * 1280) * 4 + 4], [0, 0, 0, 255]);
}

/// Render the test frame at 1x with nearest filtering into an output of the size of `view`
/// and check that output pixel (x, y) shows source pixel (x + `view.x`, y + `view.y`).
fn assert_cropped(view: View) {
    let (w, h, dx, dy) = (view.width as usize, view.height as usize, view.x as usize, view.y as usize);
    let config = RendererConfig { filter: Filter::Nearest, scale: Scale::Stretch, ..RendererConfig::new(view) };
    let Some(mut r) = renderer_with(view.width, view.height, SOURCE, config) else { return };
    let pal = palette();
    r.set_palette(&pal);
    let frame = frame();
    r.draw(shallow(&frame, 256, 240)).unwrap();
    let rgba = r.read_offscreen().unwrap();
    for y in 0..h {
        for x in 0..w {
            let [cr, cg, cb] = pal[usize::from(frame[(y + dy) * 256 + x + dx])];
            let i = (y * w + x) * 4;
            assert_eq!(&rgba[i..i + 4], [cr, cg, cb, 0xFF], "output ({x}, {y})");
        }
    }
}

#[test]
fn a_view_hides_the_lines_and_columns_outside_it() {
    assert_cropped(View { y: 8, height: 224, ..View::full(256, 240) });
    assert_cropped(View { x: 8, width: 240, ..View::full(256, 240) });
    assert_cropped(View { x: 8, y: 8, width: 240, height: 224, pixel_aspect: 1.0 });
}

/// A source of another size, whose pixels use the whole palette.
#[test]
fn sources_of_any_size_use_all_of_the_palette() {
    let source = Source::new(320, 224);
    let config =
        RendererConfig { filter: Filter::Nearest, scale: Scale::Stretch, ..RendererConfig::new(View::full(320, 224)) };
    let Some(mut r) = renderer_with(320, 224, source, config) else { return };
    let pal: Vec<[u8; 3]> = (0..=u16::MAX).map(|i| [(i >> 8) as u8, i as u8, (i >> 3) as u8]).collect();
    r.set_palette(&pal);
    let frame: Vec<u16> = (0..320 * 224u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 16) as u16).collect();
    for _ in 0..3 {
        r.draw(shallow(&frame, 320, 224)).unwrap();
    }
    let rgba = r.read_offscreen().unwrap();
    for (i, &px) in frame.iter().enumerate() {
        let [cr, cg, cb] = pal[usize::from(px)];
        assert_eq!(&rgba[i * 4..i * 4 + 4], [cr, cg, cb, 0xFF], "pixel ({}, {})", i % 320, i / 320);
    }
}

/// `frame` with every pixel repeated `kx` times across and every line `ky` times.
fn finer(frame: &[u16], kx: usize, ky: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(frame.len() * kx * ky);
    for line in frame.chunks(256) {
        let wide: Vec<u16> = line.iter().flat_map(|&px| std::iter::repeat_n(px, kx)).collect();
        for _ in 0..ky {
            out.extend_from_slice(&wide);
        }
    }
    out
}

/// A source whose frames can be finer: a frame of the usual size draws as with a source that
/// has no finer ones, after a finer frame as well, and a finer frame of repeated pixels draws
/// the same picture.
#[test]
fn finer_frames_fill_the_same_area() {
    let view = View { x: 8, y: 8, width: 240, height: 224, pixel_aspect: 8.0 / 7.0 };
    let pal = palette();
    let frame = frame();
    for filter in [Filter::Nearest, Filter::SharpBilinear] {
        let config = RendererConfig { filter, scale: Scale::Fit, ..RendererConfig::new(view) };
        let Some(mut plain) = renderer_with(822, 672, SOURCE, config) else { return };
        plain.set_palette(&pal);
        plain.draw(shallow(&frame, 256, 240)).unwrap();
        let expected = plain.read_offscreen().unwrap();

        let finer_source = Source { max_scale: [2, 2], ..SOURCE };
        let Some(mut r) = renderer_with(822, 672, finer_source, config) else { return };
        r.set_palette(&pal);
        // Another picture in the whole of the texture first: none of it may show after.
        let other: Vec<u16> = (0..512 * 480u32).map(|i| (i % 509) as u16).collect();
        r.draw(shallow(&other, 512, 480)).unwrap();
        r.draw(shallow(&frame, 256, 240)).unwrap();
        assert!(r.read_offscreen().unwrap() == expected, "{filter:?}: a usual frame after a finer one");
        if filter == Filter::Nearest {
            for (kx, ky) in [(2, 1), (1, 2), (2, 2)] {
                r.draw(shallow(&finer(&frame, kx, ky), 256 * kx as u32, 240 * ky as u32)).unwrap();
                assert!(r.read_offscreen().unwrap() == expected, "{filter:?}: {kx}x{ky} as fine");
            }
        }
    }
}

/// A frame with another number of columns fills the area of the usual ones, as one of a source
/// whose usual frames have that many, wider ones, does.
#[test]
fn frames_with_other_widths_fill_the_same_area() {
    let (pal, frame) = (palette(), frame());
    let usual = View { x: 0, y: 8, width: 320, height: 224, pixel_aspect: 0.8 };
    let wider = View { width: 256, pixel_aspect: 1.0, ..usual };
    for filter in [Filter::Nearest, Filter::SharpBilinear] {
        let draw = |source, view| {
            let config = RendererConfig { filter, scale: Scale::Fit, ..RendererConfig::new(view) };
            let mut r = renderer_with(700, 672, source, config)?;
            r.set_palette(&pal);
            r.draw(shallow(&frame, 256, 240)).unwrap();
            Some(r.read_offscreen().unwrap())
        };
        let Some(expected) = draw(SOURCE, wider) else { return };
        let source = Source { width: 320, max_scale: [1, 2], other_widths: &[256], ..SOURCE };
        assert!(draw(source, usual) == Some(expected), "{filter:?}");
    }
}

/// And one with another number of lines, more than any of the usual ones.
#[test]
fn frames_with_other_heights_fill_the_same_area() {
    let (pal, frame) = (palette(), frame());
    let draw = |source, view| {
        let mut r = renderer_with(640, 600, source, RendererConfig::new(view))?;
        r.set_palette(&pal);
        r.draw(shallow(&frame, 256, 240)).unwrap();
        Some(r.read_offscreen().unwrap())
    };
    let Some(expected) = draw(SOURCE, View { x: 8, y: 0, width: 240, height: 240, pixel_aspect: 0.8 }) else { return };
    let source = Source { height: 80, max_scale: [1, 2], other_heights: &[96, 240], ..SOURCE };
    let view = View { x: 8, y: 0, width: 240, height: 80, pixel_aspect: 0.8 / 3.0 };
    assert!(draw(source, view) == Some(expected));
}

/// Colours that a frame holds itself are those that a palette would give, for frames of any width.
#[test]
fn deep_frames_hold_their_colours() {
    let (pal, frame) = (palette(), frame());
    let source = Source { width: 128, max_scale: [2, 1], deep: true, ..SOURCE };
    let config = RendererConfig { filter: Filter::Nearest, ..RendererConfig::new(View::full(128, 240)) };
    let Some(mut r) = renderer_with(256, 480, source, config) else { return };
    r.set_palette(&pal);
    for (width, height) in [(128, 240), (256, 240)] {
        let pixels = &frame[..(width * height) as usize];
        let colours: Vec<u16> = pixels
            .iter()
            .map(|&px| pal[usize::from(px)])
            .flat_map(|[r, g, b]| [u16::from_le_bytes([r, g]), u16::from(b) | 0xA500])
            .collect();
        r.draw(shallow(pixels, width, height)).unwrap();
        let expected = r.read_offscreen().unwrap();
        r.draw(Frame { pixels: &colours, width, height, deep: true }).unwrap();
        assert!(r.read_offscreen().unwrap() == expected, "{width}");
        assert!(expected.iter().any(|&b| b != 0 && b != 255));
    }
}

#[test]
#[should_panic(expected = "none of")]
fn frames_of_other_sizes_are_refused() {
    let config = RendererConfig::new(View::full(256, 240));
    let Some(mut r) = renderer_with(256, 240, Source { max_scale: [2, 1], ..SOURCE }, config) else {
        panic!("none of the devices (skipping)");
    };
    r.draw(shallow(&vec![0; 256 * 480], 256, 480)).unwrap();
}
