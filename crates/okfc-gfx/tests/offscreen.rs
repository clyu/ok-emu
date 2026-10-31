//! Offscreen rendering on whatever Vulkan device is available (llvmpipe in CI): the GPU
//! palette decode + nearest scaling must reproduce the CPU conversion exactly.

use okfc_gfx::{Filter, Renderer, RendererConfig, Scale};

fn palette() -> Vec<[u8; 3]> {
    (0..512u32).map(|i| [(i * 7) as u8, (i * 13 + 5) as u8, (i * 31 + 9) as u8]).collect()
}

fn frame() -> Vec<u16> {
    (0..256 * 240u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 23) as u16 & 0x1FF).collect()
}

fn renderer(w: u32, h: u32, filter: Filter, scale: Scale, ntsc: bool) -> Option<Renderer> {
    let config = RendererConfig { filter, scale, ntsc_aspect: ntsc, ..RendererConfig::default() };
    match Renderer::new_offscreen(w, h, config) {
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
    let pal = palette();
    r.set_palette(&pal);
    let frame = frame();
    // Draw a few times to exercise both frames in flight.
    for _ in 0..3 {
        r.draw(&frame).unwrap();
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
    r.draw(&frame).unwrap();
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
fn sharp_bilinear_with_ntsc_aspect_renders() {
    let Some(mut r) = renderer(1280, 960, Filter::SharpBilinear, Scale::Fit, true) else { return };
    r.set_palette(&palette());
    let frame = vec![0x30u16; 256 * 240];
    r.draw(&frame).unwrap();
    let rgba = r.read_offscreen().unwrap();
    // A uniform frame stays uniform inside the picture area; the sides are letterboxed.
    let center = &rgba[(480 * 1280 + 640) * 4..(480 * 1280 + 640) * 4 + 4];
    let p = palette()[0x30];
    assert_eq!(center, [p[0], p[1], p[2], 255]);
    assert_eq!(&rgba[(480 * 1280) * 4..(480 * 1280) * 4 + 4], [0, 0, 0, 255]);
}
