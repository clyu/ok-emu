//! Drawing: triangles, rectangles and lines into VRAM.
//!
//! A triangle covers the dots whose place is on or right of its left edge and left of its right
//! one, and on or below its top and above its bottom. Colours and texture coordinates start from
//! the first vertex and change by the same amount from dot to dot and from line to line, in 12
//! bits of fraction.

use super::{Gpu, HEIGHT, WIDTH};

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

/// Bits of fraction of colours and texture coordinates.
const FRACTION: u32 = 12;

static DITHER: [[i8; 4]; 4] = [[-4, 0, -3, 1], [2, -2, 3, -1], [-3, 1, -4, 0], [3, -1, 2, -2]];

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

/// The least integer not below `a / b`, for `b` above 0.
#[inline(always)]
fn ceil_div(a: i64, b: i64) -> i64 {
    -(-a).div_euclid(b)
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

    /// Those that give each vertex its values.
    fn over(v: &[Vertex; 3], area: i64) -> Self {
        let [a, b, c] = v.each_ref().map(channels);
        let ((x1, y1), (x2, y2)) = ((v[1].x - v[0].x, v[1].y - v[0].y), (v[2].x - v[0].x, v[2].y - v[0].y));
        let mut out = Self::flat(&v[0]);
        for i in 0..5 {
            let (d1, d2) = (i64::from(b[i] - a[i]), i64::from(c[i] - a[i]));
            let dx = d1 * i64::from(y2) - d2 * i64::from(y1);
            let dy = d2 * i64::from(x1) - d1 * i64::from(x2);
            out.dx[i] = ((dx << FRACTION) / area) as i32;
            out.dy[i] = ((dy << FRACTION) / area) as i32;
            out.at[i] += 1 << (FRACTION - 1);
        }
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
}

fn channels(v: &Vertex) -> [i32; 5] {
    [v.rgb & 0xFF, v.rgb >> 8 & 0xFF, v.rgb >> 16 & 0xFF, u32::from(v.u), u32::from(v.v)].map(|c| c as i32)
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

    /// The lines of a primitive from `top` to `bottom` (not included) that are in the drawing area.
    fn lines_within(&self, top: i32, bottom: i32) -> std::ops::Range<i32> {
        let to = bottom.min(self.area.3 + 1);
        top.max(self.area.1).min(to)..to
    }

    /// Draws a triangle; how many dots and lines it covers in the drawing area.
    pub(super) fn draw_triangle(&mut self, v: &[Vertex; 3], style: Style) -> (u32, u32) {
        let spread = |a: i32, b: i32, c: i32| a.max(b).max(c) - a.min(b).min(c);
        if spread(v[0].x, v[1].x, v[2].x) >= 1024 || spread(v[0].y, v[1].y, v[2].y) >= 512 {
            return (0, 0);
        }
        let area = i64::from(v[1].x - v[0].x) * i64::from(v[2].y - v[0].y)
            - i64::from(v[2].x - v[0].x) * i64::from(v[1].y - v[0].y);
        if area == 0 {
            return (0, 0);
        }
        let gradients = if style.textured || style.shaded { Gradients::over(v, area) } else { Gradients::flat(&v[0]) };
        let mut s = *v;
        s.sort_by_key(|p| p.y);
        let [a, b, c] = s;
        // The side on which the middle vertex lies of the edge from top to bottom.
        let long_left = i64::from(b.x - a.x) * i64::from(c.y - a.y) > i64::from(c.x - a.x) * i64::from(b.y - a.y);
        let edge = |p: &Vertex, q: &Vertex, y: i32| {
            i64::from(p.x) + ceil_div(i64::from(y - p.y) * i64::from(q.x - p.x), i64::from(q.y - p.y))
        };
        let skipped = self.skipped_field();
        let (mut dots, mut lines) = (0, 0);
        for y in self.lines_within(a.y, c.y) {
            if y & 1 == skipped {
                continue;
            }
            let long = edge(&a, &c, y) as i32;
            let short = if y < b.y { edge(&a, &b, y) } else { edge(&b, &c, y) } as i32;
            let (from, to) = if long_left { (long, short) } else { (short, long) };
            let (from, to) = (from.max(self.area.0), to.min(self.area.2 + 1));
            if from < to {
                dots += (to - from) as u32;
                lines += 1;
                self.draw_span(from, to, y, &gradients, style);
            }
        }
        (dots, lines)
    }

    /// Draws a rectangle of `width` by `height` dots at `v`; how many dots and lines are in the
    /// drawing area.
    pub(super) fn draw_rectangle(&mut self, v: &Vertex, width: i32, height: i32, style: Style) -> (u32, u32) {
        // Texels come in pairs: a flipped one starts with the odd one, on the right.
        let v = &if self.flip.0 { Vertex { u: v.u | 1, ..*v } } else { *v };
        let mut gradients = Gradients::flat(v);
        gradients.dx[3] = if self.flip.0 { -1 } else { 1 } << FRACTION;
        gradients.dy[4] = if self.flip.1 { -1 } else { 1 } << FRACTION;
        let (from, to) = (v.x.max(self.area.0), (v.x + width).min(self.area.2 + 1));
        if from >= to {
            return (0, 0);
        }
        let skipped = self.skipped_field();
        let (mut dots, mut lines) = (0, 0);
        for y in self.lines_within(v.y, v.y + height) {
            if y & 1 != skipped {
                dots += (to - from) as u32;
                lines += 1;
                self.draw_span(from, to, y, &gradients, style);
            }
        }
        (dots, lines)
    }

    /// Draws the line from `a` to `b`, both ends included; how many dots it has.
    pub(super) fn draw_line(&mut self, a: &Vertex, b: &Vertex, style: Style) -> u32 {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        if dx.abs() >= 1024 || dy.abs() >= 512 {
            return 0;
        }
        // It is drawn from left to right, a step a dot along its longer side.
        let (a, b) = if dx < 0 { (b, a) } else { (a, b) };
        let (dx, dy) = (i64::from(b.x - a.x), i64::from(b.y - a.y));
        let steps = dx.max(dy.abs());
        // 32 bits of fraction, rounded away from 0, and starting a little before the middle of
        // a dot.
        let slope = |d: i64| match steps {
            0 => 0,
            _ if d < 0 => ((d << 32) - (steps - 1)) / steps,
            _ => ((d << 32) + (steps - 1)) / steps,
        };
        let (step_x, step_y) = (slope(dx), slope(dy));
        let start = |v: i32| (i64::from(v) << 32) + (1 << 31);
        let mut x = start(a.x) - 1024;
        let mut y = start(a.y) - if step_y < 0 { 1024 } else { 0 };
        let (ca, cb) = (channels(a), channels(b));
        let mut colour: [i32; 3] = std::array::from_fn(|i| (ca[i] << FRACTION) + (1 << (FRACTION - 1)));
        let change: [i32; 3] =
            std::array::from_fn(|i| if steps == 0 { 0 } else { ((cb[i] - ca[i]) << FRACTION) / steps as i32 });
        let skipped = self.skipped_field();
        for _ in 0..=steps {
            let (px, py) = ((x >> 32) as i32, (y >> 32) as i32);
            if (self.area.0..=self.area.2).contains(&px)
                && (self.area.1..=self.area.3).contains(&py)
                && py & 1 != skipped
            {
                let rgb = colour.map(|c| c >> FRACTION);
                let front = if style.dithered { dithered(rgb, px, py) } else { packed(rgb) };
                let at = py as usize % HEIGHT * WIDTH + px as usize % WIDTH;
                let back = self.vram[at];
                if back & self.mask_check == 0 {
                    let front = if style.blended { blend(back, front, self.blend_mode) } else { front };
                    self.vram[at] = front | self.mask_set;
                }
            }
            x += step_x;
            y += step_y;
            for (c, d) in colour.iter_mut().zip(change) {
                *c += d;
            }
        }
        steps as u32 + 1
    }

    /// Draws the dots from `from` to `to` (not included) of line `y`.
    #[inline]
    fn draw_span(&mut self, from: i32, to: i32, y: i32, g: &Gradients, style: Style) {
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
                    PLAIN => self.span::<PLAIN, false, $s, $b, $d>(from, to, y, g),
                    CLUT4 => self.span::<CLUT4, $m, $s, $b, $d>(from, to, y, g),
                    CLUT8 => self.span::<CLUT8, $m, $s, $b, $d>(from, to, y, g),
                    _ => self.span::<DIRECT, $m, $s, $b, $d>(from, to, y, g),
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

    #[inline(never)]
    fn span<const KIND: u8, const MODULATED: bool, const SHADED: bool, const BLENDED: bool, const DITHERED: bool>(
        &mut self,
        from: i32,
        to: i32,
        y: i32,
        g: &Gradients,
    ) {
        let line = y as usize % HEIGHT * WIDTH;
        let (check, set, mode) = (self.mask_check, self.mask_set, self.blend_mode);
        let [mut r, mut gr, mut b, mut u, mut v] = g.values(from, y);
        let flat = [r, gr, b].map(|c| c >> FRACTION);
        let flat_15 = packed(flat);
        if KIND == PLAIN && !SHADED && !BLENDED && check == 0 {
            self.vram[line + from as usize..line + to as usize].fill(flat_15 | set);
            return;
        }
        for x in from..to {
            let front = if KIND == PLAIN {
                match (SHADED, DITHERED) {
                    (false, _) => flat_15,
                    (_, true) => dithered([r, gr, b].map(|c| c >> FRACTION), x, y),
                    _ => packed([r, gr, b].map(|c| c >> FRACTION)),
                }
            } else {
                self.texel::<KIND>((u >> FRACTION) as u8, (v >> FRACTION) as u8)
            };
            if KIND == PLAIN || front != 0 {
                let at = line + x as usize;
                let back = self.vram[at];
                if back & check == 0 {
                    let mut out = front;
                    if KIND != PLAIN && MODULATED {
                        let rgb = if SHADED { [r, gr, b].map(|c| c >> FRACTION) } else { flat };
                        out = modulate::<DITHERED>(front, rgb, x, y);
                    }
                    if BLENDED && (KIND == PLAIN || front & 0x8000 != 0) {
                        out = blend(back, out, mode) | front & 0x8000;
                    }
                    self.vram[at] = out | set;
                }
            }
            if SHADED {
                r = r.wrapping_add(g.dx[0]);
                gr = gr.wrapping_add(g.dx[1]);
                b = b.wrapping_add(g.dx[2]);
            }
            if KIND != PLAIN {
                u = u.wrapping_add(g.dx[3]);
                v = v.wrapping_add(g.dx[4]);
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
}
