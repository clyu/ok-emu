// Decode a frame of 16-bit pixels into RGBA8 by looking each one up in a palette of packed
// RGBA8 words, which has an entry for every value a pixel can have; or a deep one, whose pixels
// are two texels each: red and green, and blue.

@group(0) @binding(0) var index_tex: texture_2d<u32>;
@group(0) @binding(1) var<storage, read> palette: array<u32, 65536>;
@group(0) @binding(2) var out_tex: texture_storage_2d<rgba8unorm, write>;

// 1 if the frame is deep.
var<immediate> deep: u32;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(out_tex);
    if (id.x >= size.x || id.y >= size.y) {
        return;
    }
    let coord = vec2<i32>(id.xy);
    var color: u32;
    if (deep == 1u) {
        let first = vec2<i32>(2 * coord.x, coord.y);
        let blue = textureLoad(index_tex, first + vec2<i32>(1, 0), 0).r & 0xFFu;
        color = textureLoad(index_tex, first, 0).r | blue << 16u | 0xFF000000u;
    } else {
        color = palette[textureLoad(index_tex, coord, 0).r];
    }
    textureStore(out_tex, coord, unpack4x8unorm(color));
}
