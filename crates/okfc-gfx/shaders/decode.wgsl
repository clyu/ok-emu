// Decode a PPU frame (9-bit pixels: 6-bit colour + 3 emphasis bits) into RGBA8 using a
// 512-entry palette of packed RGBA8 words.

@group(0) @binding(0) var index_tex: texture_2d<u32>;
@group(0) @binding(1) var<storage, read> palette: array<u32, 512>;
@group(0) @binding(2) var out_tex: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= 256u || id.y >= 240u) {
        return;
    }
    let coord = vec2<i32>(id.xy);
    let index = textureLoad(index_tex, coord, 0).r & 511u;
    textureStore(out_tex, coord, unpack4x8unorm(palette[index]));
}
