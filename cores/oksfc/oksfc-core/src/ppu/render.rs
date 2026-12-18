//! Drawing the picture a line at a time, as the line's horizontal blanking starts, or the
//! part of it drawn by the time a register changes in the middle of it: the BGs of modes 0-7
//! (with mosaic) and the sprites, in the priority order of the BG mode, where the windows do
//! not mask them, on the main screen and the sub screen; colour math of the two, and for the
//! hi-res modes and pseudo-hires the sub screen's dots between the main screen's in a line of
//! 512. Lines go into a buffer of 512 × 480, by field in interlaced frames, which as vblank
//! starts becomes the frame's picture, at the size the frame needs, while the buffer of the
//! picture before takes the lines of the next frame.
//!
//! References: fullsnes ("SNES PPU Video Memory (VRAM)", "SNES PPU Sprites (OBJs)", "SNES PPU
//! BG Priority", "SNES PPU Offset-per-Tile Mode", "SNES PPU Interlace/Hires", "SNES PPU
//! Color-Math", "SNES PPU Window", "SNES PPU Rotation/Scaling"), the SNESdev wiki ("Backgrounds", "Sprites", "Tilemaps",
//! "Offset-per-tile", "Tiles", "PPU registers", "Color math", "Windows").

use super::vram::Vram;
use super::{HEIGHT, Ppu, WIDTH};

/// Columns and rows of the line buffer: hi-res lines, interlaced frames.
pub const LINE_STRIDE: usize = 2 * WIDTH;
pub const MAX_ROWS: usize = 2 * HEIGHT;

/// A dot of a screen as the layers drawn so far cover it: the colour of the frontmost, BGR555
/// (the low 16 bits), its layer (bits 16-23) and depth (bits 24-31, 0 for the backdrop). Also a
/// dot of a BG's line or of the line's sprites, 0 for none. In a word, so that `merge` does the
/// same few operations on each, which the compiler does for several dots at once.
#[derive(Debug, Clone, Copy, Default)]
struct Dot(u32);

impl Dot {
    fn new(z: u8, colour: u16, layer: u8) -> Dot {
        Dot(u32::from(z) << 24 | u32::from(layer) << 16 | u32::from(colour))
    }

    fn z(self) -> u8 {
        (self.0 >> 24) as u8
    }

    fn colour(self) -> u16 {
        self.0 as u16
    }

    fn layer(self) -> u8 {
        (self.0 >> 16) as u8
    }
}

/// The layers, as colour math tells them apart: BG1-BG4 are 0-3.
const OBJ: u8 = 4;
/// Sprites of palettes 0-3, which colour math leaves alone.
const OBJ_NO_MATH: u8 = 5;
const BACKDROP: u8 = 6;

/// The windows' layers in their registers: BG1-BG4, OBJ, then the colour window.
const COLOUR_WINDOW: usize = 5;

/// The window masks of a line whose windows cover nothing.
static NO_MASKS: [[bool; WIDTH]; 6] = [[false; WIDTH]; 6];

/// The numbers of the dots of a line, a byte each, for the loop over a window's dots: with
/// the loop counting them, the compiler compared them as 64-bit numbers, which took games
/// 10-14% more cycles.
static DOT_NUMBERS: [u8; WIDTH] = {
    let mut x = [0; WIDTH];
    let mut i = 0;
    while i < WIDTH {
        x[i] = i as u8;
        i += 1;
    }
    x
};

/// The colour bits of a `Dot`.
const COLOUR: u32 = 0x7FFF;

/// CGRAM's colour `c` as the dots of BGs take it: with all the bits above its 15 set, so that
/// ANDed with a `Dot` of a layer and depth and the `COLOUR` bits it gives the `Dot` of the
/// colour there. Their tables of colours have 0 for the first colour of each palette, which is
/// transparent, and so gives 0.
fn opaque(c: u16) -> u32 {
    u32::from(c) & COLOUR | !COLOUR
}

/// The depths of the layers in a BG mode (larger is in front), 0 for a layer the mode does
/// not have: each BG's tiles of priority 0 and 1, the sprites of priorities 0-3.
struct Order {
    bg: [[u8; 2]; 4],
    obj: [u8; 4],
}

/// From front to back: OBJ3, BG1H, BG2H, OBJ2, BG1L, BG2L, OBJ1, BG3H, BG4H, OBJ0, BG3L, BG4L.
const MODE0: Order = Order { bg: [[8, 11], [7, 10], [2, 5], [1, 4]], obj: [3, 6, 9, 12] };
/// OBJ3, BG1H, BG2H, OBJ2, BG1L, BG2L, OBJ1, BG3H, OBJ0, BG3L.
const MODE1: Order = Order { bg: [[6, 9], [5, 8], [1, 3], [0, 0]], obj: [2, 4, 7, 10] };
/// With BGMODE bit 3, BG3's priority tiles come before all: BG3H, OBJ3, BG1H, BG2H, OBJ2,
/// BG1L, BG2L, OBJ1, OBJ0, BG3L.
const MODE1_BG3: Order = Order { bg: [[5, 8], [4, 7], [1, 10], [0, 0]], obj: [2, 3, 6, 9] };
/// Modes 2-5: OBJ3, BG1H, OBJ2, BG2H, OBJ1, BG1L, OBJ0, BG2L.
const MODE2: Order = Order { bg: [[3, 7], [1, 5], [0, 0], [0, 0]], obj: [2, 4, 6, 8] };
/// OBJ3, BG1H, OBJ2, OBJ1, BG1L, OBJ0.
const MODE6: Order = Order { bg: [[2, 5], [0, 0], [0, 0], [0, 0]], obj: [1, 3, 4, 6] };
/// OBJ3, OBJ2, BG2H (EXTBG), OBJ1, BG1, OBJ0, BG2L (EXTBG).
const MODE7: Order = Order { bg: [[3, 3], [1, 5], [0, 0], [0, 0]], obj: [2, 4, 6, 7] };

/// The sizes of sprites (width, height), small and large, by OBSEL bits 5-7.
const OBJ_SIZES: [[(u16, u16); 2]; 8] = [
    [(8, 8), (16, 16)],
    [(8, 8), (32, 32)],
    [(8, 8), (64, 64)],
    [(16, 16), (32, 32)],
    [(16, 16), (64, 64)],
    [(32, 32), (64, 64)],
    [(16, 32), (32, 64)],
    [(16, 32), (32, 32)],
];

/// Sprites a line can have, and 8-dot slivers of their tiles.
const OBJ_RANGE: usize = 32;
const OBJ_TILES: usize = 34;

/// How a BG of a mode is drawn: bits per dot, its first colour in CGRAM.
pub fn bg_format(mode: u8, bg: usize) -> Option<(u16, u16)> {
    Some(match (mode, bg) {
        (0, _) => (2, bg as u16 * 32),
        (1, 0 | 1) | (2, 0 | 1) | (3, 1) | (5, 0) | (6, 0) => (4, 0),
        (1, 2) | (4, 1) | (5, 1) => (2, 0),
        (3, 0) | (4, 0) => (8, 0),
        _ => return None,
    })
}

/// The colour of a dot of an 8-bit tile in direct colour: the dot's BBGGGRRR and the tile's
/// palette bits as the low bits of each.
pub fn direct_colour(c: u16, palette: u16) -> u16 {
    let r = (c & 7) << 2 | (palette & 1) << 1;
    let g = (c >> 3 & 7) << 2 | (palette & 2);
    let b = (c >> 6 & 3) << 3 | (palette & 4);
    b << 10 | g << 5 | r
}

impl Ppu {
    /// The picture of the last frame: its pixels (BGR555 with the brightness applied) in rows
    /// [`LINE_STRIDE`] apart, from the first of the first row to the last of the last, width
    /// (256, or 512 if a line of it was hi-res) and height (240, or 480 interlaced).
    pub fn picture(&self) -> (&[u16], usize, usize) {
        let (width, height) = (self.frame_width, self.frame_height);
        (&self.frame[..(height - 1) * LINE_STRIDE + width], width, height)
    }

    /// Lines of the frame are interlaced: the row of the buffer of line `v`.
    fn row(&self, v: u16) -> usize {
        if self.interlace_frame { 2 * usize::from(v) + usize::from(self.field) } else { usize::from(v) }
    }

    /// Draw line `v` (1-239) of the picture, what is left of it, as the registers and memories
    /// are now.
    pub fn render_line(&mut self, v: u16) {
        self.render_until(v, WIDTH as u16);
        self.drawn = 0;
    }

    /// Draw the dots of line `v` after those drawn already up to dot `x`, as the registers and
    /// memories are now: a register written in the middle of the line changes the dots from
    /// the one drawn as it is written on.
    pub fn render_until(&mut self, v: u16, x: u16) {
        let (from, to) = (usize::from(self.drawn), usize::from(x).min(WIDTH));
        if from >= to || usize::from(v) >= HEIGHT {
            return;
        }
        self.drawn = to as u16;
        crate::count!(if to == WIDTH { self.counters.lines += 1 } else { self.counters.line_parts += 1 });
        if self.forced_blank() {
            crate::count!(self.counters.blank_draws += 1);
            self.put_dots(v, from..to, false, &[0; WIDTH], &[0; WIDTH]);
            return;
        }
        let mode = self.r.bgmode & 7;
        let true_hires = mode == 5 || mode == 6;
        let hires = true_hires || self.r.setini & 0x08 != 0;
        crate::count!(*self.counters.mode_draws(mode) += 1);
        crate::count!(self.counters.hires_draws += u64::from(hires));
        let order = match mode {
            0 => &MODE0,
            1 if self.r.bgmode & 0x08 != 0 => &MODE1_BG3,
            1 => &MODE1,
            2..=5 => &MODE2,
            6 => &MODE6,
            _ => &MODE7,
        };
        let mut main = [Dot::new(0, self.cgram[0], BACKDROP); WIDTH];
        // The sub screen's backdrop is the fixed colour.
        let mut sub = [Dot::new(0, self.r.coldata, BACKDROP); WIDTH];
        let math = self.r.cgadsub & 0x3F != 0 && self.r.cgwsel & 0x30 != 0x30;
        let math_of_sub = math && self.r.cgwsel & 0x02 != 0;
        let (tm, ts) = (self.r.tm, if hires || math_of_sub { self.r.ts } else { 0 });
        let (clip, no_math) = (self.r.cgwsel >> 6, self.r.cgwsel >> 4 & 3);
        // Where the windows cover a layer, worked out for those whose masks are looked at: a
        // layer's where a screen draws it with its window, the colour window's where clipping
        // or colour math depends on it. Working out every layer's made games up to 2.5% slower.
        let looked_at = (tm & self.r.tmw | ts & self.r.tsw) & 0x1F
            | u8::from(matches!(clip, 1 | 2) || (math && matches!(no_math, 1 | 2))) << COLOUR_WINDOW;
        let mut buffers = self.scratch.0.take().unwrap_or_default();
        let (masks, covered) = if looked_at == 0 {
            (&NO_MASKS, 0)
        } else {
            let covered = self.windows(looked_at, &mut buffers.masks);
            (&buffers.masks, covered)
        };
        crate::count!(self.count_windows(covered));
        // Where the windows mask a layer on a screen (TMW, TSW).
        let masked = |layer: usize, on: u8| (covered & on & 1 << layer != 0).then(|| &masks[layer]);
        let slivers = &mut buffers.slivers;
        for bg in 0..4 {
            // Mode 7's BG1, and with EXTBG its BG2.
            let format = if mode == 7 {
                (bg == 0 || (bg == 1 && self.r.setini & 0x40 != 0)).then_some((8, 0))
            } else {
                bg_format(mode, bg)
            };
            let Some((bpp, palette)) = format else { continue };
            if (tm | ts) & 1 << bg == 0 {
                continue;
            }
            crate::count!(self.counters.bg_lines += 1);
            let direct = bpp == 8 && self.r.cgwsel & 1 != 0;
            // Mosaic: the BG's line of the first line of the block, its first dot's colour
            // over the block (`size` dots of the BG's line: of 256, or of 512 in hi-res), blocks
            // counted from line 1.
            let size = u16::from(self.r.mosaic >> 4) + 1;
            let mosaic = size > 1 && self.r.mosaic & 1 << bg != 0;
            let v_bg = if mosaic { v - (v - 1) % size } else { v };
            // The `Dot`s of the BG's tiles of priority 0 and 1, but for their colours.
            let z = order.bg[bg].map(|z| Dot::new(z, 0, bg as u8).0);
            let width = if true_hires { LINE_STRIDE } else { WIDTH };
            let line = if mode == 7 {
                self.mode7_line(v_bg, bg == 1, z, slivers);
                &mut slivers[..WIDTH]
            } else {
                let first = self.bg_line(bg, bpp, palette, direct, true_hires, v_bg, z, slivers);
                &mut slivers[first..first + width]
            };
            if mosaic {
                // In hi-res a block is `size` dots of the 512, not two of them per unit: the
                // Mosaic Mode 5 reference picture of the demo set has 16-dot blocks at size 16.
                let block = usize::from(size);
                for x in 0..width {
                    line[x] = line[x - x % block];
                }
            }
            // In the hi-res modes, the BG's even dots go to the sub screen and its odd ones to
            // the main screen.
            let halves: [[Dot; WIDTH]; 2];
            let (of_main, of_sub): (&[Dot; WIDTH], &[Dot; WIDTH]) = if true_hires {
                halves = [std::array::from_fn(|x| line[2 * x + 1]), std::array::from_fn(|x| line[2 * x])];
                (&halves[0], &halves[1])
            } else {
                let dots = line[..WIDTH].try_into().unwrap();
                (dots, dots)
            };
            if tm & 1 << bg != 0 {
                merge(&mut main, of_main, masked(bg, self.r.tmw));
            }
            if ts & 1 << bg != 0 {
                merge(&mut sub, of_sub, masked(bg, self.r.tsw));
            }
        }
        if (tm | ts) & 0x10 != 0 {
            let mut obj = [Dot(0); WIDTH];
            self.draw_sprites(v, order.obj, &mut obj);
            if tm & 0x10 != 0 {
                merge(&mut main, &obj, masked(4, self.r.tmw));
            }
            if ts & 0x10 != 0 {
                merge(&mut sub, &obj, masked(4, self.r.tsw));
            }
        }
        // Colour math, and the main screen's dots made black, where the colour window says.
        // A mask not worked out for this draw holds an earlier one's.
        let inside = if covered & 1 << COLOUR_WINDOW != 0 { &masks[COLOUR_WINDOW] } else { &NO_MASKS[COLOUR_WINDOW] };
        let subtract = self.r.cgadsub & 0x80 != 0;
        // In hi-res, a sub screen with nothing there shows colour 0, not the fixed colour.
        let colour0 = self.cgram[0];
        let sub_dot = |x: usize| if sub[x].layer() == BACKDROP { colour0 } else { sub[x].colour() };
        let mut main_out = [0u16; WIDTH];
        let mut sub_out = [0u16; WIDTH];
        if clip != 0 || math {
            crate::count!(self.counters.math_draws += 1);
            let rules = MathRules::new(self.r.cgwsel, self.r.cgadsub);
            let fixed = self.r.coldata;
            let case = |x: usize| {
                u32::from(main[x].layer()) << 2 | u32::from(inside[x]) << 1 | u32::from(sub[x].layer() == BACKDROP)
            };
            if subtract {
                rules.main_screen::<true>(&main, &sub, inside, fixed, &mut main_out);
            } else {
                rules.main_screen::<false>(&main, &sub, inside, fixed, &mut main_out);
            }
            // In hi-res, each sub screen dot goes through colour math too, as the main screen
            // dot before it does: made black with it, and with its colour where that one takes
            // the sub screen's. So the reference picture of PeterLemon's
            // HiColor64PerTileRowPseudoHiRes shows each dot as the mean of the two layers' dots
            // on either side of it, where the demo halves the sum of BG1 on the main screen and
            // BG2 on the sub screen. The first has no dot before it, and is left alone.
            if hires {
                sub_out[0] = sub_dot(0);
                for x in 1..WIDTH {
                    sub_out[x] = rules.apply(case(x - 1), sub_dot(x), main[x - 1].colour(), fixed, subtract);
                }
            }
        } else {
            for x in 0..WIDTH {
                main_out[x] = main[x].colour();
            }
            // Only hi-res lines show the sub screen's dots: working them out for every line
            // took games up to 1.2% more instructions.
            if hires {
                for (x, out) in sub_out.iter_mut().enumerate() {
                    *out = sub_dot(x);
                }
            }
        }
        self.put_dots(v, from..to, hires, &main_out, &sub_out);
        self.scratch.0 = Some(buffers);
    }

    /// Put dots `span` of line `v` into the lines drawn, the main screen's, and if `hires`
    /// the sub screen's between them in a line of 512. A line that turns hi-res in its middle
    /// has its dots before made pairs, and so do the dots after if it turns back.
    fn put_dots(&mut self, v: u16, span: std::ops::Range<usize>, hires: bool, main: &[u16; WIDTH], sub: &[u16; WIDTH]) {
        let row = self.row(v);
        let brightness = self.r.inidisp & 0x0F;
        let out = &mut self.lines[row * LINE_STRIDE..(row + 1) * LINE_STRIDE];
        let before = span.start > 0 && self.line_hires[row];
        if hires && span.start > 0 && !before {
            for x in (0..span.start).rev() {
                out[2 * x + 1] = out[x];
                out[2 * x] = out[x];
            }
        }
        let wide = hires || before;
        if brightness == 0x0F {
            // At full brightness every intensity is its own, as `apply_brightness` gives.
            put_span(out, span, wide, hires, main, sub, |c| c & 0x7FFF);
        } else {
            put_span(out, span, wide, hires, main, sub, |c| apply_brightness(c, brightness));
            crate::count!(self.counters.dim_draws += 1);
        }
        self.line_hires[row] = wide;
        self.frame_hires |= wide;
    }

    /// Count the window masks worked out for a draw: those of the layers of `covered`.
    #[cfg(any(feature = "counters", debug_assertions))]
    fn count_windows(&mut self, covered: u8) {
        let c = &mut self.counters;
        c.window_draws += u64::from(covered != 0);
        c.window_masks += u64::from(covered.count_ones());
    }

    /// The frame ends as vblank starts at line `vblank`: its picture is the lines drawn (and
    /// in an interlaced frame, the other field's as the frame before showed them), at 512
    /// columns if a line was hi-res, 480 rows if interlaced. Line 0 and the lines from
    /// `vblank` on are black. The buffer of the lines becomes the picture's, and that of the
    /// picture before takes the lines of the next frame: copying the lines into a picture of
    /// their own as each frame ended made games up to 1.5% slower.
    pub fn finish_frame(&mut self, vblank: u16) {
        if self.interlace_frame {
            self.take_other_field(vblank);
        }
        let wide = self.frame_hires;
        let width = if wide { LINE_STRIDE } else { WIDTH };
        let height = if self.interlace_frame { MAX_ROWS } else { HEIGHT };
        for r in 0..height {
            let v = if self.interlace_frame { r / 2 } else { r };
            let row = &mut self.lines[r * LINE_STRIDE..(r + 1) * LINE_STRIDE];
            if v == 0 || v >= usize::from(vblank) {
                row[..width].fill(0);
            } else if self.line_hires[r] && !wide {
                // A hi-res line of the other field in a frame without one: its main screen.
                for x in 0..WIDTH {
                    row[x] = row[2 * x + 1];
                }
            } else if !self.line_hires[r] && wide {
                for x in (0..WIDTH).rev() {
                    (row[2 * x], row[2 * x + 1]) = (row[x], row[x]);
                }
            }
        }
        std::mem::swap(&mut self.lines, &mut self.frame);
        self.frame_width = width;
        self.frame_height = height;
    }

    /// Put the lines of the other field of an interlaced frame, up to line `vblank`, into the
    /// lines drawn as the picture of the frame before shows them: its lines of that field, or
    /// if it was not interlaced, its lines themselves. The rows of the field in the buffer of
    /// the lines are of the picture before that one.
    fn take_other_field(&mut self, vblank: u16) {
        let (width, interlaced) = (self.frame_width, self.frame_height == MAX_ROWS);
        let other = usize::from(!self.field);
        for v in 1..usize::from(vblank) {
            let row = 2 * v + other;
            let from = if interlaced { row } else { v };
            self.lines[row * LINE_STRIDE..][..width].copy_from_slice(&self.frame[from * LINE_STRIDE..][..width]);
            self.line_hires[row] = width == LINE_STRIDE;
        }
    }

    /// Draw BG `bg`'s line at `v` into `slivers`, a sliver of 8 dots of its tiles in each 8 of
    /// them, and return where the line's first dot is among them: tiles of `bpp` bits with
    /// colours from CGRAM index `palette` on (or `direct` colour), 512 dots wide for the
    /// hi-res modes, their dots those of `z` by priority with their colours, 0 for none. Modes
    /// 2, 4 and 6 take each column's scroll from BG3's tilemap (offset-per-tile).
    #[allow(clippy::too_many_arguments)]
    fn bg_line(
        &mut self,
        bg: usize,
        bpp: u16,
        palette: u16,
        direct: bool,
        hires: bool,
        v: u16,
        z: [u32; 2],
        slivers: &mut [Dot; SLIVERS_LINE],
    ) -> usize {
        let (hofs, vofs) = (self.r.hofs[bg], self.r.vofs[bg]);
        let mut scroll = [(hofs, vofs); COLUMNS];
        let per_tile = matches!(self.r.bgmode & 7, 2 | 4 | 6);
        if per_tile {
            self.offsets_per_tile(bg, &mut scroll);
        }
        // The fine scroll, which every column has, cuts as many dots off the first sliver of
        // each. A hi-res mode's scroll counts dots of 256.
        let first = usize::from(hofs & 7) << u8::from(hires);
        let width = if hires { LINE_STRIDE } else { WIDTH };
        let count = (first + width).div_ceil(8);
        crate::count!(self.counters.bg_slivers += count as u64);
        let tiles = BgTiles::new(self, bg, hires, v, first, z);
        let out = &mut slivers[..8 * count];
        match bpp {
            2 | 4 => {
                let split = self.split_palettes(bpp, palette);
                if bpp == 2 {
                    tiles.draw::<2, _>(&self.vram, &split, &scroll, per_tile, out);
                } else {
                    tiles.draw::<4, _>(&self.vram, &split, &scroll, per_tile, out);
                }
            }
            _ if direct => tiles.draw::<8, _>(&self.vram, &DirectColour, &scroll, per_tile, out),
            _ => {
                // The BGs of 8 bits take their colours from CGRAM index 0 on.
                debug_assert_eq!(palette, 0);
                tiles.draw::<8, _>(&self.vram, &ColourTable(self.colour_table(bpp)), &scroll, per_tile, out);
            }
        }
        first
    }

    /// With offset-per-tile (modes 2, 4 and 6), BG `bg`'s scroll in each column of 8 dots:
    /// column 0, the one the fine scroll cuts, keeps the BG's, which `scroll` holds; column n
    /// takes the offsets of entry n - 1 of BG3's tilemap, from where BG3's scroll puts it.
    fn offsets_per_tile(&self, bg: usize, scroll: &mut [(u16, u16); COLUMNS]) {
        let mode = self.r.bgmode & 7;
        let hofs = self.r.hofs[bg];
        let (map3, wide3, tall3) = self.tilemap(2);
        let (col3, row3) = (self.r.hofs[2] >> 3, self.r.vofs[2] >> 3);
        let applies = 0x2000 << bg;
        for (n, (h, vv)) in scroll.iter_mut().enumerate().skip(1) {
            let entry = |row| self.vram[usize::from(map_address(map3, wide3, tall3, col3 + n as u16 - 1, row))];
            let first_row = entry(row3);
            if mode == 4 {
                // One row: bit 15 says whether the entry is a vertical offset.
                if first_row & applies != 0 {
                    if first_row & 0x8000 != 0 {
                        *vv = first_row & 0x3FF;
                    } else {
                        *h = (first_row & 0x3F8) | (hofs & 7);
                    }
                }
            } else {
                if first_row & applies != 0 {
                    *h = (first_row & 0x3F8) | (hofs & 7);
                }
                let second = entry(row3 + 1);
                if second & applies != 0 {
                    *vv = second & 0x3FF;
                }
            }
        }
    }

    /// Where the windows cover each layer of `layers` (a bit each: BG1-BG4, OBJ, colour), into
    /// `masks`, and the layers of those whose windows are enabled: the others' masks are left
    /// as they were. Worked out in place: made as an `Option` of each mask and moved into an
    /// array of them, they took games up to 1.6% more cycles.
    fn windows(&self, layers: u8, masks: &mut [[bool; WIDTH]; 6]) -> u8 {
        let mut covered = 0;
        for (layer, mask) in masks.iter_mut().enumerate() {
            if layers & 1 << layer != 0 && self.window(layer, mask) {
                covered |= 1 << layer;
            }
        }
        covered
    }

    /// Where the windows cover `layer` (BG1-BG4, OBJ, colour), into `mask`, or false for
    /// nowhere, leaving `mask` as it is: window 1 and window 2, each enabled and inverted by the
    /// layer's half of W12SEL, W34SEL or WOBJSEL, and if both are enabled combined by its
    /// WBGLOG or WOBJLOG (OR, AND, XOR, XNOR). A window covers the dots from its left to its
    /// right edge, none if left > right.
    fn window(&self, layer: usize, mask: &mut [bool; WIDTH]) -> bool {
        let r = &self.r;
        let sel = [r.w12sel, r.w12sel, r.w34sel, r.w34sel, r.wobjsel, r.wobjsel][layer] >> (4 * (layer & 1)) & 0x0F;
        let logic = match layer {
            0..=3 => r.wbglog >> (2 * layer) & 3,
            4 => r.wobjlog & 3,
            _ => r.wobjlog >> 2 & 3,
        };
        let (one, two) = (sel & 0x02 != 0, sel & 0x08 != 0);
        if !one && !two {
            return false;
        }
        // Whether the windows cover a dot inside window 1 or not and inside window 2 or not,
        // then each dot's case looked up: the same few operations on each dot, which the
        // compiler does for many at once.
        let covers = |in_one: bool, in_two: bool| {
            let (a, b) = (in_one != (sel & 0x01 != 0), in_two != (sel & 0x04 != 0));
            match (one, two) {
                (true, false) => a,
                (false, _) => b,
                _ => match logic {
                    0 => a | b,
                    1 => a & b,
                    2 => a ^ b,
                    _ => a == b,
                },
            }
        };
        let [neither, only_one, only_two, both] =
            [(false, false), (true, false), (false, true), (true, true)].map(|(a, b)| covers(a, b));
        let [left_one, right_one, left_two, right_two] = r.wh;
        for (&x, covered) in DOT_NUMBERS.iter().zip(mask.iter_mut()) {
            let (a, b) = ((left_one <= x) & (x <= right_one), (left_two <= x) & (x <= right_two));
            *covered = a & b & both | a & !b & only_one | !a & b & only_two | !a & !b & neither;
        }
        true
    }

    /// Mode 7's line at `v` into `line`, of BG1 or with `extbg` of BG2: a dot of the screen
    /// shows the dot of the 1024 × 1024 field that the matrix (M7A-M7D), the centre (M7X,
    /// M7Y) and the scroll take it to. The field's tilemap is the low bytes of VRAM's first
    /// 16K words, 128 × 128 tiles, and its 256 tiles of 8-bit dots the high bytes. Outside
    /// the field, M7SEL repeats it, leaves the dots transparent or shows tile 0. BG2 takes
    /// bit 7 of a dot as its priority and the rest as its colour. Each dot that of `z` by
    /// priority with its colour, 0 for none.
    ///
    /// A function of its own: inlined into [`Ppu::render_until`], the loop loaded the address
    /// of `line` and M7A from the stack for each dot, which took games in Mode 7 up to 1.7%
    /// more cycles.
    #[inline(never)]
    fn mode7_line(&self, v: u16, extbg: bool, z: [u32; 2], line: &mut [Dot]) {
        let r = &self.r;
        let [a, _, c, _] = r.m7.map(i32::from);
        let (start_x, start_y) = self.mode7_origin(v);
        let outside = r.m7sel >> 6;
        let direct = !extbg && r.cgwsel & 1 != 0;
        for (x, out) in line[..WIDTH].iter_mut().enumerate() {
            let tx = if r.m7sel & 1 != 0 { 255 - x as i32 } else { x as i32 };
            let (px, py) = ((start_x + a * tx) >> 8, (start_y + c * tx) >> 8);
            let in_field = (0..1024).contains(&px) && (0..1024).contains(&py);
            let tile = match outside {
                2 if !in_field => {
                    *out = Dot(0);
                    continue;
                }
                3 if !in_field => 0,
                _ => usize::from(self.vram[((py >> 3 & 127) * 128 + (px >> 3 & 127)) as usize] as u8),
            };
            let dot = (self.vram[tile * 64 + ((py & 7) * 8 + (px & 7)) as usize] >> 8) as u8;
            *out = Dot(if extbg {
                match dot & 0x7F {
                    0 => 0,
                    c => z[usize::from(dot >> 7)] | u32::from(self.cgram[usize::from(c)]) & COLOUR,
                }
            } else if dot == 0 {
                0
            } else if direct {
                z[0] | u32::from(direct_colour(u16::from(dot), 0))
            } else {
                z[0] | u32::from(self.cgram[usize::from(dot)]) & COLOUR
            });
        }
    }

    /// Where line `v` of the screen starts in Mode 7's field: (VRAM.X, VRAM.Y) in 1/256 dots
    /// for the dot whose SCREEN.X is 0, before [`Self::mode7_line`] adds M7A and M7C × SCREEN.X.
    fn mode7_origin(&self, v: u16) -> (i32, i32) {
        let r = &self.r;
        let [a, b, c, d] = r.m7.map(i32::from);
        // The scroll's distance from the centre, of up to 14 bits, keeps its sign and its low
        // 10 bits: bits 10-12 become copies of the sign.
        let origin = |scroll: i16, centre: i16| {
            let distance = i32::from(scroll) - i32::from(centre);
            if distance < 0 { distance | 0x1C00 } else { distance & !0x1C00 }
        };
        let (org_x, org_y) = (origin(r.m7hofs, r.m7x), origin(r.m7vofs, r.m7y));
        // The flip applies to the line that mosaic has already chosen.
        let screen_y = i32::from(if r.m7sel & 2 != 0 { v ^ 0xFF } else { v });
        // The multiplier drops each product's low 6 bits before they are summed, so the origin
        // and the line cannot be added together first.
        let product = |factor: i32, coordinate: i32| (factor * coordinate) & !0x3F;
        (
            product(a, org_x) + product(b, org_y) + product(b, screen_y) + i32::from(r.m7x) * 0x100,
            product(c, org_x) + product(d, org_y) + product(d, screen_y) + i32::from(r.m7y) * 0x100,
        )
    }

    /// BG `bg`'s tilemap: its address, and whether it is two screens wide and two high.
    fn tilemap(&self, bg: usize) -> (u16, bool, bool) {
        let sc = self.r.bgsc[bg];
        (u16::from(sc & 0xFC) << 8, sc & 1 != 0, sc & 2 != 0)
    }

    /// CGRAM's colours as dots of BGs take them ([`opaque`]) for a BG of `bpp`-bit tiles, by
    /// CGRAM index: 0 for the first colour of each palette, which is transparent. A dot of a
    /// tile is then one lookup, without a test of whether it has a colour. Made for each line
    /// of a BG of 8-bit tiles: copied whole, then with the first colours taken out, it takes a
    /// few dozen vector instructions, where a test of each entry made games about 2% slower.
    fn colour_table(&self, bpp: u16) -> [u32; 256] {
        let mut table = self.cgram.map(opaque);
        for first in table.iter_mut().step_by(1 << bpp) {
            *first = 0;
        }
        table
    }

    /// The palettes of a BG of `bpp`-bit tiles (2 or 4) whose first colour is at CGRAM index
    /// `palette` (0, or 32, 64 or 96 for mode 0's BGs of 2), split for byte shuffles: made
    /// again when CGRAM has changed since. Made for each line, they took most of what the
    /// shuffles save: games ran 0.1-0.9% faster than with each dot looked up in a
    /// [`Self::colour_table`], rather than 3-7%.
    fn split_palettes(&mut self, bpp: u16, palette: u16) -> SplitPalettes {
        let cache = &mut *self.palettes;
        if cache.cgram != *self.cgram {
            cache.cgram = *self.cgram;
            cache.made = 0;
        }
        let k = if bpp == 4 { 4 } else { usize::from(palette / 32) };
        if cache.made & 1 << k == 0 {
            cache.split[k] = SplitPalettes::new(&cache.cgram, bpp, usize::from(palette));
            cache.made |= 1 << k;
        }
        cache.split[k]
    }

    /// The sprites of line `v`: the first 32 on the line from the first sprite on (sprite 0,
    /// or with OAM priority rotation the one at the OAM address), then their tiles' slivers,
    /// from the last sprite's to the first's, up to 34. A sprite in front of another is the
    /// one before it, whatever their priorities. Each dot at the depth in `z` of its sprite's
    /// priority.
    fn draw_sprites(&mut self, v: u16, z: [u8; 4], line: &mut [Dot; WIDTH]) {
        let sizes = OBJ_SIZES[usize::from(self.r.obsel >> 5)];
        // With OBJ interlace in an interlaced frame, a line shows every other row of the
        // sprites, by field: they look half as tall.
        let obj_interlace = self.interlace_frame && self.r.setini & 0x02 != 0;
        let first = if self.oam_priority { usize::from(self.oam_addr >> 2) & 0x7F } else { 0 };
        let form = self.r.obsel >> 5 | u8::from(obj_interlace) << 3;
        if self.sprite_lines.form != form || self.sprite_lines.oam != *self.oam {
            self.sprite_lines.make(&self.oam, form);
            crate::count!(self.counters.sprite_layouts += 1);
        }
        // The sprites on the line, a bit each, from the first.
        let mut on = self.sprite_lines.lines[usize::from(v)].rotate_right(first as u32);
        let mut range = [0usize; OBJ_RANGE];
        let mut n = 0;
        while on != 0 {
            if n == OBJ_RANGE {
                self.range_over = true;
                break;
            }
            range[n] = (first + on.trailing_zeros() as usize) & 0x7F;
            on &= on - 1;
            n += 1;
        }
        crate::count!(self.counters.obj_draws += 1);
        crate::count!(self.counters.sprites += n as u64);
        let base = u16::from(self.r.obsel & 7) << 13;
        let gap = (u16::from(self.r.obsel >> 3 & 3) + 1) << 12;
        let mut tiles = 0;
        'sprites: for &s in range[..n].iter().rev() {
            let (x, y, (w, h)) = sprite_place(&self.oam, s, sizes);
            let [_, _, name, attr] = oam_entry(&self.oam, s);
            let (hflip, vflip) = (attr & 0x40 != 0, attr & 0x80 != 0);
            let mut dy = v.wrapping_sub(1).wrapping_sub(y) & 0xFF;
            if obj_interlace {
                dy = 2 * dy + u16::from(self.field);
            }
            if vflip {
                dy = h - 1 - dy;
            }
            let table = if attr & 1 != 0 { base.wrapping_add(gap) } else { base };
            let (name_col, name_row) = (u16::from(name) & 0x0F, u16::from(name) >> 4);
            let colours = 128 + u16::from(attr >> 1 & 7) * 16;
            // Palettes 4-7 (CGRAM 192-255) take part in colour math.
            let layer = if colours >= 192 { OBJ } else { OBJ_NO_MATH };
            let z = z[usize::from(attr >> 4 & 3)];
            let columns = w / 8;
            for t in 0..columns {
                let sx = (x + t * 8) & 511;
                if x != 256 && sx >= 256 && sx + 7 < 512 {
                    continue;
                }
                if tiles == OBJ_TILES {
                    self.time_over = true;
                    break 'sprites;
                }
                tiles += 1;
                let col = if hflip { columns - 1 - t } else { t };
                let tile = ((name_row + dy / 8) & 0x0F) << 4 | ((name_col + col) & 0x0F);
                let addr = table.wrapping_add(tile << 4).wrapping_add(dy & 7);
                let mut pixels = self.vram.sliver(addr, 4).to_le_bytes();
                if hflip {
                    pixels.reverse();
                }
                for (i, &c) in pixels.iter().enumerate() {
                    let dot = usize::from((sx + i as u16) & 511);
                    if c != 0 && dot < WIDTH {
                        line[dot] = Dot::new(z, self.cgram[usize::from(colours + u16::from(c))], layer);
                    }
                }
            }
        }
        crate::count!(self.counters.obj_slivers += tiles as u64);
    }
}

/// The sprites on each line, as OAM and the sprite sizes place them, worked out again when
/// one of these has changed since, usually once a frame: looking at each of the 128 sprites
/// for each line made games about 6% slower. Not part of the PPU's state, which OAM and the
/// registers are: PPUs in the same state are equal whatever they have worked out.
#[derive(Debug, Clone)]
pub(super) struct SpriteLines {
    /// OAM, and the sizes (OBSEL bits 5-7) with OBJ interlace (bit 3), as they were when
    /// `lines` was made; `form` is 0xFF before the first time.
    oam: [u8; 544],
    form: u8,
    /// By line, a bit for each sprite on it.
    lines: [u128; HEIGHT],
}

impl Default for SpriteLines {
    fn default() -> Self {
        Self { oam: [0; 544], form: 0xFF, lines: [0; HEIGHT] }
    }
}

impl PartialEq for SpriteLines {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SpriteLines {}

impl SpriteLines {
    /// Work the lines out for OAM `oam` and `form`.
    fn make(&mut self, oam: &[u8; 544], form: u8) {
        let sizes = OBJ_SIZES[usize::from(form & 7)];
        let obj_interlace = form & 8 != 0;
        self.oam = *oam;
        self.form = form;
        self.lines = [0; HEIGHT];
        for s in 0..128 {
            let (x, y, (w, h)) = sprite_place(oam, s, sizes);
            // Entirely off the left of the screen, but for X = -256, which counts.
            if x > 256 && x + w - 1 < 512 {
                continue;
            }
            // Sprites show a line below their Y, line 0 after line 255.
            for dy in 0..h >> u8::from(obj_interlace) {
                if let Some(line) = self.lines.get_mut(usize::from((y + 1 + dy) & 0xFF)) {
                    *line |= 1 << s;
                }
            }
        }
    }
}

/// The palettes of BGs of 2-bit and 4-bit tiles split for byte shuffles
/// ([`Ppu::split_palettes`]), as CGRAM was when they were made: those of 4 colours from CGRAM
/// index 0, 32, 64 and 96, then those of 16. Not part of the PPU's state, which CGRAM is.
#[derive(Debug, Clone)]
pub(super) struct PaletteCache {
    cgram: [u16; 256],
    /// Which of `split` are made for `cgram`: bit k for `split[k]`.
    made: u8,
    split: [SplitPalettes; 5],
}

impl Default for PaletteCache {
    fn default() -> Self {
        Self { cgram: [0; 256], made: 0, split: [SplitPalettes { low: [[0; 16]; 8], high: [[0; 16]; 8] }; 5] }
    }
}

impl PartialEq for PaletteCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for PaletteCache {}

/// The buffers [`Ppu::render_until`] works in, kept from draw to draw: made and cleared for
/// each, they took games 1.7% more cycles on average and up to 2.7%. A draw writes the parts
/// it reads: the dots of a BG's line ([`Ppu::bg_line`], [`Ppu::mode7_line`]) and the masks of
/// the layers whose windows it works out ([`Ppu::windows`]). Taken out while a draw works in
/// them, as it calls methods of the PPU. Not part of the PPU's state.
#[derive(Debug, Clone)]
pub(super) struct LineScratch(Option<Box<LineBuffers>>);

/// The slivers of a BG's line, and the window masks of the layers.
#[derive(Debug, Clone)]
pub(super) struct LineBuffers {
    slivers: [Dot; SLIVERS_LINE],
    masks: [[bool; WIDTH]; 6],
}

impl Default for LineBuffers {
    fn default() -> Self {
        Self { slivers: [Dot(0); SLIVERS_LINE], masks: [[false; WIDTH]; 6] }
    }
}

impl Default for LineScratch {
    fn default() -> Self {
        Self(Some(Box::default()))
    }
}

impl PartialEq for LineScratch {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for LineScratch {}

/// Sprite `s`'s 4 bytes in the low table of OAM `oam`.
fn oam_entry(oam: &[u8; 544], s: usize) -> [u8; 4] {
    let o = &oam[s * 4..s * 4 + 4];
    [o[0], o[1], o[2], o[3]]
}

/// Sprite `s`'s X (9 bits), Y and size.
fn sprite_place(oam: &[u8; 544], s: usize, sizes: [(u16, u16); 2]) -> (u16, u16, (u16, u16)) {
    let [x, y, ..] = oam_entry(oam, s);
    let high = oam[0x200 + s / 4] >> (2 * (s % 4));
    (u16::from(x) | u16::from(high & 1) << 8, u16::from(y), sizes[usize::from(high >> 1 & 1)])
}

/// The word address of the entry of a tilemap at `map` for tile column `tx` and row `ty`: a
/// tilemap is one to four screens of 32×32 entries, side by side if `wide`, one above
/// another if `tall`, repeated. VRAM's 32K words wrap around: a tilemap at $FC00 (BGnSC bits
/// 2-7 set) is at $7C00, and its other screens at $0000 on.
pub fn map_address(map: u16, wide: bool, tall: bool, tx: u16, ty: u16) -> u16 {
    let mut addr = u32::from(map) + u32::from(ty & 31) * 32 + u32::from(tx & 31);
    if wide && tx & 32 != 0 {
        addr += 0x400;
    }
    if tall && ty & 32 != 0 {
        addr += if wide { 0x800 } else { 0x400 };
    }
    (addr & 0x7FFF) as u16
}

/// Put a layer's dots into `screen` where they are nearer than what is there and the window
/// `mask`, if any, does not cover them. The same operations on every dot, choosing rather than
/// branching, so that they are done on several at once.
fn merge(screen: &mut [Dot; WIDTH], dots: &[Dot; WIDTH], mask: Option<&[bool; WIDTH]>) {
    match mask {
        Some(mask) => {
            for ((d, &p), &hidden) in screen.iter_mut().zip(dots).zip(mask) {
                *d = if p.z() > d.z() && !hidden { p } else { *d };
            }
        }
        None => {
            for (d, &p) in screen.iter_mut().zip(dots) {
                *d = if p.z() > d.z() { p } else { *d };
            }
        }
    }
}

/// What colour math does to a main screen dot, in each case of its layer, whether the colour
/// window covers it and whether the sub screen has nothing there: bit `layer << 2 | inside <<
/// 1 | transparent` of each set. Taken out with a shift rather than looked up in a table, and
/// the colour worked out whether colour math takes place or not, so that the compiler does
/// several dots at once.
#[derive(Debug, Clone, Copy, Default)]
struct MathRules {
    /// The dot takes part in colour math.
    on: u32,
    /// The colour window makes it black.
    black: u32,
    /// The other operand is the sub screen's dot, not the fixed colour.
    of_sub: u32,
    halve: u32,
}

/// The cases of [`MathRules`], and those inside the colour window and with nothing on the sub
/// screen: bits 1 and 0 of each.
const CASES: u32 = (1 << (4 * (BACKDROP as u32 + 1))) - 1;
const INSIDE: u32 = CASES / 0xF * 0b1100;
const TRANSPARENT: u32 = CASES / 0xF * 0b1010;

impl MathRules {
    /// The rules of CGWSEL `cgwsel` and CGADSUB `cgadsub`, each case's bit worked out for all
    /// of them at once: a loop over the cases made games up to 2.5% slower.
    fn new(cgwsel: u8, cgadsub: u8) -> MathRules {
        let math = cgadsub & 0x3F != 0 && cgwsel & 0x30 != 0x30;
        let math_of_sub = math && cgwsel & 0x02 != 0;
        // Where a region setting of CGWSEL (bits 6-7, bits 4-5) holds: nowhere, outside the
        // colour window, inside it, everywhere.
        let region = |setting: u8| [0, CASES & !INSIDE, INSIDE, CASES][usize::from(setting & 3)];
        // The layers that CGADSUB puts in colour math: BG1-BG4, OBJ (of palettes 4-7) and
        // the backdrop, by bits 0-5; then their cases.
        let layers = u32::from(cgadsub & 0x1F) | u32::from(cgadsub & 0x20) << (BACKDROP - 5);
        let of_layers =
            (0..=u32::from(BACKDROP)).fold(0, |set, layer| set | ((layers >> layer & 1) * (0xF << (4 * layer))));
        let black = region(cgwsel >> 6);
        // A sub screen with nothing there gives the fixed colour, not halved.
        let transparent_sub = if math_of_sub { TRANSPARENT } else { 0 };
        MathRules {
            on: if math { of_layers & !region(cgwsel >> 4) } else { 0 },
            black,
            of_sub: if math_of_sub { CASES & !TRANSPARENT } else { 0 },
            halve: if cgadsub & 0x40 != 0 { CASES & !transparent_sub & !black } else { 0 },
        }
    }

    /// The main screen's dots `main` after colour math into `out`, with the sub screen's dots
    /// `sub`, the fixed colour `fixed`, and the colour window over the dots of `inside`,
    /// subtracting or adding. A function of its own for each, which works out only the one:
    /// inlined into [`Ppu::render_until`] and working out both for each dot, it took games
    /// 0.7-2.3% more instructions.
    #[inline(never)]
    fn main_screen<const SUBTRACT: bool>(
        self,
        main: &[Dot; WIDTH],
        sub: &[Dot; WIDTH],
        inside: &[bool; WIDTH],
        fixed: u16,
        out: &mut [u16; WIDTH],
    ) {
        for (((o, m), s), &inside) in out.iter_mut().zip(main).zip(sub).zip(inside) {
            let case = u32::from(m.layer()) << 2 | u32::from(inside) << 1 | u32::from(s.layer() == BACKDROP);
            *o = self.apply(case, m.colour(), s.colour(), fixed, SUBTRACT);
        }
    }

    /// The dot of colour `colour` in `case` after colour math, with `other` the other
    /// screen's dot it goes with and `fixed` the fixed colour.
    #[inline(always)]
    fn apply(self, case: u32, colour: u16, other: u16, fixed: u16, subtract: bool) -> u16 {
        let holds = |set: u32| set >> case & 1 != 0;
        let colour = if holds(self.black) { 0 } else { colour };
        let operand = if holds(self.of_sub) { other } else { fixed };
        let mixed = colour_math(colour, operand, subtract, holds(self.halve));
        if holds(self.on) { mixed } else { colour }
    }
}

/// `a` plus or minus `b`, each channel halved if `halve`, then kept within 0-31: the three
/// channels at once, each in a byte of a word, where no carry or borrow reaches the next.
fn colour_math(a: u16, b: u16, subtract: bool, halve: bool) -> u16 {
    let spread = |c: u16| {
        let c = u32::from(c);
        c & 0x1F | (c & 0x3E0) << 3 | (c & 0x7C00) << 6
    };
    // 31 in each channel of `v` whose bit 5 is set.
    let bit5 = |v: u32| ((v & 0x20_2020) >> 5) * 0x1F;
    let (a, b) = (spread(a), spread(b));
    let v = if subtract {
        // 32 plus the difference, whose bit 5 is clear where the difference is negative: 0
        // there.
        let d = (a | 0x20_2020) - b;
        d & bit5(d)
    } else {
        a + b
    };
    // A sum over 31, whose bit 5 is set, made 31 unless halved.
    let v = if halve { v >> 1 } else { v | bit5(v) };
    (v & 0x1F | v >> 3 & 0x3E0 | v >> 6 & 0x7C00) as u16
}

/// Columns of 8 dots of a line that offset-per-tile scrolls each its own way: 32 and the one
/// that the fine scroll cuts in two.
const COLUMNS: usize = 33;

/// Dots of the slivers of a BG's line ([`Ppu::bg_line`]): a hi-res line's 512 from up to 14
/// dots into the first sliver.
const SLIVERS_LINE: usize = LINE_STRIDE + 16;

/// What the slivers of a BG's line have in common.
struct BgTiles {
    /// The tilemap's address, and whether it is two screens wide and two high.
    map: u32,
    wide: bool,
    tall: bool,
    /// The address of the tiles.
    chr: u32,
    /// The tiles are 16 dots wide, 16 high.
    wide_tiles: bool,
    tall_tiles: bool,
    /// A hi-res mode's: a line is 512 of the BG's dots, and the horizontal scroll counts dots
    /// of 256.
    hires: bool,
    /// The line, before the vertical scroll: in an interlaced frame a hi-res mode's lines are
    /// those of both fields, and its vertical scroll counts them.
    y: u16,
    /// Where the line's first dot is in the first sliver.
    first: u32,
    /// The `Dot`s of the tiles of priority 0 and 1 with their colour bits set, to be ANDed
    /// with them.
    keep: [u32; 2],
}

/// Where a BG's line is in its tilemap and tiles, as its scroll puts it.
struct TileRow {
    /// The address of the row's first entry in the tilemap's left screen.
    map_row: u32,
    /// The line of the BG (bits 0-9).
    y: u32,
    /// The BG's dot (of bits 0-10) at the start of the first sliver.
    x: u32,
}

impl BgTiles {
    fn new(ppu: &Ppu, bg: usize, hires: bool, v: u16, first: usize, z: [u32; 2]) -> BgTiles {
        let (map, wide, tall) = ppu.tilemap(bg);
        let tall_tiles = ppu.r.bgmode & (0x10 << bg) != 0;
        BgTiles {
            map: u32::from(map),
            wide,
            tall,
            chr: u32::from(ppu.r.nba[bg / 2] >> (4 * (bg & 1)) & 0x0F) << 12,
            // The hi-res modes' tiles are 16 dots wide; the tile size makes them 16 high.
            wide_tiles: tall_tiles || hires,
            tall_tiles,
            hires,
            y: if hires && ppu.interlace_frame { 2 * v + u16::from(ppu.field) } else { v },
            first: first as u32,
            keep: z.map(|z| z | COLOUR),
        }
    }

    /// The row of the line with scroll `hofs`, `vofs`.
    #[inline(always)]
    fn row(&self, hofs: u16, vofs: u16) -> TileRow {
        let y = self.y.wrapping_add(vofs) & 0x3FF;
        let ty = u32::from(y >> if self.tall_tiles { 4 } else { 3 });
        let mut map_row = self.map + (ty & 31) * 32;
        if self.tall && ty & 32 != 0 {
            map_row += if self.wide { 0x800 } else { 0x400 };
        }
        let h = u32::from(hofs) << u8::from(self.hires);
        TileRow { map_row, y: u32::from(y), x: h.wrapping_sub(self.first) }
    }

    /// Where the sliver of row `row` from the BG's dot `x`, the first of a sliver of a tile, is
    /// in VRAM, and its entry in the tilemap.
    #[inline(always)]
    fn sliver_at<const BPP: u16>(&self, vram: &Vram, row: &TileRow, x: u32) -> (u16, u16) {
        let x = x & 0x7FF;
        let tx = x >> if self.wide_tiles { 4 } else { 3 };
        let right_screen = if self.wide && tx & 32 != 0 { 0x400 } else { 0 };
        let entry = vram[((row.map_row + (tx & 31) + right_screen) & 0x7FFF) as usize];
        let (hflip, vflip) = (u32::from(entry >> 14 & 1), u32::from(entry >> 15));
        let mut tile = u32::from(entry & 0x3FF);
        if self.wide_tiles {
            // A 16-dot tile is two: n and n + 1.
            tile += (x >> 3 & 1) ^ hflip;
        }
        if self.tall_tiles {
            tile += 16 * ((row.y >> 3 & 1) ^ vflip);
        }
        // A tile's rows are a word apart, from the bottom one if it is flipped.
        let row_in_tile = if vflip != 0 { 7 - (row.y & 7) } else { row.y & 7 };
        ((self.chr + tile * u32::from(BPP) * 4 + row_in_tile) as u16, entry)
    }

    /// Draw the line's slivers of tiles of `BPP` bits, coloured by `colours`, into `out`, 8 dots
    /// each, with the scroll of each column in `scroll` if `per_tile`, else its first.
    ///
    /// A function of its own for each kind of tile and colour: inlined into
    /// [`Ppu::render_until`], with the tests of each kind made for each sliver and the slivers
    /// that the ends of the line cut drawn in part, the loop took about twice the instructions
    /// for each sliver, and games 2-6% more cycles in all. Where each sliver is comes first,
    /// for all of them, then their dots: in one loop, a sliver's entry, row and colours are
    /// loads that wait on each other, and fewer slivers were under way at once, which took
    /// games another 4-7% more cycles.
    #[inline(never)]
    fn draw<const BPP: u16, C: SliverColours>(
        &self,
        vram: &Vram,
        colours: &C,
        scroll: &[(u16, u16); COLUMNS],
        per_tile: bool,
        out: &mut [Dot],
    ) {
        let mut at = [(0, 0); SLIVERS_LINE / 8];
        let at = &mut at[..out.len() / 8];
        if per_tile {
            // A column of the hi-res modes is two slivers.
            let shift = u8::from(self.hires);
            for (k, at) in at.iter_mut().enumerate() {
                let (hofs, vofs) = scroll[k >> shift];
                let row = self.row(hofs, vofs);
                *at = self.sliver_at::<BPP>(vram, &row, row.x + 8 * k as u32);
            }
        } else {
            let row = self.row(scroll[0].0, scroll[0].1);
            for (k, at) in at.iter_mut().enumerate() {
                *at = self.sliver_at::<BPP>(vram, &row, row.x + 8 * k as u32);
            }
        }
        for (out, &(addr, entry)) in out.chunks_exact_mut(8).zip(&*at) {
            // A byte a dot, the first in the low one.
            let pixels = vram.sliver(addr, BPP);
            let pixels = if entry & 0x4000 != 0 { pixels.swap_bytes() } else { pixels };
            let keep = self.keep[usize::from(entry >> 13 & 1)];
            out.copy_from_slice(&colours.dots(u32::from(entry >> 10 & 7), pixels, keep));
        }
    }
}

/// The colours of a BG's dots, as dots of its line.
trait SliverColours {
    /// The 8 dots of palette `pal` (0-7) with the colour indices in the bytes of `pixels` (the
    /// first in the low byte): their colours ANDed with `keep`, a `Dot` with the colour bits
    /// set, 0 for colour 0.
    fn dots(&self, pal: u32, pixels: u64, keep: u32) -> [Dot; 8];
}

/// For tiles of 2 or 4 bits.
impl SliverColours for SplitPalettes {
    #[inline(always)]
    fn dots(&self, pal: u32, pixels: u64, keep: u32) -> [Dot; 8] {
        self.look_up_8(pal as usize, pixels, keep)
    }
}

/// For tiles of 8 bits, by CGRAM index ([`Ppu::colour_table`]).
struct ColourTable([u32; 256]);

impl SliverColours for ColourTable {
    #[inline(always)]
    fn dots(&self, _: u32, pixels: u64, keep: u32) -> [Dot; 8] {
        // With the number of dots known, the compiler does the lookups side by side.
        std::array::from_fn(|i| Dot(self.0[usize::from((pixels >> (8 * i)) as u8)] & keep))
    }
}

/// For tiles of 8 bits in direct colour.
struct DirectColour;

impl SliverColours for DirectColour {
    #[inline(always)]
    fn dots(&self, pal: u32, pixels: u64, keep: u32) -> [Dot; 8] {
        std::array::from_fn(|i| {
            let c = (pixels >> (8 * i)) as u8;
            Dot(if c == 0 { 0 } else { keep & (u32::from(direct_colour(u16::from(c), pal as u16)) | !COLOUR) })
        })
    }
}

/// The 8 palettes of a BG of tiles of 2 or 4 bits, the low 16 bits of each colour as dots of
/// BGs take it ([`opaque`]), 0 for each first colour, which is transparent: the low bytes and
/// the high bytes of each palette's colours (up to 16), so that a byte shuffle looks up the 8
/// dots of a sliver at once, without reading memory a dot at a time. Bit 15 of a colour stands
/// for the bits above it.
#[derive(Debug, Clone, Copy)]
struct SplitPalettes {
    low: [[u8; 16]; 8],
    high: [[u8; 16]; 8],
}

impl SplitPalettes {
    /// The palettes of `cgram` of `bpp`-bit tiles, the first at index `first`.
    fn new(cgram: &[u16; 256], bpp: u16, first: usize) -> SplitPalettes {
        let colours = 1 << bpp;
        let mut s = SplitPalettes { low: [[0; 16]; 8], high: [[0; 16]; 8] };
        for pal in 0..8 {
            for i in 1..colours {
                let c = opaque(cgram[first + pal * colours + i]);
                s.low[pal][i] = c as u8;
                s.high[pal][i] = (c >> 8) as u8;
            }
        }
        s
    }

    /// Colour `c` of palette `pal`, as dots of BGs take it ([`opaque`]).
    #[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "avx2"))))]
    #[inline(always)]
    fn look_up(&self, pal: usize, c: u8) -> u32 {
        let c = usize::from(c & 15);
        // Bit 15 copied into the bits above.
        i32::from(i16::from_le_bytes([self.low[pal][c], self.high[pal][c]])) as u32
    }

    /// The dots of palette `pal` at the 8 indices in the bytes of `pixels` (the first in the
    /// low byte): their colours ANDed with `keep`, a `Dot` with the colour bits set.
    #[inline(always)]
    fn look_up_8(&self, pal: usize, pixels: u64, keep: u32) -> [Dot; 8] {
        #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
        {
            use std::arch::x86_64::{
                _mm_cvtsi64_si128, _mm_loadu_si128, _mm_shuffle_epi8, _mm_unpacklo_epi8, _mm256_and_si256,
                _mm256_cvtepi16_epi32, _mm256_set1_epi32, _mm256_storeu_si256,
            };
            let mut out = [Dot(0); 8];
            // SAFETY: the build enables AVX2 (see the cfg above); the loads read 16 bytes of
            // the arrays, the store writes the 32 of `out`, with no alignment.
            unsafe {
                let at = _mm_cvtsi64_si128(pixels as i64);
                let low = _mm_shuffle_epi8(_mm_loadu_si128(self.low[pal].as_ptr().cast()), at);
                let high = _mm_shuffle_epi8(_mm_loadu_si128(self.high[pal].as_ptr().cast()), at);
                let colours = _mm256_cvtepi16_epi32(_mm_unpacklo_epi8(low, high));
                _mm256_storeu_si256(out.as_mut_ptr().cast(), _mm256_and_si256(colours, _mm256_set1_epi32(keep as i32)));
            }
            out
        }
        #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
        std::array::from_fn(|i| Dot(self.look_up(pal, (pixels >> (8 * i)) as u8) & keep))
    }
}

/// Put dots `span` of a line into `out`, a line of 512 if `wide`, each made a colour of the
/// picture by `bright`: in a wide line, a dot of the main screen with the sub screen's before
/// it if `hires`, otherwise twice. The loops go over slices of the span rather than index
/// the arrays by dot: a test of each index kept the compiler from doing the last 64 dots of a
/// line, or a part of fewer, with vector instructions, which made games up to 2% slower.
#[inline]
fn put_span(
    out: &mut [u16],
    span: std::ops::Range<usize>,
    wide: bool,
    hires: bool,
    main: &[u16; WIDTH],
    sub: &[u16; WIDTH],
    bright: impl Fn(u16) -> u16,
) {
    let (main, sub) = (&main[span.clone()], &sub[span.clone()]);
    if !wide {
        for (o, &m) in out[span].iter_mut().zip(main) {
            *o = bright(m);
        }
        return;
    }
    let out = out[2 * span.start..2 * span.end].chunks_exact_mut(2);
    if hires {
        for ((pair, &m), &s) in out.zip(main).zip(sub) {
            pair[0] = bright(s);
            pair[1] = bright(m);
        }
    } else {
        for (pair, &m) in out.zip(main) {
            let m = bright(m);
            pair[0] = m;
            pair[1] = m;
        }
    }
}

/// Each 5-bit intensity of `colour` at brightness `b` (0-15): `b + 1` sixteenths of it,
/// rounded down. One multiply scales all three, as blue stays in bits 0-4, red in 10-14 and
/// green moves to 21-25: a product, at most 31 * 16, takes 9 bits and so stays clear of the
/// next intensity. Being arithmetic, the loops of `put_span` do it for many dots at once.
#[inline]
fn apply_brightness(colour: u16, b: u8) -> u16 {
    let c = u32::from(colour);
    let scaled = (((c & 0x7C1F) | (c & 0x03E0) << 16) * (u32::from(b) + 1)) >> 4;
    (scaled & 0x7C1F | scaled >> 16 & 0x03E0) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PPU out of forced blank at full brightness, with VRAM, CGRAM and OAM as given by
    /// the test.
    fn ppu() -> Ppu {
        let mut p = Ppu::new(false);
        p.r.inidisp = 0x0F;
        // Sprites off the screen: Y 240.
        for s in 0..128 {
            p.oam[s * 4 + 1] = 240;
        }
        p
    }

    #[test]
    fn brightness_takes_b_plus_1_sixteenths_of_each_intensity() {
        for b in 0..16 {
            for c in 0..=u16::MAX {
                let part = |shift: u16| ((c >> shift & 0x1F) * (u16::from(b) + 1) / 16) << shift;
                let want = part(0) | part(5) | part(10);
                assert_eq!(apply_brightness(c, b), want, "colour {c:04X} at brightness {b}");
            }
        }
    }

    #[test]
    fn full_brightness_keeps_each_colour() {
        for c in 0..=u16::MAX {
            assert_eq!(apply_brightness(c, 15), c & 0x7FFF, "colour {c:04X}");
        }
    }

    /// Store tile `n` of 4 bits per dot at `chr`, every dot of row r colour `colour(r, x)`.
    fn tile4(p: &mut Ppu, chr: usize, n: usize, colour: impl Fn(usize, usize) -> u8) {
        for r in 0..8 {
            let mut planes = [0u8; 4];
            for x in 0..8 {
                let c = colour(r, x);
                for (k, plane) in planes.iter_mut().enumerate() {
                    *plane |= (c >> k & 1) << (7 - x);
                }
            }
            let at = chr + n * 16 + r;
            p.vram.set(at, u16::from_le_bytes([planes[0], planes[1]]));
            p.vram.set(at + 8, u16::from_le_bytes([planes[2], planes[3]]));
        }
    }

    fn line(p: &Ppu, v: usize) -> &[u16] {
        &p.lines[v * LINE_STRIDE..v * LINE_STRIDE + WIDTH]
    }

    #[test]
    fn a_mode_1_bg_scrolls_flips_and_takes_its_palette() {
        let mut p = ppu();
        p.r.bgmode = 1;
        p.r.tm = 0x01;
        // BG1: tilemap at $1000, tiles at $2000.
        p.r.bgsc[0] = 0x10;
        p.r.nba[0] = 0x02;
        // Tile 1: each dot's colour is its column + 1.
        tile4(&mut p, 0x2000, 1, |_, x| x as u8 + 1);
        // Row 2 of the tilemap: tile 1 with palette 3, then flipped horizontally.
        p.vram.set(0x1000 + 2 * 32, 0x0C01);
        p.vram.set(0x1000 + 2 * 32 + 1, 0x4C01);
        for c in 0..16 {
            p.cgram[3 * 16 + c] = 0x100 + c as u16;
        }
        p.cgram[0] = 0x7FFF;
        // Line 20 with VOFS -4 shows row 16, the tilemap's row 2; HOFS 3.
        p.r.vofs[0] = 0x3FC;
        p.r.hofs[0] = 3;
        p.render_line(20);
        let l = line(&p, 20);
        assert_eq!(&l[..5], [0x104, 0x105, 0x106, 0x107, 0x108]);
        assert_eq!(&l[5..13], [0x108, 0x107, 0x106, 0x105, 0x104, 0x103, 0x102, 0x101]);
        assert_eq!(l[13], 0x7FFF, "colour 0 lets the backdrop show");
    }

    #[test]
    fn split_palettes_give_the_dots_that_the_colour_table_gives() {
        let mut p = ppu();
        for (i, c) in p.cgram.iter_mut().enumerate() {
            *c = (i as u16).wrapping_mul(0x9E37) & 0x7FFF;
        }
        // Mode 0's BGs of 2 bits from CGRAM index 0, 32, 64 and 96, the others from 0.
        for (bpp, palette) in [(2, 0), (2, 32), (2, 64), (2, 96), (4, 0)] {
            let table = p.colour_table(bpp);
            let split = p.split_palettes(bpp, palette);
            for pal in 0..8u16 {
                let first = palette + pal * (1 << bpp);
                for c in 0..1u16 << bpp {
                    let want = table[usize::from(first + c)];
                    assert_eq!(split.look_up(usize::from(pal), c as u8), want, "{bpp} bits, palette {pal}, colour {c}");
                }
                let pixels = 0x0703_0201_0005_0300 & (0x0101_0101_0101_0101 * ((1 << bpp) - 1));
                let keep = Dot::new(5, 0, 1).0 | COLOUR;
                let eight = split.look_up_8(usize::from(pal), pixels, keep).map(|d| d.0);
                let each: [u32; 8] =
                    std::array::from_fn(|i| split.look_up(usize::from(pal), (pixels >> (8 * i)) as u8) & keep);
                assert_eq!(eight, each, "{bpp} bits, palette {pal}");
            }
        }
    }

    #[test]
    fn a_bg_takes_cgram_as_it_is_as_the_line_is_drawn() {
        let mut p = striped();
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 1);
        // Changed without a write to the port, as by a debugger or a state loaded.
        p.cgram[1] = 0x1234;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 0x1234);
    }

    #[test]
    fn tilemaps_wrap_around_at_the_end_of_vram() {
        // At $FC00, which is $7C00: the screens to the right and below start at $0000.
        assert_eq!(map_address(0xFC00, false, false, 31, 31), 0x7FFF);
        assert_eq!(map_address(0xFC00, true, false, 32, 0), 0x0000);
        assert_eq!(map_address(0xFC00, false, true, 0, 32), 0x0000);
        assert_eq!(map_address(0xFC00, true, true, 63, 63), 0x0BFF);
        assert_eq!(map_address(0x7C00, true, true, 63, 63), 0x0BFF);
    }

    #[test]
    fn sixteen_dot_tiles_are_four_tiles() {
        let mut p = ppu();
        p.r.bgmode = 0x11;
        p.r.tm = 0x01;
        p.r.bgsc[0] = 0x10;
        // Tiles 0, 1, 16 and 17 are coloured 1 to 4.
        for (n, c) in [(0, 1), (1, 2), (16, 3), (17, 4)] {
            tile4(&mut p, 0, n, |_, _| c);
        }
        for c in 0..5 {
            p.cgram[c] = c as u16;
        }
        p.vram.set(0x1000, 0x0000);
        p.vram.set(0x1001, 0xC000);
        let colours = |p: &Ppu, v: usize| [0, 8, 16, 24].map(|x| line(p, v)[x]);
        p.render_line(1);
        assert_eq!(colours(&p, 1), [1, 2, 4, 3], "line 1 is row 1: the top half");
        p.render_line(9);
        assert_eq!(colours(&p, 9), [3, 4, 2, 1], "flipped both ways");
    }

    #[test]
    fn bgs_and_sprites_cover_each_other_by_priority() {
        let mut p = ppu();
        p.r.bgmode = 1;
        p.r.tm = 0x15;
        p.r.bgsc = [0x10, 0, 0x14, 0];
        tile4(&mut p, 0, 1, |_, _| 1);
        // BG3's tiles at $3000, of 2 bits per dot: tile 1 is colour 3.
        p.r.nba[1] = 0x03;
        for a in 0x3008..0x3010 {
            p.vram.set(a, 0xFFFF);
        }
        p.vram.set(0x1000, 0x0001);
        p.vram.set(0x1400, 0x2001);
        p.cgram[1] = 0x0011;
        p.cgram[3] = 0x0033;
        // Sprite 0 at (0, 0): tile 0 of the sprite table, colour 1 of palette 0.
        tile4(&mut p, 0x4000, 0, |_, _| 1);
        p.r.obsel = 0x02;
        p.oam[0..4].copy_from_slice(&[0, 0, 0, 0x10]);
        p.oam[0x200] = 0;
        p.cgram[129] = 0x0055;
        let front = |p: &mut Ppu, attr: u8| {
            p.oam[3] = attr;
            p.render_line(1);
            line(p, 1)[0]
        };
        assert_eq!(front(&mut p, 0x20), 0x0055, "OBJ2 in front of BG1L");
        assert_eq!(front(&mut p, 0x10), 0x0011, "OBJ1 behind BG1L");
        p.r.tm = 0x14;
        assert_eq!(front(&mut p, 0x10), 0x0055, "OBJ1 in front of BG3H");
        assert_eq!(front(&mut p, 0x00), 0x0033, "OBJ0 behind BG3H");
        p.r.bgmode = 0x09;
        assert_eq!(front(&mut p, 0x30), 0x0033, "with BGMODE bit 3, BG3H in front of all");
    }

    #[test]
    fn earlier_sprites_cover_later_ones_and_a_line_has_32_of_them() {
        let mut p = ppu();
        p.r.tm = 0x10;
        tile4(&mut p, 0, 0, |_, _| 1);
        tile4(&mut p, 0, 1, |_, _| 2);
        p.cgram[129] = 0x0101;
        p.cgram[130] = 0x0202;
        // Sprite 1 (tile 1) at X 4 covers sprite 2 (tile 0) at X 0, priority aside.
        p.oam[4..8].copy_from_slice(&[4, 9, 1, 0x00]);
        p.oam[8..12].copy_from_slice(&[0, 9, 0, 0x30]);
        p.render_line(10);
        let want = [vec![0x0101; 4], vec![0x0202; 8], vec![0]].concat();
        assert_eq!(line(&p, 10)[..13], want[..]);
        assert!(!p.range_over);
        // 40 sprites on line 50: only the first 32 show.
        for s in 0..40 {
            p.oam[s * 4..s * 4 + 4].copy_from_slice(&[(s * 6) as u8, 49, 0, 0]);
        }
        p.render_line(50);
        assert!(p.range_over);
        assert_ne!(line(&p, 50)[31 * 6], 0);
        assert_eq!(line(&p, 50)[32 * 6 + 2], 0);
    }

    #[test]
    fn a_line_has_34_slivers_of_sprite_tiles() {
        let mut p = ppu();
        p.r.tm = 0x10;
        // Sprites 16×16 and 32×32; 16 large ones make 64 slivers.
        p.r.obsel = 0x60;
        for t in 0..4 {
            for r in 0..2 {
                tile4(&mut p, 0, r * 16 + t, |_, _| 1);
            }
        }
        p.cgram[129] = 0x7C00;
        for s in 0..16 {
            p.oam[s * 4..s * 4 + 4].copy_from_slice(&[(s * 16) as u8, 0, 0, 0]);
        }
        p.oam[0x200..0x204].fill(0xAA);
        p.render_line(1);
        assert!(p.time_over && !p.range_over);
        let l = line(&p, 1);
        // The slivers load from the last sprite's on: the first sprites lose theirs.
        assert_eq!(l[255], 0x7C00);
        assert_eq!(l[0], 0, "sprite 0's slivers did not load");
    }

    #[test]
    fn a_line_has_the_sprites_that_oam_and_the_sizes_place_there_as_it_is_drawn() {
        let mut p = one_sprite();
        // A column of tiles from top to bottom: a sprite on a line shows there, at any row.
        for row in 1..16 {
            tile4(&mut p, 0x4000, 16 * row, |_, _| 1);
        }
        (p.r.tm, p.cgram[129]) = (0x10, 0x0010);
        let first_dot = |p: &mut Ppu, v: u16| {
            p.render_line(v);
            p.lines[p.row(v) * LINE_STRIDE]
        };
        assert_eq!(first_dot(&mut p, 1), 0x0010, "8×8 at Y 0");
        assert_eq!(first_dot(&mut p, 20), 0, "8×8 at Y 0");
        // Sizes 16×32 and 32×64.
        p.r.obsel = 0xC2;
        assert_eq!(first_dot(&mut p, 20), 0x0010, "16×32 at Y 0");
        assert_eq!(first_dot(&mut p, 40), 0, "16×32 at Y 0");
        p.oam[0x200] = 0x02;
        assert_eq!(first_dot(&mut p, 40), 0x0010, "32×64 at Y 0");
        p.oam[1] = 40;
        assert_eq!(first_dot(&mut p, 40), 0, "32×64 at Y 40");
        // OBJ interlace in an interlaced frame: half as tall.
        (p.oam[1], p.interlace_frame, p.r.setini) = (0, true, 0x02);
        assert_eq!(first_dot(&mut p, 40), 0, "32×64 at Y 0, interlaced");
    }

    /// Store tile `n` of 8 bits per dot at `chr`, every dot `c`.
    fn tile8(p: &mut Ppu, chr: usize, n: usize, c: u8) {
        for r in 0..8 {
            for pair in 0..4 {
                let plane = |k: usize| if c >> k & 1 != 0 { 0xFF } else { 0 };
                p.vram.set(chr + n * 32 + 8 * pair + r, u16::from_le_bytes([plane(2 * pair), plane(2 * pair + 1)]));
            }
        }
    }

    #[test]
    fn eight_bit_tiles_take_direct_colour() {
        let mut p = ppu();
        p.r.bgmode = 3;
        p.r.tm = 0x01;
        p.r.bgsc[0] = 0x10;
        // BBGGGRRR = 11 010 101, palette 5.
        tile8(&mut p, 0, 1, 0xD5);
        p.vram.set(0x1000, 0x1401);
        p.cgram[0xD5] = 0x1234;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 0x1234, "through CGRAM");
        p.r.cgwsel = 0x01;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 28 << 10 | 8 << 5 | 22, "BGR from the dot, the low bits from the palette");
    }

    /// Dot `x` of BG `bg`'s line at `v`, as `Ppu::bg_line` gives it, worked out on its own
    /// from the words of VRAM: the scroll of its column, then its entry, its tile's row and
    /// the dot's bits in each plane.
    #[allow(clippy::too_many_arguments)]
    fn bg_dot(
        p: &Ppu,
        bg: usize,
        bpp: u16,
        palette: u16,
        direct: bool,
        hires: bool,
        v: u16,
        z: [u32; 2],
        x: usize,
    ) -> u32 {
        let r = &p.r;
        let mut scroll = [(r.hofs[bg], r.vofs[bg]); COLUMNS];
        if matches!(r.bgmode & 7, 2 | 4 | 6) {
            p.offsets_per_tile(bg, &mut scroll);
        }
        // Column 0 is the 8 dots (of 256) less the fine scroll.
        let (hofs, vofs) = scroll[((x >> u8::from(hires)) + usize::from(r.hofs[bg] & 7)) / 8];
        let h = if hires { 2 * u32::from(hofs) } else { u32::from(hofs) };
        let bx = (x as u32 + h) & 0x7FF;
        let line = if hires && p.interlace_frame { 2 * v + u16::from(p.field) } else { v };
        let y = line.wrapping_add(vofs) & 0x3FF;
        let tall_tiles = r.bgmode & (0x10 << bg) != 0;
        let wide_tiles = tall_tiles || hires;
        let (map, wide, tall) = p.tilemap(bg);
        let tx = (bx >> if wide_tiles { 4 } else { 3 }) as u16;
        let entry = p.vram[usize::from(map_address(map, wide, tall, tx, y >> if tall_tiles { 4 } else { 3 }))];
        let (hflip, vflip) = (entry & 0x4000 != 0, entry & 0x8000 != 0);
        let mut tile = entry & 0x3FF;
        if wide_tiles {
            tile += (bx >> 3 & 1) as u16 ^ u16::from(hflip);
        }
        if tall_tiles {
            tile += 16 * ((y >> 3 & 1) ^ u16::from(vflip));
        }
        let row = if vflip { 7 - (y & 7) } else { y & 7 };
        let chr = u16::from(r.nba[bg / 2] >> (4 * (bg & 1)) & 0x0F) << 12;
        let addr = chr.wrapping_add(tile.wrapping_mul(4 * bpp)).wrapping_add(row);
        let bit = if hflip { bx & 7 } else { 7 - (bx & 7) };
        let c = (0..bpp / 2).fold(0u16, |c, pair| {
            let w = p.vram[usize::from(addr.wrapping_add(8 * pair) & 0x7FFF)];
            c | (w >> bit & 1) << (2 * pair) | (w >> (8 + bit) & 1) << (2 * pair + 1)
        });
        let pal = entry >> 10 & 7;
        let keep = z[usize::from(entry >> 13 & 1)] | COLOUR;
        match c {
            0 => 0,
            _ if direct => keep & (u32::from(direct_colour(c, pal)) | !COLOUR),
            _ => keep & opaque(p.cgram[usize::from((palette + pal * (1 << bpp) + c) & 0xFF)]),
        }
    }

    #[test]
    fn bg_lines_have_the_dots_of_their_tiles_wherever_the_scroll_puts_them() {
        let mut p = ppu();
        let mut seed = 0x2545_F491u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for a in 0..crate::ppu::vram::WORDS {
            p.vram.set(a, next() as u16);
        }
        for c in p.cgram.iter_mut() {
            *c = next() as u16 & 0x7FFF;
        }
        let mut slivers = [Dot(0); SLIVERS_LINE];
        for round in 0..400u32 {
            // Modes 0-6, with tiles of 16 dots for some BGs.
            let mode = (round % 7) as u8;
            p.r.bgmode = mode | (next() as u8 & 0xF0);
            p.r.bgsc = std::array::from_fn(|_| next() as u8);
            p.r.nba = std::array::from_fn(|_| next() as u8);
            p.r.hofs = std::array::from_fn(|_| next() as u16 & 0x3FF);
            p.r.vofs = std::array::from_fn(|_| next() as u16 & 0x3FF);
            p.r.cgwsel = next() as u8 & 1;
            (p.interlace_frame, p.field) = (next() & 1 != 0, next() & 1 != 0);
            let v = (next() % 224 + 1) as u16;
            let hires = mode == 5 || mode == 6;
            let width = if hires { LINE_STRIDE } else { WIDTH };
            for bg in 0..4 {
                let Some((bpp, palette)) = bg_format(mode, bg) else { continue };
                let direct = bpp == 8 && p.r.cgwsel & 1 != 0;
                let z = [Dot::new(3, 0, bg as u8).0, Dot::new(7, 0, bg as u8).0];
                let first = p.bg_line(bg, bpp, palette, direct, hires, v, z, &mut slivers);
                for x in 0..width {
                    let want = bg_dot(&p, bg, bpp, palette, direct, hires, v, z, x);
                    assert_eq!(
                        slivers[first + x].0,
                        want,
                        "round {round}, mode {mode}, BG{}, line {v}, dot {x}",
                        bg + 1
                    );
                }
            }
        }
    }

    #[test]
    fn offset_per_tile_scrolls_each_column() {
        let mut p = ppu();
        p.r.bgmode = 2;
        p.r.tm = 0x01;
        p.r.bgsc = [0x10, 0, 0x20, 0];
        // Tile n is all colour n + 1; the tilemap's row 0 is tiles 0-31, row 1 tile 20.
        for n in 0..32 {
            tile4(&mut p, 0, n, |_, _| n as u8 % 15 + 1);
            p.vram.set(0x1000 + n, n as u16);
            p.vram.set(0x1020 + n, 20);
        }
        for c in 0..16 {
            p.cgram[c] = c as u16;
        }
        // BG3's tilemap: entry 0 of row 0 scrolls column 1 of BG1 by 40 dots, entry 2 of row
        // 1 column 3 down 8 lines; entry 1 does not apply to BG1.
        p.vram.set(0x2000, 0x2000 | 40);
        p.vram.set(0x2001, 0x4000 | 80);
        p.vram.set(0x2022, 0x2000 | 8);
        p.render_line(1);
        let columns: Vec<u16> = (0..5).map(|c| line(&p, 1)[c * 8]).collect();
        assert_eq!(columns, [1, 7, 3, 6, 5]);
        // Mode 4: one row, bit 15 for a vertical offset.
        p.r.bgmode = 4;
        p.r.bgsc[1] = 0x30;
        p.vram.set(0x2001, 0x8000 | 0x2000 | 8);
        tile4(&mut p, 0x3000, 0, |_, _| 0);
        p.r.nba[0] = 0x04;
        // 8-bit tiles at $4000: tile n of colour n + 1 (CGRAM 1-15).
        for n in 0..32 {
            tile8(&mut p, 0x4000, n, n as u8 % 15 + 1);
        }
        p.render_line(1);
        let columns: Vec<u16> = (0..4).map(|c| line(&p, 1)[c * 8]).collect();
        assert_eq!(columns, [1, 7, 6, 4]);
    }

    #[test]
    fn hi_res_lines_put_the_sub_screen_between_the_main_screen_s_dots() {
        let mut p = ppu();
        p.r.bgmode = 5;
        p.r.tm = 0x01;
        p.r.coldata = 0x0421;
        p.r.bgsc[0] = 0x10;
        // A 16-dot tile is tiles 2 and 3: colours 1-8, then 9.
        tile4(&mut p, 0, 2, |_, x| x as u8 + 1);
        tile4(&mut p, 0, 3, |_, _| 9);
        p.vram.set(0x1000, 2);
        for c in 1..16 {
            p.cgram[c] = c as u16;
        }
        p.cgram[0] = 0x7C00;
        p.render_line(1);
        p.finish_frame(225);
        let (picture, width, height) = p.picture();
        assert_eq!((width, height), (512, 240));
        // Where the sub screen has nothing, colour 0, not the fixed colour.
        let row = &picture[512..512 + 12];
        assert_eq!(row, [0x7C00, 2, 0x7C00, 4, 0x7C00, 6, 0x7C00, 8, 0x7C00, 9, 0x7C00, 9], "sub, main, ...");
        // BG1 on the sub screen too; a low-res line in the frame is doubled.
        p.r.ts = 0x01;
        p.render_line(1);
        p.r.bgmode = 1;
        p.render_line(2);
        p.finish_frame(225);
        let picture = p.picture().0;
        assert_eq!(&picture[512..512 + 4], [1, 2, 3, 4]);
        assert_eq!(picture[1024], picture[1025], "line 2 is low-res");
    }

    #[test]
    fn hi_res_colour_math_blends_each_dot_with_the_one_before() {
        // Pseudo hi-res: BG1 (dot x of colour x % 8 + 1) on the main screen, BG2 (colour 10)
        // on the sub screen, the sum of the two halved: each main screen dot with the sub
        // screen's dot before it, each sub screen dot with the main screen's before it.
        let mut p = striped();
        p.r.setini = 0x08;
        (p.r.ts, p.r.bgsc[1]) = (0x02, 0x14);
        tile4(&mut p, 0, 2, |_, _| 10);
        for t in 0..32 {
            p.vram.set(0x1400 + t, 2);
        }
        p.cgram[10] = 10;
        (p.r.cgwsel, p.r.cgadsub) = (0x02, 0x41);
        p.render_line(1);
        p.finish_frame(225);
        let row = |p: &Ppu| p.picture().0[512..512 + 8].to_vec();
        // (1 + 10) / 2, (10 + 1) / 2, (2 + 10) / 2, ...
        assert_eq!(row(&p), [10, 5, 5, 6, 6, 6, 6, 7]);
        // The main screen black: the sub screen's colour added, not halved; and the sub
        // screen's dots black, with the main screen's colour added.
        p.r.cgwsel = 0xC2;
        p.render_line(1);
        p.finish_frame(225);
        assert_eq!(row(&p), [10, 10, 1, 10, 2, 10, 3, 10]);
        // Without colour math, each screen's own dots.
        (p.r.cgwsel, p.r.cgadsub) = (0x02, 0x40);
        p.render_line(1);
        p.finish_frame(225);
        assert_eq!(row(&p), [10, 1, 10, 2, 10, 3, 10, 4]);
    }

    #[test]
    fn interlaced_frames_draw_each_field_s_lines() {
        let mut p = ppu();
        p.cgram[0] = 0x7FFF;
        p.frame_start(true, true);
        p.render_line(10);
        p.finish_frame(225);
        let (picture, width, height) = p.picture();
        assert_eq!((width, height), (256, 480));
        let row = |r: usize| picture[r * LINE_STRIDE];
        assert_eq!((row(21), row(20)), (0x7FFF, 0), "line 10 of the odd field is row 21");
    }

    /// The other field of an interlaced frame is the frame before as it showed: the lines of a
    /// frame that was not interlaced beside the same lines of this one, then the field of the
    /// one before.
    #[test]
    fn an_interlaced_frame_s_other_field_is_the_frame_before() {
        let mut p = ppu();
        let draw = |p: &mut Ppu, v: u16, colour: u16| {
            p.cgram[0] = colour;
            p.render_line(v);
        };
        let rows = |p: &Ppu, rows: [usize; 3]| rows.map(|r| p.picture().0[r * LINE_STRIDE]);
        p.frame_start(false, false);
        draw(&mut p, 10, 0x001F);
        draw(&mut p, 11, 0x03E0);
        p.finish_frame(225);
        p.frame_start(true, true);
        draw(&mut p, 10, 0x7C00);
        draw(&mut p, 11, 0x7FFF);
        p.finish_frame(225);
        assert_eq!(rows(&p, [20, 21, 22]), [0x001F, 0x7C00, 0x03E0], "rows 20 and 22 are lines 10 and 11");
        p.frame_start(true, false);
        draw(&mut p, 10, 0x0001);
        draw(&mut p, 11, 0x0002);
        p.finish_frame(225);
        assert_eq!(rows(&p, [20, 21, 23]), [0x0001, 0x7C00, 0x7FFF]);
    }

    /// A hi-res line of the other field, in an interlaced frame without one, shows its main
    /// screen: BG1's dots, not the sub screen's backdrop between them.
    #[test]
    fn the_other_field_s_hi_res_lines_show_their_main_screen() {
        let mut p = striped();
        (p.r.setini, p.cgram[0]) = (0x08, 0x7C00);
        p.frame_start(true, true);
        p.render_line(5);
        p.finish_frame(225);
        assert_eq!(p.picture().0[11 * LINE_STRIDE..][..4], [0x7C00, 1, 0x7C00, 2]);
        p.r.setini = 0;
        p.frame_start(true, false);
        p.render_line(5);
        p.finish_frame(225);
        let (picture, width, _) = p.picture();
        assert_eq!(width, WIDTH);
        assert_eq!(picture[11 * LINE_STRIDE..][..4], [1, 2, 3, 4]);
    }

    /// BG1 in mode 1, tilemap at $1000 of tile 1, whose dot x is colour x + 1 (CGRAM 1-8
    /// holding 1-8).
    fn striped() -> Ppu {
        let mut p = ppu();
        p.r.bgmode = 1;
        p.r.tm = 0x01;
        p.r.bgsc[0] = 0x10;
        tile4(&mut p, 0, 1, |_, x| x as u8 + 1);
        for t in 0..32 {
            p.vram.set(0x1000 + t, 1);
        }
        for c in 1..9 {
            p.cgram[c] = c as u16;
        }
        p
    }

    #[test]
    fn windows_mask_a_layer_on_a_screen() {
        let mut p = striped();
        p.cgram[0] = 0x7FFF;
        // Window 1 over dots 10-19 masks BG1 on the main screen.
        (p.r.w12sel, p.r.wh[0], p.r.wh[1], p.r.tmw) = (0x02, 10, 19, 0x01);
        p.render_line(1);
        let shown = |p: &Ppu| -> Vec<bool> { line(p, 1)[..24].iter().map(|&c| c != 0x7FFF).collect() };
        let expect = |f: &dyn Fn(usize) -> bool| -> Vec<bool> { (0..24).map(f).collect() };
        assert_eq!(shown(&p), expect(&|x| !(10..=19).contains(&x)));
        p.r.w12sel = 0x03;
        p.render_line(1);
        assert_eq!(shown(&p), expect(&|x| (10..=19).contains(&x)), "inverted");
        // Both windows, ANDed: window 2 over 15-30.
        (p.r.w12sel, p.r.wh[2], p.r.wh[3], p.r.wbglog) = (0x0A, 15, 30, 0x01);
        p.render_line(1);
        assert_eq!(shown(&p), expect(&|x| !(15..=19).contains(&x)));
        p.r.tmw = 0;
        p.render_line(1);
        assert_eq!(shown(&p), expect(&|_| true), "TMW off");
    }

    #[test]
    fn a_window_mask_covers_each_dot_its_windows_and_logic_give() {
        let mut p = ppu();
        // Each window's edges from these: empty (left > right), one dot, the whole line.
        let edges = [0, 7, 128, 254, 255];
        let n = edges.len();
        for sel in 0..16u8 {
            for logic in 0..4u8 {
                for e in 0..n.pow(4) {
                    let [l1, r1, l2, r2] = std::array::from_fn(|i| edges[e / n.pow(i as u32) % n]);
                    (p.r.w12sel, p.r.wbglog, p.r.wh) = (sel, logic, [l1, r1, l2, r2]);
                    let inside = |x: usize, left: u8, right: u8, invert: u8| {
                        (usize::from(left)..=usize::from(right)).contains(&x) != (sel & invert != 0)
                    };
                    let expect = (sel & 0x0A != 0).then(|| {
                        std::array::from_fn(|x| {
                            let (a, b) = (inside(x, l1, r1, 0x01), inside(x, l2, r2, 0x04));
                            match (sel & 0x02 != 0, sel & 0x08 != 0) {
                                (true, false) => a,
                                (false, true) => b,
                                _ => [a | b, a & b, a ^ b, !(a ^ b)][usize::from(logic)],
                            }
                        })
                    });
                    // A mask left as it was where no window is enabled.
                    let mut mask = [true; WIDTH];
                    let covers = p.window(0, &mut mask).then_some(mask);
                    assert_eq!(covers, expect, "W12SEL {sel:X}, WBGLOG {logic}, {l1}-{r1}, {l2}-{r2}");
                    if expect.is_none() {
                        assert_eq!(mask, [true; WIDTH], "W12SEL {sel:X}: the mask left as it was");
                    }
                }
            }
        }
    }

    #[test]
    fn colour_math_adds_or_subtracts_the_fixed_colour_or_the_sub_screen() {
        let mut p = ppu();
        let bgr = |b: u16, g: u16, r: u16| b << 10 | g << 5 | r;
        p.cgram[0] = bgr(10, 10, 10);
        p.r.coldata = bgr(31, 4, 20);
        // The backdrop takes part, halved.
        p.r.cgadsub = 0x60;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], bgr(20, 7, 15));
        p.r.cgadsub = 0xA0;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], bgr(0, 6, 0), "subtracted, kept at 0");
        // Black on the main screen everywhere: the fixed colour added, not halved.
        (p.r.cgwsel, p.r.cgadsub) = (0xC0, 0x60);
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], bgr(31, 4, 20));
        // The sub screen as the operand: BG1 there, halved; where it has nothing, the fixed
        // colour, not halved.
        let mut p = striped();
        p.cgram[0] = bgr(10, 10, 10);
        p.r.coldata = bgr(0, 0, 2);
        (p.r.tm, p.r.ts, p.r.cgwsel, p.r.cgadsub) = (0, 0x01, 0x02, 0x60);
        p.vram.set(0x1001, 0);
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], bgr(5, 5, 5), "(10 + 1) / 2 per channel, red 1");
        assert_eq!(line(&p, 1)[8], bgr(10, 10, 12), "column 1: no tile on the sub screen");
        // Colour math only outside the colour window (window 1 over 0-3).
        (p.r.wobjsel, p.r.wh[0], p.r.wh[1], p.r.cgwsel) = (0x20, 0, 3, 0x22);
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], bgr(10, 10, 10), "inside: no math");
        assert_eq!(line(&p, 1)[4], bgr(5, 5, 7), "(10 + 5) / 2 red");
    }

    /// Sprite 0 at (0, 0) on line 1, its tile all colour 1, of palette 0 (`cgram[129]`).
    fn one_sprite() -> Ppu {
        let mut p = ppu();
        tile4(&mut p, 0x4000, 0, |_, _| 1);
        p.r.obsel = 0x02;
        p.oam[0..4].copy_from_slice(&[0, 0, 0, 0]);
        p.oam[0x200] = 0;
        p
    }

    #[test]
    fn only_sprites_of_palettes_4_7_take_part_in_colour_math() {
        let mut p = one_sprite();
        (p.cgram[129], p.cgram[193], p.r.coldata) = (0x0010, 0x0020, 0x0001);
        // The fixed colour added to the sprites.
        (p.r.tm, p.r.cgadsub) = (0x10, 0x10);
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 0x0010, "palette 0");
        p.oam[3] = 0x08;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 0x0021, "palette 4");
    }

    #[test]
    fn the_sub_screen_s_windows_mask_its_sprites() {
        let mut p = one_sprite();
        (p.cgram[0], p.cgram[129], p.r.coldata) = (0x0400, 0x0010, 0x0001);
        // The sub screen's sprite added to the backdrop; where it has nothing there, the
        // fixed colour. Window 1 over dot 0 for the sprites, on the main screen only.
        (p.r.tm, p.r.ts, p.r.cgwsel, p.r.cgadsub) = (0, 0x10, 0x02, 0x20);
        (p.r.wobjsel, p.r.wh[0], p.r.wh[1], p.r.tmw) = (0x02, 0, 0, 0x10);
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 0x0410);
        p.r.tsw = 0x10;
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..2], [0x0401, 0x0410], "masked at dot 0 by TSW");
    }

    #[test]
    fn colour_math_gives_each_channel_the_sum_or_difference_of_its_own() {
        // A channel at a time, as the sum or difference of two numbers.
        let reference = |a: u16, b: u16, subtract: bool, halve: bool| {
            let channel = |shift: u16| {
                let (x, y) = (i32::from(a >> shift & 0x1F), i32::from(b >> shift & 0x1F));
                let mut v = if subtract { x - y } else { x + y };
                if halve {
                    v >>= 1;
                }
                (v.clamp(0, 31) as u16) << shift
            };
            channel(0) | channel(5) | channel(10)
        };
        // Every pair of values in each channel, beside other pairs in the other channels.
        for (x, y) in (0..32).flat_map(|x| (0..32).map(move |y| (x, y))) {
            let (a, b) = (x | y << 5 | (31 - x) << 10, y | x << 5 | (31 - y) << 10);
            for (subtract, halve) in [(false, false), (false, true), (true, false), (true, true)] {
                let what = format!("{a:04X} and {b:04X}, subtract {subtract}, halve {halve}");
                assert_eq!(colour_math(a, b, subtract, halve), reference(a, b, subtract, halve), "{what}");
            }
        }
    }

    #[test]
    fn mosaic_repeats_a_block_s_first_dot() {
        let mut p = striped();
        p.r.mosaic = 0x31;
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..10], [1, 1, 1, 1, 5, 5, 5, 5, 1, 1]);
    }

    #[test]
    fn hi_res_mosaic_blocks_are_counted_in_dots_of_512() {
        // Mode 5, BG1 on both screens: the picture's row is the BG's line of 512 dots. Its
        // 16-dot tile is tiles 2 and 3: colours 1-8, then 9.
        let mut p = ppu();
        p.r.bgmode = 5;
        (p.r.tm, p.r.ts) = (0x01, 0x01);
        p.r.bgsc[0] = 0x10;
        tile4(&mut p, 0, 2, |_, x| x as u8 + 1);
        tile4(&mut p, 0, 3, |_, _| 9);
        p.vram.set(0x1000, 2);
        for c in 1..16 {
            p.cgram[c] = c as u16;
        }
        // Size 4: blocks of 4 dots of the 512, not 8.
        p.r.mosaic = 0x31;
        p.render_line(1);
        p.finish_frame(225);
        let row = &p.picture().0[512..512 + 16];
        assert_eq!(row, [1, 1, 1, 1, 5, 5, 5, 5, 9, 9, 9, 9, 9, 9, 9, 9]);
    }

    #[test]
    fn a_register_written_in_the_middle_of_a_line_changes_the_dots_after() {
        // The backdrop is colour 1, BG1's dots colour 2.
        let mut p = ppu();
        p.r.bgmode = 1;
        p.r.bgsc[0] = 0x10;
        tile4(&mut p, 0, 0, |_, _| 1);
        (p.cgram[0], p.cgram[1]) = (1, 2);
        p.render_until(1, 100);
        p.r.tm = 0x01;
        p.render_until(1, 200);
        p.render_until(1, 150);
        p.r.inidisp = 0x80;
        p.render_line(1);
        let l = line(&p, 1);
        assert!(l[..100].iter().all(|&c| c == 1), "{l:?}");
        assert!(l[100..200].iter().all(|&c| c == 2), "{l:?}");
        assert!(l[200..].iter().all(|&c| c == 0), "forced blank: {l:?}");
        assert_eq!(p.drawn, 0);
        assert!(!p.line_hires[1]);
    }

    #[test]
    fn a_line_turned_hi_res_in_its_middle_has_its_dots_before_as_pairs() {
        // BG1, of colour 2, on the sub screen only; the backdrop colour 1.
        let mut p = ppu();
        p.r.bgmode = 1;
        (p.r.ts, p.r.bgsc[0]) = (0x01, 0x10);
        tile4(&mut p, 0, 0, |_, _| 1);
        (p.cgram[0], p.cgram[1]) = (1, 2);
        p.render_until(1, 10);
        // Pseudo-hires from dot 10: the sub screen's dots before the main screen's.
        p.r.setini = 0x08;
        p.render_until(1, 20);
        // And back: dots of 256 as pairs.
        p.r.setini = 0;
        p.render_line(1);
        assert!(p.line_hires[1] && p.frame_hires);
        let l = &p.lines[LINE_STRIDE..2 * LINE_STRIDE];
        assert!(l[..20].iter().all(|&c| c == 1), "{:?}", &l[..40]);
        assert_eq!(&l[20..24], [2, 1, 2, 1]);
        assert!(l[40..].iter().all(|&c| c == 1), "{:?}", &l[36..48]);
    }

    /// Mode 7 with the field's tile (0, 0) tile 1, whose dot (x, y) is colour 8y + x + 1, and
    /// the rest tile 0, of colour 200.
    fn mode7() -> Ppu {
        let mut p = ppu();
        p.r.bgmode = 7;
        p.r.tm = 0x01;
        p.r.m7 = [0x100, 0, 0, 0x100];
        p.vram.set(0, 1);
        for i in 0..64 {
            p.vram.set(64 + i, p.vram[64 + i] | (i as u16 + 1) << 8);
            p.vram.set(i, p.vram[i] | 200 << 8);
        }
        for c in 0..=255 {
            p.cgram[c] = c as u16;
        }
        p
    }

    #[test]
    fn mode_7_maps_the_screen_through_its_matrix() {
        let mut p = mode7();
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..9], [9, 10, 11, 12, 13, 14, 15, 16, 200], "row 1 of tile 1, then tile 0");
        // Twice as far across the field per dot.
        p.r.m7[0] = 0x200;
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..5], [9, 11, 13, 15, 200]);
        // Scrolled left of the field: transparent there, or tile 0 with M7SEL.
        (p.r.m7[0], p.r.m7hofs) = (0x100, -4);
        p.r.m7sel = 0x80;
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..6], [0, 0, 0, 0, 9, 10], "the backdrop, then the field");
        p.r.m7sel = 0xC0;
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..6], [200, 200, 200, 200, 9, 10], "tile 0's dots");
    }

    #[test]
    fn extbg_draws_bg2_from_the_same_dots_with_their_priority() {
        let mut p = mode7();
        // Dot (0, 1) of tile 1 gets bit 7: BG2 in front of the sprites of priority 1.
        p.vram.set(64 + 8, (0x80 | 5) << 8);
        (p.r.tm, p.r.setini) = (0x02, 0x40);
        p.render_line(1);
        assert_eq!(&line(&p, 1)[..2], [5, 10]);
    }

    #[test]
    fn brightness_scales_and_forced_blank_blacks_out() {
        let mut p = ppu();
        p.cgram[0] = 0x7FFF;
        p.r.inidisp = 0x07;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 15 << 10 | 15 << 5 | 15);
        p.r.inidisp = 0x8F;
        p.render_line(1);
        assert_eq!(line(&p, 1)[0], 0);
    }

    #[cfg(any(feature = "counters", debug_assertions))]
    #[test]
    fn counters_count_each_draw_and_what_it_works_out() {
        let mut p = striped();
        p.r.hofs[0] = 3;
        // Line 1 in two draws: up to a register written at dot 100, then the rest; asked
        // again for dots drawn already, no draw.
        p.render_until(1, 100);
        p.render_until(1, 100);
        p.render_line(1);
        p.r.setini = 0x08;
        p.render_line(2);
        p.r.inidisp = 0x87;
        p.render_line(3);
        let c = *p.counters;
        assert_eq!((c.lines, c.line_parts, c.blank_draws, c.mode1_draws, c.hires_draws), (3, 1, 1, 3, 1), "{c:?}");
        assert_eq!((c.dim_draws, c.math_draws, c.window_draws, c.obj_draws), (1, 0, 0, 0), "{c:?}");
        // Scrolled by 3, BG1's line reaches into 33 runs of 8 dots, pseudo-hires too.
        assert_eq!((c.bg_lines, c.bg_slivers), (3, 3 * 33), "{c:?}");
    }

    #[cfg(any(feature = "counters", debug_assertions))]
    #[test]
    fn counters_count_the_window_masks_that_something_looks_at() {
        let mut p = striped();
        // Window 1 masks BG1 and the sprites on the main screen, which has no sprites: BG1's
        // mask alone.
        (p.r.w12sel, p.r.wobjsel, p.r.wh[0], p.r.wh[1], p.r.tmw) = (0x02, 0x02, 10, 19, 0x11);
        p.render_line(1);
        // The colour window, without clipping or colour math, then with clipping outside it.
        p.r.wobjsel = 0x20;
        p.render_line(2);
        p.r.cgwsel = 0x40;
        p.render_line(3);
        let c = *p.counters;
        assert_eq!((c.window_draws, c.window_masks, c.math_draws), (3, 4, 1), "{c:?}");
    }

    #[test]
    fn math_rules_hold_in_the_cases_their_registers_say() {
        for (cgwsel, cgadsub) in (0..=255u8).flat_map(|w| (0..=255u8).map(move |a| (w, a))) {
            let rules = MathRules::new(cgwsel, cgadsub);
            let math = cgadsub & 0x3F != 0 && cgwsel & 0x30 != 0x30;
            let math_of_sub = math && cgwsel & 0x02 != 0;
            let region = |setting: u8, inside: bool| match setting & 3 {
                0 => false,
                1 => !inside,
                2 => inside,
                _ => true,
            };
            for case in 0..4 * (u32::from(BACKDROP) + 1) {
                let (layer, inside, transparent) = ((case >> 2) as u8, case & 2 != 0, case & 1 != 0);
                let layer_math = match layer {
                    OBJ_NO_MATH => false,
                    OBJ => cgadsub & 0x10 != 0,
                    BACKDROP => cgadsub & 0x20 != 0,
                    bg => cgadsub & 1 << bg != 0,
                };
                let black = region(cgwsel >> 6, inside);
                let want = [
                    math && layer_math && !region(cgwsel >> 4, inside),
                    black,
                    math_of_sub && !transparent,
                    cgadsub & 0x40 != 0 && !(math_of_sub && transparent) && !black,
                ];
                let got = [rules.on, rules.black, rules.of_sub, rules.halve].map(|set| set >> case & 1 != 0);
                assert_eq!(got, want, "CGWSEL {cgwsel:02X}, CGADSUB {cgadsub:02X}, case {case}");
            }
        }
    }

    #[cfg(any(feature = "counters", debug_assertions))]
    #[test]
    fn counters_count_the_sprites_and_their_layouts() {
        // An 8 × 8 sprite at Y 0, on lines 1-8.
        let mut p = one_sprite();
        p.r.tm = 0x10;
        p.render_line(1);
        p.render_line(2);
        p.oam[0] = 8;
        p.render_line(3);
        let c = *p.counters;
        assert_eq!((c.obj_draws, c.sprites, c.obj_slivers, c.sprite_layouts), (3, 3, 3, 2), "{c:?}");
    }
}
