//! The pixels of a batched visible line, from its background tiles and sprite row.
//!
//! [`Ppu::render_line`](super::Ppu::render_line) first makes the line's fetches, keeping the
//! pixels of each tile, and then combines them with the sprites here in one pass. Apart from
//! the fetches, the work is the same for every pixel, so with AVX2 it is done 32 pixels at a
//! time, colours included: a byte shuffle looks up 16 one-byte entries at once.

use super::WIDTH;
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "avx2"))))]
use super::{opaque_pixels, sprite_priority};

/// Bytes in [`LineTiles`].
pub(super) const LINE_TILE_BYTES: usize = 33 * 8;

/// The background pixels of the 33 tiles that a visible line shows parts of, leftmost first,
/// one per byte as in [`super::bg_pixels`]: pixel x of the line is byte `fine_x + x`.
pub(super) type LineTiles = [u8; LINE_TILE_BYTES];

/// What a line shows as byte masks (all ones or zero): the background and the sprites, in the
/// leftmost 8 pixels and in the others.
#[derive(Debug, Clone, Copy)]
pub(super) struct Shown {
    pub bg_left: u64,
    pub bg: u64,
    pub sprites_left: u64,
    pub sprites: u64,
}

/// The final pixels of a visible line into `out`, from its tiles, its fine X scroll and its
/// sprite row (as [`Ppu::build_sprite_row`](super::Ppu::build_sprite_row) makes it). `colors`
/// holds the colour of each palette index and `pairs` the background colours by pixel pairs
/// (see [`super::BgPairs`]). Returns whether sprite 0 hit.
#[inline(always)]
pub(super) fn compose_line(
    tiles: &LineTiles,
    fine_x: u8,
    row: &[u8; WIDTH],
    shown: Shown,
    colors: &[u16; 32],
    pairs: &[u32; 256],
    out: &mut [u16; WIDTH],
) -> bool {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        // Looking up 32 pixels at a time, this version has no use for the pairs.
        let _ = pairs;
        // SAFETY: the build enables AVX2 (see the cfg above), so the CPUs it runs on have it.
        unsafe { avx2::compose(tiles, fine_x, row, shown, colors, out) }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    compose_scalar(tiles, fine_x, row, shown, colors, pairs, out)
}

/// [`compose_line`] eight pixels at a time, without vector instructions: the background alone
/// two pixels per lookup, and the pixels one by one where sprites are.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "avx2"))))]
fn compose_scalar(
    tiles: &LineTiles,
    fine_x: u8,
    row: &[u8; WIDTH],
    shown: Shown,
    colors: &[u16; 32],
    pairs: &[u32; 256],
    out: &mut [u16; WIDTH],
) -> bool {
    let fine = usize::from(fine_x & 7);
    let mut hit = false;
    for (g, (out, row)) in out.chunks_exact_mut(8).zip(row.chunks_exact(8)).enumerate() {
        let x0 = 8 * g;
        let (bg_mask, sprite_mask) =
            if g == 0 { (shown.bg_left, shown.sprites_left) } else { (shown.bg, shown.sprites) };
        let bg = u64::from_le_bytes(tiles[fine + x0..fine + x0 + 8].try_into().expect("8 bytes")) & bg_mask;
        let tags = u64::from_le_bytes(row.try_into().expect("8 bytes")) & sprite_mask;
        if tags == 0 {
            // No sprite pixel here (the usual case). Byte 2k of `keys` is pixel 2k | pixel
            // 2k+1 << 4 (pixels < 16).
            let keys = (bg | bg >> 4).to_le_bytes();
            for (o, &key) in out.chunks_exact_mut(2).zip(keys.iter().step_by(2)) {
                let pair = pairs[usize::from(key)];
                o[0] = pair as u16;
                o[1] = (pair >> 16) as u16;
            }
        } else {
            let (bg, tags) = (opaque_pixels(bg).to_le_bytes(), tags.to_le_bytes());
            for (j, o) in out.iter_mut().enumerate() {
                hit |= tags[j] & 0x40 != 0 && bg[j] != 0 && x0 + j != 255;
                *o = colors[usize::from(sprite_priority(bg[j], tags[j]) & 0x1F)];
            }
        }
    }
    hit
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
mod avx2 {
    use std::arch::x86_64::{
        __m256i, _mm256_and_si256, _mm256_andnot_si256, _mm256_blendv_epi8, _mm256_cmpeq_epi8, _mm256_loadu_si256,
        _mm256_movemask_epi8, _mm256_or_si256, _mm256_permute2x128_si256, _mm256_permute4x64_epi64, _mm256_set1_epi8,
        _mm256_set1_epi64x, _mm256_setr_epi64x, _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_storeu_si256,
        _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
    };

    use super::{LineTiles, Shown, WIDTH};

    /// The 32 bytes of `bytes`.
    #[inline(always)]
    fn load(bytes: &[u8]) -> __m256i {
        let bytes: &[u8; 32] = bytes.try_into().expect("32 bytes");
        // SAFETY: the pointer is valid for reading 32 bytes, and the load needs no alignment.
        unsafe { _mm256_loadu_si256(bytes.as_ptr().cast()) }
    }

    /// Store `v` as the 16 pixels of `out`.
    #[inline(always)]
    fn store(out: &mut [u16], v: __m256i) {
        let out: &mut [u16; 16] = out.try_into().expect("16 pixels");
        // SAFETY: the pointer is valid for writing 32 bytes, and the store needs no alignment.
        unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), v) }
    }

    /// [`super::compose_line`], 32 pixels at a time.
    ///
    /// The final pixel is the colour of the background value or of the sprite entry, so each
    /// half of the colour is two lookups in 16-byte tables, which `vpshufb` makes for 32
    /// pixels at once, and a blend. The background table gives transparent values the
    /// backdrop colour, as [`super::super::BgPairs`] does, and the sprite one is indexed by
    /// the low four bits of the tags (the upper ones say nothing about the colour, and bit 7,
    /// which would select zero, is never set).
    #[inline]
    #[target_feature(enable = "avx2")]
    pub(super) fn compose(
        tiles: &LineTiles,
        fine_x: u8,
        row: &[u8; WIDTH],
        shown: Shown,
        colors: &[u16; 32],
        out: &mut [u16; WIDTH],
    ) -> bool {
        let fine = usize::from(fine_x & 7);
        let color = |i: usize| if i < 16 && i & 3 == 0 { colors[0] } else { colors[i] };
        let lo: [u8; 32] = std::array::from_fn(|i| color(i) as u8);
        let hi: [u8; 32] = std::array::from_fn(|i| (color(i) >> 8) as u8);
        // The background half of each table in both 128-bit lanes (vpshufb looks up within a
        // lane), and the sprite half.
        let (lo, hi) = (load(&lo), load(&hi));
        let (bg_lo, sprite_lo) = (_mm256_permute2x128_si256::<0x00>(lo, lo), _mm256_permute2x128_si256::<0x11>(lo, lo));
        let (bg_hi, sprite_hi) = (_mm256_permute2x128_si256::<0x00>(hi, hi), _mm256_permute2x128_si256::<0x11>(hi, hi));
        // The masks of the first 32 pixels (the leftmost 8 are the first quadword) and of
        // the others.
        let first = |left: u64, rest: u64| _mm256_setr_epi64x(left as i64, rest as i64, rest as i64, rest as i64);
        let (bg_first, bg_rest) = (first(shown.bg_left, shown.bg), _mm256_set1_epi64x(shown.bg as i64));
        let (sprites_first, sprites_rest) =
            (first(shown.sprites_left, shown.sprites), _mm256_set1_epi64x(shown.sprites as i64));
        let zero = _mm256_setzero_si256();
        let (pixel_bits, behind_bit, sprite0_bit) =
            (_mm256_set1_epi8(3), _mm256_set1_epi8(0x20), _mm256_set1_epi8(0x40));
        let bit_set = |v: __m256i, bit: __m256i| _mm256_cmpeq_epi8(_mm256_and_si256(v, bit), bit);
        let mut hits = 0u32;
        for (k, (out, row)) in out.chunks_exact_mut(32).zip(row.chunks_exact(32)).enumerate() {
            let x = 32 * k;
            let (bg_mask, sprite_mask) = if k == 0 { (bg_first, sprites_first) } else { (bg_rest, sprites_rest) };
            let bg = _mm256_and_si256(load(&tiles[fine + x..fine + x + 32]), bg_mask);
            let tags = _mm256_and_si256(load(row), sprite_mask);
            // The rules of super::sprite_priority, as byte masks.
            let bg_clear = _mm256_cmpeq_epi8(_mm256_and_si256(bg, pixel_bits), zero);
            let sprite_clear = _mm256_cmpeq_epi8(_mm256_and_si256(tags, pixel_bits), zero);
            let keep_bg = _mm256_or_si256(sprite_clear, _mm256_andnot_si256(bg_clear, bit_set(tags, behind_bit)));
            let hit = _mm256_andnot_si256(bg_clear, bit_set(tags, sprite0_bit));
            // Pixel 255 (bit 31 of the last mask) does not hit.
            hits |= (_mm256_movemask_epi8(hit) as u32) & if k == 7 { 0x7FFF_FFFF } else { !0 };
            let lo = _mm256_blendv_epi8(_mm256_shuffle_epi8(sprite_lo, tags), _mm256_shuffle_epi8(bg_lo, bg), keep_bg);
            let hi = _mm256_blendv_epi8(_mm256_shuffle_epi8(sprite_hi, tags), _mm256_shuffle_epi8(bg_hi, bg), keep_bg);
            // Interleaving the halves also works within lanes, so first put pixels 0-7 and
            // 8-15 in the low halves of the lanes, and 16-23 and 24-31 in the high ones.
            let (lo, hi) = (_mm256_permute4x64_epi64::<0xD8>(lo), _mm256_permute4x64_epi64::<0xD8>(hi));
            let (left, right) = out.split_at_mut(16);
            store(left, _mm256_unpacklo_epi8(lo, hi));
            store(right, _mm256_unpackhi_epi8(lo, hi));
        }
        hits != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The AVX2 version against the scalar one, on random lines with every combination of
    /// what is shown and every fine X.
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    #[test]
    fn avx2_composition_matches_the_scalar_one() {
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for round in 0..2000 {
            let tiles: LineTiles = std::array::from_fn(|_| (next() & 15) as u8);
            // Tags as build_sprite_row makes them: none, or 0x10 with the palette, the pixel
            // (1-3) and the priority and sprite 0 bits. Some lines have few sprite pixels.
            let density = round % 4;
            let row: [u8; WIDTH] = std::array::from_fn(|_| {
                let r = next();
                if r % 4 < density { 0x10 | (r >> 8) as u8 & 0x6C | (1 + (r >> 16) % 3) as u8 } else { 0 }
            });
            let colors: [u16; 32] = std::array::from_fn(|_| (next() & 0x1FF) as u16);
            let pairs = super::super::BgPairs::new(std::array::from_fn(|i| colors[i])).pairs;
            let bits = round % 16;
            let mask = |bit: u64| if bits & bit != 0 { !0u64 } else { 0 };
            let shown = Shown { bg_left: mask(1), bg: mask(2), sprites_left: mask(4), sprites: mask(8) };
            let fine_x = (round / 16 % 8) as u8;
            let (mut want, mut got) = ([0u16; WIDTH], [0u16; WIDTH]);
            let want_hit = compose_scalar(&tiles, fine_x, &row, shown, &colors, &pairs, &mut want);
            // SAFETY: the build enables AVX2, so the CPUs it runs on have it.
            let got_hit = unsafe { avx2::compose(&tiles, fine_x, &row, shown, &colors, &mut got) };
            assert_eq!(got, want, "round {round}");
            assert_eq!(got_hit, want_hit, "round {round}");
        }
    }

    /// Sprite 0 hits at x = 254 but not at x = 255, in both versions.
    #[test]
    fn sprite0_does_not_hit_at_the_last_pixel() {
        let tiles = [1u8; LINE_TILE_BYTES];
        let colors = [0u16; 32];
        let pairs = [0u32; 256];
        let all = Shown { bg_left: !0, bg: !0, sprites_left: !0, sprites: !0 };
        for (x, hits) in [(254, true), (255, false)] {
            let mut row = [0u8; WIDTH];
            row[x] = 0x51;
            let mut out = [0u16; WIDTH];
            assert_eq!(compose_scalar(&tiles, 0, &row, all, &colors, &pairs, &mut out), hits, "x {x}");
            assert_eq!(compose_line(&tiles, 0, &row, all, &colors, &pairs, &mut out), hits, "x {x}");
        }
    }
}
