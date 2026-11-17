//! Drawing the picture a line at a time, as the line's horizontal blanking starts: the BGs of
//! modes 0 and 1 and the sprites, in the priority order of the BG mode, on the main screen.
//!
//! References: fullsnes ("SNES PPU Video Memory (VRAM)", "SNES PPU Sprites (OBJs)", "SNES PPU
//! BG Priority"), the SNESdev wiki ("Backgrounds", "Sprites", "Tilemaps").

use super::{HEIGHT, Ppu, WIDTH};

/// A dot of the line as the layers drawn so far cover it: the colour of the frontmost, BGR555,
/// and its depth (0 for the backdrop).
#[derive(Debug, Clone, Copy, Default)]
struct Dot {
    z: u8,
    colour: u16,
}

/// A dot of the line's sprites: its CGRAM index (0 for none) and priority.
#[derive(Debug, Clone, Copy, Default)]
struct ObjDot {
    index: u8,
    priority: u8,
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

impl Ppu {
    /// The picture of the last frame: its pixels (BGR555 with the brightness applied), width
    /// and height.
    pub fn picture(&self) -> (&[u16], usize, usize) {
        (&self.frame[..WIDTH * HEIGHT], WIDTH, HEIGHT)
    }

    /// Draw line `v` (1-239) of the picture as the registers and memories are now.
    pub fn render_line(&mut self, v: u16) {
        let y = usize::from(v);
        if y >= HEIGHT {
            return;
        }
        if self.forced_blank() {
            self.frame[y * WIDTH..(y + 1) * WIDTH].fill(0);
            return;
        }
        let backdrop = Dot { z: 0, colour: self.cgram[0] };
        let mut dots = [backdrop; WIDTH];
        let mode = self.r.bgmode & 7;
        let order = match mode {
            0 => &MODE0,
            1 if self.r.bgmode & 0x08 != 0 => &MODE1_BG3,
            1 => &MODE1,
            // The other modes come later; their sprites show already.
            _ => &MODE1,
        };
        let tm = self.r.tm;
        for bg in 0..4 {
            if tm & 1 << bg == 0 || order.bg[bg][0] == 0 || mode > 1 {
                continue;
            }
            let (bpp, palette) = match (mode, bg) {
                (0, _) => (2, bg as u16 * 32),
                (_, 2) => (2, 0),
                _ => (4, 0),
            };
            self.draw_bg(bg, bpp, palette, order.bg[bg], v, &mut dots);
        }
        if tm & 0x10 != 0 {
            let mut obj = [ObjDot::default(); WIDTH];
            self.draw_sprites(v, &mut obj);
            for (d, o) in dots.iter_mut().zip(&obj) {
                let z = order.obj[usize::from(o.priority)];
                if o.index != 0 && z > d.z {
                    *d = Dot { z, colour: self.cgram[usize::from(o.index)] };
                }
            }
        }
        let scale = brightness_table(self.r.inidisp & 0x0F);
        let out = &mut self.frame[y * WIDTH..(y + 1) * WIDTH];
        for (o, d) in out.iter_mut().zip(&dots) {
            *o = apply_brightness(d.colour, &scale);
        }
    }

    /// Lines `from` to the bottom of the picture are not drawn this frame: black.
    pub fn blank_lines(&mut self, from: u16) {
        let from = usize::from(from).min(HEIGHT);
        self.frame[from * WIDTH..HEIGHT * WIDTH].fill(0);
    }

    /// Draw BG `bg`'s line at `v`: tiles of `bpp` bits, colours from CGRAM index `palette`
    /// on, at depths `z` by the tiles' priority.
    fn draw_bg(&self, bg: usize, bpp: u16, palette: u16, z: [u8; 2], v: u16, dots: &mut [Dot; WIDTH]) {
        let sc = self.r.bgsc[bg];
        let map = u16::from(sc & 0xFC) << 8;
        let (wide, tall) = (sc & 1 != 0, sc & 2 != 0);
        let chr = u16::from(self.r.nba[bg / 2] >> (4 * (bg & 1)) & 0x0F) << 12;
        let big = self.r.bgmode & (0x10 << bg) != 0;
        let shift = if big { 4 } else { 3 };
        // The line shows the BG's row of the line plus the scroll.
        let y = v.wrapping_add(self.r.vofs[bg]) & 0x3FF;
        let ty = y >> shift;
        let hofs = self.r.hofs[bg];
        let tile_words = bpp * 4;
        let mut x = 0;
        while x < WIDTH {
            let px = (x as u16).wrapping_add(hofs) & 0x3FF;
            let entry = self.vram[usize::from(map_address(map, wide, tall, px >> shift, ty))];
            let (hflip, vflip) = (entry & 0x4000 != 0, entry & 0x8000 != 0);
            let mut tile = entry & 0x3FF;
            let mut row = y & 7;
            if big {
                // A 16×16 tile is four 8×8 ones: n, n+1, n+16, n+17.
                let (col, half) = ((px >> 3 & 1) ^ u16::from(hflip), (y >> 3 & 1) ^ u16::from(vflip));
                tile += col + 16 * half;
            }
            if vflip {
                row = 7 - row;
            }
            let addr = chr.wrapping_add(tile.wrapping_mul(tile_words)).wrapping_add(row);
            let mut pixels = self.sliver(addr, bpp);
            if hflip {
                pixels.reverse();
            }
            let colours = palette + (entry >> 10 & 7) * (1 << bpp);
            let depth = z[usize::from(entry >> 13 & 1)];
            for &c in &pixels[usize::from(px & 7)..] {
                if x == WIDTH {
                    break;
                }
                if c != 0 && depth > dots[x].z {
                    dots[x] = Dot { z: depth, colour: self.cgram[usize::from(colours + u16::from(c)) & 0xFF] };
                }
                x += 1;
            }
        }
    }

    /// The 8 dots of a row of a tile of `bpp` bits whose first word is at `addr`: pairs of
    /// bit planes in the words at `addr`, `addr + 8`, `addr + 16`, `addr + 24`.
    fn sliver(&self, addr: u16, bpp: u16) -> [u8; 8] {
        let mut out = [0u8; 8];
        for pair in 0..bpp / 2 {
            let w = self.vram[usize::from(addr.wrapping_add(8 * pair) & 0x7FFF)];
            let (lo, hi) = (w as u8, (w >> 8) as u8);
            for (i, o) in out.iter_mut().enumerate() {
                let bit = 7 - i;
                *o |= ((lo >> bit & 1) | (hi >> bit & 1) << 1) << (2 * pair);
            }
        }
        out
    }

    /// The sprites of line `v`: the first 32 on the line from the first sprite on (sprite 0,
    /// or with OAM priority rotation the one at the OAM address), then their tiles' slivers,
    /// from the last sprite's to the first's, up to 34. A sprite in front of another is the
    /// one before it, whatever their priorities.
    fn draw_sprites(&mut self, v: u16, line: &mut [ObjDot; WIDTH]) {
        let sizes = OBJ_SIZES[usize::from(self.r.obsel >> 5)];
        let first = if self.oam_priority { usize::from(self.oam_addr >> 2) & 0x7F } else { 0 };
        let mut range = [0usize; OBJ_RANGE];
        let mut n = 0;
        for i in 0..128 {
            let s = (first + i) & 0x7F;
            let (x, y, (w, h)) = self.sprite_place(s, sizes);
            // Sprites show a line below their Y.
            let dy = v.wrapping_sub(1).wrapping_sub(y) & 0xFF;
            // Entirely off the left of the screen, but for X = -256, which counts.
            let off_left = x > 256 && x + w - 1 < 512;
            if dy >= h || off_left {
                continue;
            }
            if n == OBJ_RANGE {
                self.range_over = true;
                break;
            }
            range[n] = s;
            n += 1;
        }
        let base = u16::from(self.r.obsel & 7) << 13;
        let gap = (u16::from(self.r.obsel >> 3 & 3) + 1) << 12;
        let mut tiles = 0;
        'sprites: for &s in range[..n].iter().rev() {
            let (x, y, (w, h)) = self.sprite_place(s, sizes);
            let [_, _, name, attr] = self.oam_entry(s);
            let (hflip, vflip) = (attr & 0x40 != 0, attr & 0x80 != 0);
            let mut dy = v.wrapping_sub(1).wrapping_sub(y) & 0xFF;
            if vflip {
                dy = h - 1 - dy;
            }
            let table = if attr & 1 != 0 { base.wrapping_add(gap) } else { base };
            let (name_col, name_row) = (u16::from(name) & 0x0F, u16::from(name) >> 4);
            let colours = 128 + u16::from(attr >> 1 & 7) * 16;
            let priority = attr >> 4 & 3;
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
                let mut pixels = self.sliver(addr, 4);
                if hflip {
                    pixels.reverse();
                }
                for (i, &c) in pixels.iter().enumerate() {
                    let dot = usize::from((sx + i as u16) & 511);
                    if c != 0 && dot < WIDTH {
                        line[dot] = ObjDot { index: (colours + u16::from(c)) as u8, priority };
                    }
                }
            }
        }
    }

    /// Sprite `s`'s 4 bytes in the low table.
    fn oam_entry(&self, s: usize) -> [u8; 4] {
        let o = &self.oam[s * 4..s * 4 + 4];
        [o[0], o[1], o[2], o[3]]
    }

    /// Sprite `s`'s X (9 bits), Y and size.
    fn sprite_place(&self, s: usize, sizes: [(u16, u16); 2]) -> (u16, u16, (u16, u16)) {
        let [x, y, ..] = self.oam_entry(s);
        let high = self.oam[0x200 + s / 4] >> (2 * (s % 4));
        (u16::from(x) | u16::from(high & 1) << 8, u16::from(y), sizes[usize::from(high >> 1 & 1)])
    }
}

/// The word address of the entry of a tilemap at `map` for tile column `tx` and row `ty`: a
/// tilemap is one to four screens of 32×32 entries, side by side if `wide`, one above
/// another if `tall`, repeated.
fn map_address(map: u16, wide: bool, tall: bool, tx: u16, ty: u16) -> u16 {
    let mut addr = map + (ty & 31) * 32 + (tx & 31);
    if wide && tx & 32 != 0 {
        addr += 0x400;
    }
    if tall && ty & 32 != 0 {
        addr += if wide { 0x800 } else { 0x400 };
    }
    addr & 0x7FFF
}

/// Each 5-bit intensity at brightness `b` (0-15): `b + 1` sixteenths of it.
fn brightness_table(b: u8) -> [u8; 32] {
    std::array::from_fn(|c| (c as u16 * (u16::from(b) + 1) / 16) as u8)
}

fn apply_brightness(colour: u16, scale: &[u8; 32]) -> u16 {
    let c = |shift: u16| u16::from(scale[usize::from(colour >> shift & 0x1F)]) << shift;
    c(0) | c(5) | c(10)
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
            p.vram[at] = u16::from_le_bytes([planes[0], planes[1]]);
            p.vram[at + 8] = u16::from_le_bytes([planes[2], planes[3]]);
        }
    }

    fn line(p: &Ppu, v: usize) -> &[u16] {
        &p.frame[v * WIDTH..(v + 1) * WIDTH]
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
        p.vram[0x1000 + 2 * 32] = 0x0C01;
        p.vram[0x1000 + 2 * 32 + 1] = 0x4C01;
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
        p.vram[0x1000] = 0x0000;
        p.vram[0x1001] = 0xC000;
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
        p.vram[0x3008..0x3010].fill(0xFFFF);
        p.vram[0x1000] = 0x0001;
        p.vram[0x1400] = 0x2001;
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
}
