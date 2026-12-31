//! Drawing a line: two planes, the window, sprites, priorities, shadow and highlight.
//!
//! Tiles are fetched two cells at a time, some 21 dots ahead of the beam, and colours looked up
//! as the beam gets to a dot. So a line keeps how many columns of tiles it has and how many dots
//! are drawn, and a write in its middle first brings both to where the beam is. One to VRAM only
//! does that to the columns, and only if the word that it changes is in some of these.
//!
//! Reference: "Precise details of sprite rendering", "S/H" and "The mighty debug register" in
//! Kabuto's notes on the hardware (<https://plutiedev.com/mirror/kabuto-hardware-notes>)

use std::ops::Range;

use super::timing::LINE;
use super::{VRAM_SIZE, Vdp};
use crate::counters::{self, VdpCounters};

/// Lines of a finished picture, and dots from the start of one to the next.
pub const ROWS: usize = 240;
pub const STRIDE: usize = 320;

/// The colour of a pixel is one of CRAM's 9 bits, with one of these above.
pub const SHADOW: u16 = 0x200;
pub const HIGHLIGHT: u16 = 0x400;
/// What [`mix_shaded`] gives in bits 6-7: one of `SHADES`.
const SHADOWED: u8 = 0x40;
const HIGHLIGHTED: u8 = 0x80;
const SHADES: [u16; 4] = [0, SHADOW, HIGHLIGHT, 0];
/// Values that a pixel can have.
pub const COLOURS: usize = 0x600;

/// The layers that the debugger can hide, as bits of [`Renderer::hidden`].
pub const LAYERS: [&str; 4] = ["a", "b", "sprites", "window"];

/// A dot of a plane or of the sprites: 4 bits of colour (0 lets through), 2 of palette, and
/// the priority.
const PRIORITY: u8 = 0x40;

/// Dots of a plane's line that lie left of the picture.
const MARGIN: usize = 16;

/// Cells that a line shows of a plane at most, with those left of the picture, and a few more to work on
/// 16 at a time.
const CELLS: usize = (2 * (MARGIN + STRIDE) / 16_usize).next_multiple_of(16);

/// All of [`Renderer::unread`].
const ALL_PARTS: Range<u32> = 0..(VRAM_SIZE >> 5) as u32;

/// A sprite as fetched for a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Sprite {
    y: u16,
    size: u8,
    entry: u16,
    x: u16,
}

/// The sprites in the order of their links, as far as the chip checks them for a line: which one,
/// its position and its height, 0 after the last. It holds until the copy of their table changes,
/// or register 12.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Order {
    stale: bool,
    sprites: [u8; 80],
    ys: [u16; 80],
    heights: [u16; 80],
}

/// The colours by a dot's lower 6 bits, that of the background for each transparent one, and the same as
/// a shuffle of bytes looks them up: the lower 8 bits of each, and of those with the same lower 4 bits
/// the ninth, that of each of the four in a bit of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Palette {
    colours: [u16; 0x40],
    low: [u8; 0x40],
    ninth: [u8; 0x10],
}

impl Palette {
    fn set(&mut self, dot: usize, colour: u16) {
        self.colours[dot] = colour;
        self.low[dot] = colour as u8;
        let (ninth, bit) = (&mut self.ninth[dot & 0xF], 1 << (dot >> 4));
        *ninth = if colour & 0x100 != 0 { *ninth | bit } else { *ninth & !bit };
    }
}

/// What drawing keeps from one line or part of a line to the next. None of it is in a saved
/// state, as all of it is made anew in a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renderer {
    /// The last finished picture: rows of `STRIDE` pixels, twice as many as [`ROWS`] for an
    /// interlaced one. The lines of the next go over it if nobody looks at it before they are all
    /// there, and else over a copy, the second of these, which then takes its place.
    pictures: [Box<[u16]>; 2],
    /// Nobody looks at the picture until the next one is finished.
    unseen: bool,
    /// The picture being drawn is the copy.
    apart: bool,
    /// The picture being drawn has rows for the lines of two fields.
    both_fields: bool,
    /// The width of the picture being drawn, and the size of the finished one.
    width: u32,
    size: (u32, u32),
    /// The row of its first line, and whether the rows above are drawn, too.
    top: usize,
    above: bool,
    /// Columns of two cells that the line has, from the one left of the picture on.
    columns: u32,
    /// Dots of the line that are drawn.
    drawn: u32,
    /// The horizontal scroll of planes A and B on the line.
    scroll: [u16; 2],
    /// Their vertical scroll where the picture has one.
    vertical: [u16; 2],
    planes: [Box<[u8; MARGIN + STRIDE + 32]>; 2],
    sprites: Box<[u8; STRIDE + 64]>,
    /// The first slot of the line for which the work on sprites is not done.
    pub(super) sprite_slot: u16,
    /// The sprite of the table to check next for the next line, or an impossible one after the
    /// last.
    checking: u8,
    /// Sprites on the next line, in their order.
    visible: [u8; 20],
    visible_count: u8,
    order: Box<Order>,
    /// Those that are fetched.
    fetched: [Sprite; 20],
    fetched_count: u8,
    /// Tiles that there was time to fetch: for the line, and for the next.
    cells: [u8; 2],
    /// The last sprite that was fetched was not at position 0.
    masks: bool,
    /// Parts of VRAM of 32 bytes, as games write one after the other, that the chip does not read any
    /// more in the current line, but as the sprites' table ([`Vdp::parts_read`]). What has the line read
    /// something else empties it: a change of the registers, or of VRAM outside of these parts.
    pub(super) unread: Range<u32>,
    /// The last such part that it was found to read, for which each word is looked at then, or none.
    read: u32,
    palette: Box<Palette>,
    palette_stale: bool,
    /// The colour just written to CRAM, which the next dot shows whatever its own is.
    flash: Option<u16>,
    /// Layers not to draw, for the debugger.
    pub hidden: u8,
    /// Nothing is drawn, for a run that nobody watches.
    pub off: bool,
    pub counters: VdpCounters,
}

impl Default for Renderer {
    fn default() -> Self {
        let picture = || vec![0; 2 * ROWS * STRIDE].into_boxed_slice();
        Self {
            pictures: [picture(), picture()],
            unseen: false,
            apart: false,
            both_fields: false,
            width: 320,
            size: (320, ROWS as u32),
            top: 8,
            above: false,
            columns: 0,
            drawn: 0,
            scroll: [0; 2],
            vertical: [0; 2],
            planes: [Box::new([0; MARGIN + STRIDE + 32]), Box::new([0; MARGIN + STRIDE + 32])],
            sprites: Box::new([0; STRIDE + 64]),
            sprite_slot: 0,
            checking: 0,
            visible: [0; 20],
            visible_count: 0,
            order: Box::new(Order { stale: true, sprites: [0; 80], ys: [0; 80], heights: [0; 80] }),
            fetched: [Sprite::default(); 20],
            fetched_count: 0,
            cells: [0; 2],
            masks: false,
            unread: 0..0,
            read: !0,
            palette: Box::new(Palette { colours: [0; 0x40], low: [0; 0x40], ninth: [0; 0x10] }),
            palette_stale: true,
            flash: None,
            hidden: 0,
            off: false,
            counters: VdpCounters::default(),
        }
    }
}

impl Renderer {
    /// The last finished picture, its lines [`STRIDE`] pixels apart, and its size.
    pub fn picture(&self) -> (&[u16], u32, u32) {
        let (width, height) = self.size;
        (&self.pictures[0][..(height as usize - 1) * STRIDE + width as usize], width, height)
    }

    /// Nobody looks at the picture until the next one is finished.
    pub fn go_unseen(&mut self) {
        self.unseen = true;
    }

    /// Something of a picture is to be drawn, of field `odd` if it is `interlaced`. It starts as the last one,
    /// whose lines of the other field stay.
    #[inline(always)]
    fn prepare_picture(&mut self, interlaced: bool, odd: bool) {
        if !self.unseen && !self.apart {
            self.go_apart();
        }
        if self.both_fields != interlaced {
            self.change_rows(odd);
        }
    }

    #[cold]
    fn go_apart(&mut self) {
        self.apart = true;
        let [last, copy] = &mut self.pictures;
        copy.copy_from_slice(last);
    }

    /// Gives the picture being drawn rows for the lines of both fields in place of one, or the other way round,
    /// with each line where it was on the screen.
    #[cold]
    fn change_rows(&mut self, odd: bool) {
        self.both_fields = !self.both_fields;
        let picture = &mut self.pictures[usize::from(self.apart)];
        let mut copy = |from: usize, to: usize| picture.copy_within(from * STRIDE..(from + 1) * STRIDE, to * STRIDE);
        if self.both_fields {
            for row in (0..ROWS).rev() {
                copy(row, 2 * row + 1);
                copy(row, 2 * row);
            }
        } else {
            (0..ROWS).for_each(|row| copy(2 * row + usize::from(odd), row));
        }
    }

    /// The registers changed, or the renderer goes on with another chip.
    pub(super) fn registers_changed(&mut self) {
        self.palette_stale = true;
        self.unread = 0..0;
    }

    /// The copy of the sprites' table changed, or register 12, or the renderer goes on with another
    /// chip.
    pub(super) fn sprites_changed(&mut self) {
        self.order.stale = true;
    }
}

/// Eight 4-bit pixels, the leftmost in the highest bits, as bytes with the leftmost first.
fn spread(row: u32) -> u64 {
    let v = u64::from(row);
    let v = (v | v << 16) & 0x0000_FFFF_0000_FFFF;
    let v = (v | v << 8) & 0x00FF_00FF_00FF_00FF;
    let v = (v | v << 4) & 0x0F0F_0F0F_0F0F_0F0F;
    v.swap_bytes()
}

/// Eight dots of a tile as a map's `entry` or a sprite's shows them, from its row of pixels in VRAM.
fn dots(entry: u16, row: [u8; 4]) -> u64 {
    let dots = spread(u32::from_be_bytes(row));
    let dots = if entry & 0x800 != 0 { dots.swap_bytes() } else { dots };
    dots | (u64::from(attributes(entry)) * 0x0101_0101_0101_0101)
}

/// Where VRAM has a row of a tile: a multiple of 4.
#[derive(Clone, Copy)]
struct Row(u16);

/// [`dots`] of the first cells, as many as `to` has room for, whose rows of pixels are at `rows`.
fn dots_of_cells(to: &mut [[u8; 8]], vram: &[u8; VRAM_SIZE], entries: &[u16; CELLS], rows: &[Row; CELLS]) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    // SAFETY: the build enables AVX2 (see the cfg above), so the CPUs it runs on have it.
    if unsafe { avx2::dots_of_cells(to, vram, entries, rows) } {
        return;
    }
    for ((to, &entry), &Row(row)) in to.iter_mut().zip(entries).zip(rows) {
        let row = usize::from(row);
        *to = dots(entry, vram[row..row + 4].try_into().expect("four bytes")).to_le_bytes();
    }
}

/// What a map has for two cells side by side.
fn two_cells([a, b, c, d]: [u8; 4]) -> [u16; 2] {
    [u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d])]
}

/// What the row of a map has for the cells from the byte `from` on, and again from its start where it ends.
///
/// It goes by copies of 16 cells, which take a load and a store. Those of just the bytes up to the end of
/// the row, and of just the cells wanted, each took a call of `memcpy`.
fn map_row(entries: &mut [u16; CELLS], row: &[u8], from: usize) {
    let cells = |bytes: &[u8; 32]| std::array::from_fn(|i| u16::from_be_bytes([bytes[2 * i], bytes[2 * i + 1]]));
    let (start, end) = (row.first_chunk::<32>(), row.last_chunk::<32>());
    let (start, end) = (start.expect("32 cells or more"), end.expect("32 cells or more"));
    for (i, entries) in entries.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        // Its length is a power of two.
        let at = (from + 32 * i) & (row.len() - 1);
        *entries = if let Some(bytes) = row[at..].first_chunk() {
            cells(bytes)
        } else {
            let mut around = [0; 64];
            around[..32].copy_from_slice(end);
            around[32..].copy_from_slice(start);
            cells(around[at + 32 - row.len()..].first_chunk().expect("32 bytes from the last 32 on"))
        };
    }
}

/// [`tile_row`] of all cells, of which `lines` has the line of the tile that each shows. The compiler
/// has 16 of them worked out at once.
fn tile_rows(entries: &[u16; CELLS], lines: &[u16; CELLS], doubled: u32) -> [Row; CELLS] {
    let mut rows = [Row(0); CELLS];
    for ((row, &entry), &line) in rows.iter_mut().zip(entries).zip(lines) {
        // The bits of the entry that do not number the tile are shifted out.
        let last = if entry & 0x1000 != 0 { 7 + 8 * doubled as u16 } else { 0 };
        *row = Row(entry << (5 + doubled) | (line ^ last) << 2);
    }
    rows
}

/// 0xFF in each byte of `dots` whose colour is not 0.
fn solid(dots: u64) -> u64 {
    let low = 0x0F0F_0F0F_0F0F_0F0F;
    let bits = ((dots & low) + low) >> 4 & 0x0101_0101_0101_0101;
    bits * 0xFF
}

/// 0 for a dot that lets through, 1, or 2 with priority: of equals the layer in front is seen.
fn level(dot: u8) -> u8 {
    if dot & 0xF == 0 { 0 } else { 1 + (dot >> 6 & 1) }
}

/// Replaces the dots `a` of plane A by the colours' indices of what is seen of them, those of plane B
/// and the sprites', 0 for the background. It compares the dots, where tables would take a load each:
/// the compiler has 32 of them compared at once, but only in a function of its own, which knows
/// that the slices are apart. Inlined, it took longer than tables.
#[inline(never)]
fn mix_plain(a: &mut [u8], b: &[u8], sprites: &[u8]) {
    for ((a, &b), &s) in a.iter_mut().zip(b).zip(sprites) {
        let (level_a, level_b, level_s) = (level(*a), level(b), level(s));
        let (plane, level) = if level_a >= level_b { (*a, level_a) } else { (b, level_b) };
        let (dot, level) = if level_s >= level { (s, level_s) } else { (plane, level) };
        *a = if level == 0 { 0 } else { dot & 0x3F };
    }
}

/// [`mix_plain`] for the mode with shadow and highlight, which bits 6-7 tell. The planes are shadowed
/// where neither has priority, seen or not, and so are the sprites without it, but for their colours
/// 14. Colours 62 and 63 of the sprites are none, and highlight or shadow the planes.
#[inline(never)]
fn mix_shaded(a: &mut [u8], b: &[u8], sprites: &[u8]) {
    for ((a, &b), &s) in a.iter_mut().zip(b).zip(sprites) {
        let (level_a, level_b, level_s) = (level(*a), level(b), level(s));
        let shade = if (*a | b) & PRIORITY != 0 { 0 } else { SHADOWED };
        let (plane, level) = if level_a >= level_b { (*a, level_a) } else { (b, level_b) };
        let plane = if level == 0 { 0 } else { plane & 0x3F };
        let own = if (s & PRIORITY != 0) | (s & 0xF == 14) { 0 } else { shade };
        let over = match s & 0x3F {
            62 => plane | if shade == 0 { HIGHLIGHTED } else { 0 },
            63 => plane | SHADOWED,
            colour => colour | own,
        };
        *a = if (level_s != 0) & (level_s >= level) { over } else { plane | shade };
    }
}

/// Puts the dots `dots` of `line` where they lie in `out`, each dot of which stands for `N` / `D` of the
/// line's.
///
/// As constants these take no division for each dot, which took a fifth of the time of a frame in which
/// Mega Turrican changes the width.
fn fit<const N: usize, const D: usize>(out: &mut [u16], line: &[u16; STRIDE], dots: Range<usize>) {
    let [from, to] = [dots.start, dots.end].map(|dot| (dot * D).div_ceil(N));
    for (out, x) in out[from..to].iter_mut().zip(from..) {
        *out = line[x * N / D];
    }
}

/// [`mix_plain`] and [`colours`] of what it gives, in one go where there are 32 dots: with the dots
/// written and loaded again between the two, a line took 1.7 times as long. The sprites' dots are 0 where
/// they let through, as [`Vdp::draw_sprites`] leaves them.
fn show_plain(out: &mut [u16], a: &[u8], b: &[u8], sprites: &[u8], palette: &Palette) {
    debug_assert!(sprites.iter().all(|&dot| dot == 0 || dot & 0xF != 0), "a dot that lets through is not 0");
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    let (out, a, b, sprites) = {
        let ((out, last), [(a, last_a), (b, last_b), (s, last_s)]) =
            (out.as_chunks_mut(), [a, b, sprites].map(|dots| dots.as_chunks()));
        // SAFETY: the build enables AVX2 (see the cfg above), so the CPUs it runs on have it.
        unsafe { avx2::show_plain(out, a, b, s, palette) };
        (last, last_a, last_b, last_s)
    };
    if out.is_empty() {
        return;
    }
    let mut dots = [0; STRIDE];
    let dots = &mut dots[..out.len()];
    dots.copy_from_slice(a);
    mix_plain(dots, b, sprites);
    colours(out, dots, palette);
}

/// The colours of dots that [`mix_shaded`] gave.
fn colours(out: &mut [u16], dots: &[u8], palette: &Palette) {
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    let (out, dots) = {
        let ((out, last), (dots, last_dots)) = (out.as_chunks_mut(), dots.as_chunks());
        // SAFETY: the build enables AVX2 (see the cfg above), so the CPUs it runs on have it.
        unsafe { avx2::colours(out, dots, palette) };
        (last, last_dots)
    };
    for (out, &dot) in out.iter_mut().zip(dots) {
        *out = palette.colours[usize::from(dot & 0x3F)] | SHADES[usize::from(dot >> 6)];
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
mod avx2 {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_loadu_si128, _mm_setr_epi32, _mm256_and_si256, _mm256_andnot_si256, _mm256_blendv_epi8,
        _mm256_broadcastsi128_si256, _mm256_cmpeq_epi8, _mm256_cmpgt_epi8, _mm256_loadu_si256, _mm256_or_si256,
        _mm256_permute4x64_epi64, _mm256_set1_epi8, _mm256_set1_epi16, _mm256_setr_epi8, _mm256_setr_epi32,
        _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_slli_epi16, _mm256_srli_epi16, _mm256_storeu_si256,
        _mm256_testc_si256, _mm256_unpackhi_epi8, _mm256_unpacklo_epi8, _mm256_xor_si256,
    };

    use super::{CELLS, PRIORITY, Palette, Row, SHADES, VRAM_SIZE};

    /// [`super::dots_of_cells`] of eight cells at a time, or gives false if there are fewer.
    #[target_feature(enable = "avx2")]
    pub(super) fn dots_of_cells(
        to: &mut [[u8; 8]],
        vram: &[u8; VRAM_SIZE],
        entries: &[u16; CELLS],
        rows: &[Row; CELLS],
    ) -> bool {
        let count = to.len().min(CELLS);
        if count < 8 {
            return false;
        }
        let eights = entries.as_chunks().0.iter().zip(rows.as_chunks().0);
        for (to, (entries, rows)) in to.as_chunks_mut().0.iter_mut().zip(eights) {
            eight_cells(to, vram, entries, rows);
        }
        if !count.is_multiple_of(8) {
            // The last eight, some of them again.
            let last = count - 8..count;
            let eight = "eight cells";
            let (entries, rows) = (&entries[last.clone()], &rows[last.clone()]);
            let to = (&mut to[last]).try_into().expect(eight);
            eight_cells(to, vram, entries.try_into().expect(eight), rows.try_into().expect(eight));
        }
        true
    }

    /// [`super::dots`] of eight cells.
    ///
    /// The rows of pixels go from VRAM into a vector one by one. Through an array, with a check of each
    /// place, a line of a plane took 1.8 times the instructions.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn eight_cells(to: &mut [[u8; 8]; 8], vram: &[u8; VRAM_SIZE], entries: &[u16; 8], rows: &[Row; 8]) {
        let row = |cell: usize| four_bytes(vram, rows[cell]);
        // In the order in which unpacking below takes the cells, whose first half is that of either half
        // of a vector.
        let pixels = _mm256_setr_epi32(row(0), row(1), row(4), row(5), row(2), row(3), row(6), row(7));
        #[rustfmt::skip]
        let upper = _mm256_setr_epi8(
            1, 1, 1, 1, 3, 3, 3, 3, 9, 9, 9, 9, 11, 11, 11, 11,
            5, 5, 5, 5, 7, 7, 7, 7, 13, 13, 13, 13, 15, 15, 15, 15,
        );
        // SAFETY: the pointer is valid for reading 16 bytes, and the load needs no alignment.
        let entries = _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(entries.as_ptr().cast::<__m128i>()) });
        // In all four bytes of a cell the upper byte of its entry: whether it is mirrored, and its palette
        // and priority, a bit higher than in a dot.
        let entries = _mm256_shuffle_epi8(entries, upper);
        let mirror = _mm256_set1_epi8(8);
        let mirrored = _mm256_cmpeq_epi8(_mm256_and_si256(entries, mirror), mirror);
        let attributes = _mm256_and_si256(_mm256_srli_epi16::<1>(entries), _mm256_set1_epi8((PRIORITY | 0x30) as i8));
        // The bytes of two dots each, from the left, and which of the two comes first.
        #[rustfmt::skip]
        let bytes = _mm256_setr_epi8(
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
        );
        let bytes = _mm256_xor_si256(bytes, _mm256_and_si256(mirrored, _mm256_set1_epi8(3)));
        let pixels = _mm256_shuffle_epi8(pixels, bytes);
        let colour = _mm256_set1_epi8(0xF);
        let high = _mm256_and_si256(_mm256_srli_epi16::<4>(pixels), colour);
        let low = _mm256_and_si256(pixels, colour);
        let swap = _mm256_and_si256(_mm256_xor_si256(high, low), mirrored);
        let left = _mm256_or_si256(_mm256_xor_si256(high, swap), attributes);
        let right = _mm256_or_si256(_mm256_xor_si256(low, swap), attributes);
        let to = to.as_mut_ptr().cast::<__m256i>();
        // SAFETY: `to` is valid for writing 64 bytes, and the stores need no alignment.
        unsafe {
            _mm256_storeu_si256(to, _mm256_unpacklo_epi8(left, right));
            _mm256_storeu_si256(to.add(1), _mm256_unpackhi_epi8(left, right));
        }
    }

    /// Draws a sprite of `wide` cells, whose rows of pixels are at the first of `rows`, behind those that
    /// `to` has, and gives whether dots of it and of theirs meet.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub(super) fn draw_sprite(
        to: &mut [u8; 32],
        vram: &[u8; VRAM_SIZE],
        rows: [Row; 4],
        wide: usize,
        mirrored: bool,
        attributes: u8,
    ) -> bool {
        // Both dots of each byte take it, and one of them has its colour in the upper bits: the left one,
        // or the right one in a mirrored cell, which starts with its last byte.
        #[rustfmt::skip]
        static BYTES: [[u8; 32]; 2] = [
            [
                0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7,
                8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13, 14, 14, 15, 15,
            ],
            [
                3, 3, 2, 2, 1, 1, 0, 0, 7, 7, 6, 6, 5, 5, 4, 4,
                11, 11, 10, 10, 9, 9, 8, 8, 15, 15, 14, 14, 13, 13, 12, 12,
            ],
        ];
        /// The dots of a sprite by its width.
        static WIDE: [[u8; 32]; 4] = {
            let mut masks = [[0; 32]; 4];
            let mut i = 0;
            while i < 4 * 32 {
                if i % 32 < 8 * (i / 32 + 1) {
                    masks[i / 32][i % 32] = 0xF;
                }
                i += 1;
            }
            masks
        };
        let [a, b, c, d] = rows.map(|row| four_bytes(vram, row));
        let pixels = _mm256_broadcastsi128_si256(_mm_setr_epi32(a, b, c, d));
        let pixels = _mm256_shuffle_epi8(pixels, load(&BYTES[usize::from(mirrored)]));
        let upper = _mm256_set1_epi16(if mirrored { 0xFF00_u16 as i16 } else { 0xFF });
        let colours = _mm256_blendv_epi8(pixels, _mm256_srli_epi16::<4>(pixels), upper);
        let colours = _mm256_and_si256(colours, load(&WIDE[wide - 1]));
        let zero = _mm256_setzero_si256();
        let before = load(to);
        let free = _mm256_cmpeq_epi8(before, zero);
        let dots = _mm256_or_si256(colours, _mm256_set1_epi8(attributes as i8));
        let shown = _mm256_andnot_si256(_mm256_cmpeq_epi8(colours, zero), _mm256_and_si256(dots, free));
        // SAFETY: the pointer is valid for writing 32 bytes, and the store needs no alignment.
        unsafe { _mm256_storeu_si256(to.as_mut_ptr().cast::<__m256i>(), _mm256_or_si256(before, shown)) };
        _mm256_testc_si256(free, colours) == 0
    }

    /// A row of a tile.
    #[inline]
    fn four_bytes(vram: &[u8; VRAM_SIZE], Row(at): Row) -> i32 {
        debug_assert!(at.is_multiple_of(4), "row {at:X}");
        // SAFETY: a `Row` is a multiple of 4, so all four bytes are in VRAM, which has 0x1_0000. The load
        // needs no alignment.
        unsafe { vram.as_ptr().add(at.into()).cast::<i32>().read_unaligned() }
    }

    /// [`Palette`] in vectors, whose halves are the same: a shuffle of bytes looks up in either half.
    #[derive(Clone, Copy)]
    struct Tables {
        low: [__m256i; 4],
        ninth: __m256i,
    }

    impl Tables {
        #[target_feature(enable = "avx2")]
        #[inline]
        fn new(palette: &Palette) -> Self {
            let low = palette.low.as_chunks().0;
            Self { low: [0, 1, 2, 3].map(|i| twice(&low[i])), ninth: twice(&palette.ninth) }
        }

        /// The lower bytes of the colours of 32 dots, and 1 for each that has the ninth bit. Of the dots'
        /// upper bits 6 may be anything, and 7 is 0.
        ///
        /// A shuffle takes only the lower 4 bits of a dot, so there is one for each palette, of which bits
        /// 4 and 5 choose. For the ninth bits, one gives all four palettes' and another the palette's.
        #[target_feature(enable = "avx2")]
        #[inline]
        fn look_up(&self, dots: __m256i) -> (__m256i, __m256i) {
            let [a, b, c, d] = self.low.map(|palette| _mm256_shuffle_epi8(palette, dots));
            // The bits to choose by, in the highest of each byte.
            let (odd, upper) = (_mm256_slli_epi16::<3>(dots), _mm256_slli_epi16::<2>(dots));
            let low = _mm256_blendv_epi8(_mm256_blendv_epi8(a, b, odd), _mm256_blendv_epi8(c, d, odd), upper);
            let bits = twice(&[1, 2, 4, 8, 1, 2, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0]);
            let palette = _mm256_and_si256(_mm256_srli_epi16::<4>(dots), _mm256_set1_epi8(7));
            let bit = _mm256_shuffle_epi8(bits, palette);
            let ninth = _mm256_and_si256(_mm256_shuffle_epi8(self.ninth, dots), bit);
            let none = _mm256_cmpeq_epi8(ninth, _mm256_setzero_si256());
            (low, _mm256_andnot_si256(none, _mm256_set1_epi8(1)))
        }
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn twice(bytes: &[u8; 16]) -> __m256i {
        // SAFETY: the pointer is valid for reading 16 bytes, and the load needs no alignment.
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(bytes.as_ptr().cast::<__m128i>()) })
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn load(bytes: &[u8; 32]) -> __m256i {
        // SAFETY: the pointer is valid for reading 32 bytes, and the load needs no alignment.
        unsafe { _mm256_loadu_si256(bytes.as_ptr().cast::<__m256i>()) }
    }

    /// Puts dots into the order that has [`store`] write what comes of them in theirs.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn to_unpack(dots: __m256i) -> __m256i {
        _mm256_permute4x64_epi64::<0b11_01_10_00>(dots)
    }

    /// Writes 32 colours, from their lower and upper bytes.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn store(out: &mut [u16; 32], low: __m256i, high: __m256i) {
        let to = out.as_mut_ptr().cast::<__m256i>();
        // SAFETY: `to` is valid for writing 64 bytes, and the stores need no alignment.
        unsafe {
            _mm256_storeu_si256(to, _mm256_unpacklo_epi8(low, high));
            _mm256_storeu_si256(to.add(1), _mm256_unpackhi_epi8(low, high));
        }
    }

    /// [`super::colours`] of 32 dots at a time.
    #[target_feature(enable = "avx2")]
    pub(super) fn colours(out: &mut [[u16; 32]], dots: &[[u8; 32]], palette: &Palette) {
        let tables = Tables::new(palette);
        let shades = twice(&std::array::from_fn(|i| (SHADES[i & 3] >> 8) as u8));
        for (out, dots) in out.iter_mut().zip(dots) {
            let dots = to_unpack(load(dots));
            let (low, ninth) = tables.look_up(_mm256_and_si256(dots, _mm256_set1_epi8(0x3F)));
            let shade = _mm256_and_si256(_mm256_srli_epi16::<6>(dots), _mm256_set1_epi8(3));
            store(out, low, _mm256_or_si256(ninth, _mm256_shuffle_epi8(shades, shade)));
        }
    }

    /// [`super::show_plain`] of 32 dots at a time.
    #[target_feature(enable = "avx2")]
    pub(super) fn show_plain(
        out: &mut [[u16; 32]],
        a: &[[u8; 32]],
        b: &[[u8; 32]],
        sprites: &[[u8; 32]],
        palette: &Palette,
    ) {
        let tables = Tables::new(palette);
        // 0 for the dots that let through, whatever their priority.
        let solid = |dots: __m256i| {
            let colour = _mm256_and_si256(dots, _mm256_set1_epi8(0xF));
            _mm256_andnot_si256(_mm256_cmpeq_epi8(colour, _mm256_setzero_si256()), dots)
        };
        // Of such dots those in front are seen where they are above the priority of those behind: one with
        // it is above it, one without is above 0 only, and 0 is above none.
        let over = |front: __m256i, behind: __m256i| {
            let priority = _mm256_and_si256(behind, _mm256_set1_epi8(PRIORITY as i8));
            _mm256_blendv_epi8(behind, front, _mm256_cmpgt_epi8(front, priority))
        };
        for (((out, a), b), sprites) in out.iter_mut().zip(a).zip(b).zip(sprites) {
            let dots = over(load(sprites), over(solid(load(a)), solid(load(b))));
            let (low, ninth) = tables.look_up(to_unpack(dots));
            store(out, low, ninth);
        }
    }
}

/// Where the planes' maps have the cells that a line shows: their size as in [`Vdp::map_size`], the
/// line as in [`Vdp::picture_line`], and [`Vdp::doubled`].
struct Cells {
    size: (u32, u32, u32),
    line: u32,
    doubled: u32,
}

impl Cells {
    /// Where the map that starts at `base` has the row that a vertical scroll brings to the line, and
    /// which row of its tiles the line shows.
    fn row(&self, base: u32, vertical: u32) -> (u32, u32) {
        let ((_, shift, down), y) = (self.size, self.line + vertical);
        (base + ((y >> (3 + self.doubled) & down) << shift << 1), y & (7 + 8 * self.doubled))
    }

    /// Where a row has the two cells that a horizontal scroll brings to a column, counted from the
    /// one left of the picture.
    fn column(&self, scroll: u32, column: u32) -> u32 {
        2 * ((2 * column).wrapping_sub(2).wrapping_sub(2 * (scroll >> 4)) & self.size.0)
    }
}

/// Where a row of a tile is.
fn tile_row(entry: u16, row: u32, doubled: u32) -> u32 {
    let last = 7 + 8 * doubled;
    let row = if entry & 0x1000 != 0 { last - row } else { row };
    u32::from(entry & 0x7FF) << (5 + doubled) | row << 2
}

/// How the sprites' table and the planes' maps give a tile its palette and priority.
fn attributes(entry: u16) -> u8 {
    (entry >> 9) as u8 & (PRIORITY | 0x30)
}

impl Vdp {
    /// 1 for a picture whose two fields show different lines, whose tiles have 16.
    fn doubled(&self) -> u32 {
        u32::from(self.regs[12] >> 1 & 3 == 3)
    }

    fn word(&self, address: u32) -> u16 {
        let at = (address & 0xFFFE) as usize;
        u16::from_be_bytes([self.vram[at], self.vram[at + 1]])
    }

    /// Four bytes from the long word at an address on: two cells of a map, or a row of a tile.
    fn long(&self, address: u32) -> [u8; 4] {
        let at = (address & 0xFFFC) as usize;
        self.vram[at..at + 4].try_into().expect("four bytes")
    }

    /// Eight dots of a tile: its row `row`, mirrored as `entry` says. `doubled` is
    /// [`Vdp::doubled`].
    fn tile(&self, entry: u16, row: u32, doubled: u32) -> u64 {
        dots(entry, self.long(tile_row(entry, row, doubled)))
    }

    /// The line has just started.
    pub(super) fn start_line(&mut self) {
        let r = &mut self.renderer;
        r.columns = 0;
        r.drawn = 0;
        r.sprite_slot = 0;
        r.checking = 0;
        r.visible_count = 0;
        r.cells = [r.cells[1], 0];
        r.unread = 0..0;
        r.read = !0;
        if self.line == 0 {
            self.renderer.width = self.timing().width;
            self.renderer.top = self.first_row();
        }
    }

    /// Goes on with the sprites up to a master clock, before something changes that they depend
    /// on. While the display is off none of this work is done, nor made up for later.
    ///
    /// Next to the left edge of a line's picture the last tiles of its sprites are fetched, and
    /// meanwhile the chip checks which sprites are on the next line, two in a slot. Those are
    /// fetched during the picture. Their tiles come from its right edge on.
    pub(super) fn sprites_to(&mut self, time: u64) {
        self.sprites_to_slot((self.dot_at(time) / 2) as u16);
    }

    /// The slot of a line from which on its sprites are drawn, and those of the next one are checked.
    fn sprite_checks(&self) -> u16 {
        if self.h40() { 40 } else { 32 }
    }

    fn sprites_to_slot(&mut self, to: u16) {
        let from = self.renderer.sprite_slot;
        if to <= from || self.vertical_blank() {
            return;
        }
        self.renderer.sprite_slot = to;
        let timing = self.timing();
        let display = self.display();
        if display {
            let (this, next) = timing.sprite_tiles(from, to);
            self.renderer.cells[0] += this;
            self.renderer.cells[1] += next;
        }
        let checks = self.sprite_checks();
        let most = checks / 2;
        if from < checks {
            if to >= checks {
                // The last tile was fetched.
                self.draw_sprites();
            }
            if display {
                // The first two were checked right before the line.
                let before = if from == 0 { 0 } else { from + 1 };
                self.check_sprites(2 * (checks.min(to + 1) - before), most as u8);
            }
        }
        if display && to > timing.sprite_slot {
            // The places of sprites that the line lacks are gone through first.
            let place = |slot: u16| slot.saturating_sub(timing.sprite_slot).div_ceil(8).min(most) as u8;
            let missing = (most as u8).saturating_sub(self.renderer.visible_count);
            for i in place(from).max(missing)..place(to) {
                self.fetch_sprite(self.renderer.visible[usize::from(i - missing)]);
            }
        }
    }

    /// Checks the next `count` sprites, in the order of their links, for the first 20 on the next
    /// line (16 with 32 cells).
    fn check_sprites(&mut self, count: u16, most: u8) {
        let doubled = self.doubled();
        let next = if self.line == self.lines() - 1 { 0 } else { self.line + 1 };
        let at = (u32::from(self.v_counter(next)) + 128) << doubled | u32::from(self.odd) & doubled;
        if count == 4 * u16::from(most) && self.renderer.checking == 0 {
            return self.check_all_sprites(at as u16, most);
        }
        for _ in 0..count {
            let sprite = self.renderer.checking;
            if sprite >= 4 * most {
                return;
            }
            let [y, x, size, link] = self.cached(usize::from(sprite));
            let y = u32::from(u16::from_be_bytes([y, x])) & (0x1FF << doubled | doubled);
            let height = (u32::from(size & 3) + 1) << (3 + doubled);
            let mut link = if link & 0x7F == 0 { 0xFF } else { link & 0x7F };
            if at.wrapping_sub(y) & (0x1FF << doubled | doubled) < height {
                // More were found already if the line had 40 cells up to now.
                if self.renderer.visible_count >= most {
                    self.overflow = true;
                    link = 0xFF;
                } else {
                    self.renderer.visible[usize::from(self.renderer.visible_count)] = sprite;
                    self.renderer.visible_count += 1;
                }
            }
            self.renderer.checking = link;
        }
    }

    /// All checks for a line in which nothing changes meanwhile, as for most lines: `at` is where
    /// it lies among the sprites' positions. Going from link to link took most of the time of the
    /// sprites.
    fn check_all_sprites(&mut self, at: u16, most: u8) {
        let mask = 0x1FF << self.doubled() | self.doubled() as u16;
        if self.renderer.order.stale {
            self.order_sprites(mask, most);
        }
        let r = &mut self.renderer;
        let mut hits = [0; 80];
        for ((hit, y), height) in hits.iter_mut().zip(&r.order.ys).zip(&r.order.heights) {
            *hit = u8::from(at.wrapping_sub(*y) & mask < *height);
        }
        // No sprite is checked again in this line.
        r.checking = 0xFF;
        for (i, hits) in hits.as_chunks::<8>().0.iter().enumerate() {
            let mut hits = u64::from_le_bytes(*hits);
            while hits != 0 {
                if r.visible_count == most {
                    self.overflow = true;
                    return;
                }
                let sprite = r.order.sprites[8 * i + hits.trailing_zeros() as usize / 8];
                r.visible[usize::from(r.visible_count)] = sprite;
                r.visible_count += 1;
                hits &= hits - 1;
            }
        }
    }

    /// Makes [`Order`] anew.
    fn order_sprites(&mut self, mask: u16, most: u8) {
        let doubled = self.doubled();
        let order = &mut self.renderer.order;
        order.stale = false;
        order.heights.fill(0);
        let mut sprite = 0;
        for i in 0..4 * usize::from(most) {
            if sprite >= 4 * most {
                break;
            }
            let [y, low, size, link] = self.sprite_cache.as_chunks::<4>().0[usize::from(sprite)];
            order.sprites[i] = sprite;
            order.ys[i] = u16::from_be_bytes([y, low]) & mask;
            order.heights[i] = (u16::from(size & 3) + 1) << (3 + doubled);
            sprite = if link & 0x7F == 0 { 0xFF } else { link & 0x7F };
        }
    }

    /// Fetches what the table says about a sprite.
    fn fetch_sprite(&mut self, sprite: u8) {
        let [y, low, size, _] = self.cached(usize::from(sprite));
        let at = self.sprite_table() + 8 * u32::from(sprite);
        let sprite =
            Sprite { y: u16::from_be_bytes([y, low]), size, entry: self.word(at + 4), x: self.word(at + 6) & 0x1FF };
        let r = &mut self.renderer;
        if let Some(place) = r.fetched.get_mut(usize::from(r.fetched_count)) {
            *place = sprite;
            r.fetched_count += 1;
        }
    }

    fn cached(&self, sprite: usize) -> [u8; 4] {
        self.sprite_cache[4 * sprite..][..4].try_into().expect("four bytes")
    }

    /// Draws the line's sprites into their buffer.
    fn draw_sprites(&mut self) {
        self.renderer.sprites.fill(0);
        let count = usize::from(std::mem::take(&mut self.renderer.fetched_count));
        let mut cells = self.renderer.cells[0];
        if self.border || cells == 0 {
            return;
        }
        let doubled = self.doubled();
        let line = (u32::from(self.v_counter(self.line)) + 128) << doubled | u32::from(self.odd) & doubled;
        let mut masked = false;
        if counters::ENABLED {
            self.renderer.counters.sprites += count as u64;
        }
        for i in 0..count {
            let Sprite { y, size, entry, x } = self.renderer.fetched[i];
            let (y, x) = (u32::from(y), usize::from(x));
            if x == 0 {
                // A sprite at 0 hides those after it, unless it is the first.
                masked |= self.renderer.masks;
            }
            self.renderer.masks = x != 0;
            let (wide, high) = (u32::from(size >> 2 & 3) + 1, u32::from(size & 3) + 1);
            let rows = high << (3 + doubled);
            let row = line.wrapping_sub(y) & ((32 << doubled) - 1);
            let row = if entry & 0x1000 != 0 { (rows - 1).wrapping_sub(row) & ((32 << doubled) - 1) } else { row };
            // The row is already turned over, which `tile` must not do again.
            let (cell, row) = (row >> (3 + doubled), row & (7 + 8 * doubled));
            let entry = entry & !0x1000;
            #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
            if !masked && cells >= wide as u8 && x >= 120 && x - 120 + 8 * (wide as usize - 1) < STRIDE + 16 {
                // All of it is kept and there was time to fetch it, as mostly.
                cells -= wide as u8;
                let step = (high << (5 + doubled)) as u16;
                let first = ((u32::from(entry & 0x7FF) + cell) << (5 + doubled) | row << 2) as u16;
                let mirrored = entry & 0x800 != 0;
                let (first, step) = if mirrored {
                    (first.wrapping_add(step.wrapping_mul(wide as u16 - 1)), step.wrapping_neg())
                } else {
                    (first, step)
                };
                let rows = [0, 1, 2, 3].map(|column| Row(first.wrapping_add(step.wrapping_mul(column))));
                let to = (&mut self.renderer.sprites[x - 120..][..32]).try_into().expect("32 dots");
                // SAFETY: the build enables AVX2 (see the cfg above), so the CPUs it runs on have it.
                self.collision |=
                    unsafe { avx2::draw_sprite(to, &self.vram, rows, wide as usize, mirrored, attributes(entry)) };
                continue;
            }
            for column in 0..wide {
                if cells == 0 {
                    self.overflow = true;
                    return;
                }
                cells -= 1;
                let left = (x + 8 * column as usize).wrapping_sub(128);
                if masked || left.wrapping_add(8) >= STRIDE + 16 {
                    continue;
                }
                let from = if entry & 0x800 != 0 { wide - 1 - column } else { column };
                let number = u32::from(entry & 0x7FF) + from * high + cell;
                let dots = self.tile(entry & 0xF800 | number as u16 & 0x7FF, row, doubled);
                // Eight dots left of the picture are kept, too.
                let place = &mut self.renderer.sprites[left.wrapping_add(8)..][..8];
                let under = u64::from_le_bytes((&*place).try_into().expect("eight bytes"));
                let (new, old) = (solid(dots), solid(under));
                self.collision |= new & old != 0;
                place.copy_from_slice(&(under | dots & new & !old).to_le_bytes());
            }
        }
        if cells != 0 {
            // The slots left over fetch sprites at 0.
            self.renderer.masks = false;
        }
    }

    /// Whether the chip may yet read VRAM at `addresses`, whole words, in the current line, other than
    /// as the sprites' table. If not, what changes there needs nothing fetched before it
    /// ([`Vdp::fetch_to`]). It looks at whole tiles, and at plane A where the window covers it, too.
    pub(super) fn line_reads(&self, addresses: Range<u32>) -> bool {
        if self.vertical_blank() {
            return false;
        }
        let r = &self.renderer;
        // Tiles of 16 lines only have half as many places.
        let (shift, tiles) = (5 + self.doubled(), 0x800 >> self.doubled());
        let (first, last) = (addresses.start >> shift, (addresses.end - 1) >> shift);
        if r.sprite_slot < self.sprite_checks() {
            // The line's sprites are not drawn.
            let meets = r.fetched[..usize::from(r.fetched_count)].iter().any(|sprite| {
                let tile = u32::from(sprite.entry) & (tiles - 1);
                let end = tile + (u32::from(sprite.size >> 2 & 3) + 1) * (u32::from(sprite.size & 3) + 1);
                end > tiles || tile <= last && first < end
            });
            if meets {
                return true;
            }
        }
        if !self.shows() {
            return false;
        }
        let meets = |from: u32, bytes: u32| from < addresses.end && addresses.start < from + bytes;
        let table = self.scroll_entry();
        if r.columns == 0 && meets(table, 4) {
            return true;
        }
        // None if a line of 40 cells went on as one of 32.
        let columns = (self.timing().width / 16 + 1).saturating_sub(r.columns);
        if !self.display() || columns == 0 {
            return false;
        }
        if self.regs[11] & 4 != 0 {
            // Rare: each column has a vertical scroll of its own.
            return true;
        }
        let meets_tile = |entry: &[u8; 2]| {
            let tile = u32::from(u16::from_be_bytes(*entry)) & (tiles - 1);
            (tile >= first) & (tile <= last)
        };
        // Without a branch for each: the compiler has many compared at once.
        let any = |cells: &[u8]| cells.as_chunks::<2>().0.iter().fold(false, |any, entry| any | meets_tile(entry));
        let cells_read =
            |at: u32, bytes: u32| bytes != 0 && (meets(at, bytes) || any(&self.vram[at as usize..][..bytes as usize]));
        let (scroll, vertical) = if r.columns == 0 {
            ([self.word(table), self.word(table + 2)], [self.vsram[0], self.vsram[1]])
        } else {
            (r.scroll, r.vertical)
        };
        let cells = self.cells();
        (0..2).any(|plane| {
            let row = cells.row(self.map_base(plane), u32::from(vertical[plane])).0;
            // From the first cell on, and again from the start of a row that ends before the last.
            let (from, bytes) = (cells.column(u32::from(scroll[plane] & 0x3FF), r.columns), 4 * columns);
            let right = bytes.min(2 * cells.size.0 + 2 - from);
            cells_read(row + from, right) || cells_read(row, (bytes - right).min(from))
        }) || {
            let window = self.window();
            let columns = window.start.max(r.columns)..window.end;
            let at = self.window_cells(columns.start, cells.line) & 0xFFFF;
            !columns.is_empty() && cells_read(at, 4 * columns.len() as u32)
        }
    }

    /// [`Vdp::line_reads`] for all of the parts of 32 bytes that `addresses` lie in, which it need not
    /// look at again if not ([`Renderer::unread`]).
    pub(super) fn parts_read(&mut self, addresses: Range<u32>) -> bool {
        let parts = addresses.start >> 5..addresses.end.div_ceil(32);
        let unread = &self.renderer.unread;
        if unread.start <= parts.start && parts.end <= unread.end {
            return false;
        }
        if self.vertical_blank() {
            self.renderer.unread = ALL_PARTS;
            return false;
        }
        // Mostly the next word that changes is the next one in VRAM, and a line of a picture has slots for
        // 18 bytes. A look at one more part takes no longer, and spares the line a second one.
        let more = parts.start..(parts.end + 1).min(ALL_PARTS.end);
        for parts in [more, parts] {
            if !self.line_reads(parts.start << 5..parts.end << 5) {
                self.renderer.unread = parts;
                return false;
            }
        }
        true
    }

    /// Whether the word at `address` of VRAM, which is not in the sprites' table, can change without
    /// anything fetched before it ([`Vdp::fetch_to`]): its bytes one after the other at the master clocks
    /// `times`, before anything else does.
    pub(super) fn changes_unseen(&mut self, address: u32, times: [u64; 2]) -> bool {
        if self.renderer.unread.contains(&(address >> 5)) {
            return true;
        }
        let dot = self.dot_at(times[0]);
        if self.timing().columns_at(dot) == self.timing().width / 16 + 1 {
            // Nothing is left to read after this, and it does not come any earlier than it has to.
            self.fetch_to(times[0]);
            self.renderer.unread = ALL_PARTS;
            return true;
        }
        if self.renderer.read != address >> 5 {
            if !self.parts_read(address..address + 2) {
                return true;
            }
            self.renderer.read = address >> 5;
        }
        self.renderer.unread = 0..0;
        !self.has_read(address..address + 2, times[1])
    }

    /// Whether the chip has read VRAM at `addresses`, a word, for the current line by the master clock
    /// `time`, other than as the sprites' table, and the renderer has yet to: it does then before the
    /// word changes ([`Vdp::fetch_to`]). What the chip only reads later has the word as it is then.
    ///
    /// A game that writes to the row of a map that the beam is in is mostly behind it or ahead of it, and
    /// of a tile that the line shows it has one row of eight.
    pub(super) fn has_read(&self, addresses: Range<u32>, time: u64) -> bool {
        if self.vertical_blank() {
            return false;
        }
        let r = &self.renderer;
        let dot = self.dot_at(time);
        if r.sprite_slot < self.sprite_checks() && dot / 2 >= self.sprite_checks().into() {
            // The line's sprites are drawn there: seldom.
            return true;
        }
        let columns = r.columns..self.timing().columns_at(dot);
        if columns.is_empty() || !self.shows() {
            return false;
        }
        let meets = |from: u32| from < addresses.end && addresses.start < from + 4;
        let table = self.scroll_entry();
        if r.columns == 0 && meets(table) {
            return true;
        }
        if !self.display() {
            return false;
        }
        let (scroll, vertical) = if r.columns == 0 {
            ([self.word(table), self.word(table + 2)], [self.vsram[0], self.vsram[1]])
        } else {
            (r.scroll, r.vertical)
        };
        let (cells, window, each) = (self.cells(), self.window(), self.regs[11] & 4 != 0);
        // Two cells of a map, and the row that the line shows of the tile of each.
        let reads = |at: u32, row: u32| {
            let [first, second] = [0, 2].map(|cell| tile_row(self.word(at + cell), row, cells.doubled));
            [at, first, second].into_iter().any(|at| meets(at & 0xFFFC))
        };
        columns.into_iter().any(|column| {
            (0..2).any(|plane| {
                if plane == 0 && window.contains(&column) {
                    return reads(self.window_cells(column, cells.line), cells.line & (7 + 8 * cells.doubled));
                }
                let vertical = if each { self.vertical_scroll(plane, column) } else { u32::from(vertical[plane]) };
                let (map, row) = cells.row(self.map_base(plane), vertical);
                reads(map + cells.column(u32::from(scroll[plane] & 0x3FF), column), row)
            })
        })
    }

    /// The dot of the line at which the beam is at a master clock.
    fn dot_at(&self, time: u64) -> u32 {
        self.timing().dot_at(time.saturating_sub(self.line_start).min(LINE - 1))
    }

    /// Fetches of the line what the chip has by a master clock, before that changes in VRAM. The dots
    /// that are made of it can wait.
    pub(super) fn fetch_to(&mut self, time: u64) {
        self.sprites_to(time);
        if self.shows() {
            self.draw(self.timing().columns_at(self.dot_at(time)), 0);
        }
    }

    /// Draws the line up to where the beam is at a master clock, before something changes that
    /// shows.
    pub(super) fn draw_to(&mut self, time: u64) {
        self.renderer.unread = 0..0;
        self.sprites_to(time);
        if !self.shows() {
            return;
        }
        let (timing, dot) = (self.timing(), self.dot_at(time));
        self.draw(timing.columns_at(dot), dot.saturating_sub(timing.left).min(timing.width));
    }

    pub(super) fn finish_line(&mut self) {
        self.sprites_to_slot(self.timing().slots);
        if self.shows() {
            let width = self.timing().width;
            self.draw(width / 16 + 1, width);
        }
    }

    fn draw(&mut self, columns: u32, dots: u32) {
        let width = self.timing().width;
        if columns > self.renderer.columns {
            if self.renderer.columns == 0 {
                self.fetch_scroll();
            }
            if counters::ENABLED {
                self.renderer.counters.cell_pairs += 2 * u64::from(columns - self.renderer.columns);
            }
            self.fetch_columns(self.renderer.columns..columns);
            self.renderer.columns = columns;
        }
        if dots > self.renderer.drawn {
            if counters::ENABLED {
                let c = &mut self.renderer.counters;
                *(if dots == width { &mut c.lines } else { &mut c.line_parts }) += 1;
                c.blank_draws += u64::from(self.regs[1] & 0x40 == 0);
            }
            self.mix(self.renderer.drawn as usize, dots as usize);
            self.renderer.drawn = dots;
        }
    }

    /// Colour `index` of CRAM is written at `time`: the picture so far has the old one, and the
    /// dot that is drawn shows the new one, as CRAM has no other output meanwhile.
    fn draw_colour(&mut self, colour: u16, time: u64) {
        self.draw_to(time);
        let (timing, dot) = (self.timing(), self.dot_at(time));
        let drawing = self.shows() && dot >= timing.left;
        self.renderer.flash = (drawing && self.renderer.drawn < timing.width).then_some(colour);
    }

    /// Where the line's horizontal scroll is: in a table with one for the picture, for each cell or
    /// for each line.
    pub(super) fn scroll_entry(&self) -> u32 {
        let line = u32::from(self.v_counter(self.line)) & 0xFF;
        let index = match self.regs[11] & 3 {
            0 => 0,
            1 => line & 7,
            2 => line & !7,
            _ => line,
        };
        (u32::from(self.regs[13] & 0x3F) << 10) + 4 * index
    }

    /// The scroll of the line: the horizontal one, and the vertical one of the picture, which later
    /// writes no longer change in this line.
    fn fetch_scroll(&mut self) {
        let table = self.scroll_entry();
        self.renderer.scroll = [self.word(table) & 0x3FF, self.word(table + 2) & 0x3FF];
        self.renderer.vertical = [self.vsram[0], self.vsram[1]];
    }

    /// The columns of the line in which plane A shows the window, counted from the one left of the
    /// picture, which never does.
    fn window(&self) -> Range<u32> {
        let row = u32::from(self.v_counter(self.line)) >> 3;
        let (h, v) = (self.regs[17], self.regs[18]);
        let (across, down) = (u32::from(h & 31), u32::from(v & 31));
        let end = self.timing().width / 16 + 1;
        if (row >= down) == (v & 0x80 != 0) {
            1..end
        } else if h & 0x80 != 0 {
            across + 1..end
        } else {
            1..across + 1
        }
    }

    /// The vertical scroll of a plane in a column, counted from the one left of the picture.
    fn vertical_scroll(&self, plane: usize, column: u32) -> u32 {
        if self.regs[11] & 4 == 0 {
            return u32::from(self.renderer.vertical[plane]);
        }
        if column == 0 {
            // It has no entry of its own.
            return if self.h40() { u32::from(self.vsram[38] & self.vsram[39]) } else { 0 };
        }
        u32::from(self.vsram[2 * (column as usize - 1) + plane])
    }

    /// The size of the planes' maps: the mask of a cell's column, the shift that a row takes, and the
    /// mask of a row.
    pub(super) fn map_size(&self) -> (u32, u32, u32) {
        // A size of 2 is not one: it addresses like 32 cells across, or down.
        let sizes = self.regs[16];
        let (across, shift) = match sizes & 3 {
            0 => (31, 5),
            1 => (63, 6),
            2 => (31, 5),
            _ => (127, 7),
        };
        let down = match (sizes >> 4 & 3, shift) {
            (_, 7) | (0 | 2, _) => 31,
            (1, _) => 63,
            (_, 6) => 63,
            _ => 127,
        };
        (across, shift, down)
    }

    /// Where the map of a plane starts.
    pub(super) fn map_base(&self, plane: usize) -> u32 {
        if plane == 0 { u32::from(self.regs[2] & 0x38) << 10 } else { u32::from(self.regs[4] & 7) << 13 }
    }

    /// Where the window's map starts, and the shift that a row takes.
    pub(super) fn window_map(&self) -> (u32, u32) {
        let (mask, shift) = if self.h40() { (0x3C, 6) } else { (0x3E, 5) };
        (u32::from(self.regs[3] & mask) << 10, shift)
    }

    /// Fetches two cells of each plane for each of `columns`: those of a column of the picture, moved
    /// right by the fine part of the scroll. Column 0 is left of the picture.
    fn fetch_columns(&mut self, columns: Range<u32>) {
        if !self.display() {
            for plane in &mut self.renderer.planes {
                plane[16 * columns.start as usize..16 * columns.end as usize + 16].fill(0);
            }
            return;
        }
        let (window, cells) = (self.window(), self.cells());
        for plane in 0..2 {
            let window = if plane == 0 && !window.is_empty() { window.clone() } else { 0..0 };
            let within = |from: u32, to: u32| from.max(columns.start)..to.min(columns.end);
            self.fetch_plane(plane, within(0, window.start), &cells);
            self.fetch_window(within(window.start, window.end));
            let after = within(window.end, columns.end);
            self.fetch_plane(plane, after.clone(), &cells);
            let fine = usize::from(self.renderer.scroll[plane] & 15);
            if !after.is_empty() && after.start > 0 && after.start == window.end {
                // Right of a window on the left the plane lacks the column before, and shows
                // this one's tiles in its place.
                let from = 16 * after.start as usize;
                self.renderer.planes[plane].copy_within(from + 16..from + 16 + fine, from);
            }
        }
    }

    /// Fetches the plane in some columns of which none shows the window.
    fn fetch_plane(&mut self, plane: usize, columns: Range<u32>, cells: &Cells) {
        if columns.is_empty() {
            return;
        }
        let base = self.map_base(plane);
        let scroll = u32::from(self.renderer.scroll[plane]);
        let mut entries = [0; CELLS];
        let mut lines = [0; CELLS];
        if self.regs[11] & 4 == 0 {
            let (row, line) = cells.row(base, self.vertical_scroll(plane, 0));
            lines.fill(line as u16);
            let row = &self.vram[row as usize..][..2 * cells.size.0 as usize + 2];
            map_row(&mut entries, row, cells.column(scroll, columns.start) as usize);
        } else {
            let each = entries.as_chunks_mut().0.iter_mut().zip(lines.as_chunks_mut().0);
            for ((entries, lines), column) in each.zip(columns.clone()) {
                let (row, line) = cells.row(base, self.vertical_scroll(plane, column));
                *lines = [line as u16; 2];
                *entries = two_cells(self.long(row + cells.column(scroll, column)));
            }
        }
        let to = 16 * columns.start as usize + (scroll & 15) as usize;
        let hidden = self.renderer.hidden >> plane & 1 != 0;
        self.fetch_cells(plane, to, 2 * columns.len(), &entries, &lines, hidden);
    }

    /// Fetches the tiles of `count` cells into a plane's line, from dot `to` on, by what the map has for
    /// them, and the lines of the tiles.
    fn fetch_cells(
        &mut self,
        plane: usize,
        to: usize,
        count: usize,
        entries: &[u16; CELLS],
        lines: &[u16; CELLS],
        hidden: bool,
    ) {
        let to = to..to + 8 * count;
        if hidden {
            self.renderer.planes[plane][to].fill(0);
            return;
        }
        let rows = tile_rows(entries, lines, self.doubled());
        dots_of_cells(self.renderer.planes[plane][to].as_chunks_mut().0, &self.vram, entries, &rows);
    }

    /// The current line among those that the maps and tiles have for the picture: twice as many as
    /// it has if its fields show different ones.
    fn picture_line(&self) -> u32 {
        let doubled = self.doubled();
        u32::from(self.v_counter(self.line)) << doubled | u32::from(self.odd) & doubled
    }

    /// The cells that the current line shows.
    fn cells(&self) -> Cells {
        Cells { size: self.map_size(), line: self.picture_line(), doubled: self.doubled() }
    }

    /// Where the map has the two cells of the window in a column that shows it.
    fn window_cells(&self, column: u32, line: u32) -> u32 {
        let (base, shift) = self.window_map();
        base + 2 * ((line >> (3 + self.doubled()) << shift) | (2 * (column - 1)))
    }

    /// Fetches the window, which does not scroll, in columns that show it.
    fn fetch_window(&mut self, columns: Range<u32>) {
        if columns.is_empty() {
            return;
        }
        let line = self.picture_line();
        let mut entries = [0; CELLS];
        for (entries, column) in entries.as_chunks_mut().0.iter_mut().zip(columns.clone()) {
            *entries = two_cells(self.long(self.window_cells(column, line)));
        }
        let lines = [(line & (7 + 8 * self.doubled())) as u16; CELLS];
        let hidden = self.renderer.hidden & 8 != 0;
        self.fetch_cells(0, 16 * columns.start as usize, 2 * columns.len(), &entries, &lines, hidden);
    }

    pub(super) fn set_colour(&mut self, index: usize, colour: u16, time: u64) {
        self.draw_colour(colour, time);
        self.cram[index] = colour;
        // Colour 0 of any palette is only seen as the background.
        let background = index == usize::from(self.regs[7] & 0x3F);
        let palette = &mut self.renderer.palette;
        if index & 15 != 0 {
            palette.set(index, colour);
        }
        if background {
            (0..0x40).step_by(16).for_each(|transparent| palette.set(transparent, colour));
        }
    }

    fn update_palette(&mut self) {
        self.renderer.palette_stale = false;
        let background = self.cram[usize::from(self.regs[7] & 0x3F)];
        for (i, &colour) in self.cram.iter().enumerate() {
            self.renderer.palette.set(i, if i & 15 == 0 { background } else { colour });
        }
    }

    /// Puts the layers together from dot `from` to `to`, and writes the picture.
    fn mix(&mut self, from: usize, to: usize) {
        if self.renderer.palette_stale {
            self.update_palette();
        }
        let Some(row) = self.row() else { return };
        self.renderer.above |= usize::from(self.line) >= ROWS;
        let interlaced = self.interlaced();
        let row = if interlaced { 2 * row + usize::from(self.odd) } else { row };
        self.renderer.prepare_picture(interlaced, self.odd);
        let width = self.timing().width;
        let display = self.display();
        let left_blank = self.regs[0] & 0x20 != 0;
        let shaded = self.regs[12] & 8 != 0;
        let test = usize::from(self.test >> 6 & 7);
        let r = &mut self.renderer;
        let out = &mut r.pictures[usize::from(r.apart)][row * STRIDE..][..STRIDE];
        // Where the width changed in the picture, whose first line's it keeps, the line is made apart.
        let mut apart = if r.width == width { None } else { Some([0; STRIDE]) };
        let line = apart.as_mut().map_or(&mut *out, |line| &mut line[..]);
        if display {
            let [a, b] = [0, 1].map(|plane| &r.planes[plane][MARGIN + from..MARGIN + to]);
            let sprites = if r.hidden & 4 == 0 { &r.sprites[8 + from..8 + to] } else { &[0; STRIDE][..to - from] };
            if !shaded && test == 0 {
                show_plain(&mut line[from..to], a, b, sprites, &r.palette);
            } else {
                let mut dots = [0; STRIDE];
                let dots = &mut dots[..to - from];
                dots.copy_from_slice(a);
                if shaded {
                    mix_shaded(dots, b, sprites);
                } else {
                    mix_plain(dots, b, sprites);
                }
                if test == 0 {
                    colours(&mut line[from..to], dots, &r.palette);
                } else {
                    for (i, dot) in line[from..to].iter_mut().enumerate() {
                        let everywhere = [0, sprites[i], a[i], b[i]][test >> 1] & 0x3F;
                        let mixed = if test & 1 != 0 { 0 } else { dots[i] };
                        // The colours that are seen at once are combined; the background is not one.
                        let normal = if mixed & 0xF == 0 { 0x3F } else { mixed & 0x3F };
                        *dot = match test >> 1 {
                            0 => r.palette.colours[0],
                            _ => SHADES[usize::from(mixed >> 6)] | self.cram[usize::from(normal & everywhere)],
                        };
                    }
                }
            }
            if left_blank && from < 8 {
                line[from..to.min(8)].fill(r.palette.colours[0]);
            }
        } else {
            line[from..to].fill(r.palette.colours[0]);
        }
        if let Some(colour) = r.flash.take() {
            line[from] = colour;
        }
        let Some(line) = apart else { return };
        // Lines have 256 dots or 320.
        if width > r.width { fit::<5, 4>(out, &line, from..to) } else { fit::<4, 5>(out, &line, from..to) }
    }

    fn interlaced(&self) -> bool {
        self.regs[12] & 2 != 0
    }

    /// The row of a picture's first line.
    fn first_row(&self) -> usize {
        (ROWS - usize::from(self.height())) / 2
    }

    /// The row of the current line in the picture being drawn: the last lines of a frame lie
    /// above the next one's picture.
    fn row(&self) -> Option<usize> {
        let (line, left) = (usize::from(self.line), usize::from(self.lines() - self.line));
        if line < ROWS {
            Some(self.renderer.top + line).filter(|&row| row < ROWS)
        } else {
            self.first_row().checked_sub(left)
        }
    }

    /// Whether something of the line is to be drawn.
    fn shows(&self) -> bool {
        !self.border && !self.renderer.off && self.row().is_some()
    }

    /// The last line of the picture is drawn, the one before the current: the borders around it,
    /// and the next picture.
    pub(super) fn finish_frame(&mut self) {
        self.frames += 1;
        let interlaced = self.interlaced();
        if !self.renderer.off {
            if self.renderer.palette_stale {
                self.update_palette();
            }
            let lines = if self.border { self.line.min(self.height()) } else { self.line };
            let below = self.renderer.top + usize::from(lines);
            let field = if interlaced { usize::from(self.odd) } else { 0 };
            let r = &mut self.renderer;
            r.prepare_picture(interlaced, self.odd);
            let step = if interlaced { 2 } else { 1 };
            let above = if std::mem::take(&mut r.above) { 0 } else { r.top };
            for row in (0..above).chain(below..ROWS) {
                let row = &mut r.pictures[usize::from(r.apart)][(step * row + field) * STRIDE..][..STRIDE];
                row.fill(r.palette.colours[0]);
            }
            r.size = (r.width, (step * ROWS) as u32);
            if std::mem::take(&mut r.apart) {
                r.pictures.swap(0, 1);
            }
        }
        self.renderer.unseen = false;
        self.odd = interlaced && !self.odd;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use super::*;

    /// Which of planes A (in the low bits) and B is seen: a dot, whose priority is that of what is
    /// seen, and in bit 7 whether either has priority, seen or not.
    static PLANES: LazyLock<Box<[u8; 0x4000]>> = LazyLock::new(|| {
        let mut table = Box::new([0; 0x4000]);
        for (i, seen) in table.iter_mut().enumerate() {
            let (a, b) = (i as u8 & 0x7F, (i >> 7) as u8);
            let solid = |dot: u8| dot & 0xF != 0;
            let dot = if solid(a) && (a & PRIORITY != 0 || !(solid(b) && b & PRIORITY != 0)) {
                a
            } else if solid(b) {
                b
            } else {
                0
            };
            *seen = dot | if (a | b) & PRIORITY != 0 { 0x80 } else { 0 };
        }
        table
    });

    /// The colour's index of a dot, 0 for the background, and in bits 6-7 whether it is normal,
    /// shadowed or highlighted: from what the planes show and the sprites' dot in the low bits. The
    /// second half is for the mode with shadow and highlight.
    static MIXED: LazyLock<Box<[u8; 0x1_0000]>> = LazyLock::new(|| {
        let mut table = Box::new([0; 0x1_0000]);
        for (i, mixed) in table.iter_mut().enumerate() {
            let (sprite, planes) = (i as u8 & 0x7F, (i >> 7) as u8);
            let over = sprite & 0xF != 0 && (sprite & PRIORITY != 0 || planes & PRIORITY == 0 || planes & 0xF == 0);
            let (sprite_colour, plane_colour) = (sprite & 0x3F, planes & 0x3F);
            *mixed = if i & 0x8000 == 0 {
                if over { sprite_colour } else { plane_colour }
            } else {
                let shade = if planes & 0x80 != 0 { 0 } else { SHADOWED };
                match (over, sprite_colour) {
                    (true, 62) => plane_colour | if shade == 0 { HIGHLIGHTED } else { 0 },
                    (true, 63) => plane_colour | SHADOWED,
                    (true, _) if sprite & PRIORITY != 0 || sprite & 0xF == 14 => sprite_colour,
                    (true, _) => sprite_colour | shade,
                    (false, _) => plane_colour | shade,
                }
            };
        }
        table
    });

    #[test]
    fn dots_spread_from_the_left() {
        assert_eq!(spread(0x1234_5678).to_le_bytes(), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(
            solid(u64::from_le_bytes([0x10, 0x4F, 0, 1, 0x60, 8, 0x3E, 0])).to_le_bytes(),
            [0, 0xFF, 0, 0xFF, 0, 0xFF, 0xFF, 0]
        );
    }

    #[test]
    fn a_part_of_a_line_lies_in_one_of_another_width_as_each_dot_does() {
        let line = std::array::from_fn(|x| x as u16 + 1);
        for (width, other) in [(320, 256), (256, 320)] {
            for (from, to) in (0..=width).flat_map(|from| (from..=width.min(from + 11)).map(move |to| (from, to))) {
                // Each dot by itself, with its division.
                let mut each = [0; STRIDE];
                for (x, out) in each[..other].iter_mut().enumerate() {
                    let source = x * width / other;
                    if (from..to).contains(&source) {
                        *out = line[source];
                    }
                }
                let mut out = [0; STRIDE];
                if width > other {
                    fit::<5, 4>(&mut out, &line, from..to)
                } else {
                    fit::<4, 5>(&mut out, &line, from..to)
                }
                assert_eq!(out, each, "{width} dots in {other}, {from} to {to}");
            }
        }
    }

    #[test]
    fn dots_have_what_the_map_says_of_their_cell() {
        let row = [0x12, 0x34, 0x56, 0x70];
        let shown = |entry| dots(entry, row).to_le_bytes();
        assert_eq!(shown(0x07FF), [1, 2, 3, 4, 5, 6, 7, 0]);
        assert_eq!(shown(0x0800), [0, 7, 6, 5, 4, 3, 2, 1], "mirrored");
        assert_eq!(shown(0x2000), [0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x10], "palette 1");
        assert_eq!(shown(0xC000), [0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x60], "palette 2, with priority");
        assert_eq!([0, 0x1000].map(|entry| tile_row(entry | 3, 2, 0)), [0x68, 0x74], "upside down");
        assert_eq!([0, 0x1000].map(|entry| tile_row(entry | 3, 2, 1)), [0xC8, 0xF4], "of 16 lines");
    }

    /// Fetches columns one by one.
    fn fetch_one_by_one(vdp: &mut Vdp, columns: Range<u32>) {
        let cells = vdp.cells();
        for plane in 0..2 {
            let scroll = u32::from(vdp.renderer.scroll[plane]);
            let fine = (scroll & 15) as usize;
            let window = if plane == 0 { vdp.window() } else { 0..0 };
            for column in columns.clone() {
                let from = 16 * column as usize;
                let shows_window = window.contains(&column);
                let (at, row) = if shows_window {
                    (vdp.window_cells(column, cells.line), cells.line & (7 + 8 * cells.doubled))
                } else {
                    let (map, row) = cells.row(vdp.map_base(plane), vdp.vertical_scroll(plane, column));
                    (map + cells.column(scroll, column), row)
                };
                let hidden = vdp.renderer.hidden >> (if shows_window { 3 } else { plane }) & 1 != 0;
                let cells = [at, at + 2].map(|at| if hidden { 0 } else { vdp.tile(vdp.word(at), row, cells.doubled) });
                let dots = cells.map(u64::to_le_bytes).as_flattened().to_vec();
                let to = &mut vdp.renderer.planes[plane][from..];
                if shows_window {
                    to[..16].copy_from_slice(&dots);
                    continue;
                }
                if column > 0 && window.contains(&(column - 1)) {
                    to[..fine].copy_from_slice(&dots[16 - fine..]);
                }
                to[fine..fine + 16].copy_from_slice(&dots);
            }
        }
    }

    #[test]
    fn columns_fetched_at_once_are_as_one_by_one() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut vdp = Vdp::new(false);
        vdp.vram.fill_with(|| random(0x100) as u8);
        vdp.set_register(1, 0x44);
        let mut windows = 0;
        for round in 0..20_000 {
            let register = [2, 3, 4, 11, 12, 13, 16, 17, 18][random(9) as usize];
            let v = match register {
                11 => random(8),
                12 => [0x81, 0x00, 0x87, 0x06][random(4) as usize],
                _ => random(0x100),
            };
            vdp.set_register(register, v as u8);
            let entry = random(40) as usize;
            vdp.vsram[entry] = random(0x800) as u16;
            vdp.renderer.hidden = if random(4) == 0 { random(16) as u8 } else { 0 };
            (vdp.line, vdp.odd) = (random(224) as u16, random(2) != 0);
            vdp.fetch_scroll();
            let end = vdp.timing().width / 16 + 1;
            let from = [0, random(end)][random(2) as usize];
            let columns = from..[end, from + 1 + random(end - from)][random(2) as usize];
            let window = vdp.window();
            windows += u32::from(window.start < window.end && window.end < end && columns.contains(&window.end));
            let mut one_by_one = vdp.clone();
            fetch_one_by_one(&mut one_by_one, columns.clone());
            vdp.fetch_columns(columns.clone());
            assert!(vdp.renderer.planes == one_by_one.renderer.planes, "round {round}: {columns:?}, window {window:?}");
        }
        assert!(windows > 1000, "{windows} with a window on the left");
    }

    #[test]
    fn dots_compared_are_as_in_the_tables() {
        for (i, &planes) in PLANES.iter().enumerate() {
            let (a, b) = (i as u8 & 0x7F, (i >> 7) as u8);
            let sprites: [u8; 0x80] = std::array::from_fn(|s| s as u8);
            for (shaded, mix) in [mix_plain, mix_shaded].into_iter().enumerate() {
                let mut dots = [a; 0x80];
                mix(&mut dots, &[b; 0x80], &sprites);
                let table = &MIXED[shaded << 15 | usize::from(planes) << 7..][..0x80];
                assert_eq!(dots[..], *table, "{a:02X} {b:02X}, shadow and highlight: {shaded}");
            }
        }
    }

    /// A palette of such colours, whose two forms the lookups take.
    fn palette_of(colours: [u16; 0x40]) -> Palette {
        let mut palette = Palette { colours: [0; 0x40], low: [0; 0x40], ninth: [0xF; 0x10] };
        for (i, colour) in colours.into_iter().enumerate() {
            palette.set(i, colour);
        }
        palette
    }

    #[test]
    fn layers_shown_at_once_are_those_of_the_tables() {
        let palette = palette_of(std::array::from_fn(|i| (i * 0x137 % 0x200) as u16));
        // Each dot of the sprites that shows, or 0, with all of the planes' that it can meet.
        let sprites: Vec<u8> = (0..0x80).filter(|dot| dot & 0xF != 0 || *dot == 0).collect();
        let mut out = [0; STRIDE];
        for (i, &planes) in PLANES.iter().enumerate() {
            let (a, b) = (i as u8 & 0x7F, (i >> 7) as u8);
            let shown =
                sprites.iter().map(|&s| palette.colours[usize::from(MIXED[usize::from(planes) << 7 | usize::from(s)])]);
            // So many are in 32 and some left over.
            let n = sprites.len();
            show_plain(&mut out[..n], &[a; 0x80][..n], &[b; 0x80][..n], &sprites, &palette);
            assert!(shown.eq(out[..n].iter().copied()), "{a:02X} {b:02X}");
        }
        assert!(!sprites.len().is_multiple_of(32));
        // Dots that differ from one to the next, in lines of all lengths.
        let dots: [[u8; STRIDE]; 3] = [0x4D, 0x65, 0x3B].map(|step| std::array::from_fn(|i| (i * step) as u8 & 0x7F));
        for (from, to) in [(0, STRIDE), (0, 256), (3, 100), (40, 47), (9, 9)] {
            let [a, b, s] = dots;
            let s = s.map(|dot| if dot & 0xF == 0 { 0 } else { dot });
            let mut out = [0x7FF; STRIDE];
            show_plain(&mut out[from..to], &a[from..to], &b[from..to], &s[from..to], &palette);
            for (i, &colour) in out.iter().enumerate() {
                let planes = PLANES[usize::from(b[i]) << 7 | usize::from(a[i])];
                let shown = palette.colours[usize::from(MIXED[usize::from(planes) << 7 | usize::from(s[i])])];
                assert_eq!(colour, if (from..to).contains(&i) { shown } else { 0x7FF }, "{from} to {to}: {i}");
            }
        }
    }

    #[test]
    fn a_colour_that_changes_does_in_all_forms_of_the_palette() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut vdp = Vdp::new(false);
        vdp.set_register(1, 0x44);
        for round in 0..5000 {
            if random(20) == 0 {
                vdp.set_register(7, random(0x40) as u8);
                vdp.update_palette();
            }
            vdp.set_colour(random(0x40) as usize, random(0x200) as u16, 0);
            let background = vdp.cram[usize::from(vdp.regs[7])];
            let colours = std::array::from_fn(|i| if i & 15 == 0 { background } else { vdp.cram[i] });
            assert_eq!(*vdp.renderer.palette, palette_of(colours), "round {round}");
        }
    }

    #[test]
    fn colours_looked_up_at_once_are_those_of_the_palette() {
        let palette = palette_of(std::array::from_fn(|i| (i * 0x137 % 0x200) as u16));
        let dots: [u8; STRIDE] = std::array::from_fn(|i| (i * 0x4D) as u8);
        for (from, to) in [(0, STRIDE), (0, 256), (3, 100), (40, 47), (9, 9)] {
            let mut out = [0; STRIDE];
            colours(&mut out[from..to], &dots[from..to], &palette);
            for (i, &colour) in out.iter().enumerate() {
                let shown =
                    palette.colours[usize::from(dots[i] & 0x3F)] | [0, SHADOW, HIGHLIGHT, 0][usize::from(dots[i] >> 6)];
                assert_eq!(colour, if (from..to).contains(&i) { shown } else { 0 }, "{from} to {to}: {i}");
            }
        }
    }

    /// [`Vdp::draw_sprites`] dot by dot.
    fn draw_dot_by_dot(vdp: &mut Vdp) {
        let doubled = vdp.doubled();
        let line = (u32::from(vdp.v_counter(vdp.line)) + 128) << doubled | u32::from(vdp.odd) & doubled;
        let count = usize::from(std::mem::take(&mut vdp.renderer.fetched_count));
        let mut cells = vdp.renderer.cells[0];
        let mut masked = false;
        vdp.renderer.sprites.fill(0);
        if cells == 0 {
            return;
        }
        for Sprite { y, size, entry, x } in vdp.renderer.fetched.into_iter().take(count) {
            masked |= x == 0 && vdp.renderer.masks;
            vdp.renderer.masks = x != 0;
            let (wide, lines) = (8 * (u32::from(size >> 2 & 3) + 1), (8 * (u32::from(size & 3) + 1)) << doubled);
            let down = line.wrapping_sub(u32::from(y)) % (32 << doubled);
            let down = if entry & 0x1000 != 0 { (lines - 1).wrapping_sub(down) % (32 << doubled) } else { down };
            for across in 0..wide {
                if across % 8 == 0 {
                    if cells == 0 {
                        vdp.overflow = true;
                        return;
                    }
                    cells -= 1;
                }
                // The tiles go down first, and then to the right.
                let right = if entry & 0x800 != 0 { wide - 1 - across } else { across };
                let tile = u32::from(entry & 0x7FF) + (right / 8 * lines + down) / (8 << doubled);
                let at = (tile << (5 + doubled)) + 4 * (down % (8 << doubled)) + right % 8 / 2;
                let dot = vdp.vram[at as usize & 0xFFFF] >> (4 * (right & 1 ^ 1)) & 0xF;
                // Kept are whole cells, those that start in the eight dots on the left of the picture or in
                // the ones from there on.
                let cell = i32::from(x) - 120 + (across & !7) as i32;
                if masked || !(0..STRIDE as i32 + 16).contains(&cell) || dot == 0 {
                    continue;
                }
                let place = &mut vdp.renderer.sprites[cell as usize + across as usize % 8];
                if *place == 0 {
                    *place = dot | attributes(entry);
                } else {
                    vdp.collision = true;
                }
            }
        }
        if cells != 0 {
            vdp.renderer.masks = false;
        }
    }

    #[test]
    fn sprites_drawn_at_once_are_as_dot_by_dot() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut vdp = Vdp::new(false);
        // Half of the dots let through, and whole tiles.
        vdp.vram.fill_with(|| random(0x100) as u8 & [0, 0xF, 0xF0, 0xFF][random(4) as usize]);
        vdp.vram.as_chunks_mut::<32>().0.iter_mut().step_by(3).for_each(|tile| tile.fill(0));
        let (mut seen, mut collisions, mut overflows) = (0, 0, 0);
        for round in 0..20_000 {
            vdp.set_register(1, 0x44);
            vdp.set_register(12, [0x81, 0x00, 0x87, 0x06][random(4) as usize]);
            (vdp.line, vdp.odd) = (random(224) as u16, random(2) != 0);
            (vdp.collision, vdp.overflow) = (false, false);
            let few = random(2) == 0;
            let r = &mut vdp.renderer;
            r.fetched_count = random(if few { 3 } else { 21 }) as u8;
            r.cells[0] = [40, random(41)][random(2) as usize] as u8;
            r.masks = random(2) == 0;
            let mut last = 0;
            for sprite in &mut r.fetched {
                // At an edge of what is kept, near the last one or anywhere, and seldom one that hides those
                // after it.
                let near = (last + random(80)).saturating_sub(40).min(511);
                last = [96 + random(40), 420 + random(48), random(512), near][random(4) as usize];
                let x = if random(40) == 0 { 0 } else { last };
                *sprite = Sprite {
                    y: random(0x400) as u16,
                    size: random(16) as u8,
                    entry: random(0x1_0000) as u16,
                    x: x as u16,
                };
            }
            let mut dot_by_dot = vdp.clone();
            draw_dot_by_dot(&mut dot_by_dot);
            vdp.draw_sprites();
            let all = |vdp: &Vdp| {
                let r = &vdp.renderer;
                (r.sprites.clone(), r.fetched_count, r.cells, r.masks, vdp.collision, vdp.overflow)
            };
            assert!(all(&vdp) == all(&dot_by_dot), "round {round}: {:?}", vdp.renderer.fetched);
            seen += u32::from(vdp.renderer.sprites.iter().any(|&dot| dot != 0));
            collisions += u32::from(few && vdp.collision);
            overflows += u32::from(vdp.overflow);
        }
        assert!(seen > 10_000 && overflows > 1000, "{seen} lines with sprites, {overflows} with too many");
        assert!(collisions > 100, "{collisions} lines of few sprites where two meet");
    }

    #[test]
    fn sprites_checked_at_once_are_those_found_link_by_link() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut vdp = Vdp::new(false);
        vdp.set_register(1, 0x44);
        // The sprites found in so many goes.
        let checked = |vdp: &mut Vdp, times: u16| {
            let most = if vdp.h40() { 20 } else { 16 };
            vdp.start_line();
            vdp.overflow = false;
            for _ in 0..times {
                vdp.check_sprites(4 * u16::from(most) / times, most);
            }
            let r = &vdp.renderer;
            (r.visible[..usize::from(r.visible_count)].to_vec(), vdp.overflow)
        };
        let (mut most_seen, mut overflows) = (0, 0);
        for round in 0..20_000 {
            match random(20) {
                0 => vdp.set_register(12, [0x81, 0x00, 0x87, 0x06][random(4) as usize]),
                1..10 => {
                    // Close to each other in one table, and links that mostly go on.
                    let (sprite, table) = (random(80), vdp.sprite_table());
                    let y = 128 + random(if round % 4000 < 2000 { 60 } else { 512 });
                    let link = if random(30) == 0 { random(128) } else { sprite + 1 };
                    for (at, v) in [y >> 8, y, random(16), link].into_iter().enumerate() {
                        vdp.write_vram(table + 8 * sprite + at as u32, v as u8, 0);
                    }
                }
                _ => {}
            }
            vdp.line = random(224) as u16;
            let mut by_links = vdp.clone();
            let found = checked(&mut vdp, 1);
            assert_eq!(found, checked(&mut by_links, 2), "round {round}");
            (most_seen, overflows) = (most_seen.max(found.0.len()), overflows + u32::from(found.1));
        }
        assert!(most_seen == 20 && overflows > 100, "{most_seen} sprites on a line, {overflows} with more");
        // A state is loaded whose chip has no sprites in the picture.
        let mut loaded = Vdp::new(false);
        loaded.resume(vdp.renderer.clone());
        let [before, after] = [&mut vdp, &mut loaded].map(|vdp| {
            let on = |line: u16| {
                vdp.line = line;
                checked(vdp, 1).0.len()
            };
            (0..224).map(on).sum::<usize>()
        });
        assert!(before > 0 && after == 0, "{before} on all lines, then {after}");
    }

    #[test]
    fn a_line_that_gets_narrower_finds_no_more_sprites_than_it_shows() {
        let mut vdp = Vdp::new(false);
        vdp.set_register(1, 0x44);
        vdp.set_register(12, 0x81);
        // All on the lines from 0 to 7, linked in their order.
        let table = vdp.sprite_table();
        for sprite in 0..80 {
            for (at, v) in [0, 128, 0, sprite as u8 + 1].into_iter().enumerate() {
                vdp.write_vram(table + 8 * sprite + at as u32, v, 0);
            }
        }
        vdp.line = 3;
        vdp.start_line();
        let mut found = Vec::new();
        for time in (0..LINE).step_by(8) {
            // 32 cells from this time on, up to the end of the line.
            let mut vdp = vdp.clone();
            vdp.now = vdp.line_start + time;
            vdp.set_register(12, 0x00);
            let before = vdp.renderer.visible_count;
            vdp.sprites_to(vdp.line_start + LINE - 1);
            assert_eq!((vdp.renderer.visible_count, vdp.overflow), (before.max(16), true), "at {time}");
            found.push(before);
        }
        for before in [0, 16, 18, 20] {
            assert!(found.contains(&before), "{before}: {found:?}");
        }
    }

    #[test]
    fn priorities_order_the_layers() {
        let seen = |a: u8, b: u8, s: u8, shaded: usize| {
            let planes = PLANES[usize::from(b) << 7 | usize::from(a)];
            MIXED[shaded << 15 | usize::from(planes) << 7 | usize::from(s)]
        };
        assert_eq!(seen(0x01, 0x12, 0x23, 0), 0x23, "sprite, A, B");
        assert_eq!(seen(0x01, 0x12, 0x00, 0), 0x01);
        assert_eq!(seen(0x01, 0x52, 0x23, 0), 0x12, "B with priority");
        assert_eq!(seen(0x41, 0x52, 0x63, 0), 0x23);
        assert_eq!(seen(0x00, 0x00, 0x00, 0), 0);
        // Shadow and highlight.
        assert_eq!(seen(0x01, 0x12, 0x00, 1), 0x41, "both low: shadowed");
        assert_eq!(seen(0x01, 0x50, 0x00, 1), 0x01, "one high, even where it is transparent");
        assert_eq!(seen(0x01, 0x12, 0x3E, 1), 0x01, "highlighted in shadow");
        assert_eq!(seen(0x01, 0x40, 0x3E, 1), 0x81);
        assert_eq!(seen(0x01, 0x40, 0x3F, 1), 0x41);
        assert_eq!(seen(0x01, 0x12, 0x23, 1), 0x63);
        assert_eq!(seen(0x01, 0x12, 0x2E, 1), 0x2E);
    }
}
