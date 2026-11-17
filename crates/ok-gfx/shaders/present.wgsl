// Scale the visible part of the decoded frame into the output viewport.

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

// Full-screen triangle; uv (0,0) is the top-left corner of the viewport.
@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    var out: VsOut;
    out.pos = vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

struct Params {
    // Viewport size in pixels.
    output_size: vec2<f32>,
    // 0 = nearest, 1 = sharp bilinear.
    filter_mode: u32,
    // 1 if the target format is sRGB (values must be linearized before the store).
    srgb_target: u32,
    // Visible part of the frame: first column and line, then column and line counts.
    visible_origin: vec2<f32>,
    visible_size: vec2<f32>,
    // Size of the frame, which fills the top left of the texture.
    picture_size: vec2<f32>,
}

var<immediate> params: Params;

@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var nearest_sampler: sampler;
@group(0) @binding(2) var linear_sampler: sampler;

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let source_size = vec2<f32>(textureDimensions(src));
    let visible_size = params.visible_size;
    let texel = params.visible_origin + in.uv * visible_size;
    var color: vec4<f32>;
    if (params.filter_mode == 1u) {
        // Sharp bilinear: nearest-neighbour inside each texel, a short linear blend at the
        // texel edges whose width shrinks with the integer prescale.
        let scale = max(floor(params.output_size / visible_size), vec2<f32>(1.0));
        let region = vec2<f32>(0.5) - vec2<f32>(0.5) / scale;
        let center_dist = fract(texel) - vec2<f32>(0.5);
        let f = (center_dist - clamp(center_dist, -region, region)) * scale + vec2<f32>(0.5);
        // The texels around the frame, in a texture larger than it, hold no part of it: clamp
        // as at the edge of the texture.
        let at = clamp(floor(texel) + f, vec2<f32>(0.5), params.picture_size - vec2<f32>(0.5));
        color = textureSample(src, linear_sampler, at / source_size);
    } else {
        let at = clamp(texel, vec2<f32>(0.0), params.picture_size - vec2<f32>(0.5));
        color = textureSample(src, nearest_sampler, at / source_size);
    }
    if (params.srgb_target == 1u) {
        color = vec4<f32>(srgb_to_linear(color.rgb), 1.0);
    }
    return vec4<f32>(color.rgb, 1.0);
}
