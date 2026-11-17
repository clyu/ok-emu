// Decode a frame of 16-bit pixels into RGBA8 by looking each one up in a palette of packed
// RGBA8 words, which has an entry for every value a pixel can have.

@group(0) @binding(0) var index_tex: texture_2d<u32>;
@group(0) @binding(1) var<storage, read> palette: array<u32, 65536>;
@group(0) @binding(2) var out_tex: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(index_tex);
    if (id.x >= size.x || id.y >= size.y) {
        return;
    }
    let coord = vec2<i32>(id.xy);
    let index = textureLoad(index_tex, coord, 0).r;
    textureStore(out_tex, coord, unpack4x8unorm(palette[index]));
}
