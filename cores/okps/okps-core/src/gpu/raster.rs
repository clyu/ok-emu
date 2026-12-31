//! Drawing: triangles, rectangles and lines into VRAM.
//!
//! A triangle covers the dots whose place is on or right of its left edge and left of its right
//! one, and on or below its top and above its bottom. Colours and texture coordinates start from
//! the first vertex and change by the same amount from dot to dot and from line to line, in 12
//! bits of fraction.
//!
//! The dots of a line are drawn [`LANES`] at a time, by loops that the compiler makes vector
//! instructions of: the texels, their colours, then those of them that are written. Each is drawn by
//! itself only where a texture is read from the dots that are drawn.

use std::cmp::Ordering;
use std::ops::Range;

use super::{Gpu, HEIGHT, Texture, WIDTH};

/// A vertex, moved by the drawing offset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Vertex {
    pub x: i32,
    pub y: i32,
    pub u: u8,
    pub v: u8,
    pub rgb: u32,
}

/// How a primitive's dots get their colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub textured: bool,
    /// The texture's colours are multiplied by the primitive's.
    pub modulated: bool,
    /// The colour changes from vertex to vertex.
    pub shaded: bool,
    /// Dots are mixed with those behind them: all without a texture, those that the texture marks
    /// with one.
    pub blended: bool,
    pub dithered: bool,
}

/// The kinds of texture, for the drawing loops: none, of 4, 8 and 16 bits a texel.
const PLAIN: u8 = 0;
const CLUT4: u8 = 1;
const CLUT8: u8 = 2;
const DIRECT: u8 = 3;

/// The dots drawn at a time.
const LANES: usize = 16;

/// A halfword for each of them.
type Dots = [u16; LANES];

/// The dots of line `y` from `from` to `to` (not included). In this order, eight of them are made at once of
/// vectors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub(super) struct Span {
    from: i16,
    to: i16,
    y: i32,
}

/// Room for as many as a primitive has: those of a triangle, or of a quadrilateral's two and then of both together.
pub(super) fn no_spans() -> Box<[Span]> {
    vec![Span::default(); 3 * HEIGHT].into()
}

/// Puts those of a parallelogram's two triangles together into `out`; how many there are. On a line that both are on,
/// one starts where the other ends, as they share a side.
fn joined(first: &[Span], second: &[Span], out: &mut [Span]) -> usize {
    let (mut a, mut b, mut count) = (0, 0, 0);
    while let (Some(&p), Some(&q)) = (first.get(a), second.get(b)) {
        out[count] = match p.y.cmp(&q.y) {
            Ordering::Less => p,
            Ordering::Greater => q,
            Ordering::Equal => {
                debug_assert!(p.to == q.from || q.to == p.from, "{p:?}, {q:?}");
                Span { from: p.from.min(q.from), to: p.to.max(q.to), y: p.y }
            }
        };
        (a, b) = (a + usize::from(p.y <= q.y), b + usize::from(q.y <= p.y));
        count += 1;
    }
    for rest in [&first[a..], &second[b..]] {
        out[count..][..rest.len()].copy_from_slice(rest);
        count += rest.len();
    }
    count
}

/// [`Gpu::paint`] for a style.
type Paint = fn(&mut Gpu, &[Span], &Gradients);

/// The texels of a small rectangle that is as large as they are ([`Gpu::draw_tile`]).
#[derive(Debug, Clone, Copy)]
struct Tile {
    /// The leftmost of their columns in the page, and how many there are.
    column: usize,
    count: usize,
    /// The first dot of a line has the rightmost one.
    back: bool,
}

/// [`Gpu::paint_tile`] for a style.
type PaintTile = fn(&mut Gpu, &[Span], &Gradients, Tile);

/// How many lines ahead [`Gpu::fetch`] is asked for: of tiles, which take few cycles a line, and of all else.
const TILE_AHEAD: usize = 4;
const SPANS_AHEAD: usize = 2;

/// Bits of fraction of colours and texture coordinates.
const FRACTION: u32 = 12;

static DITHER: [[i8; 4]; 4] = [[-4, 0, -3, 1], [2, -2, 3, -1], [-3, 1, -4, 0], [3, -1, 2, -2]];

/// Limits a channel with [`CHANNEL_FRACTION`]: the sum with it stops at the end of 16 bits, which is where 256
/// would be, and the difference then at 0.
const LIMIT: u16 = 0xF000;

/// Bits of fraction of a dot's channels until they are put together: a texel's 5 bits times a colour's 8 have
/// as many, and 16 bits have room for the product.
const CHANNEL_FRACTION: u32 = 4;

/// [`DITHER`] added to [`LIMIT`], for [`LANES`] dots from one of the first four columns on.
static DITHERS: [[u16; LANES + 3]; 4] = {
    let mut dithers = [[0; LANES + 3]; 4];
    let mut i = 0;
    while i < 4 * (LANES + 3) {
        let (line, column) = (i / (LANES + 3), i % (LANES + 3));
        dithers[line][column] = LIMIT.wrapping_add_signed((DITHER[line][column % 4] as i16) << CHANNEL_FRACTION);
        i += 1;
    }
    dithers
};

/// Masks of which the first half is set: from `LANES - n` on are those of the first `n` of [`LANES`] dots.
static FIRST: [u16; 2 * LANES] = {
    let mut first = [0; 2 * LANES];
    let mut i = 0;
    while i < LANES {
        first[i] = 0xFFFF;
        i += 1;
    }
    first
};

/// A colour of 8 bits a channel as VRAM holds it.
#[inline(always)]
pub fn to_15(rgb: u32) -> u16 {
    (rgb >> 3 & 0x1F | rgb >> 6 & 0x3E0 | rgb >> 9 & 0x7C00) as u16
}

/// `front` over `back` as mode `mode` mixes them: half of each, their sum, their difference, or
/// the back and a quarter of the front.
#[inline(always)]
pub fn blend(back: u16, front: u16, mode: u8) -> u16 {
    let (b, f) = (u32::from(back & 0x7FFF), u32::from(front & 0x7FFF));
    let sum = |f: u32| {
        let sum = b + f;
        let carry = (sum - ((b ^ f) & 0x8421)) & 0x8420;
        (sum - carry) | (carry - (carry >> 5))
    };
    let out = match mode {
        0 => (b & f) + (((b ^ f) & 0x7BDE) >> 1),
        1 => sum(f),
        2 => {
            let diff = b + 0x10_8420 - f;
            let borrow = (diff - ((b ^ f) & 0x8420)) & 0x10_8420;
            (diff - borrow) & (borrow - (borrow >> 5))
        }
        _ => sum(f >> 2 & 0x1CE7),
    };
    out as u16 & 0x7FFF
}

/// Where a vertex is. They are in the order from top to bottom.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    y: i32,
    x: i32,
}

/// Bits of fraction of how far an edge goes to the right from a line to the next.
///
/// That is rounded down, so after at most 511 lines a place is less than 511 / (1 << 20) of a dot left
/// of where the edge is. An edge that is not on a dot is at least 1 / 511 right of the last one, as its
/// height is what divides: the least dot that is not left of it stays the same.
const EDGE_FRACTION: u32 = 20;

/// Where an edge of a triangle is on the lines drawn, one after the other: at the least `x` not left of it.
#[derive(Debug, Clone, Copy)]
struct Edge {
    /// Where it starts, and how far right of that it is.
    x: i32,
    past: i32,
    step: i32,
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
impl Edge {
    /// The place on this line; the edge is at the next one drawn then.
    #[inline(always)]
    fn next(&mut self) -> i32 {
        let x = self.x + (self.past.wrapping_add((1 << EDGE_FRACTION) - 1) >> EDGE_FRACTION);
        self.past = self.past.wrapping_add(self.step);
        x
    }
}

/// The edges from the first of each two points to the second, which is further down, on line `y` and every
/// `by` lines after it. They are less than 1024 dots and 512 lines apart. An edge is right only on its own
/// lines, from the first point's to the one before the second's.
#[inline(always)]
fn edges(ends: [(Point, Point); 3], y: i32, by: i32) -> [Edge; 3] {
    let (mut widths, mut heights) = ([0i32; 4], [1i32; 4]);
    for (i, (p, q)) in ends.iter().enumerate() {
        (widths[i], heights[i]) = ((q.x - p.x) << EDGE_FRACTION, q.y - p.y);
    }
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    let steps = {
        use std::arch::x86_64::{
            _mm_loadu_si128, _mm_storeu_si128, _mm256_cvtepi32_pd, _mm256_cvttpd_epi32, _mm256_div_pd, _mm256_floor_pd,
        };
        let mut steps = [0i32; 4];
        // SAFETY: the build enables AVX2 (see the cfg above); the loads read the 16 bytes of the arrays, and
        // the store writes those of `steps`, with no alignment.
        unsafe {
            let widths = _mm256_cvtepi32_pd(_mm_loadu_si128(widths.as_ptr().cast()));
            let heights = _mm256_cvtepi32_pd(_mm_loadu_si128(heights.as_ptr().cast()));
            let quotients = _mm256_floor_pd(_mm256_div_pd(widths, heights));
            _mm_storeu_si128(steps.as_mut_ptr().cast(), _mm256_cvttpd_epi32(quotients));
        }
        steps
    };
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    let steps: [i32; 4] = std::array::from_fn(|i| widths[i].div_euclid(heights[i].max(1)));
    std::array::from_fn(|i| {
        let (p, step) = (ends[i].0, steps[i]);
        Edge { x: p.x, past: step.wrapping_mul(y - p.y), step: step.wrapping_mul(by) }
    })
}

/// For each set of eight lanes, as the bits of its number, those of the set, the first one first.
#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
static LANES_OF: [[u8; 8]; 256] = {
    let mut lanes = [[0; 8]; 256];
    let mut set = 0;
    while set < 256 {
        let (mut lane, mut count) = (0, 0);
        while lane < 8 {
            if set >> lane & 1 != 0 {
                lanes[set][count] = lane as u8;
                count += 1;
            }
            lane += 1;
        }
        set += 1;
    }
    lanes
};

/// Puts the dots of a triangle on `lines`, of which every `by`th is drawn, into `spans`, without the lines that
/// have none; how many dots and lines that makes. There is a span for each line drawn at least, and for as many
/// more as make their number a multiple of eight.
///
/// `edges`: the one from the triangle's top to its bottom, and those that meet on line `middle`, all from the
/// first line on. `sides`: the least column that is drawn, and the one after the last.
///
/// Which edge is on the left, and whether a line has dots, are as good as random, and not to be a matter of
/// branches.
#[inline(always)]
fn spans_between(
    spans: &mut [Span],
    edges: [Edge; 3],
    lines: Range<i32>,
    by: i32,
    middle: i32,
    sides: (i32, i32),
) -> (i32, usize) {
    let mut count = 0;
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{
            _mm_add_epi32, _mm_cvtsi128_si32, _mm_loadl_epi64, _mm_shuffle_epi32, _mm256_add_epi32, _mm256_and_si256,
            _mm256_blend_epi16, _mm256_blendv_epi8, _mm256_castsi256_ps, _mm256_castsi256_si128, _mm256_cmpgt_epi32,
            _mm256_cvtepu8_epi32, _mm256_extracti128_si256, _mm256_max_epi32, _mm256_min_epi32, _mm256_movemask_ps,
            _mm256_mullo_epi32, _mm256_permute2x128_si256, _mm256_permutevar8x32_epi32, _mm256_set1_epi32,
            _mm256_setr_epi32, _mm256_setzero_si256, _mm256_slli_epi32, _mm256_srai_epi32, _mm256_storeu_si256,
            _mm256_sub_epi32, _mm256_unpackhi_epi32, _mm256_unpacklo_epi32,
        };
        // SAFETY: the build enables AVX2 (see the cfg above); the load reads the 8 bytes of a row of `LANES_OF`, and
        // the stores write the 64 bytes of `out`, with no alignment.
        unsafe {
            let all = |v: i32| _mm256_set1_epi32(v);
            let lanes = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
            let x = edges.map(|e| all(e.x));
            let mut past = edges.map(|e| {
                let first = all(e.past.wrapping_add((1 << EDGE_FRACTION) - 1));
                _mm256_add_epi32(first, _mm256_mullo_epi32(all(e.step), lanes))
            });
            let further = edges.map(|e| all(e.step.wrapping_mul(8)));
            let mut y = _mm256_add_epi32(all(lines.start), _mm256_mullo_epi32(all(by), lanes));
            let mut dots = _mm256_setzero_si256();
            for _ in lines.clone().step_by(8 * by as usize) {
                let at = |n: usize| _mm256_add_epi32(x[n], _mm256_srai_epi32::<{ EDGE_FRACTION as i32 }>(past[n]));
                let (long, short) = (at(0), _mm256_blendv_epi8(at(2), at(1), _mm256_cmpgt_epi32(all(middle), y)));
                let from = _mm256_max_epi32(_mm256_min_epi32(long, short), all(sides.0));
                let to = _mm256_min_epi32(_mm256_max_epi32(long, short), all(sides.1));
                let drawn = _mm256_and_si256(_mm256_cmpgt_epi32(to, from), _mm256_cmpgt_epi32(all(lines.end), y));
                dots = _mm256_add_epi32(dots, _mm256_and_si256(_mm256_sub_epi32(to, from), drawn));

                // The lines with dots move to the front, and the next ones go over what is after them.
                let set = _mm256_movemask_ps(_mm256_castsi256_ps(drawn)) as usize;
                let order = _mm256_cvtepu8_epi32(_mm_loadl_epi64(LANES_OF[set].as_ptr().cast()));
                let columns = _mm256_blend_epi16::<0xAA>(from, _mm256_slli_epi32::<16>(to));
                let columns = _mm256_permutevar8x32_epi32(columns, order);
                let numbers = _mm256_permutevar8x32_epi32(y, order);
                let (a, b) = (_mm256_unpacklo_epi32(columns, numbers), _mm256_unpackhi_epi32(columns, numbers));
                let out: &mut [Span; 8] = spans[count..].first_chunk_mut().expect("there is room for eight");
                let out = out.as_mut_ptr().cast();
                _mm256_storeu_si256(out, _mm256_permute2x128_si256::<0x20>(a, b));
                _mm256_storeu_si256(out.add(1), _mm256_permute2x128_si256::<0x31>(a, b));
                count += set.count_ones() as usize;

                for (past, further) in past.iter_mut().zip(further) {
                    *past = _mm256_add_epi32(*past, further);
                }
                y = _mm256_add_epi32(y, all(8 * by));
            }
            let four = _mm_add_epi32(_mm256_castsi256_si128(dots), _mm256_extracti128_si256::<1>(dots));
            let two = _mm_add_epi32(four, _mm_shuffle_epi32::<0b1110>(four));
            (_mm_cvtsi128_si32(_mm_add_epi32(two, _mm_shuffle_epi32::<1>(two))), count)
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    {
        let ([mut long, mut upper, mut lower], mut dots) = (edges, 0);
        for y in lines.step_by(by as usize) {
            let (long, upper, lower) = (long.next(), upper.next(), lower.next());
            let short = if y < middle { upper } else { lower };
            let (from, to) = (long.min(short).max(sides.0), long.max(short).min(sides.1));
            let drawn = from < to;
            spans[count] = Span { from: from as i16, to: to as i16, y };
            count += usize::from(drawn);
            dots += if drawn { to - from } else { 0 };
        }
        (dots, count)
    }
}

/// Values that change evenly over a primitive: red, green, blue, and the texture's coordinates.
#[derive(Debug, Clone, Copy)]
struct Gradients {
    at: [i32; 5],
    dx: [i32; 5],
    dy: [i32; 5],
    origin: (i32, i32),
}

impl Gradients {
    fn flat(v: &Vertex) -> Self {
        Self { at: channels(v).map(|c| c << FRACTION), dx: [0; 5], dy: [0; 5], origin: (v.x, v.y) }
    }

    /// Those that give each vertex its values. `area` is twice the triangle's.
    ///
    /// All fits in 32 bits, whose division takes a fraction of the time of 64: the vertices are less than
    /// 1024 dots and 512 lines apart, and 2 * 255 * 1023 << 12 is less than 1 << 31.
    fn over(v: &[Vertex; 3], area: i32) -> Self {
        let [a, b, c] = v.each_ref().map(channels);
        let ((x1, y1), (x2, y2)) = ((v[1].x - v[0].x, v[1].y - v[0].y), (v[2].x - v[0].x, v[2].y - v[0].y));
        let mut out = Self::flat(&v[0]);
        let mut sums = [0; 12];
        for i in 0..5 {
            let (d1, d2) = (b[i] - a[i], c[i] - a[i]);
            sums[i] = (d1 * y2 - d2 * y1) << FRACTION;
            sums[i + 5] = (d2 * x1 - d1 * x2) << FRACTION;
            out.at[i] += 1 << (FRACTION - 1);
        }
        let slopes = divided(&sums, area);
        out.dx.copy_from_slice(&slopes[..5]);
        out.dy.copy_from_slice(&slopes[5..10]);
        out
    }

    /// The values at a dot.
    #[inline(always)]
    fn values(&self, x: i32, y: i32) -> [i32; 5] {
        let (x, y) = (x - self.origin.0, y - self.origin.1);
        std::array::from_fn(|i| {
            self.at[i].wrapping_add(self.dx[i].wrapping_mul(x)).wrapping_add(self.dy[i].wrapping_mul(y))
        })
    }

    /// Whether they give all dots the values that `other` does.
    fn goes_on_in(&self, other: &Self) -> bool {
        self.dx == other.dx && self.dy == other.dy && self.values(other.origin.0, other.origin.1) == other.at
    }

    /// The texel at a dot: its column and line.
    #[inline(always)]
    fn texel(&self, x: i32, y: i32) -> [u8; 2] {
        let (x, y) = (x - self.origin.0, y - self.origin.1);
        [3, 4].map(|i| {
            let v = self.at[i].wrapping_add(self.dx[i].wrapping_mul(x)).wrapping_add(self.dy[i].wrapping_mul(y));
            (v >> FRACTION) as u8
        })
    }
}

/// The whole parts of the quotients of `values` and `by`, which is not 0.
#[inline(always)]
fn divided(values: &[i32; 12], by: i32) -> [i32; 12] {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{
            _mm_loadu_si128, _mm_storeu_si128, _mm256_cvtepi32_pd, _mm256_cvttpd_epi32, _mm256_div_pd, _mm256_set1_pd,
        };
        // Four at a time, with 52 bits of fraction: a quotient that is no whole number is at least
        // 1 / `by` away from one, and rounding moves it by less than 1 / (`by` << 22).
        let mut out = [0; 12];
        for (out, values) in out.as_chunks_mut::<4>().0.iter_mut().zip(values.as_chunks::<4>().0) {
            // SAFETY: the build enables AVX2 (see the cfg above); the load reads the 16 bytes of four
            // values, and the store writes those of four results, with no alignment.
            unsafe {
                let values = _mm256_cvtepi32_pd(_mm_loadu_si128(values.as_ptr().cast()));
                let quotients = _mm256_div_pd(values, _mm256_set1_pd(by.into()));
                _mm_storeu_si128(out.as_mut_ptr().cast(), _mm256_cvttpd_epi32(quotients));
            }
        }
        out
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    values.map(|v| v / by)
}

/// The colour of a dot with these values.
#[inline(always)]
fn values_8(values: &[i32; 5]) -> [i32; 3] {
    [values[0], values[1], values[2]].map(|c| c >> FRACTION)
}

fn channels(v: &Vertex) -> [i32; 5] {
    [v.rgb & 0xFF, v.rgb >> 8 & 0xFF, v.rgb >> 16 & 0xFF, u32::from(v.u), u32::from(v.v)].map(|c| c as i32)
}

/// The texels of dots next to each other in a texture of 4 bits a texel, where they are so near each other that
/// they are in a strip of [`STRIP_LINES`] lines and [`STRIP_COLUMNS`] columns: a line of it fits in a register,
/// from which all dots get theirs at once, in place of a read of memory for each. Most textures are drawn about
/// as large as they are, or larger, and along their lines.
#[derive(Debug, Clone, Copy)]
struct Strip {
    /// How many of [`LANES`] dots, the first not counted, are so near for sure: less than 0 if a texture window
    /// moves the texels.
    reach: i32,
    /// How far the texel of each dot is from the first one's, right and down.
    moved: [[i32; 2]; LANES],
    /// The texture's first halfword in VRAM.
    page: usize,
    /// How far the second to the last line that texels may be on are from the first one, in halfwords.
    lines: [usize; STRIP_LINES - 1],
}

const STRIP_LINES: usize = 4;
/// They start with a halfword, that is at one of every four columns.
const STRIP_COLUMNS: usize = 32;
/// The halfwords of a line of it.
const STRIP_WIDTH: usize = STRIP_COLUMNS / 4;

impl Strip {
    /// That of no dots.
    const NONE: Self = Self { reach: -1, moved: [[0; 2]; LANES], page: 0, lines: [0; STRIP_LINES - 1] };

    fn new(t: &Texture, g: &Gradients) -> Self {
        if (t.window_and, t.window_or) != ((0xFF, 0xFF), (0, 0)) {
            return Self::NONE;
        }
        let last = LANES as u32 - 1;
        let step = [g.dx[3], g.dx[4]];
        // With a way of whole texels at most, they are no further apart than that, wherever the first one is.
        let [right, down] = [STRIP_COLUMNS - 4, STRIP_LINES - 1].map(|texels| (texels as u32) << FRACTION);
        let reach = |way: u32, step: i32| match step.unsigned_abs() {
            step if step <= way / last => last,
            step => way / step,
        };
        let below = (step[1].unsigned_abs().min(down) * last).div_ceil(1 << FRACTION) as usize;
        Self {
            reach: reach(right, step[0]).min(reach(down, step[1])) as i32,
            moved: std::array::from_fn(|i| step.map(|d| d.wrapping_mul(i as i32))),
            page: t.page.1 * WIDTH + t.page.0,
            lines: std::array::from_fn(|n| below.min(n + 1) * WIDTH),
        }
    }

    /// The numbers of the colours of the first `count` dots, [`LANES`] at most, and others after them, or `None`
    /// if they are not near enough, or on both sides of the texture's edge. `at`: where the first one's texel is.
    #[inline(always)]
    fn numbers(&self, vram: &[u16; WIDTH * HEIGHT], at: [i32; 2], count: usize) -> Option<[u8; LANES]> {
        /// The bits of a place in a texture, which has 256 columns and lines.
        const PLACE: i32 = (256 << FRACTION) - 1;
        let last = count.min(LANES) - 1;
        if last as i32 > self.reach {
            return None;
        }
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            use std::arch::x86_64::{
                _mm_add_epi32, _mm_and_si128, _mm_blendv_epi8, _mm_cvtsi128_si64, _mm_loadl_epi64, _mm_loadu_si128,
                _mm_min_epi32, _mm_set1_epi8, _mm_set1_epi32, _mm_setr_epi32, _mm_slli_epi16, _mm_srli_epi16,
                _mm_srli_epi64, _mm_storeu_si128, _mm_sub_epi32, _mm256_add_epi16, _mm256_add_epi32,
                _mm256_blendv_epi8, _mm256_broadcastd_epi32, _mm256_broadcastsi128_si256, _mm256_broadcastw_epi16,
                _mm256_castsi128_si256, _mm256_castsi256_si128, _mm256_extracti128_si256, _mm256_inserti128_si256,
                _mm256_mullo_epi16, _mm256_mullo_epi32, _mm256_packs_epi16, _mm256_packs_epi32,
                _mm256_permutevar8x32_epi32, _mm256_set1_epi16, _mm256_set1_epi32, _mm256_setr_epi16,
                _mm256_setr_epi32, _mm256_shuffle_epi8, _mm256_srai_epi32, _mm256_srli_epi16,
            };
            let mut out = [0; LANES];
            // SAFETY: the build enables AVX2 (see the cfg above). The loads read the 8 bytes of `at` and of one of
            // `moved`, and 16 bytes of `strip` from its start on and from each of `lines`, of which none is more than
            // the last, 16 bytes before its end; the store writes the 16 bytes of `out`; none needs an alignment.
            unsafe {
                let first = _mm_and_si128(_mm_loadl_epi64(at.as_ptr().cast()), _mm_set1_epi32(PLACE));
                let end = _mm_add_epi32(first, _mm_loadl_epi64(self.moved[last].as_ptr().cast()));
                if _mm_cvtsi128_si64(end) & !(i64::from(PLACE) << 32 | i64::from(PLACE)) != 0 {
                    return None;
                }
                // The strip starts at the least column and line, those of the first dot or of the last.
                let least = _mm_min_epi32(first, end);
                let corner = _mm_cvtsi128_si64(least) as usize;
                let (column, line) = (corner as u32 >> FRACTION, corner >> (32 + FRACTION));
                let start = self.page + line * WIDTH + column as usize / 4;
                let strip = vram.get(start..start + self.lines[STRIP_LINES - 2] + STRIP_WIDTH)?;
                let whole = _mm_setr_epi32(!((4 << FRACTION) - 1), !((1 << FRACTION) - 1), 0, 0);
                let first = _mm_sub_epi32(first, _mm_and_si128(least, whole));

                // Each dot's column and line in the strip. The lines are in 16 bits, and in the order that the
                // columns get into as they are packed.
                let step = self.moved[1];
                let columns = |lanes| {
                    let moved = _mm256_mullo_epi32(_mm256_set1_epi32(step[0]), lanes);
                    _mm256_srai_epi32::<{ FRACTION as i32 }>(_mm256_add_epi32(_mm256_broadcastd_epi32(first), moved))
                };
                let columns = _mm256_packs_epi32(
                    columns(_mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7)),
                    columns(_mm256_setr_epi32(8, 9, 10, 11, 12, 13, 14, 15)),
                );
                let lanes = _mm256_setr_epi16(0, 1, 2, 3, 8, 9, 10, 11, 4, 5, 6, 7, 12, 13, 14, 15);
                let moved = _mm256_mullo_epi16(_mm256_set1_epi16(step[1] as i16), lanes);
                let lines = _mm256_add_epi16(_mm256_broadcastw_epi16(_mm_srli_epi64::<32>(first)), moved);
                let lines = _mm256_srli_epi16::<{ FRACTION as i32 }>(lines);
                let both = _mm256_packs_epi16(columns, lines);
                let both = _mm256_permutevar8x32_epi32(both, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7));
                let (columns, lines) = (_mm256_castsi256_si128(both), _mm256_extracti128_si256::<1>(both));

                // The byte that has it, of each of the lines, then of its own.
                let line = |n: usize| _mm_loadu_si128(strip.as_ptr().add(n).cast());
                let two = |a, b| _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(a), b);
                let nibble = _mm_set1_epi8(0xF);
                let bytes = _mm256_broadcastsi128_si256(_mm_and_si128(_mm_srli_epi16::<1>(columns), nibble));
                let of_even = _mm256_shuffle_epi8(two(line(0), line(self.lines[1])), bytes);
                let of_odd = _mm256_shuffle_epi8(two(line(self.lines[0]), line(self.lines[2])), bytes);
                let is_odd = _mm256_broadcastsi128_si256(_mm_slli_epi16::<7>(lines));
                let of_two = _mm256_blendv_epi8(of_even, of_odd, is_odd);
                let (upper, lower) = (_mm256_castsi256_si128(of_two), _mm256_extracti128_si256::<1>(of_two));
                let pairs = _mm_blendv_epi8(upper, lower, _mm_slli_epi16::<6>(lines));
                let numbers = _mm_blendv_epi8(pairs, _mm_srli_epi16::<4>(pairs), _mm_slli_epi16::<7>(columns));
                _mm_storeu_si128(out.as_mut_ptr().cast(), _mm_and_si128(numbers, nibble));
            }
            Some(out)
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        {
            let first = at.map(|v| v & PLACE);
            let end = [0, 1].map(|i| first[i] + self.moved[last][i]);
            if end.iter().any(|v| v & !PLACE != 0) {
                return None;
            }
            let [left, top] = [0, 1].map(|i| first[i].min(end[i]) as usize >> FRACTION);
            let start = self.page + top * WIDTH + left / 4;
            let strip = vram.get(start..start + self.lines[STRIP_LINES - 2] + STRIP_WIDTH)?;
            Some(self.moved.map(|moved| {
                let [column, line] = [0, 1].map(|i| first[i].wrapping_add(moved[i]) as usize >> FRACTION);
                // The dots after the last one may have none in the strip.
                let (column, line) = (column.wrapping_sub(left & !3), line.wrapping_sub(top) % STRIP_LINES);
                let line = if line == 0 { 0 } else { self.lines[line - 1] };
                (strip[line + column / 4 % STRIP_WIDTH] >> (4 * (column % 4)) & 0xF) as u8
            }))
        }
    }
}

impl Gpu {
    /// Whether lines of this parity are left out, as the field shown has them: 0 or 1, or 2 if
    /// none is. The next field takes the place of the one shown as soon as the picture ends: the
    /// BIOS draws what is behind its logo once in the odd field and once in the vertical blanking
    /// after it, which covers all lines on a console.
    pub(super) fn skipped_field(&self) -> i32 {
        if !self.lines_doubled() || self.draw_to_display {
            return 2;
        }
        let ended = self.video.line >= self.video.shown_lines.1;
        i32::from(self.shows_odd_lines != ended)
    }

    /// The lines of a primitive from `top` to `bottom` (not included) that are drawn, which are in the drawing
    /// area: from the first of them on, and how far each is from the next, 2 if a field is left out.
    fn lines_drawn(&self, top: i32, bottom: i32) -> (Range<i32>, i32) {
        let lines = top.max(self.area.1)..bottom.min(self.area.3 + 1);
        match self.skipped_field() {
            2 => (lines, 1),
            skipped => (lines.start + i32::from(lines.start & 1 == skipped)..lines.end, 2),
        }
    }

    /// The dots of a triangle in the drawing area, of which `spans` gets the lines: how many dots and lines, and the
    /// values of the dots.
    #[inline(always)]
    fn cover(&self, spans: &mut [Span], v: &[Vertex; 3], style: Style) -> Option<(u32, usize, Gradients)> {
        let spread = |a: i32, b: i32, c: i32| a.max(b).max(c) - a.min(b).min(c);
        if spread(v[0].x, v[1].x, v[2].x) >= 1024 || spread(v[0].y, v[1].y, v[2].y) >= 512 {
            return None;
        }
        let area = (v[1].x - v[0].x) * (v[2].y - v[0].y) - (v[2].x - v[0].x) * (v[1].y - v[0].y);
        if area == 0 {
            return None;
        }
        // Their order is as good as random: it is not to be a matter of branches.
        let [p, q, r] = v.each_ref().map(|v| Point { y: v.y, x: v.x });
        let ((p, q), r) = ((p.min(q), p.max(q)), r);
        let (a, r) = (p.min(r), p.max(r));
        let (b, c) = (q.min(r), q.max(r));
        let (lines, by) = self.lines_drawn(a.y, c.y);
        let edges = edges([(a, c), (a, b), (b, c)], lines.start, by);
        let sides = (self.area.0, self.area.2 + 1);
        let (dots, count) = spans_between(spans, edges, lines, by, b.y, sides);
        if count == 0 {
            // It is outside the drawing area, or so small or thin that it lies between the dots: so are up to
            // half of the triangles in some frames of games.
            return None;
        }
        let gradients = if style.textured || style.shaded { Gradients::over(v, area) } else { Gradients::flat(&v[0]) };
        Some((dots as u32, count, gradients))
    }

    /// Draws a triangle; how many dots and lines it covers in the drawing area.
    pub(super) fn draw_triangle(&mut self, v: &[Vertex; 3], style: Style) -> (u32, u32) {
        let mut spans = std::mem::take(&mut self.spans);
        let covered = self.cover(&mut spans, v, style);
        if let Some((_, count, gradients)) = &covered {
            self.draw_spans(&spans[..*count], gradients, style);
        }
        self.spans = spans;
        covered.map_or((0, 0), |(dots, count, _)| (dots, count as u32))
    }

    /// Draws a quadrilateral: a triangle of its first three vertices, and then one of its last three; how many dots
    /// and lines these cover in the drawing area, together.
    ///
    /// Programs draw flat pictures so too, most of all flipped ones, which rectangles cannot be. If the two are parts
    /// of one plane, each of its lines is drawn in one go in place of two.
    pub(super) fn draw_quadrilateral(&mut self, v: &[Vertex; 4], style: Style) -> (u32, u32) {
        let ([upper @ .., _], [_, lower @ ..]) = (v, v);
        let goes_on = |of: fn(&Vertex) -> i32| of(&v[0]) + of(&v[3]) == of(&v[1]) + of(&v[2]);
        if !(goes_on(|v| v.x) && goes_on(|v| v.y) && goes_on(|v| v.u.into()) && goes_on(|v| v.v.into())) {
            let (first, second) = (self.draw_triangle(upper, style), self.draw_triangle(lower, style));
            return (first.0 + second.0, first.1 + second.1);
        }
        self.draw_parallelogram(v, style)
    }

    /// The same where the vertices are the corners of a parallelogram, and so are their texels.
    #[inline(never)]
    fn draw_parallelogram(&mut self, v: &[Vertex; 4], style: Style) -> (u32, u32) {
        let ([upper @ .., _], [_, lower @ ..]) = (v, v);
        let mut spans = std::mem::take(&mut self.spans);
        let (first, others) = spans.split_at_mut(HEIGHT);
        let (second, both) = others.split_at_mut(HEIGHT);
        let covered = [self.cover(first, upper, style), self.cover(second, lower, style)];
        let together = match &covered {
            // The second may have dots of the first for its texels.
            [Some((_, a, g)), Some((_, b, other))]
                if g.goes_on_in(other) && !(style.textured && self.draws_on_texture()) =>
            {
                let count = joined(&first[..*a], &second[..*b], both);
                Some((&both[..count], g))
            }
            _ => None,
        };
        if let Some((lines, g)) = together {
            let upright = lines.iter().all(|line| (line.from, line.to) == (lines[0].from, lines[0].to));
            if !upright || !self.draw_tile(lines, g, style) {
                self.draw_spans(lines, g, style);
            }
        } else {
            for (covered, spans) in covered.iter().zip([first, second]) {
                if let Some((_, count, g)) = covered {
                    self.draw_spans(&spans[..*count], g, style);
                }
            }
        }
        self.spans = spans;
        covered.iter().flatten().fold((0, 0), |sum, (dots, count, _)| (sum.0 + dots, sum.1 + *count as u32))
    }

    /// Draws a rectangle of `width` by `height` dots at `v`; how many dots and lines are in the
    /// drawing area.
    pub(super) fn draw_rectangle(&mut self, v: &Vertex, width: i32, height: i32, style: Style) -> (u32, u32) {
        let (from, to) = (v.x.max(self.area.0), (v.x + width).min(self.area.2 + 1));
        if from >= to {
            return (0, 0);
        }
        let (lines, by) = self.lines_drawn(v.y, v.y + height);
        let lines = lines.step_by(by as usize);
        if !style.textured && !style.blended && self.mask_check == 0 {
            // Programs draw text with a rectangle for each dot, for which all that follows is a long way.
            let (colour, width) = (to_15(v.rgb) | self.mask_set, (to - from) as usize);
            let mut drawn = 0;
            for y in lines {
                let at = y as usize % HEIGHT * WIDTH + from as usize;
                if width == 1 {
                    self.vram[at] = colour;
                } else {
                    self.vram[at..][..width].fill(colour);
                }
                drawn += 1;
            }
            return (drawn * width as u32, drawn);
        }
        // Texels come in pairs: a flipped one starts with the odd one, on the right.
        let v = &if self.flip.0 { Vertex { u: v.u | 1, ..*v } } else { *v };
        let mut gradients = Gradients::flat(v);
        gradients.dx[3] = if self.flip.0 { -1 } else { 1 } << FRACTION;
        gradients.dy[4] = if self.flip.1 { -1 } else { 1 } << FRACTION;
        let mut spans = std::mem::take(&mut self.spans);
        let mut count = 0;
        for y in lines {
            spans[count] = Span { from: from as i16, to: to as i16, y };
            count += 1;
        }
        if !self.draw_tile(&spans[..count], &gradients, style) {
            self.draw_spans(&spans[..count], &gradients, style);
        }
        self.spans = spans;
        ((to - from) as u32 * count as u32, count as u32)
    }

    /// Draws the line from `a` to `b`, both ends included; how many dots it has.
    pub(super) fn draw_line(&mut self, a: &Vertex, b: &Vertex, style: Style) -> u32 {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        if dx.abs() >= 1024 || dy.abs() >= 512 {
            return 0;
        }
        // It is drawn from left to right, a step a dot along its longer side.
        let (a, b) = if dx < 0 { (b, a) } else { (a, b) };
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let (flat, steps) = (dx >= dy.abs(), dx.max(dy.abs()));
        // It starts a little before the middle of a dot.
        let less = step_of(dx.min(dy.abs()), steps);
        let (step_x, down) = if flat { (DOT, less) } else { (less, DOT) };
        let step_y = if dy < 0 { -down } else { down };
        let start = |v: i32| i64::from(v) * DOT + DOT / 2;
        let mut x = start(a.x) - 1024;
        let mut y = start(a.y) - if dy < 0 { 1024 } else { 0 };
        let (ca, cb) = (channels(a), channels(b));
        let mut colour: [i32; 3] = std::array::from_fn(|i| (ca[i] << FRACTION) + (1 << (FRACTION - 1)));
        let mut change = [0; 3];
        // Most lines have one colour, and a few dots: that is worked out once for all places of the dithering.
        let mut fronts = [[0; 4]; 4];
        if style.shaded {
            change = std::array::from_fn(|i| ((cb[i] - ca[i]) << FRACTION) / steps.max(1));
        } else {
            fronts = colours_of(colour.map(|c| c >> FRACTION), style.dithered);
        }
        // Most lines hide what is behind them. A read of it takes longer than all else: the dots of a steep
        // line are far apart in memory.
        let covers = !style.blended && self.mask_check == 0;
        let area = self.area;
        let inside = |x: i32, y: i32| (area.0..=area.2).contains(&x) && (area.1..=area.3).contains(&y);
        let whole = inside(a.x, a.y) && inside(b.x, b.y);
        let skipped = self.skipped_field();
        let mut left = steps + 1;
        let mut by = 1;
        if !flat && skipped != 2 {
            // Every second of its dots is on a line that is left out.
            if a.y & 1 == skipped {
                (x, y, left) = (x + step_x, y + step_y, left - 1);
                colour.iter_mut().zip(change).for_each(|(c, d)| *c += d);
            }
            by = 2;
        }
        while left > 0 {
            let (px, py) = ((x >> 32) as i32, (y >> 32) as i32);
            if py & 1 != skipped && (whole || inside(px, py)) {
                let front = if !style.shaded {
                    fronts[(py & 3) as usize][(px & 3) as usize]
                } else {
                    let rgb = colour.map(|c| c >> FRACTION);
                    if style.dithered { dithered(rgb, px, py) } else { packed(rgb) }
                };
                let at = py as usize % HEIGHT * WIDTH + px as usize % WIDTH;
                if covers {
                    self.vram[at] = front | self.mask_set;
                } else {
                    let back = self.vram[at];
                    if back & self.mask_check == 0 {
                        let front = if style.blended { blend(back, front, self.blend_mode) } else { front };
                        self.vram[at] = front | self.mask_set;
                    }
                }
            }
            x += step_x * i64::from(by);
            y += step_y * i64::from(by);
            if style.shaded {
                colour.iter_mut().zip(change).for_each(|(c, d)| *c += d * by);
            }
            left -= by;
        }
        steps as u32 + 1
    }

    /// Draws the dots of `spans`.
    fn draw_spans(&mut self, spans: &[Span], g: &Gradients, style: Style) {
        self.painter(Self::simpler(style, g))(self, spans, g);
    }

    /// The style without what changes nothing.
    #[inline(always)]
    fn simpler(style: Style, g: &Gradients) -> Style {
        // A colour of $80 leaves texels as they are, but for dithering.
        let unchanged = !style.shaded && !style.dithered && values_8(&g.at) == [0x80; 3];
        Style { modulated: style.modulated && !unchanged, ..style }
    }

    /// Draws a rectangle, whose lines are `spans`, if it is one of the small ones that programs put most of their flat
    /// pictures together of: up to [`LANES`] columns, with as many texels, which may be flipped. Whether it is.
    fn draw_tile(&mut self, spans: &[Span], g: &Gradients, style: Style) -> bool {
        const NEXT: i32 = 1 << FRACTION;
        let (Some(&Span { from, to, y }), Some(last)) = (spans.first(), spans.last()) else { return true };
        let (t, count) = (&self.texture, (to - from) as usize);
        let whole = (t.window_and, t.window_or) == ((0xFF, 0xFF), (0, 0));
        let in_rows = g.dx[3].abs() == NEXT && (g.dx[4], g.dy[3]) == (0, 0) && g.dy[4].abs() == NEXT;
        if !style.textured || style.shaded || count > LANES || !whole || !in_rows {
            return false;
        }
        // Beyond the last column and line of the page, on either side, it starts again, and so does VRAM.
        let [[u, v], [_, end]] = [y, last.y].map(|y| g.texel(from.into(), y).map(usize::from));
        let back = g.dx[3] < 0;
        let column = if back { (u + 1).wrapping_sub(count) } else { u };
        if column > 256 - count || v.abs_diff(end) != (last.y - y) as usize {
            return false;
        }
        // The halfwords that are read of each line, and the lines. None may be one of the rectangle's dots: a line's
        // texels are all read before its dots are drawn.
        let texels = 4 >> t.depth.min(2);
        let left = t.page.0 + column / texels;
        let right = left + LANES / texels;
        let (top, bottom) = (t.page.1 + v.min(end), t.page.1 + v.max(end));
        let apart = right < from as usize || left >= to as usize || bottom < y as usize || top > last.y as usize;
        if !apart || right >= WIDTH || last.y as usize == HEIGHT - 1 {
            return false;
        }
        self.tile_painter(Self::simpler(style, g))(self, spans, g, Tile { column, count, back });
        true
    }

    /// What draws tiles of this style.
    fn tile_painter(&self, style: Style) -> PaintTile {
        macro_rules! by_kind {
            ($m:expr, $b:expr, $d:expr) => {
                match self.texture.depth {
                    0 => Self::paint_tile::<CLUT4, $m, $b, $d>,
                    1 => Self::paint_tile::<CLUT8, $m, $b, $d>,
                    _ => Self::paint_tile::<DIRECT, $m, $b, $d>,
                }
            };
        }
        match (style.modulated, style.blended, style.modulated && style.dithered) {
            (false, false, _) => by_kind!(false, false, false),
            (false, true, _) => by_kind!(false, true, false),
            (true, false, false) => by_kind!(true, false, false),
            (true, false, true) => by_kind!(true, false, true),
            (true, true, false) => by_kind!(true, true, false),
            (true, true, true) => by_kind!(true, true, true),
        }
    }

    /// What draws the dots of primitives of this style.
    fn painter(&self, style: Style) -> Paint {
        let kind = match (style.textured, self.texture.depth) {
            (false, _) => PLAIN,
            (_, 0) => CLUT4,
            (_, 1) => CLUT8,
            _ => DIRECT,
        };
        // What does not matter for a kind of primitive is made the same, for fewer loops.
        let modulated = style.textured && style.modulated;
        let shaded = style.shaded && (modulated || !style.textured);
        let dithered = style.dithered && (shaded || modulated);
        macro_rules! by_kind {
            ($m:expr, $s:expr, $b:expr, $d:expr) => {
                match kind {
                    PLAIN => Self::paint::<PLAIN, false, $s, $b, $d>,
                    CLUT4 => Self::paint::<CLUT4, $m, $s, $b, $d>,
                    CLUT8 => Self::paint::<CLUT8, $m, $s, $b, $d>,
                    _ => Self::paint::<DIRECT, $m, $s, $b, $d>,
                }
            };
        }
        macro_rules! by_blend {
            ($m:expr, $s:expr, $d:expr) => {
                if style.blended { by_kind!($m, $s, true, $d) } else { by_kind!($m, $s, false, $d) }
            };
        }
        match (modulated, shaded, dithered) {
            (false, false, _) => by_blend!(false, false, false),
            (false, true, false) => by_blend!(false, true, false),
            (false, true, true) => by_blend!(false, true, true),
            (true, false, false) => by_blend!(true, false, false),
            (true, false, true) => by_blend!(true, false, true),
            (true, true, false) => by_blend!(true, true, false),
            (true, true, true) => by_blend!(true, true, true),
        }
    }

    /// Draws the dots of `spans`, [`LANES`] at a time, or one by one where that is not the same.
    fn paint<const KIND: u8, const MODULATED: bool, const SHADED: bool, const BLENDED: bool, const DITHERED: bool>(
        &mut self,
        spans: &[Span],
        g: &Gradients,
    ) {
        match self.blend_mode {
            0 if BLENDED => self.paint_as::<KIND, MODULATED, SHADED, BLENDED, DITHERED, 0>(spans, g),
            1 if BLENDED => self.paint_as::<KIND, MODULATED, SHADED, BLENDED, DITHERED, 1>(spans, g),
            2 if BLENDED => self.paint_as::<KIND, MODULATED, SHADED, BLENDED, DITHERED, 2>(spans, g),
            _ => self.paint_as::<KIND, MODULATED, SHADED, BLENDED, DITHERED, 3>(spans, g),
        }
    }

    /// Draws a tile, whose lines are `lines`, all dots of a line at once.
    fn paint_tile<const KIND: u8, const MODULATED: bool, const BLENDED: bool, const DITHERED: bool>(
        &mut self,
        lines: &[Span],
        g: &Gradients,
        tile: Tile,
    ) {
        match self.blend_mode {
            0 if BLENDED => self.paint_tile_as::<KIND, MODULATED, BLENDED, DITHERED, 0>(lines, g, tile),
            1 if BLENDED => self.paint_tile_as::<KIND, MODULATED, BLENDED, DITHERED, 1>(lines, g, tile),
            2 if BLENDED => self.paint_tile_as::<KIND, MODULATED, BLENDED, DITHERED, 2>(lines, g, tile),
            _ => self.paint_tile_as::<KIND, MODULATED, BLENDED, DITHERED, 3>(lines, g, tile),
        }
    }

    #[inline(always)]
    fn paint_tile_as<
        const KIND: u8,
        const MODULATED: bool,
        const BLENDED: bool,
        const DITHERED: bool,
        const MODE: u8,
    >(
        &mut self,
        lines: &[Span],
        g: &Gradients,
        Tile { column, count, back }: Tile,
    ) {
        let colours = if KIND == CLUT4 { Colours::new(&self.texture.clut) } else { Colours::default() };
        let rgb = values_8(&g.at).map(|c| [(c & 0xFF) as u16; LANES]);
        let (check, set, page) = (self.mask_check, self.mask_set, self.texture.page);
        let written: &Dots = FIRST[LANES - count..].first_chunk().expect("as many again");
        let texels = match KIND {
            CLUT4 => 4,
            CLUT8 => 2,
            _ => 1,
        };
        let texels_at = page.1 * WIDTH + page.0 + column / texels;
        let up = g.dy[4] < 0;
        for &Span { from, y, .. } in lines {
            let [_, v] = g.texel(from.into(), y);
            let texels_at = texels_at + usize::from(v) * WIDTH;
            let at = y as usize % HEIGHT * WIDTH + from as usize;
            let soon = TILE_AHEAD * WIDTH;
            self.fetch(at + soon);
            self.fetch(if up { texels_at.wrapping_sub(soon) } else { texels_at + soon });
            let row = &self.vram[texels_at..];
            let texels = match KIND {
                CLUT4 => {
                    let &[a, b, c, d, e] = row.first_chunk().expect("a tile is not at VRAM's end");
                    let (low, by) = (four([a, b, c, d]), 4 * (column % 4));
                    let numbers = nibbles(low >> by | u64::from(e) << 1 << (63 - by));
                    colours.of_bytes(if back { reversed(numbers, count) } else { numbers })
                }
                CLUT8 => {
                    let clut = &self.texture.clut;
                    let &[a, b, c, d, e, f, g, h, last] = row.first_chunk().expect("a tile is not at VRAM's end");
                    // The numbers of the colours in general registers, the first in the lowest bits: they are taken
                    // from there sooner than from a vector or from memory.
                    let mut numbers = [four([a, b, c, d]), four([e, f, g, h])];
                    if column % 2 != 0 {
                        numbers = [numbers[0] >> 8 | numbers[1] << 56, numbers[1] >> 8 | u64::from(last) << 56];
                    }
                    // Most pictures of 8 bits a texel have large parts that are clear.
                    if numbers == [0; 2] && clut[0] == 0 {
                        continue;
                    }
                    if back {
                        let all = u128::from(numbers[0]) | u128::from(numbers[1]) << 64;
                        let all = (all << (8 * (LANES - count))).swap_bytes();
                        numbers = [all as u64, (all >> 64) as u64];
                    }
                    gather(count, |i| clut[usize::from((numbers[i / 8] >> (8 * (i % 8))) as u8)])
                }
                _ => {
                    let texels: Dots = *row.first_chunk().expect("a tile is not at VRAM's end");
                    if back { std::array::from_fn(|i| texels[count.wrapping_sub(i + 1) % LANES]) } else { texels }
                }
            };
            let dither: &Dots = DITHERS[(y & 3) as usize][(from & 3) as usize..].first_chunk().expect("three more");
            let dots: &mut Dots = self.vram[at..].first_chunk_mut().expect("a tile is not at VRAM's end");
            *dots = mixed::<KIND, MODULATED, BLENDED, DITHERED, MODE>(&texels, dots, &rgb, dither, written, check, set);
        }
    }

    #[inline(always)]
    fn paint_as<
        const KIND: u8,
        const MODULATED: bool,
        const SHADED: bool,
        const BLENDED: bool,
        const DITHERED: bool,
        const MODE: u8,
    >(
        &mut self,
        spans: &[Span],
        g: &Gradients,
    ) {
        let (check, set) = (self.mask_check, self.mask_set);
        let colours = if KIND == CLUT4 { Colours::new(&self.texture.clut) } else { Colours::default() };
        let mut rgb = values_8(&g.at).map(|c| [(c & 0xFF) as u16; LANES]);
        // Most of what programs draw flat has texels that need no strip.
        let straight = self.texels_are_straight(g);
        let strip = if KIND == CLUT4 && !straight { Strip::new(&self.texture, g) } else { Strip::NONE };
        let near = self.may_draw_beyond() || KIND != PLAIN && self.draws_on_texture();
        for (n, &Span { from, to, y }) in spans.iter().enumerate() {
            if let Some(soon) = spans.get(n + SPANS_AHEAD) {
                self.fetch(soon.y as usize % HEIGHT * WIDTH + soon.from as usize);
            }
            let (from, to) = (i32::from(from), i32::from(to));
            let line = y as usize % HEIGHT * WIDTH;
            let (at, count) = (line + from as usize, (to - from) as usize);
            if KIND == PLAIN && !SHADED && !BLENDED && check == 0 {
                let colour = [packed(values_8(&g.at)) | set; LANES];
                let whole = self.vram[at..][..count].as_chunks_mut().0;
                whole.fill(colour);
                let (at, left) = (at + LANES * whole.len(), count % LANES);
                if let Some(dots) = self.vram[at..].first_chunk_mut::<LANES>() {
                    // Chance has it how many are left: the branches of a loop would mostly go wrong.
                    let written: &Dots = FIRST[LANES - left..].first_chunk().expect("as many again");
                    *dots = std::array::from_fn(|i| colour[i] & written[i] | dots[i] & !written[i]);
                } else {
                    self.vram[at..][..left].fill(colour[0]);
                }
                continue;
            }
            if near {
                // The last dots written together may be beyond the last column: those stay as they are.
                let fits = at + count.next_multiple_of(LANES) <= WIDTH * HEIGHT;
                let on_texture = || self.texture_has(line, from as usize, count) && self.may_read_line(y, from, g);
                if !fits || KIND != PLAIN && on_texture() {
                    self.dots_one_by_one::<KIND, MODULATED, SHADED, BLENDED, DITHERED>(from..to, y, g);
                    continue;
                }
            }
            let dither: &Dots = DITHERS[(y & 3) as usize][(from & 3) as usize..].first_chunk().expect("three more");
            let mut values = g.values(from, y);
            for done in (0..count).step_by(LANES) {
                let left = count - done;
                let texels = match KIND {
                    PLAIN => [0; LANES],
                    _ => self.texels::<KIND>(&values, g, left, &colours, &strip),
                };
                if SHADED {
                    for i in 0..3 {
                        for lane in 0..LANES {
                            let c = values[i].wrapping_add(g.dx[i].wrapping_mul(lane as i32)) >> FRACTION;
                            rgb[i][lane] = (c & 0xFF) as u16;
                        }
                    }
                }
                let dots: &mut Dots = self.vram[at + done..].first_chunk_mut().expect("they fit");
                let written: &Dots = FIRST[LANES - left.min(LANES)..].first_chunk().expect("as many again");
                *dots =
                    mixed::<KIND, MODULATED, BLENDED, DITHERED, MODE>(&texels, dots, &rgb, dither, written, check, set);
                for (value, d) in values.iter_mut().zip(g.dx) {
                    *value = value.wrapping_add(d.wrapping_mul(LANES as i32));
                }
            }
        }
    }

    /// Has the processor bring the dots from `at` on into its cache, if there are any, while others are drawn: lines
    /// are too far apart in memory for it to foresee that they will be needed.
    #[inline(always)]
    fn fetch(&self, at: usize) {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: the instruction, which every such processor has, changes nothing that the program sees, and
        // takes any address.
        unsafe {
            use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
            _mm_prefetch::<_MM_HINT_T0>(self.vram.as_ptr().wrapping_add(at).cast());
        }
        #[cfg(not(target_arch = "x86_64"))]
        let _ = at;
    }

    /// Whether dots that are written together with the last ones of a line of the drawing area may be
    /// beyond VRAM's end.
    #[inline(always)]
    fn may_draw_beyond(&self) -> bool {
        self.area.3 as usize == HEIGHT - 1 && self.area.2 as usize > WIDTH - LANES
    }

    /// Whether the texture's page has some of the drawing area's dots.
    #[inline(always)]
    fn draws_on_texture(&self) -> bool {
        let (left, top, right, bottom) = self.area;
        let (y, lines) = (self.texture.page.1, (bottom - top + 1).max(0) as usize);
        let to = |a: usize, b: usize| b.wrapping_sub(a) % HEIGHT;
        (to(y, top as usize) < 256 || to(top as usize, y) < lines)
            && self.texture_has(y * WIDTH, left as usize, (right - left + 1).max(0) as usize)
    }

    /// Whether the texture's page has some of the `count` dots from column `from` on of the line that
    /// starts at `line`: what is drawn there may then be read for the dots after it.
    #[inline(always)]
    fn texture_has(&self, line: usize, from: usize, count: usize) -> bool {
        let (x, y) = self.texture.page;
        let width = 64 << self.texture.depth.min(2);
        let to = |a: usize, b: usize| b.wrapping_sub(a) % WIDTH;
        (line / WIDTH).wrapping_sub(y) % HEIGHT < 256 && (to(x, from) < width || to(from, x) < count)
    }

    /// Whether the texels of a span of line `y`, which starts at column `from`, may be on that line too: no other
    /// dots change while it is drawn.
    #[inline(always)]
    fn may_read_line(&self, y: i32, from: i32, g: &Gradients) -> bool {
        let t = &self.texture;
        let [_, v] = g.texel(from, y);
        let v = usize::from(v & t.window_and.1 | t.window_or.1);
        g.dx[4] != 0 || (t.page.1 + v) % HEIGHT == y as usize % HEIGHT
    }

    /// Whether each dot of a line has the texel to the right of that of the dot before it.
    #[inline(always)]
    fn texels_are_straight(&self, g: &Gradients) -> bool {
        let t = &self.texture;
        (g.dx[3], g.dx[4]) == (1 << FRACTION, 0) && (t.window_and.0, t.window_or.0) == (0xFF, 0)
    }

    /// The texels of `count` dots, [`LANES`] at most, from the one with the values `values` on, with
    /// others after them.
    #[inline(always)]
    fn texels<const KIND: u8>(
        &self,
        values: &[i32; 5],
        g: &Gradients,
        count: usize,
        colours: &Colours,
        strip: &Strip,
    ) -> Dots {
        let (u, v) = (values[3] >> FRACTION, values[4] >> FRACTION);
        let t = &self.texture;
        if self.texels_are_straight(g)
            && let Some(texels) = self.texels_from::<KIND>(u as u8, v as u8, count, colours)
        {
            return texels;
        }
        if KIND == CLUT4
            && let Some(numbers) = strip.numbers(&self.vram, [values[3], values[4]], count)
        {
            return colours.of_bytes(numbers);
        }
        // Where they all are is worked out before any is read: a loop with the reads in it is not made
        // vector instructions of.
        let page = (t.page.0 as u32, t.page.1 as u32);
        let (and, or) =
            ([t.window_and.0, t.window_and.1].map(u32::from), [t.window_or.0, t.window_or.1].map(u32::from));
        let (mut columns, mut places) = ([0; LANES], [0; LANES]);
        for lane in 0..LANES {
            let at = |i: usize| (values[i].wrapping_add(g.dx[i].wrapping_mul(lane as i32)) >> FRACTION) as u32;
            let (u, v) = (at(3) & and[0] | or[0], at(4) & and[1] | or[1]);
            let halfword = match KIND {
                CLUT4 => u >> 2,
                CLUT8 => u >> 1,
                _ => u,
            };
            columns[lane] = u as u16;
            places[lane] = (page.1 + v) % HEIGHT as u32 * WIDTH as u32 + (page.0 + halfword) % WIDTH as u32;
        }
        let halfwords = gather(count, |i| self.vram[places[i] as usize % (WIDTH * HEIGHT)]);
        match KIND {
            CLUT4 => colours.of(std::array::from_fn(|i| halfwords[i] >> (4 * (columns[i] & 3)) & 0xF)),
            CLUT8 => {
                let numbers: Dots = std::array::from_fn(|i| halfwords[i] >> (8 * (columns[i] & 1)) & 0xFF);
                gather(count, |i| t.clut[usize::from(numbers[i] as u8)])
            }
            _ => halfwords,
        }
    }

    /// The `count` texels, [`LANES`] at most, from (`u`, `v`) of the page to the right, with others
    /// after them, or `None` if they are not one after the other in VRAM.
    #[inline(always)]
    fn texels_from<const KIND: u8>(&self, u: u8, v: u8, count: usize, colours: &Colours) -> Option<Dots> {
        let t = &self.texture;
        let (u, v) = (usize::from(u), usize::from(v & t.window_and.1 | t.window_or.1));
        if u + count.min(LANES) > 256 {
            return None;
        }
        let line: &[u16; WIDTH] = self.vram[(t.page.1 + v) % HEIGHT * WIDTH..].first_chunk().expect("a line");
        Some(match KIND {
            CLUT4 => {
                let &[a, b, c, d, e] = line.get(t.page.0 + u / 4..)?.first_chunk()?;
                let (first, by) = (four([a, b, c, d]), 4 * (u % 4));
                colours.of_bytes(nibbles(first >> by | u64::from(e) << 1 << (63 - by)))
            }
            CLUT8 => {
                let halfwords: &[u16; LANES / 2 + 1] = line.get(t.page.0 + u / 2..)?.first_chunk()?;
                let mut numbers = [0; LANES + 2];
                for (pair, h) in numbers.as_chunks_mut().0.iter_mut().zip(halfwords) {
                    *pair = h.to_le_bytes();
                }
                // Most pictures of 8 bits a texel have large parts that are clear.
                if numbers == [0; LANES + 2] && t.clut[0] == 0 {
                    return Some([0; LANES]);
                }
                let numbers: &[u8; LANES] = numbers[u % 2..].first_chunk()?;
                gather(count, |i| t.clut[usize::from(numbers[i])])
            }
            _ => *line.get(t.page.0 + u..)?.first_chunk()?,
        })
    }

    /// Draws the dots of the columns `columns` of line `y`, each when those before it are in VRAM.
    #[inline(never)]
    fn dots_one_by_one<
        const KIND: u8,
        const MODULATED: bool,
        const SHADED: bool,
        const BLENDED: bool,
        const DITHERED: bool,
    >(
        &mut self,
        columns: Range<i32>,
        y: i32,
        g: &Gradients,
    ) {
        let line = y as usize % HEIGHT * WIDTH;
        let (check, set, mode) = (self.mask_check, self.mask_set, self.blend_mode);
        for x in columns {
            let values = g.values(x, y);
            let rgb = values_8(&values);
            let front = if KIND == PLAIN {
                if DITHERED { dithered(rgb, x, y) } else { packed(rgb) }
            } else {
                self.texel::<KIND>((values[3] >> FRACTION) as u8, (values[4] >> FRACTION) as u8)
            };
            let at = line + x as usize;
            let back = self.vram[at];
            if (KIND == PLAIN || front != 0) && back & check == 0 {
                let mut out = front;
                if KIND != PLAIN && MODULATED {
                    out = modulate::<DITHERED>(front, rgb, x, y);
                }
                if BLENDED && (KIND == PLAIN || front & 0x8000 != 0) {
                    out = blend(back, out, mode) | front & 0x8000;
                }
                self.vram[at] = out | set;
            }
        }
    }

    /// The texture's dot at (`u`, `v`) of its page.
    #[inline(always)]
    fn texel<const KIND: u8>(&self, u: u8, v: u8) -> u16 {
        let t = &self.texture;
        let u = u & t.window_and.0 | t.window_or.0;
        let v = v & t.window_and.1 | t.window_or.1;
        let line = (t.page.1 + usize::from(v)) % HEIGHT * WIDTH;
        let halfword = |column: u8| self.vram[line + (t.page.0 + usize::from(column)) % WIDTH];
        match KIND {
            CLUT4 => t.clut[usize::from(halfword(u >> 2) >> (4 * (u & 3)) & 0xF)],
            CLUT8 => t.clut[usize::from(halfword(u >> 1) >> (8 * (u & 1)) & 0xFF)],
            _ => halfword(u),
        }
    }
}

/// Halfwords in one, the first in its lowest bits.
#[inline(always)]
fn four(h: [u16; 4]) -> u64 {
    u64::from(h[0]) | u64::from(h[1]) << 16 | u64::from(h[2]) << 32 | u64::from(h[3]) << 48
}

/// What `of` gives for the first `count` dots, and maybe for more. They are put together in registers:
/// written to memory one by one, a processor waits long for all of them at once.
#[inline(always)]
fn gather(count: usize, of: impl Fn(usize) -> u16) -> Dots {
    let mut fours = [0; LANES / 4];
    for (n, v) in fours.iter_mut().enumerate() {
        let i = 4 * n;
        if i < count {
            *v = four([of(i), of(i + 1), of(i + 2), of(i + 3)]);
        }
    }
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{_mm256_set_epi64x, _mm256_storeu_si256};
        let mut out = [0; LANES];
        let [a, b, c, d] = fours;
        // SAFETY: the build enables AVX2 (see the cfg above); the store writes the 32 bytes of `out`,
        // with no alignment.
        unsafe {
            let all = _mm256_set_epi64x(d as i64, c as i64, b as i64, a as i64);
            _mm256_storeu_si256(out.as_mut_ptr().cast(), all);
        }
        out
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    std::array::from_fn(|i| (fours[i / 4] >> (16 * (i % 4))) as u16)
}

/// The first 16 colours of the table, their lower and their upper bytes.
#[derive(Debug, Clone, Copy, Default)]
struct Colours([[u8; 16]; 2]);

impl Colours {
    fn new(clut: &[u16; 256]) -> Self {
        Self([0, 8].map(|by| std::array::from_fn(|i| (clut[i] >> by) as u8)))
    }

    /// The colours with these numbers, each less than 16.
    #[inline(always)]
    fn of(&self, numbers: Dots) -> Dots {
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            use std::arch::x86_64::{
                _mm_loadu_si128, _mm256_broadcastsi128_si256, _mm256_loadu_si256, _mm256_or_si256, _mm256_set1_epi16,
                _mm256_shuffle_epi8, _mm256_slli_epi16, _mm256_storeu_si256,
            };
            let mut out = [0; LANES];
            // SAFETY: the build enables AVX2 (see the cfg above); the loads read the 16 bytes of each
            // table and the 32 of `numbers`, the store writes the 32 of `out`, with no alignment.
            unsafe {
                let numbers = _mm256_loadu_si256(numbers.as_ptr().cast());
                let table = |n: usize| _mm256_broadcastsi128_si256(_mm_loadu_si128(self.0[n].as_ptr().cast()));
                // A number with its highest bit set gives 0.
                let low = _mm256_or_si256(numbers, _mm256_set1_epi16(0x8000u16 as i16));
                let high = _mm256_or_si256(_mm256_slli_epi16::<8>(numbers), _mm256_set1_epi16(0x80));
                let all = _mm256_or_si256(_mm256_shuffle_epi8(table(0), low), _mm256_shuffle_epi8(table(1), high));
                _mm256_storeu_si256(out.as_mut_ptr().cast(), all);
            }
            out
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        numbers.map(|n| u16::from_le_bytes([0, 1].map(|half: usize| self.0[half][usize::from(n & 0xF)])))
    }

    /// The colours with these numbers, each less than 16.
    #[inline(always)]
    fn of_bytes(&self, numbers: [u8; LANES]) -> Dots {
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            use std::arch::x86_64::{
                _mm_loadu_si128, _mm_shuffle_epi8, _mm_unpackhi_epi8, _mm_unpacklo_epi8, _mm256_set_m128i,
                _mm256_storeu_si256,
            };
            let mut out = [0; LANES];
            // SAFETY: the build enables AVX2 (see the cfg above); the loads read the 16 bytes of `numbers` and of
            // each table, the store writes the 32 of `out`, with no alignment.
            unsafe {
                let numbers = _mm_loadu_si128(numbers.as_ptr().cast());
                let low = _mm_shuffle_epi8(_mm_loadu_si128(self.0[0].as_ptr().cast()), numbers);
                let high = _mm_shuffle_epi8(_mm_loadu_si128(self.0[1].as_ptr().cast()), numbers);
                let all = _mm256_set_m128i(_mm_unpackhi_epi8(low, high), _mm_unpacklo_epi8(low, high));
                _mm256_storeu_si256(out.as_mut_ptr().cast(), all);
            }
            out
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        numbers.map(|n| u16::from_le_bytes([0, 1].map(|half: usize| self.0[half][usize::from(n & 0xF)])))
    }
}

/// The numbers in `texels`, 4 bits each, the first in the lowest.
#[inline(always)]
fn nibbles(texels: u64) -> [u8; LANES] {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{
            _mm_and_si128, _mm_cvtsi64_si128, _mm_set1_epi8, _mm_srli_epi16, _mm_storeu_si128, _mm_unpacklo_epi8,
        };
        let mut numbers = [0; LANES];
        // SAFETY: the build enables AVX2 (see the cfg above); the store writes the 16 bytes of `numbers`, with
        // no alignment.
        unsafe {
            let (pairs, mask) = (_mm_cvtsi64_si128(texels as i64), _mm_set1_epi8(0xF));
            let (even, odd) = (_mm_and_si128(pairs, mask), _mm_and_si128(_mm_srli_epi16::<4>(pairs), mask));
            _mm_storeu_si128(numbers.as_mut_ptr().cast(), _mm_unpacklo_epi8(even, odd));
        }
        numbers
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    std::array::from_fn(|i| (texels >> (4 * i)) as u8 & 0xF)
}

/// The first `count` of the numbers, 1 at least, from the last to the first, with others after them.
#[inline(always)]
fn reversed(numbers: [u8; LANES], count: usize) -> [u8; LANES] {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{
            _mm_loadu_si128, _mm_set1_epi8, _mm_setr_epi8, _mm_shuffle_epi8, _mm_storeu_si128, _mm_sub_epi8,
        };
        let mut out = [0; LANES];
        // SAFETY: the build enables AVX2 (see the cfg above); the load reads the 16 bytes of `numbers`, the store
        // writes those of `out`, with no alignment.
        unsafe {
            let lanes = _mm_setr_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
            let places = _mm_sub_epi8(_mm_set1_epi8(count as i8 - 1), lanes);
            // A place with its highest bit set gives 0.
            let all = _mm_shuffle_epi8(_mm_loadu_si128(numbers.as_ptr().cast()), places);
            _mm_storeu_si128(out.as_mut_ptr().cast(), all);
        }
        out
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    std::array::from_fn(|i| (count - 1).checked_sub(i).map_or(0, |i| numbers[i]))
}

/// What is in VRAM once dots with these texels and colours are drawn over those `behind`, the ones that are
/// `written`. `check` and `set` are the bits that keep a dot as it is and that a drawn one gets.
#[inline(always)]
fn mixed<const KIND: u8, const MODULATED: bool, const BLENDED: bool, const DITHERED: bool, const MODE: u8>(
    texels: &Dots,
    behind: &Dots,
    rgb: &[Dots; 3],
    dither: &Dots,
    written: &Dots,
    check: u16,
    set: u16,
) -> Dots {
    let mut drawn = [0; LANES];
    for i in 0..LANES {
        let (texel, back) = (texels[i], behind[i]);
        let channel = |n: usize| {
            let c = if MODULATED { (texel >> (5 * n) & 0x1F) * rgb[n][i] } else { rgb[n][i] << CHANNEL_FRACTION };
            let c = c.saturating_add(if DITHERED { dither[i] } else { LIMIT }).saturating_sub(LIMIT);
            // Its upper 5 bits of 12 go to their place in one step.
            match n {
                0 => c >> 7,
                1 => c >> 2 & 0x3E0,
                _ => c << 3 & 0x7C00,
            }
        };
        let mut out =
            if KIND == PLAIN || MODULATED { channel(0) | channel(1) | channel(2) | texel & 0x8000 } else { texel };
        if BLENDED && (KIND == PLAIN || texel & 0x8000 != 0) {
            out = blend(back, out, MODE) | texel & 0x8000;
        }
        let clear = if KIND != PLAIN && texel == 0 { 0 } else { 0xFFFF };
        let free = if back & check == 0 { 0xFFFF } else { 0 };
        let mask = written[i] & clear & free;
        drawn[i] = (out | set) & mask | back & !mask;
    }
    drawn
}

/// Channels of 8 bits as VRAM holds them.
#[inline(always)]
fn packed(rgb: [i32; 3]) -> u16 {
    let [r, g, b] = rgb.map(|c| u16::from(c as u8 >> 3));
    r | g << 5 | b << 10
}

/// The same with the dithering of the dot at (`x`, `y`).
#[inline(always)]
fn dithered(rgb: [i32; 3], x: i32, y: i32) -> u16 {
    let d = i32::from(DITHER[(y & 3) as usize][(x & 3) as usize]);
    packed(rgb.map(|c| ((c & 0xFF) + d).clamp(0, 0xFF)))
}

/// The way from a dot to the next, in a line's steps.
const DOT: i64 = 1 << 32;

/// How far a line that has `steps` steps goes in each of them to get `dots` dots, `steps` at most, away: rounded
/// up. 64 bits divided as whole numbers take several times as long.
///
/// A quotient that is no whole number is at least 1 / 1023 away from one, and rounding to the 53 bits of a double
/// moves it by less than 1 / (1 << 20).
#[inline(always)]
fn step_of(dots: i32, steps: i32) -> i64 {
    ((i64::from(dots) * DOT + i64::from(steps - 1)) as f64 / f64::from(steps.max(1))) as i64
}

/// [`dithered`] for the dots of four lines and columns, if `dither` is set, and else [`packed`] for all of them.
#[inline(always)]
fn colours_of(rgb: [i32; 3], dither: bool) -> [[u16; 4]; 4] {
    if dither {
        std::array::from_fn(|y| std::array::from_fn(|x| dithered(rgb, x as i32, y as i32)))
    } else {
        [[packed(rgb); 4]; 4]
    }
}

/// A texel multiplied by a colour, of which $80 leaves it as it is.
#[inline(always)]
fn modulate<const DITHERED: bool>(texel: u16, rgb: [i32; 3], x: i32, y: i32) -> u16 {
    let t = i32::from(texel);
    let d = if DITHERED { i32::from(DITHER[(y & 3) as usize][(x & 3) as usize]) } else { 0 };
    let channel = |shift: u32, c: i32| ((((t >> shift & 0x1F) * (c & 0xFF)) >> 4) + d).clamp(0, 0xFF);
    packed([channel(0, rgb[0]), channel(5, rgb[1]), channel(10, rgb[2])]) | texel & 0x8000
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    /// The mixing of each channel by itself.
    fn slowly(back: u16, front: u16, mode: u8) -> u16 {
        [0, 5, 10].into_iter().fold(0, |out, shift| {
            let (b, f) = (i32::from(back >> shift & 0x1F), i32::from(front >> shift & 0x1F));
            let v = [(b + f) / 2, b + f, b - f, b + f / 4][usize::from(mode)];
            out | (v.clamp(0, 0x1F) as u16) << shift
        })
    }

    #[test]
    fn channels_are_mixed_apart() {
        for i in 0..0x1_0000u32 {
            let (back, front) = (((i * 0x9E37) >> 3) as u16 & 0x7FFF, ((i * 0x6D2B) >> 2) as u16 & 0x7FFF);
            for mode in 0..4 {
                assert_eq!(blend(back, front, mode), slowly(back, front, mode), "{back:04X} {front:04X} {mode}");
            }
        }
    }

    /// The dots of `spans`, each by itself.
    fn one_by_one(gpu: &mut Gpu, spans: &[Span], g: &Gradients, style: Style) {
        for s in spans {
            for x in i32::from(s.from)..s.to.into() {
                let at = s.y as usize * WIDTH + x as usize;
                let back = gpu.vram[at];
                let value =
                    |i: usize| (g.at[i] + (x - g.origin.0) * g.dx[i] + (s.y - g.origin.1) * g.dy[i]) >> FRACTION;
                let t = &gpu.texture;
                let u = usize::from(value(3) as u8 & t.window_and.0 | t.window_or.0);
                let v = usize::from(value(4) as u8 & t.window_and.1 | t.window_or.1);
                let halfword = |n: usize| gpu.vram[(t.page.1 + v) % HEIGHT * WIDTH + (t.page.0 + n) % WIDTH];
                let texel = match t.depth {
                    0 => t.clut[usize::from(halfword(u / 4) >> (u % 4 * 4)) % 16],
                    1 => t.clut[usize::from(halfword(u / 2) >> (u % 2 * 8)) % 256],
                    _ => halfword(u),
                };
                if back & gpu.mask_check != 0 || style.textured && texel == 0 {
                    continue;
                }
                let dithered = style.dithered && (style.shaded || style.textured && style.modulated);
                let dither = if dithered { i32::from(DITHER[s.y as usize % 4][x as usize % 4]) } else { 0 };
                let channel = |i: usize| {
                    let (c, t) = (value(i) & 0xFF, i32::from(texel >> (5 * i) & 0x1F));
                    let c = if !style.textured {
                        c + dither
                    } else if style.modulated {
                        t * c / 16 + dither
                    } else {
                        t * 8
                    };
                    (c.clamp(0, 0xFF) as u16 / 8) << (5 * i)
                };
                let front = channel(0) | channel(1) | channel(2);
                let (mixed, bit) = if style.textured { (texel & 0x8000 != 0, texel & 0x8000) } else { (true, 0) };
                let front = if style.blended && mixed { slowly(back, front, gpu.blend_mode) } else { front };
                gpu.vram[at] = front | bit | gpu.mask_set;
            }
        }
    }

    #[test]
    fn rectangles_are_drawn_as_dot_by_dot() {
        let mut rng = Rng(5);
        let mut gpu = Gpu::new(false);
        let (mut plain, mut left_out) = (0, 0);
        for n in 0..3000 {
            if n % 500 == 0 {
                gpu.vram.fill_with(|| rng.next() as u16);
            }
            let mut to = |most: u32| rng.next() % most;
            gpu.texture.page = (64 * to(16) as usize, 256 * to(2) as usize);
            gpu.texture.depth = to(3) as u8;
            gpu.texture.clut.fill_with(|| to(0x1_0000) as u16);
            gpu.blend_mode = to(4) as u8;
            (gpu.mask_set, gpu.mask_check) = (0x8000 * to(2) as u16, 0x8000 * to(2) as u16);
            gpu.flip = (to(4) == 0, to(4) == 0);
            // Half of the pictures have the lines of two fields, and of those half leave out one's.
            (gpu.mode, gpu.draw_to_display) = (0x24 * to(2), to(2) == 0);
            gpu.shows_odd_lines = to(2) == 0;
            gpu.area = (to(200) as i32, to(100) as i32, 1023 - to(200) as i32, 511 - to(100) as i32);
            let (width, height) = match to(4) {
                0 => (1, 1),
                1 => (8, 8),
                2 => (to(1024) as i32, to(40) as i32),
                _ => (to(40) as i32, to(40) as i32),
            };
            // Many are partly out of the drawing area, or of VRAM.
            let v = Vertex {
                x: to(1200) as i32 - 100,
                y: to(700) as i32 - 100,
                u: to(256) as u8,
                v: to(256) as u8,
                rgb: to(0x100_0000),
            };
            let style = Style {
                textured: to(3) == 0,
                modulated: to(2) == 0,
                shaded: false,
                blended: to(3) == 0,
                dithered: false,
            };

            let sign = |flipped: bool| if flipped { -1 } else { 1 } << FRACTION;
            let u = if gpu.flip.0 { v.u | 1 } else { v.u };
            let g = Gradients {
                at: [v.rgb & 0xFF, v.rgb >> 8 & 0xFF, v.rgb >> 16, u.into(), v.v.into()]
                    .map(|c| (c as i32) << FRACTION),
                dx: [0, 0, 0, sign(gpu.flip.0), 0],
                dy: [0, 0, 0, 0, sign(gpu.flip.1)],
                origin: (v.x, v.y),
            };
            let skipped = gpu.skipped_field();
            let inside =
                |x: i32, y: i32| (gpu.area.0..=gpu.area.2).contains(&x) && (gpu.area.1..=gpu.area.3).contains(&y);
            let dots: Vec<Span> = (v.y..v.y + height)
                .flat_map(|y| (v.x..v.x + width).map(move |x| Span { from: x as i16, to: x as i16 + 1, y }))
                .filter(|s| inside(s.from.into(), s.y) && s.y & 1 != skipped)
                .collect();
            let mut lines: Vec<i32> = dots.iter().map(|s| s.y).collect();
            lines.dedup();
            let mut expected = gpu.clone();
            one_by_one(&mut expected, &dots, &g, style);
            assert_eq!(gpu.draw_rectangle(&v, width, height, style), (dots.len() as u32, lines.len() as u32));
            assert!(gpu.vram == expected.vram, "round {n}: {style:?}, {v:?}, {width} by {height}");
            plain += u32::from(!dots.is_empty() && !style.textured && !style.blended && gpu.mask_check == 0);
            left_out += u32::from(!dots.is_empty() && skipped != 2);
        }
        assert!(plain > 200 && left_out > 200, "{plain}, {left_out}");
    }

    /// The spans of a triangle, with a division for each place of an edge on a line.
    fn divided(gpu: &Gpu, v: &[Vertex; 3]) -> Vec<Span> {
        let edges = [(v[0], v[1]), (v[1], v[2]), (v[2], v[0])].map(|(p, q)| if p.y < q.y { (p, q) } else { (q, p) });
        let skipped = gpu.skipped_field();
        let lines = (gpu.area.1..=gpu.area.3).filter(|y| y & 1 != skipped);
        let spans = lines.filter_map(|y| {
            let crossed = edges.iter().filter(|(p, q)| (p.y..q.y).contains(&y));
            let places = crossed.map(|(p, q)| {
                let (n, d) = (i64::from(y - p.y) * i64::from(q.x - p.x), i64::from(q.y - p.y));
                p.x + (n + d - 1).div_euclid(d) as i32
            });
            let places: Vec<i32> = places.collect();
            let (from, to) = (*places.iter().min()?, *places.iter().max()?);
            Some(Span { from: from.max(gpu.area.0) as i16, to: to.min(gpu.area.2 + 1) as i16, y })
        });
        spans.filter(|s| s.from < s.to).collect()
    }

    #[test]
    fn triangles_have_the_spans_that_divisions_give() {
        let mut rng = Rng(7);
        let mut gpu = Gpu::new(false);
        let (mut cut, mut left_out, mut too_large) = (0, 0, 0);
        for n in 0..20_000 {
            let mut to = |most: i32| (rng.next() % most as u32) as i32;
            // Of half of the pictures with two fields' lines, one's are left out.
            (gpu.mode, gpu.draw_to_display, gpu.shows_odd_lines) = (0x24 * to(2) as u32, to(2) == 0, to(2) == 0);
            gpu.area = (to(200), to(200), 1023 - to(200), 511 - to(200));
            let (width, height) = [(8, 8), (80, 80), (1100, 20), (20, 520), (1030, 514)][to(5) as usize];
            let (x, y) = (to(1200) - 100, to(700) - 100);
            let mut v = [(); 3].map(|()| Vertex { x: x + to(width), y: y + to(height), ..Vertex::default() });
            if to(4) == 0 {
                v[to(3) as usize].y = v[0].y;
            }
            let spread = |of: fn(&Vertex) -> i32| v.iter().map(of).max().unwrap() - v.iter().map(of).min().unwrap();
            let expected = if spread(|p| p.x) >= 1024 || spread(|p| p.y) >= 512 {
                too_large += 1;
                Vec::new()
            } else {
                divided(&gpu, &v)
            };
            let style = Style { textured: false, modulated: false, shaded: false, blended: false, dithered: false };
            let dots = expected.iter().map(|s| (s.to - s.from) as u32).sum();
            assert_eq!(gpu.draw_triangle(&v, style), (dots, expected.len() as u32), "round {n}: {v:?}");
            assert_eq!(gpu.spans[..expected.len()], expected, "round {n}: {v:?}");
            cut += u32::from(expected.first().is_some_and(|s| v.iter().all(|p| p.y != s.y)));
            left_out += u32::from(!expected.is_empty() && gpu.skipped_field() != 2);
        }
        assert!(cut > 1000 && left_out > 1000 && too_large > 10, "{cut}, {left_out}, {too_large}");
    }

    #[test]
    fn edges_are_where_a_division_for_each_line_has_them() {
        let mut rng = Rng(13);
        let mut spans = no_spans();
        for height in 1..512 {
            for n in 0..30 {
                let mut to = |most: i32| (rng.next() % most as u32) as i32;
                // The steepest and the flattest, those nearest to a whole number of dots a line, and others.
                let width = match n {
                    0..4 => [-1023, 1023, 0, 1][n],
                    4..12 => (to(2047 / height + 1) - 1023 / height) * height + to(3) - 1,
                    _ => to(2047) - 1023,
                };
                let width = width.clamp(-1023, 1023);
                let p = Point { y: to(1000) - 500, x: to(4000) - 2000 };
                let q = Point { y: p.y + height, x: p.x + width };
                let (first, by) = (if n % 2 == 0 { 0 } else { to(height) }, 1 + to(2));
                let level = (q, Point { y: q.y, x: q.x + 5 });
                let [_, edge, _] = edges([level, (p, q), level], p.y + first, by);
                // The other edges are left of all that this one may be at.
                let left = Edge { x: -4000, past: 0, step: 0 };
                let lines = p.y + first..q.y;
                let (_, count) = spans_between(&mut spans, [left, edge, left], lines, by, q.y, (-4000, 4000));
                let expected = (first..height).step_by(by as usize).map(|line| {
                    let place = p.x + (line * width + height - 1).div_euclid(height);
                    Span { from: -4000, to: place as i16, y: p.y + line }
                });
                assert!(spans[..count].iter().copied().eq(expected), "{width} dots in {height} lines, every {by}");
            }
        }
    }

    #[test]
    fn gradients_are_those_of_whole_divisions() {
        let mut rng = Rng(11);
        let mut extremes = 0;
        for n in 0..200_000 {
            let mut to = |most: i32| (rng.next() % most as u32) as i32;
            // The largest that are drawn, or small ones, whose areas divide with and without a rest.
            let (width, height) = if n % 2 == 0 { (1023, 511) } else { (1 + to(16), 1 + to(16)) };
            let ends = n % 4 == 0;
            let v = [(); 3].map(|()| {
                let mut up_to = |most: i32| if ends { most * to(2) } else { to(most + 1) };
                let (x, y) = (up_to(width) - 100, up_to(height) - 100);
                let (u, v) = (up_to(0xFF) as u8, up_to(0xFF) as u8);
                Vertex { x, y, u, v, rgb: [(); 3].iter().fold(0, |rgb, ()| rgb << 8 | up_to(0xFF) as u32) }
            });
            let [(x1, y1), (x2, y2)] = [1, 2].map(|i| (i64::from(v[i].x - v[0].x), i64::from(v[i].y - v[0].y)));
            let area = x1 * y2 - x2 * y1;
            if area == 0 {
                continue;
            }
            let g = Gradients::over(&v, area as i32);
            let [a, b, c] = v.each_ref().map(channels);
            for i in 0..5 {
                let (d1, d2) = (i64::from(b[i] - a[i]), i64::from(c[i] - a[i]));
                let (dx, dy) = ((d1 * y2 - d2 * y1) * 4096, (d2 * x1 - d1 * x2) * 4096);
                assert_eq!((i64::from(g.dx[i]), i64::from(g.dy[i])), (dx / area, dy / area), "round {n}: {v:?}");
                extremes += u32::from(dx.abs().max(dy.abs()) > 1 << 29);
            }
        }
        assert!(extremes > 1000, "{extremes}");
    }

    #[test]
    fn lines_cover_or_mix_with_what_is_behind_them() {
        let mut rng = Rng(9);
        let mut gpu = Gpu::new(false);
        gpu.vram.fill_with(|| rng.next() as u16);
        let mut kinds = [0; 4];
        for n in 0..150 {
            let mut to = |most: i32| (rng.next() % most as u32) as i32;
            gpu.area = (to(200), to(100), 1023 - to(200), 511 - to(100));
            let mut end = || Vertex { x: to(1100) - 40, y: to(560) - 20, rgb: to(0x100_0000) as u32, u: 0, v: 0 };
            let (a, b) = (end(), end());
            let style =
                Style { textured: false, modulated: false, shaded: true, blended: to(2) == 0, dithered: to(2) == 0 };
            gpu.blend_mode = to(4) as u8;
            // The colours of its dots, in front of dots of which none is like them. With another bit to be looked
            // at, which these do not have, each of them is read.
            let drawn = |mask_check: u16| {
                let mut gpu = gpu.clone();
                (gpu.mask_set, gpu.mask_check) = (0, mask_check);
                gpu.vram.fill(0x8000);
                gpu.draw_line(&a, &b, Style { blended: false, ..style });
                gpu.vram
            };
            let fronts = drawn(0);
            assert!(fronts == drawn(0x4000), "round {n}: {a:?}, {b:?}");
            (gpu.mask_set, gpu.mask_check) = (0x8000 * to(2) as u16, 0x8000 * to(2) as u16);
            let mut expected = gpu.vram.clone();
            for (dot, &front) in expected.iter_mut().zip(fronts.iter()).filter(|(_, front)| **front != 0x8000) {
                if *dot & gpu.mask_check == 0 {
                    let mixed = if style.blended { slowly(*dot, front, gpu.blend_mode) } else { front };
                    *dot = mixed | gpu.mask_set;
                    kinds[usize::from(style.blended) + 2 * usize::from(gpu.mask_check != 0)] += 1;
                }
            }
            gpu.draw_line(&a, &b, style);
            assert!(gpu.vram == expected, "round {n}: {a:?}, {b:?}, {style:?}, mask {:X}", gpu.mask_check);
        }
        assert!(kinds.iter().all(|&dots| dots > 500), "{kinds:?}");
    }

    #[test]
    fn steps_of_lines_are_those_of_whole_divisions() {
        for steps in 1..1024 {
            for dots in 0..=steps {
                let whole = ((i64::from(dots) << 32) + i64::from(steps) - 1) / i64::from(steps);
                assert_eq!(step_of(dots, steps), whole, "{dots} dots in {steps} steps");
            }
        }
    }

    #[test]
    fn lines_have_a_dot_for_each_step_of_their_longer_side() {
        let mut rng = Rng(31);
        let mut gpu = Gpu::new(false);
        // Those that are steep and leave out a field, by whether it has the first dot; cut off; of a dot; too long.
        let (mut left_out, mut cut, mut single, mut too_long) = ([0; 2], 0, 0, 0);
        for n in 0..12_000 {
            let mut to = |most: i32| (rng.next() % most as u32) as i32;
            // Of half of the pictures with two fields' lines, one's are left out.
            (gpu.mode, gpu.draw_to_display, gpu.shows_odd_lines) = (0x24 * to(2) as u32, to(2) == 0, to(2) == 0);
            gpu.area = (to(200), to(200), 1023 - to(200), 511 - to(200));
            gpu.mask_set = 0x8000 * to(2) as u16;
            let (width, height) = [(2, 2), (12, 12), (40, 300), (500, 20), (1100, 520)][to(5) as usize];
            let (x, y) = (to(1200) - 100, to(700) - 100);
            let rgb = to(0x100_0000) as u32;
            let shaded = to(3) == 0;
            let [a, b] = [(); 2].map(|()| {
                let (x, y) = (x + to(width), y + to(height));
                Vertex { x, y, rgb: if shaded { to(0x100_0000) as u32 } else { rgb }, ..Vertex::default() }
            });
            let style = Style { textured: false, modulated: false, shaded, blended: false, dithered: to(2) == 0 };

            let mut expected = Vec::new();
            let (from, end) = if a.x <= b.x { (a, b) } else { (b, a) };
            let (dx, dy) = (i64::from(end.x - from.x), i64::from(end.y - from.y));
            let steps = dx.max(dy.abs());
            let is_drawn = dx < 1024 && dy.abs() < 512;
            let skipped = gpu.skipped_field();
            let mut outside = 0;
            for i in 0..if is_drawn { steps + 1 } else { 0 } {
                let place = |v: i32, d: i64, before: i64| {
                    let step = ((d.abs() << 32) + steps - 1) / steps.max(1) * d.signum();
                    (((i64::from(v) << 32) + (1 << 31) - before + i * step) >> 32) as i32
                };
                let (x, y) = (place(from.x, dx, 1024), place(from.y, dy, if dy < 0 { 1024 } else { 0 }));
                if !(gpu.area.0..=gpu.area.2).contains(&x) || !(gpu.area.1..=gpu.area.3).contains(&y) {
                    outside += 1;
                } else if y & 1 != skipped {
                    let (ca, cb) = (channels(&from), channels(&end));
                    let dither = if style.dithered { i32::from(DITHER[y as usize % 4][x as usize % 4]) } else { 0 };
                    let front = (0..3).fold(0, |dot, c| {
                        let change = ((cb[c] - ca[c]) << FRACTION) / steps.max(1) as i32;
                        let v = ((ca[c] << FRACTION) + (1 << (FRACTION - 1)) + i as i32 * change) >> FRACTION;
                        dot | ((v + dither).clamp(0, 0xFF) as u16 / 8) << (5 * c)
                    });
                    expected.push((y as usize * WIDTH + x as usize, front | gpu.mask_set));
                }
            }
            let mut vram = gpu.vram.clone();
            expected.iter().for_each(|&(at, dot)| vram[at] = dot);
            assert_eq!(gpu.draw_line(&a, &b, style), if is_drawn { steps as u32 + 1 } else { 0 });
            assert!(gpu.vram == vram, "round {n}: {a:?}, {b:?}, {style:?}, {:?}, field {skipped}", gpu.area);
            if !expected.is_empty() && skipped != 2 && dy.abs() > dx {
                left_out[usize::from(from.y & 1 == skipped)] += 1;
            }
            cut += u32::from(outside > 0 && !expected.is_empty());
            single += u32::from(steps == 0 && !expected.is_empty());
            too_long += u32::from(!is_drawn);
        }
        assert!(
            left_out.iter().all(|&n| n > 100) && cut > 500 && single > 100 && too_long > 2,
            "{left_out:?}, {cut}, {single}, {too_long}"
        );
    }

    #[test]
    fn a_texture_in_the_drawing_area_is_on_one_of_its_lines() {
        let mut rng = Rng(17);
        let mut gpu = Gpu::new(false);
        let mut found = [0; 2];
        for n in 0..20_000 {
            let mut to = |most: u32| (rng.next() % most) as i32;
            let page = (64 * to(16), 256 * to(2));
            (gpu.texture.page, gpu.texture.depth) = ((page.0 as usize, page.1 as usize), to(4) as u8);
            // Most of the area's edges are next to one of the page's, which goes around at VRAM's.
            let mut near = |from: i32, size: i32, most: i32| match to(4) {
                0 => to(most as u32),
                1 => (from + to(3) - 1).rem_euclid(most),
                _ => (from + size + to(3) - 1).rem_euclid(most),
            };
            let width = 64 << gpu.texture.depth.min(2);
            let (columns, lines) =
                ([(); 2].map(|()| near(page.0, width, 1024)), [(); 2].map(|()| near(page.1, 256, 512)));
            let ends = |[a, b]: [i32; 2]| (a.min(b), a.max(b));
            let ((left, right), (top, bottom)) = (ends(columns), ends(lines));
            gpu.area = (left, top, right, bottom);
            let has = |y: i32| gpu.texture_has(y as usize * WIDTH, left as usize, (right - left + 1) as usize);
            let expected = (top..=bottom).any(has);
            assert_eq!(gpu.draws_on_texture(), expected, "round {n}: {:?}, {page:?}", gpu.area);
            found[usize::from(expected)] += 1;
        }
        assert!(found.iter().all(|&n| n > 1000), "{found:?}");
    }

    #[test]
    fn strips_have_the_texels_that_dots_read_one_by_one() {
        let mut rng = Rng(19);
        let mut gpu = Gpu::new(false);
        gpu.vram.fill_with(|| rng.next() as u16);
        // By how many lines the texels are on, and whether to the left or right, and up or down.
        let mut found = [[0; 4]; STRIP_LINES];
        let (mut far, mut beyond) = (0, 0);
        for n in 0..200_000 {
            let mut to = |most: i32| (rng.next() % most as u32) as i32;
            let t = &mut gpu.texture;
            t.page = (64 * to(16) as usize, 256 * to(2) as usize);
            (t.window_and, t.window_or) = ((0xFF, 0xFF), (0, 0));
            let count = 1 + to(2 * LANES as i32) as usize;
            let steps = count.min(LANES) as i32 - 1;
            // The largest steps with which the dots are near enough, those next to them, and others.
            let mut step = |texels: i32| {
                let most = (texels << FRACTION) / steps.max(1);
                let step = match to(4) {
                    0 => most + to(3) - 1,
                    1 => to(1 << FRACTION),
                    2 => to(2 * most),
                    _ => to(most + 1),
                };
                if to(2) == 0 { step } else { -step }
            };
            let mut g = Gradients::flat(&Vertex::default());
            (g.dx[3], g.dx[4]) = (step(STRIP_COLUMNS as i32 - 4), step(STRIP_LINES as i32 - 1));
            // From anywhere on, or from near an edge of the texture, and the bits above a place are any.
            let at = [(); 2].map(|()| match to(4) {
                0 => to(4 << FRACTION) + ((to(2) * 252) << FRACTION),
                _ => to(256 << FRACTION),
            });
            let texel = |i: usize| {
                let place = [0, 1].map(|n| (at[n] + i as i32 * g.dx[3 + n]) >> FRACTION);
                let [u, v] = place.map(|p| p as usize & 0xFF);
                let halfword = gpu.vram[(gpu.texture.page.1 + v) * WIDTH + gpu.texture.page.0 + u / 4];
                (place, (halfword >> (u % 4 * 4)) as u8 & 0xF)
            };
            let expected: Vec<_> = (0..count.min(LANES)).map(texel).collect();
            let (first, last) = (expected[0].0, expected[expected.len() - 1].0);
            let strip = Strip::new(&gpu.texture, &g);
            let above = [0, 1].map(|n| at[n] | (to(1 << 12) - (1 << 11)) << 20);
            let numbers = strip.numbers(&gpu.vram, above, count);

            let near = [28, 3].into_iter().enumerate().all(|(n, most)| g.dx[3 + n].abs() * steps <= most << FRACTION);
            let inside = last.iter().all(|p| (0..256).contains(p));
            let context = format!("round {n}: {count} dots from {at:X?} by {:X?}, {:?}", &g.dx[3..], gpu.texture.page);
            if let Some(numbers) = numbers {
                assert!(near && inside, "{context}");
                for (i, (_, number)) in expected.iter().enumerate() {
                    assert_eq!(numbers[i], *number, "dot {i}, {context}");
                }
                let directions = usize::from(g.dx[3] < 0) + 2 * usize::from(g.dx[4] < 0);
                found[first[1].abs_diff(last[1]) as usize][directions] += 1;
            } else {
                // Lines after the last one that has a texel may be beyond VRAM's end.
                let at_end = gpu.texture.page.1 == 256 && first[1].max(last[1]) >= 256 - STRIP_LINES as i32;
                assert!(!near || !inside || at_end, "{context}");
                far += u32::from(!near);
                beyond += u32::from(near && !inside);
            }
            // With a window, the texels are not where the steps lead.
            let windows =
                [((0xF7, 0xFF), (0, 0)), ((0xFF, 0xF7), (0, 0)), ((0xF7, 0xFF), (8, 0)), ((0xFF, 0xF7), (0, 8))];
            (gpu.texture.window_and, gpu.texture.window_or) = windows[n % 4];
            assert_eq!(Strip::new(&gpu.texture, &g).numbers(&gpu.vram, at, count), None);
        }
        assert!(
            found.as_flattened().iter().all(|&n| n > 1000) && far > 1000 && beyond > 1000,
            "{found:?}, {far}, {beyond}"
        );
    }

    #[test]
    fn quadrilaterals_are_drawn_as_two_triangles() {
        let mut rng = Rng(4);
        // VRAM is the same in both after each round.
        let (mut gpu, mut expected) = (Gpu::new(false), Gpu::new(false));
        gpu.area = (8, 4, 400, 300);
        let (mut drawn, mut whole) = (0, 0);
        for n in 0..20_000 {
            if n % 1000 == 0 {
                scatter(&mut gpu.vram[..], &mut rng);
                expected.vram.copy_from_slice(&gpu.vram[..]);
            }
            let mut to = |most: u32| rng.next() % most;
            // The texture's page may be where they are drawn.
            gpu.texture.page = (64 * to(16) as usize, 256 * to(2) as usize);
            gpu.texture.depth = to(3) as u8;
            gpu.texture.clut.fill_with(|| if to(4) == 0 { 0 } else { to(0x1_0000) as u16 });
            gpu.blend_mode = to(4) as u8;
            gpu.mask_check = 0x8000 * (to(4) / 3) as u16;
            let style = Style {
                textured: to(4) != 0,
                modulated: to(2) == 0,
                shaded: to(4) == 0,
                blended: to(2) == 0,
                dithered: to(2) == 0,
            };
            // Upright rectangles as large as their textures, which may be flipped, or any sides, and some that one
            // corner is not in line with.
            let (x, y) = (to(400) as i32 - 10, to(300) as i32 - 10);
            let (width, height) = (1 + to([20, 90][n % 2]) as i32, 1 + to(40) as i32);
            let mut sides = [[width, 0], [0, height]];
            let mut texels = [[width, 0], [0, height]];
            if to(3) == 0 {
                texels = [[-width, 0], [0, height]];
            }
            if to(4) == 0 {
                sides = sides.map(|side| side.map(|v| v + to(9) as i32 - 4));
                texels = texels.map(|side| side.map(|v| v + to(5) as i32 - 2));
            } else if to(8) == 0 {
                // A slanting part of an upright picture.
                sides[1][0] = to(20) as i32 - 10;
                texels = sides;
            }
            let (u, v) = (100 + to(50) as i32, 50 + to(100) as i32);
            let odd = to(5) == 0;
            let grey = to(0x100);
            let v: [Vertex; 4] = std::array::from_fn(|i| {
                let at = |of: [[i32; 2]; 2], n: usize| (i as i32 & 1) * of[0][n] + (i as i32 >> 1) * of[1][n];
                let off = i32::from(odd && i == 3) * (to(7) as i32 - 3);
                let rgb = if style.shaded { grey + 0x10101 * i as u32 * to(2) } else { grey };
                let (u, v) = ((u + at(texels, 0) + off) as u8, (v + at(texels, 1)) as u8);
                Vertex { x: x + at(sides, 0) + off, y: y + at(sides, 1), u, v, rgb }
            });
            (expected.area, expected.texture) = (gpu.area, gpu.texture.clone());
            (expected.blend_mode, expected.mask_check) = (gpu.blend_mode, gpu.mask_check);
            let [a, b, c, d] = v;
            let first = expected.draw_triangle(&[a, b, c], style);
            let second = expected.draw_triangle(&[b, c, d], style);
            let lines = (first.0 + second.0, first.1 + second.1);
            assert_eq!(gpu.draw_quadrilateral(&v, style), lines, "round {n}: {v:?}");
            assert!(gpu.vram == expected.vram, "round {n}: {style:?}, {v:?}, {:?}", gpu.texture);
            drawn += u32::from(first.1 > 1 && second.1 > 1);
            // Room that only those get whose triangles were put together.
            whole += u32::from(gpu.spans[2 * HEIGHT..].iter().any(|span| *span != Span::default()));
            gpu.spans.fill(Span::default());
        }
        assert!(drawn > 12_000 && whole > 2500 && whole < drawn, "{drawn}, {whole}");
    }

    /// Fills VRAM: many texels are 0, in parts all of them, and many dots have the mask's bit.
    fn scatter(vram: &mut [u16], rng: &mut Rng) {
        for dots in vram.as_chunks_mut::<32>().0 {
            let clear = rng.next().is_multiple_of(4);
            dots.fill_with(|| if clear { 0 } else { (rng.next() & rng.next()) as u16 });
        }
    }

    /// Any texture, a third of them with a window, and settings for how its dots are drawn.
    fn set_up(gpu: &mut Gpu, rng: &mut Rng) {
        let mut to = |most: u32| rng.next() % most;
        let t = &mut gpu.texture;
        t.page = (64 * to(16) as usize, 256 * to(2) as usize);
        t.depth = to(4) as u8;
        (t.window_and, t.window_or) = ((0xFF, 0xFF), (0, 0));
        if to(3) == 0 {
            t.window_and = (!(to(32) << 3) as u8, !(to(32) << 3) as u8);
            t.window_or = (!t.window_and.0 & (to(32) << 3) as u8, !t.window_and.1 & (to(32) << 3) as u8);
        }
        t.clut.fill_with(|| if to(4) == 0 { 0 } else { to(0x1_0000) as u16 });
        gpu.blend_mode = to(4) as u8;
        (gpu.mask_set, gpu.mask_check) = (0x8000 * to(2) as u16, 0x8000 * to(2) as u16);
    }

    #[test]
    fn dots_are_drawn_as_one_by_one() {
        let mut rng = Rng(3);
        // VRAM is the same in both after each round.
        let (mut gpu, mut expected) = (Gpu::new(false), Gpu::new(false));
        let mut before = 0;
        for n in 0..30_000 {
            if n % 1000 == 0 {
                scatter(&mut gpu.vram[..], &mut rng);
                expected.vram.copy_from_slice(&gpu.vram[..]);
            }
            set_up(&mut gpu, &mut rng);
            expected.texture = gpu.texture.clone();
            (expected.blend_mode, expected.mask_set, expected.mask_check) =
                (gpu.blend_mode, gpu.mask_set, gpu.mask_check);
            let mut to = |most: u32| rng.next() % most;
            let style = Style {
                textured: to(4) != 0,
                modulated: to(2) == 0,
                shaded: to(2) == 0,
                blended: to(2) == 0,
                dithered: to(2) == 0,
            };
            let mut slopes = |most: i32, of: &mut [i32]| of.fill_with(|| to(2 * most as u32) as i32 - most);
            let mut g = Gradients::flat(&Vertex::default());
            if style.shaded {
                slopes(0x8000, &mut g.dx[..3]);
                slopes(0x8000, &mut g.dy[..3]);
            }
            slopes(0x4000, &mut g.dx[3..]);
            slopes(0x4000, &mut g.dy[3..]);
            // Mostly as in rectangles, or with only the texture's lines or only its columns changing on the way.
            match to(9) {
                0 | 1 => (),
                2 => g.dx[3] = 1 << FRACTION,
                8 => g.dx[4] = 0,
                3 => (g.dx[3], g.dx[4], g.dy[3], g.dy[4]) = (-1 << FRACTION, 0, 0, 1 << FRACTION),
                _ => (g.dx[3], g.dx[4], g.dy[3], g.dy[4]) = (1 << FRACTION, 0, 0, 1 << FRACTION),
            }
            let (mut x, mut y) = (to(1024) as i32, to(512) as i32);
            let mut uv = [to(256), to(256)];
            match to(4) {
                // The texture is where it is drawn, and its texels are among the dots before them.
                0 => {
                    let texels = 4 >> gpu.texture.depth.min(2);
                    let width = 64 << gpu.texture.depth.min(2);
                    let column = to(width) as i32;
                    x = (gpu.texture.page.0 as i32 + column - to(20) as i32).clamp(0, 1023);
                    let v = uv[1] as u8 & gpu.texture.window_and.1 | gpu.texture.window_or.1;
                    y = (gpu.texture.page.1 as i32 + i32::from(v) + to(3) as i32 - 1).clamp(0, 511);
                    uv[0] = column as u32 * texels;
                }
                // The end of a line, maybe of VRAM.
                1 => (x, y) = (1023 - to(40) as i32, 512 - 1 - to(4) as i32),
                _ => (),
            }
            let rgb = if to(4) == 0 { [0x80; 3] } else { [to(256), to(256), to(256)] };
            g.origin = (x, y);
            g.at = [rgb[0], rgb[1], rgb[2], uv[0], uv[1]].map(|v| (v as i32) << FRACTION);
            let longest = [8, 40, 300][to(3) as usize];
            let spans: Vec<Span> = (y..(y + 1 + to(4) as i32).min(512))
                .map(|y| Span { from: x as i16, to: (x + 1 + to(longest) as i32).min(1024) as i16, y })
                .collect();

            // The drawing area is as large as VRAM, or no larger than the spans need.
            let right = spans.iter().map(|s| i32::from(s.to) - 1).max().expect("some");
            gpu.area = if n % 2 == 0 { (0, 0, 1023, 511) } else { (x, y, right, y + spans.len() as i32 - 1) };

            one_by_one(&mut expected, &spans, &g, style);
            gpu.draw_spans(&spans, &g, style);
            assert!(gpu.vram == expected.vram, "round {n}: {style:?}, {spans:?}, {g:?}, {:?}", gpu.texture);
            before += u32::from(
                style.textured
                    && spans
                        .iter()
                        .any(|s| gpu.texture_has(s.y as usize * WIDTH, s.from as usize, (s.to - s.from) as usize)),
            );
        }
        assert!(before > 4000, "{before}");
    }

    #[test]
    fn tiles_are_drawn_as_one_by_one() {
        let mut rng = Rng(5);
        // VRAM is the same in both after each round.
        let (mut gpu, mut expected) = (Gpu::new(false), Gpu::new(false));
        let mut drawn = 0;
        for n in 0..100_000 {
            if n % 1000 == 0 {
                scatter(&mut gpu.vram[..], &mut rng);
                expected.vram.copy_from_slice(&gpu.vram[..]);
            }
            set_up(&mut gpu, &mut rng);
            expected.texture = gpu.texture.clone();
            (expected.blend_mode, expected.mask_set, expected.mask_check) =
                (gpu.blend_mode, gpu.mask_set, gpu.mask_check);
            let mut to = |most: u32| rng.next() % most;
            let style = Style {
                textured: to(16) != 0,
                modulated: to(2) == 0,
                shaded: to(16) == 0,
                blended: to(2) == 0,
                dithered: to(2) == 0,
            };
            let mut g = Gradients::flat(&Vertex::default());
            (g.dx[3], g.dy[4]) = ([-1, 1][to(2) as usize] << FRACTION, [-1, 1][to(2) as usize] << FRACTION);
            // What is no tile: a slanting texture, one that is drawn larger, and one of more colours.
            match to(16) {
                0 => g.dx[4] = to(0x2000) as i32 - 0x1000,
                1 => g.dy[3] = to(0x2000) as i32 - 0x1000,
                2 => g.dx[3] /= 2,
                3 => g.dy[4] /= 2,
                _ if style.shaded => g.dx[0] = to(0x2000) as i32,
                _ => (),
            }
            // Mostly the dots are close to the texels, and those to an edge of the page, or on either side of it.
            let t = &gpu.texture;
            let (texels, columns) = (4 >> t.depth.min(2), 64 << t.depth.min(2));
            let column = [to(6), columns - 1 - to(6), to(columns), to(columns)][to(4) as usize];
            let v = [to(20), 255 - to(20), to(256)][to(3) as usize];
            let (x, y) = match to(4) {
                0 => (to(1024) as i32, to(512) as i32),
                _ => (
                    (t.page.0 as i32 + column as i32 + to(44) as i32 - 24).clamp(0, 1023),
                    (t.page.1 as i32 + (v + [0, 0, 0, 256][to(4) as usize]) as i32 + to(30) as i32 - 15).clamp(0, 511),
                ),
            };
            let rgb = if to(4) == 0 { [0x80; 3] } else { [to(256), to(256), to(256)] };
            g.origin = (x, y);
            g.at = [rgb[0], rgb[1], rgb[2], column * texels + to(texels), v].map(|v| (v as i32) << FRACTION);
            let (to_column, to_line) = ((x + 1 + to(18) as i32).min(1024), (y + 1 + to(24) as i32).min(512));
            let spans: Vec<Span> = (y..to_line).map(|y| Span { from: x as i16, to: to_column as i16, y }).collect();

            if gpu.draw_tile(&spans, &g, style) {
                one_by_one(&mut expected, &spans, &g, style);
                assert!(gpu.vram == expected.vram, "round {n}: {style:?}, {spans:?}, {g:?}, {:?}", gpu.texture);
                drawn += 1;
            }
        }
        assert!(drawn > 15_000, "{drawn}");
    }
}
