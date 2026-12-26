//! Ricoh 2C02 PPU, emulated dot by dot and advanced lazily ("catch-up").
//!
//! The PPU only runs when someone needs its state: a CPU access to $2000–$3FFF, or a
//! scheduled event (vblank start/end). [`Ppu::run_until`] processes every dot whose whole
//! duration lies before the requested master time, so what the CPU sees is identical to
//! stepping the PPU in lockstep with the CPU; read from outside between those moments, its
//! state lags behind (see [`Nes::step`](crate::Nes::step)). A $2002 read does not even need
//! that while its flags cannot change ([`Ppu::status_forecast`]).
//!
//! Output is a 256×240 buffer of 9-bit pixels: 6-bit palette index plus the three colour
//! emphasis bits (`index | emphasis << 6`). Converting to RGB is left to the renderer.
//!
//! Boards that watch PPU address line A12 (the MMC3 scanline counter) are told about every
//! A12 change: tile fetches while rendering, and `v` otherwise (it drives the address bus
//! after $2006/$2007 accesses). Because the PPU runs lazily, it can also predict when such a
//! board's IRQ will fire ([`Ppu::a12_irq_time`]), so the console catches it up in time.
//!
//! The MMC5 sees every rendering read and substitutes nametable, attribute and pattern data;
//! the PPU makes those reads through its fetch functions (`LineFetch` in the batched
//! renderer), and predicts its line-counting IRQ as well ([`Ppu::scanline_irq_time`]). The
//! Namco 163 can show the PPU's own nametable RAM in the pattern tables, so the PPU reads its
//! pattern tables with that RAM at hand. The MMC2 and MMC4 switch CHR banks when the PPU
//! fetches certain tiles, so their pattern reads go through the board one by one.
//!
//! Reference: <https://www.nesdev.org/wiki/PPU_rendering>, <https://www.nesdev.org/wiki/PPU_scrolling>

mod compose;

use serde::{Deserialize, Serialize};

use self::compose::{LINE_TILE_BYTES, LineTiles, Shown, compose_line};
use crate::clock::TimingParams;
#[cfg(any(feature = "counters", debug_assertions))]
use crate::counters::PpuCounters;
use crate::mapper::{A12Forecast, ChrView, Mapper, Mmc2, Mmc5, Nametable, PagedView, ScanlineForecast};

/// Visible width in pixels.
pub const WIDTH: usize = 256;
/// Visible height in pixels.
pub const HEIGHT: usize = 240;
/// Dots per scanline.
pub const DOTS: u16 = 341;

const STATUS_OVERFLOW: u8 = 0x20;
const STATUS_SPRITE0: u8 = 0x40;
const STATUS_VBLANK: u8 = 0x80;

const CTRL_INC32: u8 = 0x04;
const CTRL_SPRITE_TABLE: u8 = 0x08;
const CTRL_BG_TABLE: u8 = 0x10;
const CTRL_SPRITE_16: u8 = 0x20;
const CTRL_NMI: u8 = 0x80;

const MASK_GRAYSCALE: u8 = 0x01;
const MASK_BG_LEFT: u8 = 0x02;
const MASK_SPRITE_LEFT: u8 = 0x04;
const MASK_BG: u8 = 0x08;
const MASK_SPRITES: u8 = 0x10;

/// Palette RAM at power-on. Real PPUs come up with arbitrary contents, which games see while
/// rendering is off: the screen then shows the colour at $3F00. Zeroes made that colour $00,
/// a light grey, for as long as a game runs before writing its palette (Lagrange Point tests
/// its PRG-RAM for over a second first). These values were read from a console by blargg's
/// power-up palette test, which makes $3F00 a dark green; the mirrored entries $10, $14, $18
/// and $1C equal $00, $04, $08 and $0C, as the shared RAM requires.
const POWER_UP_PALETTE: [u8; 32] = [
    0x09, 0x01, 0x00, 0x01, 0x00, 0x02, 0x02, 0x0D, 0x08, 0x10, 0x08, 0x24, 0x00, 0x00, 0x04, 0x2C, //
    0x09, 0x01, 0x34, 0x03, 0x00, 0x04, 0x00, 0x14, 0x08, 0x3A, 0x00, 0x02, 0x00, 0x20, 0x2C, 0x08,
];

/// What a fetch of a rendered scanline puts on the PPU address bus, as far as address line
/// A12 is concerned.
#[derive(Debug, Clone, Copy)]
enum BusFetch {
    /// No new address at this dot.
    Idle,
    /// Nametable or attribute fetch ($2xxx: A12 low), including the garbage fetches of the
    /// sprite phase.
    Name,
    /// Background pattern fetch (A12 = background table).
    Background,
    /// Pattern fetch for sprite slot n (A12 = that sprite's table).
    Sprite(u8),
}

impl BusFetch {
    /// The fetch that starts at `dot` (the address phase of each two-dot memory access).
    const fn at(dot: u16) -> Self {
        match dot {
            1..=256 | 321..=336 => match (dot - 1) & 7 {
                0 | 2 => BusFetch::Name,
                4 | 6 => BusFetch::Background,
                _ => BusFetch::Idle,
            },
            257..=320 => match (dot - 257) & 7 {
                0 | 2 => BusFetch::Name,
                4 | 6 => BusFetch::Sprite(((dot - 257) / 8) as u8),
                _ => BusFetch::Idle,
            },
            337 | 339 => BusFetch::Name,
            _ => BusFetch::Idle,
        }
    }

    const fn same_source(self, other: Self) -> bool {
        match (self, other) {
            (BusFetch::Name, BusFetch::Name) | (BusFetch::Background, BusFetch::Background) => true,
            (BusFetch::Sprite(a), BusFetch::Sprite(b)) => a == b,
            _ => false,
        }
    }

    /// A12 level of this fetch: `bg` is the background table, bit n of `sprites` the table of
    /// sprite slot n.
    #[inline(always)]
    fn a12(self, bg: bool, sprites: u8) -> Option<bool> {
        match self {
            BusFetch::Idle => None,
            BusFetch::Name => Some(false),
            BusFetch::Background => Some(bg),
            BusFetch::Sprite(slot) => Some(sprites >> slot & 1 != 0),
        }
    }

    /// The bit of [`a12_levels`] that holds the A12 level of this fetch, as [`BusFetch::a12`]
    /// gives it: bit 9, always clear, for a nametable fetch (and an idle dot, which drives
    /// nothing).
    #[inline(always)]
    const fn a12_bit(self) -> u32 {
        match self {
            BusFetch::Idle | BusFetch::Name => 9,
            BusFetch::Background => 8,
            BusFetch::Sprite(slot) => slot as u32,
        }
    }
}

/// The A12 level of each source of pattern fetches, at the bits [`BusFetch::a12_bit`] reads:
/// that of sprite slot n at bit n, of the background at bit 8.
#[inline(always)]
fn a12_levels(bg: bool, sprites: u8) -> u16 {
    u16::from(sprites) | u16::from(bg) << 8
}

/// [`BusFetch`] of every dot of a rendered scanline.
const BUS_FETCH: [BusFetch; DOTS as usize] = {
    let mut table = [BusFetch::Idle; DOTS as usize];
    let mut dot = 0;
    while dot < DOTS {
        table[dot as usize] = BusFetch::at(dot);
        dot += 1;
    }
    table
};

/// The fetches of a rendered scanline whose source differs from the previous fetch: the only
/// ones that can change A12 when rendering stays on for the whole line. Dot 339 repeats the
/// nametable fetch of dot 337 and is not listed, so the list also fits the pre-render line
/// that skips it.
const BUS_CHANGES: [(u16, BusFetch); 85] = {
    let mut list = [(0u16, BusFetch::Idle); 85];
    let mut n = 0;
    let mut last = BusFetch::Idle;
    let mut dot = 0;
    while dot < DOTS {
        let f = BusFetch::at(dot);
        if !matches!(f, BusFetch::Idle) && !f.same_source(last) {
            list[n] = (dot, f);
            n += 1;
            last = f;
        }
        dot += 1;
    }
    assert!(n == list.len());
    list
};

/// Entry `d` is the number of [`BUS_CHANGES`] before dot `d` (up to `DOTS`), so that those
/// from dot `a` up to dot `b` are `BUS_CHANGES[CHANGES_BEFORE[a]..CHANGES_BEFORE[b]]`. A
/// catch-up that ends inside a line replays only the changes of its span, not the whole list.
const CHANGES_BEFORE: [u8; DOTS as usize + 1] = {
    let mut table = [0u8; DOTS as usize + 1];
    let mut n = 0;
    let mut dot = 0;
    while dot <= DOTS {
        while n < BUS_CHANGES.len() && BUS_CHANGES[n].0 < dot {
            // The list is in dot order, as the slices need.
            assert!(n == 0 || BUS_CHANGES[n - 1].0 < BUS_CHANGES[n].0);
            n += 1;
        }
        table[dot as usize] = n as u8;
        dot += 1;
    }
    table
};

/// Byte j of `BIT_SPREAD[b]` is bit 7 - j of `b`: shifter bytes hold the leftmost pixel in
/// bit 7, the batched renderer wants pixel j in byte j.
const BIT_SPREAD: [u64; 256] = {
    let mut table = [0u64; 256];
    let mut b = 0;
    while b < 256 {
        let mut j = 0;
        while j < 8 {
            table[b] |= ((b as u64 >> (7 - j)) & 1) << (8 * j);
            j += 1;
        }
        b += 1;
    }
    table
};

/// Eight background pixels in the bytes of the result, leftmost first, from the pattern
/// (`lo`, `hi`) and attribute (`alo`, `ahi`) bytes of the shifters: attribute in bits 2-3,
/// pattern in bits 0-1. Pixels with pattern 0 are transparent whatever their attribute
/// (see [`opaque_pixels`]).
#[inline(always)]
fn bg_pixels(lo: u8, hi: u8, alo: u8, ahi: u8) -> u64 {
    let pattern = BIT_SPREAD[usize::from(lo)] | BIT_SPREAD[usize::from(hi)] << 1;
    let attribute = BIT_SPREAD[usize::from(alo)] << 2 | BIT_SPREAD[usize::from(ahi)] << 3;
    pattern | attribute
}

/// [`bg_pixels`] of a tile as the shift registers load it: pattern bytes `lo` and `hi`, and
/// the attribute bits `at` (0-3) for all eight pixels.
#[inline(always)]
fn tile_pixels(lo: u8, hi: u8, at: u8) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    let pattern = BIT_SPREAD[usize::from(lo)] | BIT_SPREAD[usize::from(hi)] << 1;
    pattern | (u64::from(at & 3) * ONES) << 2
}

/// Priority between background pixel `bg` (as in [`opaque_pixels`]) and the sprite row `tag`
/// (0: no sprite pixel): the palette index (0-31) of the final pixel.
#[inline(always)]
fn sprite_priority(bg: u8, tag: u8) -> u8 {
    let sp = tag & 0x1F;
    match (bg & 3 != 0, sp & 3 != 0) {
        (false, false) => 0,
        (false, true) => sp,
        (true, false) => bg,
        (true, true) if tag & 0x20 != 0 => bg,
        (true, true) => sp,
    }
}

/// [`bg_pixels`] with transparent pixels cleared: the palette index (0-15, 0 transparent)
/// that sprite priority and sprite 0 hits look at.
#[inline(always)]
fn opaque_pixels(pixels: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    // 0xFF in the bytes whose pattern bits are not both 0.
    let opaque = ((pixels | pixels >> 1) & ONES) * 0xFF;
    pixels & opaque
}

/// Colours of two adjacent background pixels at once: entry `n0 | n1 << 4` holds the colour of
/// pixel value `n0` (as in [`bg_pixels`]) in its low half and that of `n1` in its high half,
/// transparent values giving the backdrop colour. It depends only on the line's 16
/// background colours, so it is kept until they change, which is rare between lines.
#[derive(Debug, Clone)]
struct BgPairs {
    colors: [u16; 16],
    pairs: [u32; 256],
}

impl BgPairs {
    fn new(colors: [u16; 16]) -> Self {
        let color = |n: usize| u32::from(if n & 3 == 0 { colors[0] } else { colors[n] });
        Self { colors, pairs: std::array::from_fn(|i| color(i & 15) | color(i >> 4) << 16) }
    }
}

/// The A12 levels of a fully rendered scanline, for boards to apply in one step rather than
/// one change at a time (see [`A12Line::effect`]).
///
/// The fetches of such a line come in 42 units of 8 dots, unit i starting at dot 1 + 8i: a
/// nametable or attribute fetch (A12 low) at dot 1 + 8i, then a pattern fetch at 5 + 8i
/// (units 0-31 and 40-41 background, 32-39 sprite slots 0-7), and a last nametable fetch at
/// dot 337. So A12 can only rise at dot 5 + 8i, in units whose pattern fetch is high, and
/// falls 4 dots later; bit i holds that level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct A12Line(u64);

/// What a fully rendered scanline does to an A12 filter. A12 is low when the line ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct A12Effect {
    /// Rises that pass the filter.
    pub counted: u32,
    /// The units whose rise passes the filter (bit i: the rise at dot 5 + 8i).
    pub counted_units: u64,
    /// Dot of the last fall in the line, if any.
    pub fall: Option<u16>,
    /// Falls in the line, which no filter holds back.
    pub falls: u32,
}

impl A12Effect {
    /// Dot of counted rise `n` of the line (from 0, below [`A12Effect::counted`]).
    #[inline]
    pub fn counted_rise(&self, n: u32) -> u16 {
        let units = (0..n).fold(self.counted_units, |units, _| units & (units - 1));
        5 + 8 * units.trailing_zeros() as u16
    }
}

impl A12Line {
    /// The line with background table `bg` and sprite slot n's table in bit n of `sprites`.
    #[inline]
    fn new(bg: bool, sprites: u8) -> Self {
        const BACKGROUND: u64 = 0xFFFF_FFFF | 0b11 << 40;
        Self(if bg { BACKGROUND } else { 0 } | u64::from(sprites) << 32)
    }

    /// The A12 changes of the line through a filter that counts rises after at least
    /// `min_low` low dots. The line starts with A12 at `high`, `since_fall` dots after its
    /// last fall (only compared against `min_low`, so it can be capped there).
    #[inline]
    pub fn effect(self, high: bool, since_fall: u64, min_low: u64) -> A12Effect {
        let units = self.0;
        // A12 falls at dot 1 if it was high, and 4 dots after each rise.
        let falls = u32::from(high) + units.count_ones();
        if units == 0 {
            // Only the nametable fetch at dot 1 can change A12.
            return A12Effect { counted: 0, counted_units: 0, fall: high.then_some(1), falls };
        }
        let first = u64::from(units.trailing_zeros());
        let last = 63 - units.leading_zeros() as u16;
        // A12 was low before the first rise since dot 1, or since before the line.
        let low = if high { 8 * first + 4 } else { since_fall + 8 * first + 5 };
        // A later rise comes 8g - 4 dots after the fall that ended the previous high unit,
        // g units back, so it counts if none of the `min_gap - 1` units before it is high.
        let min_gap = (min_low + 4).div_ceil(8).min(64);
        let near = (1..min_gap).fold(0, |m, shift| m | units << shift);
        let later = units & (units - 1) & !near;
        let first_unit = if low >= min_low { units & units.wrapping_neg() } else { 0 };
        let counted_units = first_unit | later;
        A12Effect { counted: counted_units.count_ones(), counted_units, fall: Some(9 + 8 * last), falls }
    }
}

/// Inputs of an A12 forecast on the PPU side (see [`Ppu::a12_forecast_inputs`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct A12Inputs {
    ctrl: u8,
    pub(crate) rendering: bool,
    oam_gen: u32,
}

/// What a $2002 read can change in the PPU (see [`Ppu::status_read_state`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusReadState {
    master: u64,
    status: u8,
    w: bool,
    suppress_vblank: bool,
    nmi_output: bool,
    io_latch: u8,
    latch_stamp: [u64; 8],
}

/// A 256×240 frame of 9-bit pixels.
#[derive(Clone, PartialEq, Eq)]
pub struct FrameBuffer(pub Box<[u16]>);

impl Default for FrameBuffer {
    fn default() -> Self {
        Self(vec![0; WIDTH * HEIGHT].into_boxed_slice())
    }
}

impl std::fmt::Debug for FrameBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FrameBuffer({}x{})", WIDTH, HEIGHT)
    }
}

/// The memory reads of a rendered scanline, which the batched renderer makes in the order of
/// dot-by-dot rendering. `tile` numbers the background tiles as they are fetched: 0-1 at
/// dots 321-336 of the line before, 2-33 at dots 1-256. A board that watches the reads hears
/// about the line as a whole instead (see [`Ppu::render_exrom_line`] and
/// [`Ppu::render_exrom_span`]).
trait LineFetch {
    /// Background nametable fetch.
    fn nt(&mut self, vram: &[u8], addr: u16, tile: u8) -> u8;
    /// Background attribute fetch.
    fn at(&mut self, vram: &[u8], addr: u16) -> u8;
    /// Background pattern fetch (`vram`: the PPU's nametable RAM, which some boards show in
    /// the pattern tables).
    fn bg(&mut self, vram: &[u8], addr: u16) -> u8;
    /// Sprite pattern fetch.
    fn sprite(&mut self, vram: &[u8], addr: u16) -> u8;
    /// Sprite pattern fetch for an empty slot, whose byte goes unused: only a board that
    /// watches the reads needs it made. Leaving it out on the others saved some 5% of most
    /// games' emulation time.
    #[inline(always)]
    fn empty_sprite(&mut self, vram: &[u8], addr: u16) {
        self.sprite(vram, addr);
    }
    /// The dummy nametable fetches at the end of the line.
    fn dummy_nt(&mut self, vram: &[u8], addr: u16) -> u8;

    /// The background fetches of dots 1-256 of a visible line, which `v` and `pipe` go
    /// through as in [`Ppu::tile_group`], with the pixels of the tile in the latches at the
    /// start of each group (see [`tile_pixels`]) put into `tiles`. They are the tiles that the
    /// line shows after the one in the shift registers.
    #[inline(always)]
    fn visible_tiles(&mut self, vram: &[u8], ctrl: u8, pipe: &mut BgPipeline, v: &mut u16, tiles: &mut [u8; WIDTH]) {
        for (g, out) in tiles.chunks_exact_mut(8).enumerate() {
            out.copy_from_slice(&tile_pixels(pipe.pat_lo_latch, pipe.pat_hi_latch, pipe.at_latch).to_le_bytes());
            pipe.nt_latch = self.nt(vram, nt_addr(*v), tile_at(g as u16 * 8 + 1));
            pipe.group_fetches(self, vram, ctrl, v);
        }
    }
}

/// Reads that the board does not substitute: the CPU does not run during [`Ppu::run_line`],
/// so CHR banks and nametables stay put, and resolving them once per line spares a mapper
/// dispatch per fetch.
struct PlainFetch<'a> {
    background: ChrView<'a>,
    /// The same as `background` except on the MMC5 with 8x16 sprites.
    sprites: ChrView<'a>,
    /// Offset into `vram` of each of the four nametables.
    nametables: [usize; 4],
}

impl PlainFetch<'_> {
    /// Nametable or attribute byte at `addr` ($2000-$2FFF).
    #[inline(always)]
    fn nametable(&self, vram: &[u8], addr: u16) -> u8 {
        vram[self.nametables[usize::from(addr >> 10) & 3] + usize::from(addr & 0x03FF)]
    }
}

impl LineFetch for PlainFetch<'_> {
    #[inline(always)]
    fn nt(&mut self, vram: &[u8], addr: u16, _tile: u8) -> u8 {
        self.nametable(vram, addr)
    }

    #[inline(always)]
    fn at(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.nametable(vram, addr)
    }

    #[inline(always)]
    fn bg(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.background.read(addr)
    }

    #[inline(always)]
    fn sprite(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.sprites.read(addr)
    }

    #[inline(always)]
    fn empty_sprite(&mut self, _vram: &[u8], _addr: u16) {}

    #[inline(always)]
    fn dummy_nt(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.nametable(vram, addr)
    }

    /// The fetches read memory and do nothing else, so they are made along the row of
    /// nametable bytes at `v`, in one run for each nametable that the line crosses (`v` comes
    /// back to the same coarse X after 32 increments, in the other one). The row, its
    /// attribute bytes and the pattern table are found once per run or line instead of from
    /// `v` for each fetch, which took most of the work of the line.
    #[inline(always)]
    fn visible_tiles(&mut self, vram: &[u8], ctrl: u8, pipe: &mut BgPipeline, v: &mut u16, tiles: &mut [u8; WIDTH]) {
        let v0 = *v;
        let coarse_y = usize::from(v0 >> 5) & 31;
        let fine_y = usize::from(v0 >> 12) & 7;
        // The four 1 KiB windows of the background pattern table, whose bounds are then known.
        let table = if ctrl & CTRL_BG_TABLE != 0 { 4 } else { 0 };
        let chr = &self.background;
        let windows: [&[u8; 0x400]; 4] =
            std::array::from_fn(|i| chr.data[chr.windows[table + i]..][..0x400].try_into().expect("1 KiB window"));
        let mut latch = (pipe.pat_lo_latch, pipe.pat_hi_latch, pipe.at_latch, pipe.nt_latch);
        let mut outs = tiles.chunks_exact_mut(8);
        let (mut x0, mut nametable, mut left) = (usize::from(v0) & 31, usize::from(v0 >> 10) & 3, 32);
        while left > 0 {
            let base = self.nametables[nametable];
            let page: &[u8; 0x400] = vram[base..base + 0x400].try_into().expect("1 KiB nametable");
            let names = &page[coarse_y * 32..coarse_y * 32 + 32];
            // The attribute fields of the row, tile x's at bit x & !1: byte k covers tiles
            // 4k-4k+3, with coarse Y bit 1 selecting its upper or lower half, in which the
            // field of tiles 4k+2 and 4k+3 comes second. So the halves of the 8 bytes, packed
            // into 32 bits, give each pair of tiles 2 bits.
            let bytes = u64::from_le_bytes(page[0x3C0 + (coarse_y >> 2) * 8..][..8].try_into().expect("8 bytes"));
            let halves = (bytes >> ((v0 >> 4) & 4)) & 0x0F0F_0F0F_0F0F_0F0F;
            let halves = (halves | halves >> 4) & 0x00FF_00FF_00FF_00FF;
            let halves = (halves | halves >> 8) & 0x0000_FFFF_0000_FFFF;
            let fields = (halves | halves >> 16) as u32;
            let n = (32 - x0).min(left);
            for ((x, &name), out) in (x0..).zip(&names[x0..x0 + n]).zip(&mut outs) {
                out.copy_from_slice(&tile_pixels(latch.0, latch.1, latch.2).to_le_bytes());
                let at = (fields >> (x & 30)) as u8 & 3;
                let row = usize::from(name & 0x3F) * 16 + fine_y;
                let window = windows[usize::from(name >> 6)];
                latch = (window[row], window[row + 8], at, name);
            }
            (x0, nametable, left) = (0, nametable ^ 1, left - n);
        }
        (pipe.pat_lo_latch, pipe.pat_hi_latch, pipe.at_latch, pipe.nt_latch) = latch;
        *v = v0 ^ 0x0400;
    }
}

/// Reads through the MMC5, which substitutes them.
struct ExromFetch<'a> {
    board: &'a mut Mmc5,
    /// Address of the last read, where a batched part of a line leaves the board's bus
    /// watching (see [`Mmc5::watch_span_end`]).
    last: u16,
}

impl LineFetch for ExromFetch<'_> {
    #[inline(always)]
    fn nt(&mut self, vram: &[u8], addr: u16, tile: u8) -> u8 {
        self.last = addr;
        self.board.read_nt(addr, tile, vram)
    }

    #[inline(always)]
    fn at(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.last = addr;
        self.board.read_at(addr, vram)
    }

    #[inline(always)]
    fn bg(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.last = addr;
        self.board.read_bg(addr)
    }

    #[inline(always)]
    fn sprite(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.last = addr;
        self.board.read_sprite(addr)
    }

    #[inline(always)]
    fn dummy_nt(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.last = addr;
        self.board.read_dummy_nt(addr, vram)
    }
}

/// Reads on an MMC5 line whose only substitution is extended attributes
/// ([`Mmc5::ext_attr_line`]): each nametable fetch picks up the tile's ExRAM byte, which the
/// attribute and pattern fetches after it use, as the board does through
/// [`Mmc5::read_nt`] and friends. Asking the board, which checks the split and the ExRAM
/// mode at each read and keeps the tile's source in memory, took a quarter of Just Breed's
/// emulation time; here the byte stays in a register.
struct ExtAttrFetch<'a> {
    exram: &'a [u8],
    chr: &'a [u8],
    upper: usize,
    sprites: ChrView<'a>,
    /// Offset into `vram` of each of the four nametables.
    nametables: [usize; 4],
    /// ExRAM byte of the tile being fetched.
    byte: u8,
}

impl ExtAttrFetch<'_> {
    #[inline(always)]
    fn nametable(&self, vram: &[u8], addr: u16) -> u8 {
        vram[self.nametables[usize::from(addr >> 10) & 3] + usize::from(addr & 0x03FF)]
    }
}

impl LineFetch for ExtAttrFetch<'_> {
    #[inline(always)]
    fn nt(&mut self, vram: &[u8], addr: u16, _tile: u8) -> u8 {
        self.byte = self.exram[usize::from(addr & 0x03FF)];
        self.nametable(vram, addr)
    }

    /// The palette, in all four fields of the byte.
    #[inline(always)]
    fn at(&mut self, _vram: &[u8], _addr: u16) -> u8 {
        (self.byte >> 6) * 0x55
    }

    /// From the 4 KiB bank of the byte, whichever pattern table the PPU selects.
    #[inline(always)]
    fn bg(&mut self, _vram: &[u8], addr: u16) -> u8 {
        let bank = self.upper | usize::from(self.byte & 0x3F);
        self.chr[(bank << 12 | usize::from(addr & 0x0FFF)) & (self.chr.len() - 1)]
    }

    #[inline(always)]
    fn sprite(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.sprites.read(addr)
    }

    #[inline(always)]
    fn empty_sprite(&mut self, _vram: &[u8], _addr: u16) {}

    #[inline(always)]
    fn dummy_nt(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.nametable(vram, addr)
    }
}

/// Reads on a board that maps each 1 KiB page to CHR or CIRAM on its own, while its pages are
/// not where other boards keep them ([`Mapper::paged_view`]).
struct PagedFetch<'a>(PagedView<'a>);

impl LineFetch for PagedFetch<'_> {
    #[inline(always)]
    fn nt(&mut self, vram: &[u8], addr: u16, _tile: u8) -> u8 {
        self.0.read(vram, addr)
    }

    #[inline(always)]
    fn at(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.0.read(vram, addr)
    }

    #[inline(always)]
    fn bg(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.0.read(vram, addr)
    }

    #[inline(always)]
    fn sprite(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.0.read(vram, addr)
    }

    #[inline(always)]
    fn empty_sprite(&mut self, _vram: &[u8], _addr: u16) {}

    #[inline(always)]
    fn dummy_nt(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.0.read(vram, addr)
    }
}

/// Reads on the MMC2 and MMC4, whose pattern reads switch CHR banks ([`Mmc2::ppu_read`]): they
/// go through the board one by one, in the order of dot-by-dot rendering, so that each sees
/// the latches as the reads before it left them. Nametables stay put during the line.
struct LatchFetch<'a> {
    board: &'a mut Mmc2,
    /// Offset into `vram` of each of the four nametables.
    nametables: [usize; 4],
}

impl LatchFetch<'_> {
    #[inline(always)]
    fn nametable(&self, vram: &[u8], addr: u16) -> u8 {
        vram[self.nametables[usize::from(addr >> 10) & 3] + usize::from(addr & 0x03FF)]
    }
}

impl LineFetch for LatchFetch<'_> {
    #[inline(always)]
    fn nt(&mut self, vram: &[u8], addr: u16, _tile: u8) -> u8 {
        self.nametable(vram, addr)
    }

    #[inline(always)]
    fn at(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.nametable(vram, addr)
    }

    #[inline(always)]
    fn bg(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.board.ppu_read(addr)
    }

    #[inline(always)]
    fn sprite(&mut self, _vram: &[u8], addr: u16) -> u8 {
        self.board.ppu_read(addr)
    }

    #[inline(always)]
    fn dummy_nt(&mut self, vram: &[u8], addr: u16) -> u8 {
        self.nametable(vram, addr)
    }
}

/// A batched scanline: its reads and what it needs that cannot change while it is rendered.
/// The CPU does not run during [`Ppu::run_line`], so palette and mask stay put, and the
/// colours are resolved once per line instead of per pixel.
struct Line<'a, F> {
    fetch: F,
    /// Final pixel (grayscale and emphasis applied) of each palette index that a pixel can
    /// have (see [`Ppu::line_colors`]).
    colors: [u16; 32],
    /// The background part of `colors` by pixel pairs.
    pairs: &'a [u32; 256],
}

/// Nametable byte address of the tile at `v`.
#[inline(always)]
const fn nt_addr(v: u16) -> u16 {
    0x2000 | (v & 0x0FFF)
}

/// Attribute byte address of the tile at `v`.
#[inline(always)]
const fn at_addr(v: u16) -> u16 {
    0x23C0 | (v & 0x0C00) | ((v >> 4) & 0x38) | ((v >> 2) & 0x07)
}

/// The background tile fetched by the 8-dot group starting at `dot` (see [`LineFetch`]).
#[inline(always)]
const fn tile_at(dot: u16) -> u8 {
    if dot > 256 { ((dot - 321) / 8) as u8 } else { ((dot - 1) / 8 + 2) as u8 }
}

/// The sprites sprite evaluation selects for each visible line: the first eight in range, in
/// OAM order, and whether it sets the overflow flag. Derived from OAM and the sprite height,
/// so it is only rebuilt after one of them changes instead of scanning all 64 sprites for
/// every line (see [`Ppu::evaluate_sprites`], and [`Ppu::a12_irq_time`], which replays a
/// frame's lines for every forecast).
#[derive(Debug, Clone)]
struct SpriteLines {
    /// The lists match the current OAM.
    valid: bool,
    /// Built for 8x16 sprites.
    tall: bool,
    count: [u8; HEIGHT],
    index: [[u8; 8]; HEIGHT],
    /// Bit n of word n / 64: evaluating line n sets the overflow flag.
    overflow: [u64; 4],
    /// `a12` matches the lists. Only A12 forecasts need it, so it is worked out for them
    /// ([`Ppu::update_sprite_a12`]) rather than with the lists.
    a12_valid: bool,
    /// With 8x16 sprites, the A12 level of each slot's pattern fetches (bit n = slot n): bit 0
    /// of the sprite's tile number, or 1 for an empty slot, which fetches tile $FF.
    a12: [u8; HEIGHT],
}

impl SpriteLines {
    fn overflows(&self, line: u16) -> bool {
        self.overflow[usize::from(line / 64)] & (1 << (line % 64)) != 0
    }

    /// The first line, from `line` on, whose evaluation sets the overflow flag.
    fn next_overflow(&self, line: u16) -> Option<u16> {
        let mut word = usize::from(line / 64);
        let mut bits = self.overflow[word] & (!0u64 << (line % 64));
        loop {
            if bits != 0 {
                return Some(word as u16 * 64 + bits.trailing_zeros() as u16);
            }
            word += 1;
            bits = *self.overflow.get(word)?;
        }
    }
}

impl Default for SpriteLines {
    fn default() -> Self {
        Self {
            valid: false,
            tall: false,
            count: [0; HEIGHT],
            index: [[0; 8]; HEIGHT],
            overflow: [0; 4],
            a12_valid: false,
            a12: [0xFF; HEIGHT],
        }
    }
}

/// Background fetch latches and shift registers.
///
/// The batched renderer works on a copy in a local for a whole line. Kept in `self`, they
/// would be stored back after every tile, because the compiler cannot rule out that the
/// frame buffer stores change them, and the next tile would read the latches as one word
/// right after they were stored byte by byte, which store forwarding cannot serve.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct BgPipeline {
    nt_latch: u8,
    at_latch: u8,
    pat_lo_latch: u8,
    pat_hi_latch: u8,
    bg_lo: u16,
    bg_hi: u16,
    at_lo: u16,
    at_hi: u16,
}

impl BgPipeline {
    #[inline(always)]
    fn shift(&mut self) {
        self.bg_lo <<= 1;
        self.bg_hi <<= 1;
        self.at_lo <<= 1;
        self.at_hi <<= 1;
    }

    /// Move the latched tile into the low bytes of the shift registers.
    #[inline(always)]
    fn load_shifters(&mut self) {
        self.bg_lo = (self.bg_lo & 0xFF00) | u16::from(self.pat_lo_latch);
        self.bg_hi = (self.bg_hi & 0xFF00) | u16::from(self.pat_hi_latch);
        self.at_lo = (self.at_lo & 0xFF00) | if self.at_latch & 1 != 0 { 0xFF } else { 0 };
        self.at_hi = (self.at_hi & 0xFF00) | if self.at_latch & 2 != 0 { 0xFF } else { 0 };
    }

    /// Pattern address of the latched tile's row selected by fine Y in `v`.
    #[inline(always)]
    fn pattern_addr(&self, ctrl: u8, v: u16) -> u16 {
        let table = if ctrl & CTRL_BG_TABLE != 0 { 0x1000 } else { 0 };
        table + u16::from(self.nt_latch) * 16 + ((v >> 12) & 7)
    }

    /// The other seven dots of an 8-dot fetch group after its nametable fetch: the attribute
    /// and pattern fetches into the latches, and the coarse X increment of `v`.
    #[inline(always)]
    fn group_fetches<F: LineFetch + ?Sized>(&mut self, fetch: &mut F, vram: &[u8], ctrl: u8, v: &mut u16) {
        let v0 = *v;
        let at_shift = ((v0 >> 4) & 4) | (v0 & 2);
        self.at_latch = (fetch.at(vram, at_addr(v0)) >> at_shift) & 3;
        let addr = self.pattern_addr(ctrl, v0);
        self.pat_lo_latch = fetch.bg(vram, addr);
        self.pat_hi_latch = fetch.bg(vram, addr + 8);
        *v = coarse_x_incremented(v0);
    }
}

/// `v` after a coarse X increment (wrapping into the horizontally adjacent nametable).
#[inline(always)]
fn coarse_x_incremented(v: u16) -> u16 {
    if v & 0x001F == 31 { (v & !0x001F) ^ 0x0400 } else { v + 1 }
}

/// One sprite loaded for the scanline being drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SpriteSlot {
    x: u8,
    attr: u8,
    lo: u8,
    hi: u8,
    /// Tile row fetched for this sprite (already flipped vertically, 0–15).
    row: u8,
    tile: u8,
}

/// PPU state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ppu {
    // ---- timing
    /// Scanline of the next dot to process (0–239 visible, 240 post-render,
    /// 241.. vblank, last line = pre-render).
    pub scanline: u16,
    /// Next dot to process (0–340).
    pub dot: u16,
    pub odd_frame: bool,
    /// Completed frames.
    pub frame: u64,
    /// Master time at which the next dot starts.
    pub master: u64,
    ppu_divider: u64,
    scanlines: u16,
    vblank_line: u16,
    prerender_line: u16,
    skip_odd_dot: bool,

    // ---- registers
    pub ctrl: u8,
    pub mask: u8,
    pub status: u8,
    pub oam_addr: u8,
    /// Current VRAM address (15 bits).
    pub v: u16,
    /// Temporary VRAM address (15 bits).
    pub t: u16,
    /// Fine X scroll.
    pub fine_x: u8,
    /// First/second write toggle.
    pub w: bool,
    read_buffer: u8,
    /// PPU I/O data bus latch (open bus for reads of write-only registers).
    io_latch: u8,
    /// Frame at which each latch bit was last driven (bits decay to 0 when left floating).
    latch_stamp: [u64; 8],
    /// A $2002 read one dot before vblank suppresses the flag for this frame.
    suppress_vblank: bool,
    /// NMI output level (vblank flag AND NMI enable).
    pub nmi_output: bool,
    /// Set when a frame completes (vblank start); cleared by the consumer.
    pub frame_ready: bool,

    // ---- memory
    /// Nametable RAM (2 KiB CIRAM + 2 KiB for four-screen boards).
    vram: Box<[u8]>,
    palette: [u8; 32],
    /// Only written through [`Ppu::write_oam`] and [`Ppu::poke_oam`], which keep the derived
    /// `sprite_lines` and `oam_gen` up to date.
    oam: Box<[u8]>,

    // ---- background pipeline
    bg: BgPipeline,

    // ---- sprites
    line_sprites: [SpriteSlot; 8],
    line_sprite_count: u8,
    line_has_sprite0: bool,
    /// The current line's sprites rendered into a pixel row: 0 = transparent, otherwise
    /// bits 0-4 palette index, bit 5 behind background, bit 6 sprite 0.
    #[serde(skip, default = "empty_sprite_row")]
    sprite_row: Box<[u8; 256]>,
    next_sprites: [SpriteSlot; 8],
    next_sprite_count: u8,
    next_has_sprite0: bool,

    /// Process scanlines with the batched renderer (whole lines, or the parts of a line before
    /// and after a mid-line catch-up), and runs of idle dots at once, when possible (results
    /// are identical to dot-by-dot stepping; disabled only to test that equivalence).
    #[serde(skip, default = "default_true")]
    pub fast_path: bool,
    /// Bumped on every OAM write (cache key for A12 forecasts with 8x16 sprites).
    #[serde(skip)]
    oam_gen: u32,
    /// Per-line sprite lists derived from OAM.
    #[serde(skip)]
    sprite_lines: Box<SpriteLines>,
    /// Pixel pair colours of the last batched line (`None` until one is drawn).
    #[serde(skip)]
    bg_pairs: Option<Box<BgPairs>>,
    /// The last [`Ppu::status_forecast`] of [`Ppu::run_for_status_read`], until it is
    /// reached or [`Ppu::forget_status_forecast`] drops it.
    #[serde(skip)]
    status_until: Option<u64>,
    /// What the PPU did since the console was built, in builds that keep counters (kept
    /// across state loads and power-ons).
    #[cfg(any(feature = "counters", debug_assertions))]
    #[serde(skip)]
    pub counters: PpuCounters,

    // ---- output
    #[serde(skip)]
    back: FrameBuffer,
    #[serde(skip)]
    front: FrameBuffer,
}

impl Ppu {
    /// Power-on state, positioned at scanline 0, dot 0.
    pub fn new(timing: &TimingParams) -> Self {
        let scanlines = timing.scanlines as u16;
        Self {
            scanline: 0,
            dot: 0,
            odd_frame: false,
            frame: 0,
            master: 0,
            ppu_divider: timing.ppu_divider,
            scanlines,
            vblank_line: timing.vblank_scanline as u16,
            prerender_line: scanlines - 1,
            skip_odd_dot: scanlines == 262,
            ctrl: 0,
            mask: 0,
            status: 0,
            oam_addr: 0,
            v: 0,
            t: 0,
            fine_x: 0,
            w: false,
            read_buffer: 0,
            io_latch: 0,
            latch_stamp: [0; 8],
            suppress_vblank: false,
            nmi_output: false,
            frame_ready: false,
            vram: vec![0; 0x1000].into_boxed_slice(),
            palette: POWER_UP_PALETTE,
            oam: vec![0; 256].into_boxed_slice(),
            bg: BgPipeline::default(),
            line_sprites: [SpriteSlot::default(); 8],
            line_sprite_count: 0,
            line_has_sprite0: false,
            sprite_row: empty_sprite_row(),
            next_sprites: [SpriteSlot::default(); 8],
            next_sprite_count: 0,
            next_has_sprite0: false,
            fast_path: true,
            oam_gen: 0,
            sprite_lines: Box::default(),
            bg_pairs: None,
            status_until: None,
            #[cfg(any(feature = "counters", debug_assertions))]
            counters: PpuCounters::default(),
            back: FrameBuffer::default(),
            front: FrameBuffer::default(),
        }
    }

    /// Warm reset: clears the registers the reset line clears.
    pub fn reset(&mut self) {
        self.ctrl = 0;
        self.mask = 0;
        self.w = false;
        self.t = 0;
        self.fine_x = 0;
        self.read_buffer = 0;
        self.odd_frame = false;
        self.update_nmi();
        self.forget_status_forecast();
    }

    /// The most recently completed frame.
    pub fn frame_buffer(&self) -> &[u16] {
        &self.front.0
    }

    /// The most recently completed frame and the one being drawn. They are output, not
    /// machine state, so the PPU's own serialization skips them; save states store them
    /// separately so that a state loaded while paused shows its picture.
    pub(crate) fn frames(&self) -> (&FrameBuffer, &FrameBuffer) {
        (&self.front, &self.back)
    }

    /// Replace both frames (see [`Ppu::frames`]).
    pub(crate) fn set_frames(&mut self, front: FrameBuffer, back: FrameBuffer) {
        self.front = front;
        self.back = back;
    }

    /// Whether the back buffer holds pixels of the frame being drawn: from the first visible
    /// line until the buffers swap at dot 1 of the vblank line. Otherwise it holds an older
    /// frame that the next one overwrites completely (every visible dot outputs a pixel).
    pub(crate) fn drawing(&self) -> bool {
        self.scanline < self.vblank_line || (self.scanline == self.vblank_line && self.dot < 2)
    }

    /// Rebuild what deserialization skips but cannot recompute on its own: the current line's
    /// sprite row, which is only drawn at dot 320. Without it, a state saved in the middle of
    /// a line would lose that line's remaining sprites.
    pub(crate) fn rebuild_after_load(&mut self) {
        self.build_sprite_row();
    }

    /// Validate deserialized state (array lengths).
    pub fn is_consistent(&self) -> bool {
        self.vram.len() == 0x1000 && self.oam.len() == 256
    }

    #[inline]
    fn rendering_enabled(&self) -> bool {
        self.mask & (MASK_BG | MASK_SPRITES) != 0
    }

    #[inline]
    fn update_nmi(&mut self) {
        self.nmi_output = self.status & STATUS_VBLANK != 0 && self.ctrl & CTRL_NMI != 0;
    }

    // ------------------------------------------------------------------ scheduling

    /// Process every dot that ends at or before master time `t`.
    pub fn run_until(&mut self, t: u64, mapper: &mut Mapper) {
        crate::count!(self.counters.catch_ups += u64::from(self.master + self.ppu_divider <= t));
        while self.master + self.ppu_divider <= t {
            if self.fast_path {
                if self.dot == 0 {
                    let len = self.line_dots();
                    if self.master + len * self.ppu_divider <= t {
                        self.run_line(mapper);
                        self.master += len * self.ppu_divider;
                        crate::count!(self.counters.line_dots += len);
                        continue;
                    }
                }
                if let Some(n) = self.idle_run(t) {
                    self.skip_idle(n);
                    crate::count!(self.counters.idle_dots += u64::from(n));
                    continue;
                }
                let fit = self.dots(t - self.master);
                if let Some(end) = self.span_end(fit) {
                    let n = self.run_span(mapper, end);
                    self.master += n * self.ppu_divider;
                    crate::count!(self.counters.span_dots += n);
                    continue;
                }
            }
            self.tick(mapper);
            self.master += self.ppu_divider;
            crate::count!(self.counters.ticked_dots += 1);
        }
    }

    /// How many dots from the current one, up to master time `t` and the end of the line, the
    /// PPU neither fetches nor changes a flag in: anywhere outside the rendered lines but dot 1
    /// of the vblank line, and anywhere in them with rendering off but dot 1 of the pre-render
    /// line. A visible line then only outputs the backdrop (or the palette entry at `v`). The
    /// CPU stops on PPU writes in the middle of such lines, which games make while rendering
    /// is off for a few lines to update VRAM (Metal Slader Glory, below its picture), and in
    /// vblank; stepping each dot to the next stop would cost far more.
    fn idle_run(&self, t: u64) -> Option<u16> {
        let line = self.scanline;
        let rendered = line < HEIGHT as u16 || line == self.prerender_line;
        if rendered && self.rendering_enabled() {
            return None;
        }
        if self.dot <= 1 && (line == self.prerender_line || line == self.vblank_line) {
            return None;
        }
        let fit = self.dots(t - self.master);
        Some(u64::from(DOTS - self.dot).min(fit) as u16)
    }

    /// Process the `n` dots that [`Ppu::idle_run`] found, as [`Ppu::tick`] would one by one.
    fn skip_idle(&mut self, n: u16) {
        let line = self.scanline;
        let (first, end) = (self.dot.max(1), (self.dot + n).min(257));
        if line < HEIGHT as u16 && first < end {
            let color = if self.v & 0x3F00 == 0x3F00 { self.palette[palette_index(self.v)] } else { self.palette[0] };
            let pixel = self.finish_color(color);
            let row = usize::from(line) * WIDTH;
            self.back.0[row + usize::from(first - 1)..row + usize::from(end - 1)].fill(pixel);
        }
        self.dot += n;
        self.master += u64::from(n) * self.ppu_divider;
        if self.dot == DOTS {
            self.next_line();
        }
    }

    /// Dots in the current scanline (340 for the pre-render line of an odd rendered frame).
    fn line_dots(&self) -> u64 {
        let skip =
            self.scanline == self.prerender_line && self.skip_odd_dot && self.odd_frame && self.rendering_enabled();
        if skip { 340 } else { 341 }
    }

    /// Number of dots from the next dot to process up to (and including) `(line, dot)`,
    /// honouring the odd-frame skip with the current rendering state.
    fn dots_until(&self, line: u16, dot: u16) -> u64 {
        let per_frame = u64::from(self.scanlines) * u64::from(DOTS);
        let cur = u64::from(self.scanline) * u64::from(DOTS) + u64::from(self.dot);
        // Positions lie within a frame, so distances from `cur` lie within two: a compare
        // wraps them, where a 64-bit `%` cost several percent of games that poll $2002.
        let ahead = |pos: u64| {
            let d = pos + per_frame - cur;
            if d >= per_frame { d - per_frame } else { d }
        };
        let dist = ahead(u64::from(line) * u64::from(DOTS) + u64::from(dot));
        let crosses_skip = ahead(u64::from(self.prerender_line) * u64::from(DOTS) + 339) < dist;
        let skipped = crosses_skip && self.skip_odd_dot && self.odd_frame && self.rendering_enabled();
        dist - u64::from(skipped) + 1
    }

    /// Master time of the next externally visible event (vblank set or cleared).
    pub fn next_event_time(&self) -> u64 {
        let a = self.dots_until(self.vblank_line, 1);
        let b = self.dots_until(self.prerender_line, 1);
        self.master + a.min(b) * self.ppu_divider
    }

    /// Dot counter (dots since power-on, skipped dots not counted) of the next dot to process.
    /// While a dot is processed, it is that dot's number.
    #[inline]
    pub fn dot_clock(&self) -> u64 {
        self.dots(self.master)
    }

    /// Whole dots in `ticks` of the master clock. By a constant, the division is a multiplication:
    /// the CPU's own, which every catch-up made, took 1% of the cycles of 79 games.
    #[inline(always)]
    fn dots(&self, ticks: u64) -> u64 {
        match self.ppu_divider {
            4 => ticks / 4,
            5 => ticks / 5,
            divider => ticks / divider,
        }
    }

    // ------------------------------------------------------------------ status forecast

    /// Bring the PPU up to master time `t` for a $2002 read, unless the read sees the same
    /// flags without that (see [`Ppu::status_forecast`]).
    pub fn run_for_status_read(&mut self, t: u64, mapper: &mut Mapper) {
        crate::count!(self.counters.status_reads += 1);
        if self.master + self.ppu_divider > t {
            return;
        }
        // Polling loops read $2002 many times with nothing in between that the forecast
        // depends on, and computing it took up to a tenth of the time of such games. It is
        // an absolute time, so it holds while the PPU runs on by itself, until it is reached.
        let until = match self.status_until {
            Some(until) if until > self.master => until,
            _ => {
                let until = self.status_forecast(mapper);
                self.status_until = Some(until);
                crate::count!(self.counters.status_forecasts += 1);
                until
            }
        };
        if t >= until {
            crate::count!(self.counters.status_catch_ups += 1);
            self.run_until(t, mapper);
            self.status_until = None;
        }
    }

    /// The forecast that [`Ppu::run_for_status_read`] keeps, while it still holds: reads
    /// before it see the flags the PPU holds now, without a catch-up.
    pub fn kept_status_forecast(&self) -> Option<u64> {
        self.status_until.filter(|&until| until > self.master)
    }

    /// Everything that a $2002 read can change, its catch-up included (through `master`).
    /// When a read leaves it as it was, reads until the kept forecast all do the same.
    pub fn status_read_state(&self) -> StatusReadState {
        StatusReadState {
            master: self.master,
            status: self.status,
            w: self.w,
            suppress_vblank: self.suppress_vblank,
            nmi_output: self.nmi_output,
            io_latch: self.io_latch,
            latch_stamp: self.latch_stamp,
        }
    }

    /// Drop the kept [`Ppu::status_forecast`] after a change to something it depends on
    /// besides the PPU's own progress: PPU registers, OAM, or pattern memory and its banks.
    /// The PPU's own writes call it; others (board registers, debugger writes to CHR) must.
    pub fn forget_status_forecast(&mut self) {
        self.status_until = None;
    }

    /// Master time from which a $2002 read may see other flags than the PPU holds now, if the
    /// CPU leaves the PPU alone until then: the end of the dot before the next change of the
    /// vblank flag (a read in that dot suppresses it), or of the first dot that may set the
    /// sprite 0 hit or the overflow flag. A read before then needs no catch-up, so loops that
    /// poll $2002 (for sprite 0 hit, or for vblank with NMIs off) leave the PPU behind and it
    /// later renders those lines in batches instead of a few dots per read.
    ///
    /// The answer may be early, which only costs a catch-up, but never late. Sprite evaluation
    /// and sprite 0's pixels are known; the background is assumed opaque wherever it is shown,
    /// so a hit is predicted at the first opaque sprite 0 pixel that is not clipped. Games put
    /// sprite 0 over solid background, so that is usually where the hit happens.
    ///
    /// Always 0 (catch up for every read) on the dot-by-dot path, which serves as the
    /// reference for the forecast too.
    pub fn status_forecast(&mut self, mapper: &Mapper) -> u64 {
        if !self.fast_path {
            return 0;
        }
        let div = self.ppu_divider;
        let mut horizon = self.next_event_time() - div;
        if !self.rendering_enabled() {
            return horizon;
        }
        let visible = HEIGHT as u16;
        // The first line whose sprite evaluation (at dot 257) is still to come. The sprites it
        // selects show on the line after it.
        let evaluated_from = if self.scanline < visible {
            Some(if self.dot <= 257 { self.scanline } else { self.scanline + 1 })
        } else if self.scanline == self.prerender_line {
            Some(0)
        } else {
            None
        };
        if self.status & STATUS_OVERFLOW == 0
            && let Some(first) = evaluated_from.filter(|&l| l < visible)
        {
            let tall = self.ctrl & CTRL_SPRITE_16 != 0;
            if !self.sprite_lines.valid || self.sprite_lines.tall != tall {
                self.build_sprite_lines(tall);
            }
            if let Some(line) = self.sprite_lines.next_overflow(first) {
                horizon = horizon.min(self.master + self.dots_until(line, 257) * div);
            }
        }
        if self.status & STATUS_SPRITE0 == 0
            && let Some((line, x)) = self.sprite0_candidate(mapper, evaluated_from)
        {
            // The pixel at x is output at dot x + 1.
            horizon = horizon.min(self.master + self.dots_until(line, x + 1) * div);
        }
        horizon
    }

    /// The first line and x from the next dot on where an opaque pixel of sprite 0 is shown
    /// together with the background, so that a hit may happen there.
    fn sprite0_candidate(&self, mapper: &Mapper, evaluated_from: Option<u16>) -> Option<(u16, u16)> {
        let both = MASK_BG | MASK_SPRITES;
        if self.mask & both != both {
            return None;
        }
        let left = MASK_BG_LEFT | MASK_SPRITE_LEFT;
        let left = self.mask & left == left;
        let shown = |x: u16| x != 255 && (x >= 8 || left);
        let (line, dot) = (self.scanline, self.dot);
        let visible = HEIGHT as u16;
        // A line whose sprites are in `sprite_row` already, and the first of its pixels still
        // to come: this line until its last pixel is out, the next one from dot 321 on.
        let built = if line < visible && dot <= 256 {
            Some((line, dot.saturating_sub(1)))
        } else if dot > 320 && line == self.prerender_line {
            Some((0, 0))
        } else if dot > 320 && line + 1 < visible {
            Some((line + 1, 0))
        } else {
            None
        };
        if let Some((l, from)) = built
            && self.line_has_sprite0
            && let Some(x) = (from..256).find(|&x| self.sprite_row[usize::from(x)] & 0x40 != 0 && shown(x))
        {
            return Some((l, x));
        }
        // The next line's sprites are evaluated, and their patterns fetched from dot 261 on.
        if line + 1 < visible && (258..=320).contains(&dot) && self.next_has_sprite0 {
            let s = self.next_sprites[0];
            let addr = self.sprite_tile_addr(s.tile, s.row);
            let lo = if dot > 261 { s.lo } else { self.sprite_pattern_peek(mapper, addr) };
            let hi = if dot > 263 { s.hi } else { self.sprite_pattern_peek(mapper, addr + 8) };
            if let Some(x) = first_opaque_pixel(s.x, s.attr, lo | hi, shown) {
                return Some((line + 1, x));
            }
        }
        // Later lines: sprite 0 is always selected while it is in range.
        let first = evaluated_from?;
        let height: u16 = if self.ctrl & CTRL_SPRITE_16 != 0 { 16 } else { 8 };
        let &[y, tile, attr, x] = &self.oam[..4] else { unreachable!("OAM holds 64 sprites") };
        let y = u16::from(y);
        for e in first.max(y)..(y + height).min(visible - 1) {
            let mut row = (e - y) as u8;
            if attr & 0x80 != 0 {
                row = height as u8 - 1 - row;
            }
            let addr = self.sprite_tile_addr(tile, row);
            let pixels = self.sprite_pattern_peek(mapper, addr) | self.sprite_pattern_peek(mapper, addr + 8);
            if let Some(x) = first_opaque_pixel(x, attr, pixels, shown) {
                return Some((e + 1, x));
            }
        }
        None
    }

    /// A sprite pattern byte as the sprite fetch will read it. The MMC5 fetches sprites from
    /// banks of their own, and the latches of the MMC2 and MMC4 may switch banks before the
    /// fetch, so all their pixels count as opaque.
    fn sprite_pattern_peek(&self, mapper: &Mapper, addr: u16) -> u8 {
        match mapper {
            Mapper::Mmc5(_) | Mapper::Mmc2(_) => 0xFF,
            _ => self.peek_vram(mapper, addr),
        }
    }

    // ------------------------------------------------------------------ line IRQ forecast

    /// Master time at which the dot ends in which a line-counting board (MMC5) raises its
    /// IRQ, if that happens before `horizon`. Lines 0-239 start, for the board, at their
    /// attribute fetch at dot 3: the first one ahead starts a frame if the board is not in
    /// one (line 0 always does, after the idle vblank), and the others count up to the target.
    ///
    /// Assumes the CPU leaves the PPU and the board alone until then; the console asks again
    /// whenever it does not. A line start that does not happen after all (rendering turned on
    /// just before it) only makes the answer early, which costs a needless catch-up but never
    /// a late IRQ.
    pub fn scanline_irq_time(&self, f: &ScanlineForecast, horizon: u64) -> Option<u64> {
        const START_DOT: u16 = 3;
        if !self.rendering_enabled() {
            return None;
        }
        let visible = HEIGHT as u16;
        let reading = f.in_frame && self.dot_clock().saturating_sub(f.last_read) < f.idle_dots;
        // The next line start, and whether the board is in a frame when it comes.
        let (first, in_frame) = if self.scanline < visible && self.dot <= START_DOT {
            (self.scanline, self.scanline != 0 && reading)
        } else if self.scanline + 1 < visible {
            (self.scanline + 1, reading)
        } else {
            (0, false)
        };
        // Lines between `first` and the one that reaches the target: a line that starts a
        // frame counts 0, the following ones count from 1.
        let ahead = if in_frame { f.target.wrapping_sub(f.count.wrapping_add(1)) } else { f.target };
        let line = first + u16::from(ahead);
        if line >= visible {
            return None;
        }
        let t = self.master + self.dots_until(line, START_DOT) * self.ppu_divider;
        (t <= horizon).then_some(t)
    }

    // ------------------------------------------------------------------ A12 forecast

    /// Master time at which the dot ends that brings the `f.clocks`-th rise of A12 passing
    /// the board's filter (or the `f.clocks`-th fall, with `f.falls`), if that happens before
    /// `horizon`. Assumes the CPU leaves the PPU and the board alone until then; the console
    /// asks again whenever it does not.
    ///
    /// This replays the fetch schedule ([`BUS_CHANGES`]) from the current dot, scanline by
    /// scanline, through the same filter as the board. A game typically arms the IRQ in
    /// vblank for a line far down the next frame, so most of the replay is whole lines that
    /// count fewer rises than are left; those only need their total effect
    /// ([`A12Line::effect`]). With 8x16 sprites, the sprites of each line come from
    /// `sprite_lines`, which this brings up to date ([`Ppu::update_sprite_a12`]).
    ///
    /// The next fetch may move A12 although its source is that of the fetch before it: the write
    /// after which the console asks may have switched pattern tables between the two, or turned
    /// rendering on (see [`Ppu::drive_a12_span`]).
    pub fn a12_irq_time(&mut self, f: &A12Forecast, horizon: u64) -> Option<u64> {
        if !self.rendering_enabled() {
            // Without rendering only CPU accesses move A12, and they ask again.
            return None;
        }
        if self.ctrl & CTRL_SPRITE_16 != 0 {
            self.update_sprite_a12();
        }
        let div = self.ppu_divider;
        let bg = self.ctrl & CTRL_BG_TABLE != 0;
        let (mut high, mut fall, mut left) = (f.high, f.fall, f.clocks);
        let (mut line, mut first, mut odd) = (self.scanline, self.dot, self.odd_frame);
        // Dot counter (master / divider) of dot 0 of `line`. Past the skipped dot of a short
        // pre-render line, dot 340 is the 340th dot.
        let skipped = u64::from(self.dot == DOTS - 1 && self.line_dots() == u64::from(DOTS) - 1);
        let mut line_start = self.master / div - u64::from(self.dot) + skipped;
        loop {
            let short = line == self.prerender_line && self.skip_odd_dot && odd;
            if line < HEIGHT as u16 || line == self.prerender_line {
                let sprites = if first <= 320 { self.sprite_fetch_a12(line) } else { 0 };
                let mut line_done = false;
                if first == 0 {
                    let effect = A12Line::new(bg, sprites).effect(high, line_start.saturating_sub(fall), f.min_low);
                    let counted = if f.falls { effect.falls } else { effect.counted };
                    // Edges past the horizon do not matter here: the IRQ is not in this line,
                    // and the check after it ends the forecast.
                    if counted < left {
                        left -= counted;
                        high = false;
                        if let Some(dot) = effect.fall {
                            fall = line_start + u64::from(dot);
                        }
                        line_done = true;
                    }
                }
                // The next fetch, and the changes of the source after it. A short line has no dot 339.
                let end = if short { DOTS - 2 } else { DOTS };
                let mut dots = if line_done { end..end } else { first..end };
                let next = dots.find(|&dot| !matches!(BUS_FETCH[usize::from(dot)], BusFetch::Idle));
                let changes =
                    next.map_or(&[][..], |dot| &BUS_CHANGES[usize::from(CHANGES_BEFORE[usize::from(dot) + 1])..]);
                let next = next.map(|dot| (dot, BUS_FETCH[usize::from(dot)]));
                for (dot, fetch) in next.into_iter().chain(changes.iter().copied()) {
                    let Some(level) = fetch.a12(bg, sprites) else { continue };
                    if level == high {
                        continue;
                    }
                    let t = line_start + u64::from(dot);
                    if (t + 1) * div > horizon {
                        return None;
                    }
                    high = level;
                    let counted = if level {
                        !f.falls && t.saturating_sub(fall) >= f.min_low
                    } else {
                        fall = t;
                        f.falls
                    };
                    if counted {
                        left -= 1;
                        if left == 0 {
                            return Some((t + 1) * div);
                        }
                    }
                }
            }
            line_start += if short { u64::from(DOTS) - 1 } else { u64::from(DOTS) };
            if line_start * div >= horizon {
                return None;
            }
            line += 1;
            if line == self.scanlines {
                line = 0;
                odd = !odd;
            }
            first = 0;
        }
    }

    /// Everything on the PPU side besides time that [`Ppu::a12_irq_time`] depends on:
    /// rendering on/off, pattern table selection, sprite size and, for 8x16 sprites, OAM.
    pub fn a12_forecast_inputs(&self) -> A12Inputs {
        let ctrl = self.ctrl & (CTRL_BG_TABLE | CTRL_SPRITE_TABLE | CTRL_SPRITE_16);
        let oam_gen = if ctrl & CTRL_SPRITE_16 != 0 { self.oam_gen } else { 0 };
        A12Inputs { ctrl, rendering: self.rendering_enabled(), oam_gen }
    }

    /// A12 level of each sprite slot's pattern fetches during `line` (bit n = slot n). With
    /// 8x16 sprites, `sprite_lines` must be up to date ([`Ppu::update_sprite_a12`]).
    fn sprite_fetch_a12(&self, line: u16) -> u8 {
        if line == self.scanline && self.dot > 257 {
            // The sprites fetched on this line are already evaluated.
            return (0..8).fold(0, |m, slot| m | u8::from(self.sprite_pattern_addr(slot) & 0x1000 != 0) << slot);
        }
        if self.ctrl & CTRL_SPRITE_16 == 0 {
            return if self.ctrl & CTRL_SPRITE_TABLE != 0 { 0xFF } else { 0 };
        }
        // Scanning OAM here for every line of every forecast took 10% of the host instructions
        // of Super Mario Bros. 3, and the scan's exit, which only a long branch history
        // predicts, was predicted or not depending on where the code landed: a change
        // elsewhere that moved it cost 3% more cycles in mispredictions.
        debug_assert!(self.sprite_lines.valid && self.sprite_lines.tall && self.sprite_lines.a12_valid);
        // The pre-render line fetches no sprites, only tile $FF.
        self.sprite_lines.a12.get(usize::from(line)).copied().unwrap_or(0xFF)
    }

    /// Bring `sprite_lines` up to date for 8x16 sprites, `a12` included. Worked out with the
    /// lists, `a12` took 0.2% more host instructions in games with 8x16 sprites on boards that
    /// do not watch A12, such as Contra.
    fn update_sprite_a12(&mut self) {
        if !(self.sprite_lines.valid && self.sprite_lines.tall) {
            self.build_sprite_lines(true);
        }
        let lines = &mut *self.sprite_lines;
        if lines.a12_valid {
            return;
        }
        for line in 0..HEIGHT {
            let sprites = &lines.index[line][..usize::from(lines.count[line])];
            // An 8x16 sprite's pattern table is bit 0 of its tile number.
            lines.a12[line] = sprites.iter().enumerate().fold(0xFF, |mask, (slot, &n)| {
                if self.oam[usize::from(n) * 4 + 1] & 1 == 0 { mask & !(1 << slot) } else { mask }
            });
        }
        lines.a12_valid = true;
    }

    /// Tell an A12-watching board about the fetch at `dot` (dot-by-dot path).
    fn drive_a12(&self, mapper: &mut Mapper, dot: u16) {
        let high = match BUS_FETCH[usize::from(dot)] {
            BusFetch::Idle => return,
            BusFetch::Name => false,
            BusFetch::Background => self.ctrl & CTRL_BG_TABLE != 0,
            BusFetch::Sprite(slot) => self.sprite_pattern_addr(usize::from(slot)) & 0x1000 != 0,
        };
        mapper.ppu_a12(high, self.dot_clock());
    }

    /// The A12 changes of a whole rendered scanline starting now (batched path); `sprites`
    /// holds the A12 level of each sprite slot's fetches. Reporting them one by one took a
    /// fifth of the time of games like Super Mario Bros. 3, so the board gets the whole line.
    fn drive_a12_line(&self, mapper: &mut Mapper, sprites: u8) {
        let bg = self.ctrl & CTRL_BG_TABLE != 0;
        mapper.ppu_a12_line(A12Line::new(bg, sprites), self.dot_clock());
    }

    /// Outside the rendering period the address bus holds `v`: report its A12 after a CPU
    /// access moved it.
    fn bus_follows_v(&self, mapper: &mut Mapper) {
        if mapper.watches_a12() && !self.in_render_period() {
            mapper.ppu_a12(self.v & 0x1000 != 0, self.dot_clock());
        }
    }

    // ------------------------------------------------------------------ dot processing

    fn tick(&mut self, mapper: &mut Mapper) {
        let line = self.scanline;
        let dot = self.dot;
        let visible = line < HEIGHT as u16;
        let prerender = line == self.prerender_line;

        if visible || prerender {
            if prerender && dot == 1 {
                self.status &= !(STATUS_VBLANK | STATUS_SPRITE0 | STATUS_OVERFLOW);
                self.update_nmi();
            }
            if self.rendering_enabled() {
                self.render_dot(mapper, line, dot, visible, prerender);
            }
            if visible && (1..=256).contains(&dot) {
                self.output_pixel(dot - 1, line);
            }
        } else if line == self.vblank_line && dot == 1 {
            self.vblank_start();
        }

        // Advance. On odd frames with rendering enabled, pre-render dot 339 is skipped.
        self.dot += 1;
        if prerender && self.dot == 339 && self.skip_odd_dot && self.odd_frame && self.rendering_enabled() {
            self.dot = 340;
        }
        if self.dot == DOTS {
            self.next_line();
        }
    }

    fn next_line(&mut self) {
        self.dot = 0;
        self.scanline += 1;
        if self.scanline == self.scanlines {
            self.scanline = 0;
            self.odd_frame = !self.odd_frame;
        }
    }

    fn vblank_start(&mut self) {
        if !self.suppress_vblank {
            self.status |= STATUS_VBLANK;
            self.update_nmi();
        }
        self.suppress_vblank = false;
        self.frame += 1;
        self.frame_ready = true;
        std::mem::swap(&mut self.back, &mut self.front);
    }

    // ------------------------------------------------------------------ batched renderer

    /// Process a complete scanline that starts at dot 0, exactly as `tick` would dot by dot.
    /// Within one catch-up run the CPU cannot touch the PPU, so `ctrl` and `mask` are
    /// constant and the per-dot dispatch can be replaced by straight-line code.
    fn run_line(&mut self, mapper: &mut Mapper) {
        let line = self.scanline;
        let visible = line < HEIGHT as u16;
        let prerender = line == self.prerender_line;
        if visible || prerender {
            if prerender {
                self.status &= !(STATUS_VBLANK | STATUS_SPRITE0 | STATUS_OVERFLOW);
                self.update_nmi();
            }
            if self.rendering_enabled() {
                if let Mapper::Mmc5(board) = mapper {
                    self.render_exrom_line(board, line, visible, prerender);
                } else if let Some(view) = mapper.paged_view() {
                    self.render_line(PagedFetch(view), line, visible, prerender);
                } else {
                    let nametables = mapper.ciram_offsets();
                    if let Mapper::Mmc2(board) = mapper {
                        self.render_line(LatchFetch { board, nametables }, line, visible, prerender);
                    } else {
                        let chr = mapper.chr_view();
                        let fetch = PlainFetch { background: chr, sprites: chr, nametables };
                        let (sprite_a12, _) = self.render_line(fetch, line, visible, prerender);
                        if mapper.watches_a12() {
                            // Nothing else in the line depends on the board's IRQ state.
                            self.drive_a12_line(mapper, sprite_a12);
                        }
                    }
                }
            } else if visible {
                let color =
                    if self.v & 0x3F00 == 0x3F00 { self.palette[palette_index(self.v)] } else { self.palette[0] };
                let pixel = self.finish_color(color);
                let start = usize::from(line) * WIDTH;
                self.back.0[start..start + WIDTH].fill(pixel);
            }
        } else if line == self.vblank_line {
            self.vblank_start();
        }
        self.next_line();
    }

    /// [`Ppu::render_line`] on the MMC5, which watches the line's reads ([`Mmc5::watch_line_start`])
    /// and may substitute them. Lines on which it substitutes nothing, or only extended
    /// attributes, read CHR, CIRAM and ExRAM directly.
    fn render_exrom_line(&mut self, board: &mut Mmc5, line: u16, visible: bool, prerender: bool) {
        let start = self.dot_clock();
        board.watch_line_start(start, nt_addr(self.v), at_addr(self.v));
        if let Some(plain) = board.plain_line() {
            let nametables = plain.pages.map(|page| usize::from(page) * 0x400);
            let fetch = PlainFetch { background: plain.background, sprites: plain.sprites, nametables };
            self.render_line(fetch, line, visible, prerender);
            board.plain_line_done();
        } else if let Some(ext) = board.ext_attr_line() {
            let nametables = ext.pages.map(|page| usize::from(page) * 0x400);
            let fetch = ExtAttrFetch {
                exram: ext.exram,
                chr: ext.chr,
                upper: ext.upper,
                sprites: ext.sprites,
                nametables,
                byte: 0,
            };
            let (_, fetch) = self.render_line(fetch, line, visible, prerender);
            let last = fetch.byte;
            board.ext_attr_line_done(last);
        } else {
            self.render_line(ExromFetch { board: &mut *board, last: 0 }, line, visible, prerender);
        }
        // The dummy fetches read the tile after the two fetched for the next line.
        board.watch_line_end(start, nt_addr(self.v), start + self.line_dots() - 1);
    }

    /// The rendering part of [`Ppu::run_line`] for a pre-render or visible line with rendering
    /// enabled, reading through `fetch`. Returns the A12 level of each sprite slot's pattern
    /// fetches (bit n = slot n), and `fetch` for what it noted.
    ///
    /// Each kind of fetch gets a function of its own: with both inlined into `run_line`, the
    /// common one ran a few percent slower.
    #[inline(never)]
    fn render_line<F: LineFetch>(&mut self, fetch: F, line: u16, visible: bool, prerender: bool) -> (u8, F) {
        let (colors, pairs) = self.line_colors();
        let mut cx = Line { fetch, colors, pairs: &pairs.pairs };
        // Dots 1-256: 32 tile groups.
        let mut bg = self.bg;
        let mut v = self.v;
        if visible {
            let mut tiles = [0u8; LINE_TILE_BYTES];
            self.visible_tiles(&mut cx.fetch, &mut bg, &mut v, &mut tiles);
            let (fine_x, shown) = (self.fine_x, self.shown());
            let start = usize::from(line) * WIDTH;
            let out = (&mut self.back.0[start..start + WIDTH]).try_into().expect("a line");
            if compose_line(&tiles, fine_x, &self.sprite_row, shown, &cx.colors, cx.pairs, out) {
                self.status |= STATUS_SPRITE0;
            }
        } else {
            for g in 0..32u16 {
                self.tile_group(&mut cx, &mut bg, &mut v, g * 8 + 1, g > 0, None);
            }
        }
        self.v = v;
        self.increment_y(); // dot 256
        // Dot 257.
        bg.shift();
        bg.load_shifters();
        self.v = (self.v & !0x041F) | (self.t & 0x041F);
        self.oam_addr = 0;
        if visible {
            self.evaluate_sprites(line);
        } else {
            self.next_sprite_count = 0;
            self.next_has_sprite0 = false;
        }
        // Dots 257-320: sprite pattern fetches (low plane at 261 + 8n, high at 263 + 8n), the
        // sprites' first and then the empty slots', which all fetch the same address.
        let mut sprite_a12 = 0u8;
        let count = usize::from(self.next_sprite_count);
        for slot in 0..count {
            let s = self.next_sprites[slot];
            let addr = self.sprite_tile_addr(s.tile, s.row);
            sprite_a12 |= u8::from(addr & 0x1000 != 0) << slot;
            self.next_sprites[slot].lo = cx.fetch.sprite(&self.vram, addr);
            self.next_sprites[slot].hi = cx.fetch.sprite(&self.vram, addr + 8);
        }
        let empty = self.empty_sprite_addr();
        if empty & 0x1000 != 0 {
            sprite_a12 |= (0xFF_u16 << count) as u8;
        }
        for _ in count..8 {
            cx.fetch.empty_sprite(&self.vram, empty);
            cx.fetch.empty_sprite(&self.vram, empty + 8);
        }
        if prerender {
            self.v = (self.v & !0x7BE0) | (self.t & 0x7BE0); // dots 280-304
        }
        self.line_sprites = self.next_sprites; // dot 320
        self.line_sprite_count = self.next_sprite_count;
        self.line_has_sprite0 = self.next_has_sprite0;
        self.build_sprite_row();
        // Dots 321-336: the first two tiles of the next line; dot 337 shifts.
        let mut v = self.v;
        self.tile_group(&mut cx, &mut bg, &mut v, 321, false, None);
        self.tile_group(&mut cx, &mut bg, &mut v, 329, true, None);
        bg.shift();
        // Dots 338 and 340: dummy nametable fetches of the same byte.
        cx.fetch.dummy_nt(&self.vram, nt_addr(v));
        bg.nt_latch = cx.fetch.dummy_nt(&self.vram, nt_addr(v));
        let fetch = cx.fetch;
        self.v = v;
        self.bg = bg;
        self.bg_pairs = Some(pairs);
        (sprite_a12, fetch)
    }

    /// Final colours of the 32 palette entries for batched rendering, and the background pixel
    /// pairs (kept from the last batched line while the palette is the same; give them back
    /// through `bg_pairs`).
    ///
    /// Entries $10, $14, $18 and $1C, which mirror $00, $04, $08 and $0C, are left as they are
    /// in palette RAM: they are those of transparent sprite pixels, which no pixel shows. So
    /// the entries need no mapping, and the compiler converts them with a few vector
    /// instructions; mapping each one through [`palette_index`] took a loop.
    fn line_colors(&mut self) -> ([u16; 32], Box<BgPairs>) {
        let colors: [u16; 32] = std::array::from_fn(|i| self.finish_color(self.palette[i]));
        let bg_colors: [u16; 16] = std::array::from_fn(|i| colors[i]);
        let pairs = match self.bg_pairs.take() {
            Some(p) if p.colors == bg_colors => p,
            Some(mut p) => {
                *p = BgPairs::new(bg_colors);
                p
            }
            None => Box::new(BgPairs::new(bg_colors)),
        };
        (colors, pairs)
    }

    // ------------------------------------------------------------------ batched line spans

    /// Where a batched run of the current line from the current dot can end, when `fit` dots
    /// fit before the catch-up target; `None` if the dots have to be ticked one by one.
    ///
    /// A catch-up that ends in the middle of a line (a CPU access to the PPU, or to a board
    /// register that changes what it shows) leaves a partial line before and after it. Those
    /// are run in steps that the batched renderer can do: dot 0 (nothing happens), whole tile
    /// groups (dots 8g+1..8g+8, and 321-328 and 329-336 for the next line), and the sprite
    /// phase (dots 257-320), which only does something at a few dots and can stop anywhere.
    /// Only the dots of a tile group cut by the catch-up and dots 337-340 (with the skipped dot
    /// of odd frames) are ticked. The MMC5, which watches the reads, hears about a span as a
    /// whole (see [`Ppu::render_exrom_span`]).
    fn span_end(&self, fit: u64) -> Option<u16> {
        let line = self.scanline;
        if !(line < HEIGHT as u16 || line == self.prerender_line) || !self.rendering_enabled() {
            return None;
        }
        let dot = self.dot;
        let step_start = match dot {
            0 | 257..=321 | 329 => true,
            1..=256 => (dot - 1).is_multiple_of(8),
            _ => false,
        };
        if !step_start {
            return None;
        }
        // The last step boundary that fits.
        let end = match (u64::from(dot) + fit).min(337) as u16 {
            0 => 0,
            reach @ 1..=256 => 1 + (reach - 1) / 8 * 8,
            reach @ 257..=321 => reach,
            322..=328 => 321,
            329..=336 => 329,
            _ => 337,
        };
        (end > dot).then_some(end)
    }

    /// Process dots from the current one up to `end` of a pre-render or visible line with
    /// rendering enabled (a step boundary from [`Ppu::span_end`]), exactly as `tick` would one
    /// by one. Returns the number of dots.
    fn run_span(&mut self, mapper: &mut Mapper, end: u16) -> u64 {
        let (line, start) = (self.scanline, self.dot);
        let visible = line < HEIGHT as u16;
        let prerender = line == self.prerender_line;
        if prerender && start <= 1 && end > 1 {
            self.status &= !(STATUS_VBLANK | STATUS_SPRITE0 | STATUS_OVERFLOW);
            self.update_nmi();
        }
        if let Mapper::Mmc5(board) = mapper {
            self.render_exrom_span(board, line, visible, prerender, end);
        } else if let Some(view) = mapper.paged_view() {
            self.render_span(PagedFetch(view), line, visible, prerender, end);
        } else {
            let nametables = mapper.ciram_offsets();
            if let Mapper::Mmc2(board) = mapper {
                self.render_span(LatchFetch { board, nametables }, line, visible, prerender, end);
            } else {
                let chr = mapper.chr_view();
                self.render_span(
                    PlainFetch { background: chr, sprites: chr, nametables },
                    line,
                    visible,
                    prerender,
                    end,
                );
            }
        }
        if mapper.watches_a12() {
            self.drive_a12_span(mapper, start, end);
        }
        self.dot = end;
        u64::from(end - start)
    }

    /// [`Ppu::render_span`] on the MMC5. The reads go through the board, which keeps track of
    /// the substitutions itself; it watches the first reads of the line if the span starts it
    /// ([`Mmc5::watch_line_start`]) and hears where the span left the bus
    /// ([`Mmc5::watch_span_end`]).
    fn render_exrom_span(&mut self, board: &mut Mmc5, line: u16, visible: bool, prerender: bool, end: u16) {
        let start = self.dot;
        let line_start = self.dot_clock() - u64::from(start);
        // A span that starts the line covers its first tile group.
        if start <= 1 && end > 1 {
            board.watch_line_start(line_start, nt_addr(self.v), at_addr(self.v));
        }
        let fetch = self.render_span(ExromFetch { board, last: 0 }, line, visible, prerender, end);
        // The dot-by-dot path reads at odd dots of the tile groups and at 261 + 8n and 263 + 8n
        // for the sprites (see `render_dot`); a span ends after a whole group or anywhere in
        // the sprite phase.
        let read = (start..end).rev().find(|&dot| match dot {
            1..=256 | 321..=336 => dot & 1 == 1,
            257..=320 => matches!((dot - 257) & 7, 4 | 6),
            _ => false,
        });
        if let Some(dot) = read {
            fetch.board.watch_span_end(line_start + u64::from(dot), fetch.last);
        }
    }

    /// The rendering part of [`Ppu::run_span`]: [`Ppu::render_line`] from the current dot to
    /// `end`. Leaves `dot` alone, and returns `fetch` for what it noted.
    #[inline(never)]
    fn render_span<F: LineFetch>(&mut self, fetch: F, line: u16, visible: bool, prerender: bool, end: u16) -> F {
        let (colors, pairs) = self.line_colors();
        let mut cx = Line { fetch, colors, pairs: &pairs.pairs };
        let mut bg = self.bg;
        let mut v = self.v;
        // Dot 0 does nothing.
        let mut dot = self.dot.max(1);
        // Dots 1-256: tile groups, then the Y increment at dot 256.
        while dot < end.min(257) {
            let g = (dot - 1) / 8;
            self.tile_group(&mut cx, &mut bg, &mut v, dot, g > 0, visible.then_some((line, g * 8)));
            dot += 8;
            if dot == 257 {
                self.v = v;
                self.increment_y();
                v = self.v;
            }
        }
        // Dots 257-320, as far as the span goes.
        if dot < end && dot <= 320 {
            let stop = end.min(321);
            if dot == 257 {
                bg.shift();
                bg.load_shifters();
                v = (v & !0x041F) | (self.t & 0x041F);
                self.oam_addr = 0;
                if visible {
                    self.evaluate_sprites(line);
                } else {
                    self.next_sprite_count = 0;
                    self.next_has_sprite0 = false;
                }
            }
            // Sprite pattern fetches: the low plane at dot 261 + 8n, the high one at 263 + 8n.
            for slot in 0..8 {
                let first = 261 + 8 * slot as u16;
                for (fetch_dot, plane) in [(first, 0), (first + 2, 8)] {
                    if !(dot..stop).contains(&fetch_dot) {
                        continue;
                    }
                    let value = cx.fetch.sprite(&self.vram, self.sprite_pattern_addr(slot) + plane);
                    if slot < usize::from(self.next_sprite_count) {
                        let s = &mut self.next_sprites[slot];
                        if plane == 0 {
                            s.lo = value;
                        } else {
                            s.hi = value;
                        }
                    }
                }
            }
            if prerender && dot <= 304 && stop > 280 {
                v = (v & !0x7BE0) | (self.t & 0x7BE0); // dots 280-304
            }
            if (dot..stop).contains(&320) {
                self.line_sprites = self.next_sprites;
                self.line_sprite_count = self.next_sprite_count;
                self.line_has_sprite0 = self.next_has_sprite0;
                self.build_sprite_row();
            }
            dot = stop;
        }
        // Dots 321-336: the next line's first two tiles.
        if dot == 321 && end >= 329 {
            self.tile_group(&mut cx, &mut bg, &mut v, 321, false, None);
            dot = 329;
        }
        if dot == 329 && end >= 337 {
            self.tile_group(&mut cx, &mut bg, &mut v, 329, true, None);
            dot = 337;
        }
        debug_assert_eq!(dot, end.max(1), "span ends at a step boundary");
        let fetch = cx.fetch;
        self.v = v;
        self.bg = bg;
        self.bg_pairs = Some(pairs);
        fetch
    }

    /// The A12 changes of the dots from `start` to `end` of a rendered scanline, run by
    /// [`Ppu::run_span`] (whose sprites are evaluated by then): the first fetch, and then those
    /// that change the source. The registers stay put during the span, so the others repeat
    /// the level of the last fetch from their source. The first one may not: a write since the
    /// previous fetch may have switched pattern tables or the sprite size, and a span in the
    /// sprite phase can start between two fetches for the same slot.
    ///
    /// After the first, the board only hears the fetches that change the level: a report of
    /// the level A12 already has changes nothing, as [`Mapper::ppu_a12_line`] relies on too.
    /// High Speed runs some 220 spans a frame; going through the whole list for each, and
    /// calling the board for all their changes (27 on average), took a tenth of its time.
    /// The level comes from a bit of a mask ([`BusFetch::a12_bit`]) rather than a match on
    /// the fetch, which compiled to an indirect jump whose cost changed by 3% of the game's
    /// time when other code moved this function by 32 bytes.
    fn drive_a12_span(&self, mapper: &mut Mapper, start: u16, end: u16) {
        let Some(first) = (start..end).find(|&dot| !matches!(BUS_FETCH[usize::from(dot)], BusFetch::Idle)) else {
            return;
        };
        let line_start = self.dot_clock() - u64::from(start);
        let bg = self.ctrl & CTRL_BG_TABLE != 0;
        let sprites = (0..8).fold(0, |m, slot| m | u8::from(self.sprite_pattern_addr(slot) & 0x1000 != 0) << slot);
        let levels = a12_levels(bg, sprites);
        let mut high = levels >> BUS_FETCH[usize::from(first)].a12_bit() & 1 != 0;
        mapper.ppu_a12(high, line_start + u64::from(first));
        // The changes after `first` and before `end`; none of them is idle.
        let after_first = usize::from(CHANGES_BEFORE[usize::from(first) + 1]);
        for &(dot, fetch) in &BUS_CHANGES[after_first..usize::from(CHANGES_BEFORE[usize::from(end)])] {
            let level = levels >> fetch.a12_bit() & 1 != 0;
            if level != high {
                high = level;
                mapper.ppu_a12(level, line_start + u64::from(dot));
            }
        }
    }

    /// One 8-dot fetch group (dots 8g+1..8g+8 or 321+8g..328+8g, starting at `dot`) on the
    /// line's copies of the background pipeline and `v`. `shift_first` says whether the first
    /// dot shifts; `pixels` gives the scanline and first x if pixels are output.
    #[inline(always)]
    fn tile_group<F: LineFetch>(
        &mut self,
        cx: &mut Line<'_, F>,
        pipe: &mut BgPipeline,
        v: &mut u16,
        dot: u16,
        shift_first: bool,
        pixels: Option<(u16, u16)>,
    ) {
        if shift_first {
            pipe.shift();
        }
        pipe.load_shifters();
        pipe.nt_latch = cx.fetch.nt(&self.vram, nt_addr(*v), tile_at(dot));
        if let Some((line, x0)) = pixels {
            // Pixel j of the group reads bit 15 - fine_x of the shifters after j more shifts,
            // so the eight pixels are the bytes below that bit. `x0` is a multiple of 8, so
            // the left-column masks apply to the whole group or not at all.
            let sh = 8 - u16::from(self.fine_x);
            let bg_shown = self.mask & MASK_BG != 0 && (x0 >= 8 || self.mask & MASK_BG_LEFT != 0);
            let bg = if bg_shown {
                bg_pixels(
                    (pipe.bg_lo >> sh) as u8,
                    (pipe.bg_hi >> sh) as u8,
                    (pipe.at_lo >> sh) as u8,
                    (pipe.at_hi >> sh) as u8,
                )
            } else {
                0
            };
            // Build the eight pixels locally and store them at once: a store into the frame
            // buffer per pixel makes the compiler reload the buffer pointer and length after
            // each one.
            let mut out = [0u16; 8];
            let tags = if self.sprites_shown(x0) {
                let x = usize::from(x0);
                u64::from_le_bytes(self.sprite_row[x..x + 8].try_into().expect("8 bytes"))
            } else {
                0
            };
            if tags == 0 {
                // No sprite pixel here (the usual case): the background alone, two pixels per
                // lookup. Byte 2k of `pair_keys` is pixel 2k | pixel 2k+1 << 4 (pixels < 16).
                let pair_keys = (bg | bg >> 4).to_le_bytes();
                for (o, &key) in out.chunks_exact_mut(2).zip(pair_keys.iter().step_by(2)) {
                    let colors = cx.pairs[usize::from(key)];
                    o[0] = colors as u16;
                    o[1] = (colors >> 16) as u16;
                }
            } else {
                let bg = opaque_pixels(bg).to_le_bytes();
                for (j, (o, tag)) in out.iter_mut().zip(tags.to_le_bytes()).enumerate() {
                    let index = self.mix_sprite(x0 + j as u16, bg[j], tag);
                    *o = cx.colors[usize::from(index & 0x1F)];
                }
            }
            let start = usize::from(line) * WIDTH + usize::from(x0);
            self.back.0[start..start + 8].copy_from_slice(&out);
        }
        pipe.group_fetches(&mut cx.fetch, &self.vram, self.ctrl, v);
        pipe.bg_lo <<= 7;
        pipe.bg_hi <<= 7;
        pipe.at_lo <<= 7;
        pipe.at_hi <<= 7;
    }

    /// Dots 1-256 of a visible line: the fetches of the 32 groups of [`Ppu::tile_group`], with
    /// the pixels of the tiles that the line shows put into `tiles` for [`compose_line`].
    ///
    /// It works on whole tiles instead of the shift registers: the line shows the tile in
    /// their high bytes and then the 32 tiles that the groups load from the latches, from
    /// pixel `fine_x` of the first. The shift registers are left as they are: the load at
    /// dot 329 and the eight shifts after it replace all their bits, and nothing reads them
    /// before. And it takes `&self` and writes only the caller's locals, so the compiler can
    /// keep the fields it reads in registers; with stores into the frame buffer, which it
    /// cannot tell apart from `self`, it reloaded them for every group.
    #[inline(always)]
    fn visible_tiles<F: LineFetch>(&self, fetch: &mut F, pipe: &mut BgPipeline, v: &mut u16, tiles: &mut LineTiles) {
        let pre = |r: u16| (r >> 8) as u8;
        let first = bg_pixels(pre(pipe.bg_lo), pre(pipe.bg_hi), pre(pipe.at_lo), pre(pipe.at_hi));
        let (first_tile, rest) = tiles.split_first_chunk_mut::<8>().expect("33 tiles");
        *first_tile = first.to_le_bytes();
        fetch.visible_tiles(&self.vram, self.ctrl, pipe, v, rest.try_into().expect("32 tiles"));
    }

    /// What the current line shows (see [`Shown`]).
    #[inline(always)]
    fn shown(&self) -> Shown {
        let masks = |on: bool, left: bool| (if on && left { !0u64 } else { 0 }, if on { !0u64 } else { 0 });
        let (bg_left, bg) = masks(self.mask & MASK_BG != 0, self.mask & MASK_BG_LEFT != 0);
        let sprites_on = self.line_sprite_count != 0 && self.mask & MASK_SPRITES != 0;
        let (sprites_left, sprites) = masks(sprites_on, self.mask & MASK_SPRITE_LEFT != 0);
        Shown { bg_left, bg, sprites_left, sprites }
    }

    fn render_dot(&mut self, mapper: &mut Mapper, line: u16, dot: u16, visible: bool, prerender: bool) {
        if mapper.watches_a12() {
            self.drive_a12(mapper, dot);
        }
        let fetch_range = (1..=256).contains(&dot) || (321..=336).contains(&dot);
        if (2..=257).contains(&dot) || (322..=337).contains(&dot) {
            self.bg.shift();
        }
        if fetch_range {
            match (dot - 1) & 7 {
                0 => {
                    self.bg.load_shifters();
                    self.bg.nt_latch = self.fetch_nt(mapper, nt_addr(self.v), tile_at(dot));
                }
                2 => {
                    let v = self.v;
                    let shift = ((v >> 4) & 4) | (v & 2);
                    self.bg.at_latch = (self.fetch_at(mapper, at_addr(v)) >> shift) & 3;
                }
                4 => {
                    let addr = self.bg.pattern_addr(self.ctrl, self.v);
                    self.bg.pat_lo_latch = self.fetch_bg(mapper, addr);
                }
                6 => {
                    let addr = self.bg.pattern_addr(self.ctrl, self.v) + 8;
                    self.bg.pat_hi_latch = self.fetch_bg(mapper, addr);
                }
                7 => self.increment_coarse_x(),
                _ => {}
            }
        }
        match dot {
            256 => self.increment_y(),
            257 => {
                self.bg.load_shifters();
                self.v = (self.v & !0x041F) | (self.t & 0x041F);
                self.oam_addr = 0;
                if visible {
                    self.evaluate_sprites(line);
                } else {
                    self.next_sprite_count = 0;
                    self.next_has_sprite0 = false;
                }
            }
            280..=304 if prerender => {
                self.v = (self.v & !0x7BE0) | (self.t & 0x7BE0);
            }
            338 | 340 => {
                // Dummy nametable fetches (the MMC5 counts them).
                self.bg.nt_latch = self.fetch_dummy_nt(mapper, nt_addr(self.v));
            }
            _ => {}
        }
        // Sprite pattern fetches for the next line: 8 slots × 8 dots in 257–320.
        if (257..=320).contains(&dot) {
            let slot = usize::from((dot - 257) / 8);
            match (dot - 257) & 7 {
                4 => {
                    let addr = self.sprite_pattern_addr(slot);
                    let v = self.fetch_sprite(mapper, addr);
                    if slot < usize::from(self.next_sprite_count) {
                        self.next_sprites[slot].lo = v;
                    }
                }
                6 => {
                    let addr = self.sprite_pattern_addr(slot) + 8;
                    let v = self.fetch_sprite(mapper, addr);
                    if slot < usize::from(self.next_sprite_count) {
                        self.next_sprites[slot].hi = v;
                    }
                }
                _ => {}
            }
            if dot == 320 {
                self.line_sprites = self.next_sprites;
                self.line_sprite_count = self.next_sprite_count;
                self.line_has_sprite0 = self.next_has_sprite0;
                self.build_sprite_row();
            }
        }
    }

    // Rendering reads of the dot-by-dot path. The MMC5 sees and substitutes them (see
    // `LineFetch`); other boards only supply pattern data (and the Namco 163 nametables).

    fn fetch_nt(&mut self, mapper: &mut Mapper, addr: u16, tile: u8) -> u8 {
        match mapper {
            Mapper::Mmc5(m) => m.fetch_nt(addr, tile, self.dot_clock(), &self.vram),
            _ => self.read_vram(mapper, addr),
        }
    }

    fn fetch_at(&mut self, mapper: &mut Mapper, addr: u16) -> u8 {
        match mapper {
            Mapper::Mmc5(m) => m.fetch_at(addr, self.dot_clock(), &self.vram),
            _ => self.read_vram(mapper, addr),
        }
    }

    fn fetch_bg(&mut self, mapper: &mut Mapper, addr: u16) -> u8 {
        match mapper {
            Mapper::Mmc5(m) => m.fetch_bg(addr, self.dot_clock()),
            _ => self.pattern_read(mapper, addr),
        }
    }

    fn fetch_sprite(&mut self, mapper: &mut Mapper, addr: u16) -> u8 {
        match mapper {
            Mapper::Mmc5(m) => m.fetch_sprite(addr, self.dot_clock()),
            _ => self.pattern_read(mapper, addr),
        }
    }

    fn fetch_dummy_nt(&mut self, mapper: &mut Mapper, addr: u16) -> u8 {
        match mapper {
            Mapper::Mmc5(m) => m.fetch_dummy_nt(addr, self.dot_clock(), &self.vram),
            _ => self.read_vram(mapper, addr),
        }
    }

    fn sprite_pattern_addr(&self, slot: usize) -> u16 {
        if slot < usize::from(self.next_sprite_count) {
            let s = &self.next_sprites[slot];
            self.sprite_tile_addr(s.tile, s.row)
        } else {
            self.empty_sprite_addr()
        }
    }

    /// Pattern address that the empty sprite slots fetch on this line.
    fn empty_sprite_addr(&self) -> u16 {
        // Empty slots fetch the $FF bytes that fill the rest of secondary OAM: tile $FF,
        // flipped vertically, at the row that Y = $FF gives on this line. Only the address
        // matters, which boards that watch the bus see: with 8x16 sprites, the row picks the
        // top half (tile $FE) on lines 7-14 of every 16, where the MMC2 and MMC4 switch their
        // $1000 bank to the one for tile $FE (nesdev wiki, MMC2).
        let height = if self.ctrl & CTRL_SPRITE_16 != 0 { 16 } else { 8 };
        let row = (self.scanline as u8).wrapping_sub(0xFF) & (height - 1);
        self.sprite_tile_addr(0xFF, height - 1 - row)
    }

    /// Pattern address of row `row` (already flipped vertically, 0-15) of sprite tile `tile`.
    fn sprite_tile_addr(&self, tile: u8, row: u8) -> u16 {
        if self.ctrl & CTRL_SPRITE_16 != 0 {
            let table = u16::from(tile & 1) * 0x1000;
            let tile = u16::from(tile & 0xFE) + u16::from(row >= 8);
            table + tile * 16 + u16::from(row & 7)
        } else {
            let table = if self.ctrl & CTRL_SPRITE_TABLE != 0 { 0x1000 } else { 0 };
            table + u16::from(tile) * 16 + u16::from(row & 7)
        }
    }

    #[inline]
    fn increment_coarse_x(&mut self) {
        self.v = coarse_x_incremented(self.v);
    }

    fn increment_y(&mut self) {
        if self.v & 0x7000 != 0x7000 {
            self.v += 0x1000;
        } else {
            self.v &= !0x7000;
            let mut y = (self.v & 0x03E0) >> 5;
            if y == 29 {
                y = 0;
                self.v ^= 0x0800;
            } else if y == 31 {
                y = 0;
            } else {
                y += 1;
            }
            self.v = (self.v & !0x03E0) | (y << 5);
        }
    }

    /// Sprite evaluation for the next scanline, including the hardware overflow bug.
    fn evaluate_sprites(&mut self, line: u16) {
        let tall = self.ctrl & CTRL_SPRITE_16 != 0;
        if !self.sprite_lines.valid || self.sprite_lines.tall != tall {
            self.build_sprite_lines(tall);
        }
        let height: u16 = if tall { 16 } else { 8 };
        let count = usize::from(self.sprite_lines.count[usize::from(line)]);
        let index = self.sprite_lines.index[usize::from(line)];
        for (slot, &n) in index[..count].iter().enumerate() {
            let s = &self.oam[usize::from(n) * 4..][..4];
            let mut row = (line - u16::from(s[0])) as u8;
            if s[2] & 0x80 != 0 {
                row = (height as u8 - 1) - row;
            }
            self.next_sprites[slot] = SpriteSlot { x: s[3], attr: s[2], lo: 0, hi: 0, row, tile: s[1] };
        }
        self.next_has_sprite0 = count > 0 && index[0] == 0;
        self.next_sprite_count = count as u8;
        if self.sprite_lines.overflows(line) {
            self.status |= STATUS_OVERFLOW;
        }
    }

    /// Sort the sprites into the visible lines they cover, keeping the first eight per line,
    /// and find the lines whose evaluation sets the overflow flag.
    fn build_sprite_lines(&mut self, tall: bool) {
        let height = if tall { 16 } else { 8 };
        let lines = &mut *self.sprite_lines;
        lines.count = [0; HEIGHT];
        lines.overflow = [0; 4];
        lines.a12_valid = false;
        for (n, sprite) in self.oam.chunks_exact(4).enumerate() {
            let y = usize::from(sprite[0]);
            for line in y..(y + height).min(HEIGHT) {
                let c = &mut lines.count[line];
                if *c < 8 {
                    lines.index[line][usize::from(*c)] = n as u8;
                    *c += 1;
                }
            }
        }
        for line in 0..HEIGHT {
            if lines.count[line] < 8 {
                continue;
            }
            // After 8 sprites the evaluator also increments the byte index (the hardware bug).
            let in_range = |y: u8| line.wrapping_sub(usize::from(y)) < height;
            let mut n = usize::from(lines.index[line][7]) + 1;
            let mut m = 0usize;
            while n < 64 {
                if in_range(self.oam[n * 4 + m]) {
                    lines.overflow[line / 64] |= 1 << (line % 64);
                    break;
                }
                n += 1;
                m = (m + 1) & 3;
            }
        }
        lines.valid = true;
        lines.tall = tall;
    }

    /// Render the loaded sprites into `sprite_row`. Lower OAM indices win, so draw from the
    /// highest slot down.
    fn build_sprite_row(&mut self) {
        let row = &mut self.sprite_row;
        row.fill(0);
        for i in (0..usize::from(self.line_sprite_count)).rev() {
            let s = self.line_sprites[i];
            let tag =
                0x10 | ((s.attr & 3) << 2) | ((s.attr & 0x20) | if i == 0 && self.line_has_sprite0 { 0x40 } else { 0 });
            for off in 0..8u8 {
                let x = usize::from(s.x) + usize::from(off);
                if x >= 256 {
                    break;
                }
                let bit = if s.attr & 0x40 != 0 { off } else { 7 - off };
                let p = ((s.hi >> bit) & 1) << 1 | ((s.lo >> bit) & 1);
                if p != 0 {
                    row[x] = tag | p;
                }
            }
        }
    }

    fn output_pixel(&mut self, x: u16, line: u16) {
        if self.rendering_enabled() {
            let mut bg = 0u8;
            if self.mask & MASK_BG != 0 && (x >= 8 || self.mask & MASK_BG_LEFT != 0) {
                let bit = 15 - u16::from(self.fine_x);
                let b = &self.bg;
                let p = (((b.bg_hi >> bit) & 1) << 1 | ((b.bg_lo >> bit) & 1)) as u8;
                if p != 0 {
                    let a = (((b.at_hi >> bit) & 1) << 1 | ((b.at_lo >> bit) & 1)) as u8;
                    bg = (a << 2) | p;
                }
            }
            let index = self.pixel_index(x, bg);
            let pixel = self.finish_color(self.palette[palette_index(u16::from(index))]);
            self.back.0[usize::from(line) * WIDTH + usize::from(x)] = pixel;
        } else {
            // Rendering off with v pointing into palette RAM shows that colour.
            let color = if self.v & 0x3F00 == 0x3F00 { self.palette[palette_index(self.v)] } else { self.palette[0] };
            let pixel = self.finish_color(color);
            self.back.0[usize::from(line) * WIDTH + usize::from(x)] = pixel;
        }
    }

    /// Apply grayscale and emphasis to a palette RAM value.
    #[inline(always)]
    fn finish_color(&self, color: u8) -> u16 {
        let gray = if self.mask & MASK_GRAYSCALE != 0 { 0x30 } else { 0x3F };
        u16::from(color & gray) | (u16::from(self.mask >> 5) << 6)
    }

    /// Combine a background pixel (4-bit, 0 = transparent) with the sprite row, detecting
    /// sprite 0 hits: the palette index (0-31) of the final pixel. Rendering must be enabled.
    #[inline(always)]
    fn pixel_index(&mut self, x: u16, bg: u8) -> u8 {
        let tag = if self.sprites_shown(x) { self.sprite_row[usize::from(x as u8)] } else { 0 };
        self.mix_sprite(x, bg, tag)
    }

    /// Are sprites drawn at `x` on this line?
    #[inline(always)]
    fn sprites_shown(&self, x: u16) -> bool {
        self.line_sprite_count != 0 && self.mask & MASK_SPRITES != 0 && (x >= 8 || self.mask & MASK_SPRITE_LEFT != 0)
    }

    /// Priority between background pixel `bg` and the sprite row `tag` at `x` (0: no sprite
    /// pixel), detecting sprite 0 hits: the palette index of the final pixel.
    #[inline(always)]
    fn mix_sprite(&mut self, x: u16, bg: u8, tag: u8) -> u8 {
        if tag & 0x40 != 0 && bg != 0 && x != 255 {
            self.status |= STATUS_SPRITE0;
        }
        sprite_priority(bg, tag)
    }

    // ------------------------------------------------------------------ PPU memory

    /// Pattern-table byte at `addr` ($0000-$1FFF), wherever the board maps it.
    #[inline]
    fn pattern_read(&self, mapper: &mut Mapper, addr: u16) -> u8 {
        match mapper {
            Mapper::Namco163(m) => m.pattern_read(addr, &self.vram),
            _ => mapper.ppu_read(addr),
        }
    }

    /// Nametable byte at `addr` ($2000-$3EFF), wherever the board maps it.
    fn nt_read(&self, mapper: &Mapper, addr: u16) -> u8 {
        match mapper.nametable(addr >> 10) {
            Nametable::Ciram(page) => self.vram[usize::from(page) * 0x400 + usize::from(addr & 0x03FF)],
            Nametable::Board => mapper.nt_read(addr),
        }
    }

    fn read_vram(&mut self, mapper: &mut Mapper, addr: u16) -> u8 {
        let addr = addr & 0x3FFF;
        match addr {
            0x0000..=0x1FFF => self.pattern_read(mapper, addr),
            0x2000..=0x3EFF => self.nt_read(mapper, addr),
            _ => self.palette[palette_index(addr)],
        }
    }

    fn write_vram(&mut self, mapper: &mut Mapper, addr: u16, value: u8) {
        let addr = addr & 0x3FFF;
        match addr {
            0x0000..=0x1FFF => match mapper {
                Mapper::Namco163(m) => m.pattern_write(addr, value, &mut self.vram),
                _ => mapper.ppu_write(addr, value),
            },
            0x2000..=0x3EFF => match mapper.nametable(addr >> 10) {
                Nametable::Ciram(page) => self.vram[usize::from(page) * 0x400 + usize::from(addr & 0x03FF)] = value,
                Nametable::Board => mapper.nt_write(addr, value),
            },
            _ => self.palette[palette_index(addr)] = value & 0x3F,
        }
    }

    /// Side-effect-free read of the PPU address space.
    pub fn peek_vram(&self, mapper: &Mapper, addr: u16) -> u8 {
        let addr = addr & 0x3FFF;
        match addr {
            0x0000..=0x1FFF => match mapper {
                Mapper::Namco163(m) => m.pattern_read(addr, &self.vram),
                _ => mapper.ppu_peek(addr),
            },
            0x2000..=0x3EFF => self.nt_read(mapper, addr),
            _ => self.palette[palette_index(addr)],
        }
    }

    /// Debugger write to the PPU address space.
    pub fn poke_vram(&mut self, mapper: &mut Mapper, addr: u16, value: u8) {
        self.write_vram(mapper, addr, value);
        self.forget_status_forecast();
    }

    /// Palette RAM (32 bytes) as stored. The slots at $10, $14, $18 and $1C are never written
    /// (the entries of those addresses are in the slots at $00, $04, $08 and $0C), and no
    /// pixel shows them, so they keep the power-up values. For the entry an address shows,
    /// use [`Ppu::peek_vram`] at $3F00 plus the offset.
    pub fn palette_ram(&self) -> &[u8; 32] {
        &self.palette
    }

    // ------------------------------------------------------------------ CPU interface

    fn in_render_period(&self) -> bool {
        self.rendering_enabled() && (self.scanline < HEIGHT as u16 || self.scanline == self.prerender_line)
    }

    fn increment_v_after_access(&mut self) {
        if self.in_render_period() {
            // $2007 access during rendering bumps coarse X and Y simultaneously.
            self.increment_coarse_x();
            self.increment_y();
        } else {
            self.v = self.v_incremented();
        }
    }

    /// `v` after an access to $2007 outside the rendering period.
    fn v_incremented(&self) -> u16 {
        (self.v + if self.ctrl & CTRL_INC32 != 0 { 32 } else { 1 }) & 0x7FFF
    }

    /// CPU read of $2000–$2007 (the PPU must already be caught up).
    pub fn read_register(&mut self, reg: u16, mapper: &mut Mapper) -> u8 {
        let (value, driven) = match reg & 7 {
            2 => {
                let r = (self.status & 0xE0) | (self.latch() & 0x1F);
                self.status &= !STATUS_VBLANK;
                self.w = false;
                if self.scanline == self.vblank_line && self.dot == 1 {
                    // Read one dot before the flag would be set.
                    self.suppress_vblank = true;
                }
                self.update_nmi();
                (r, 0xE0)
            }
            4 => {
                let v = self.oam[usize::from(self.oam_addr)];
                (if self.oam_addr & 3 == 2 { v & 0xE3 } else { v }, 0xFF)
            }
            7 => {
                let addr = self.v & 0x3FFF;
                self.bus_follows_v(mapper);
                let r = if addr >= 0x3F00 {
                    // The palette answers from inside the PPU, while the buffer takes what the
                    // cartridge puts on the bus at $3Fxx: on most boards the nametable at
                    // $2Fxx, but boards that decode PPU A12 (TxSROM, mappers 95 and 207) can
                    // map another one there, and on mapper 77 nothing answers.
                    self.read_buffer = self.nt_read(mapper, addr);
                    ((self.palette[palette_index(addr)] & 0x3F) | (self.latch() & 0xC0), 0x3F)
                } else {
                    let r = self.read_buffer;
                    self.read_buffer = self.read_vram(mapper, addr);
                    (r, 0xFF)
                };
                mapper.ppu_data_read();
                self.increment_v_after_access();
                self.bus_follows_v(mapper);
                r
            }
            _ => (self.latch(), 0),
        };
        self.drive_latch(driven, value);
        value
    }

    /// Current I/O latch value with undriven bits decayed.
    fn latch(&mut self) -> u8 {
        /// Frames a floating bit keeps its value (about 600 ms on hardware).
        const DECAY_FRAMES: u64 = 36;
        for bit in 0..8 {
            if self.frame.saturating_sub(self.latch_stamp[bit]) > DECAY_FRAMES {
                self.io_latch &= !(1 << bit);
            }
        }
        self.io_latch
    }

    /// Drive the bits in `mask` of the I/O latch with `value`, refreshing their decay timers.
    fn drive_latch(&mut self, mask: u8, value: u8) {
        self.io_latch = (self.io_latch & !mask) | (value & mask);
        for bit in 0..8 {
            if mask & (1 << bit) != 0 {
                self.latch_stamp[bit] = self.frame;
            }
        }
    }

    /// Side-effect-free view of a register.
    pub fn peek_register(&self, reg: u16) -> u8 {
        match reg & 7 {
            2 => (self.status & 0xE0) | (self.io_latch & 0x1F),
            4 => self.oam[usize::from(self.oam_addr)],
            7 => self.read_buffer,
            _ => self.io_latch,
        }
    }

    /// Can the CPU write `value` to `reg` before the PPU is caught up to the write, as the dots up
    /// to it do the same after it, and it does the same before them? The caller sees to it that the
    /// write comes before the line of the PPU's next event ([`Ppu::next_event_time`]).
    ///
    /// In vblank, and with rendering off, the PPU neither fetches nor uses the registers, but for
    /// $2000 and $2001, and the addresses that an access moves. With rendering off, the visible
    /// lines show the backdrop, or the palette entry that `v` points to. And a board that
    /// watches A12 learns the dot of a change.
    ///
    /// Of the writes to $2007 of 79 games, 99.5% can. Catching the PPU up to each took a third of
    /// the time of the frames in which High Speed clears VRAM, with rendering off, and with the
    /// writes of OAM DMA it took the 79 games 3% of theirs.
    ///
    /// Never on the dot-by-dot path, which serves as the reference for this too.
    #[inline]
    pub fn write_can_go_first(&self, reg: u16, value: u8, mapper: &Mapper) -> bool {
        // Where the write leaves `v`, if it may move it.
        let moved = match reg & 7 {
            0 | 1 => return false,
            6 if self.w => Some(self.t & 0x7F00 | u16::from(value)),
            7 => Some(self.v_incremented()),
            _ => None,
        };
        let shown = |v: u16| v & 0x3F00 == 0x3F00;
        let unseen = (self.vblank_line..self.prerender_line).contains(&self.scanline)
            || !self.rendering_enabled() && moved.is_none_or(|v| !shown(self.v) && !shown(v));
        let a12_stays = |v: u16| mapper.a12_stays(v & 0x1000 != 0);
        self.fast_path && unseen && moved.is_none_or(|v| a12_stays(self.v) && a12_stays(v))
    }

    /// CPU write of $2000–$2007 (the PPU must already be caught up, unless
    /// [`Ppu::write_can_go_first`]).
    pub fn write_register(&mut self, reg: u16, value: u8, mapper: &mut Mapper) {
        self.drive_latch(0xFF, value);
        self.forget_status_forecast();
        match reg & 7 {
            0 => {
                self.ctrl = value;
                self.t = (self.t & !0x0C00) | (u16::from(value & 3) << 10);
                self.update_nmi();
            }
            1 => self.mask = value,
            3 => self.oam_addr = value,
            4 => {
                if self.in_render_period() {
                    // Writes during rendering only bump the high 6 bits of OAMADDR.
                    self.oam_addr = self.oam_addr.wrapping_add(4);
                } else {
                    self.write_oam(value);
                }
            }
            5 => {
                if !self.w {
                    self.t = (self.t & !0x001F) | u16::from(value >> 3);
                    self.fine_x = value & 7;
                } else {
                    self.t = (self.t & !0x73E0) | (u16::from(value & 7) << 12) | (u16::from(value & 0xF8) << 2);
                }
                self.w = !self.w;
            }
            6 => {
                if !self.w {
                    self.t = (self.t & 0x00FF) | (u16::from(value & 0x3F) << 8);
                } else {
                    self.t = (self.t & 0x7F00) | u16::from(value);
                    self.v = self.t;
                    self.bus_follows_v(mapper);
                }
                self.w = !self.w;
            }
            7 => {
                let addr = self.v & 0x3FFF;
                self.bus_follows_v(mapper);
                self.write_vram(mapper, addr, value);
                self.increment_v_after_access();
                self.bus_follows_v(mapper);
            }
            // $2002 is read-only; the write only lands on the I/O latch.
            _ => {}
        }
    }

    /// Repeat a write of `value` to $2007 up to `n` times, as long as the PPU need not be caught up
    /// to the writes ([`Ppu::write_can_go_first`], on whose caller's terms the last of them has to
    /// be), and return how often. All of them go to one 4 KiB page of the PPU's addresses and leave
    /// `v` there, and none that starts below the palette reaches it, so that what goes for the first
    /// goes for the others.
    pub fn repeat_data_write(&mut self, value: u8, n: u64, mapper: &mut Mapper) -> u64 {
        if !self.write_can_go_first(7, value, mapper) {
            return 0;
        }
        let step = if self.ctrl & CTRL_INC32 != 0 { 32 } else { 1 };
        let first = self.v & 0x3FFF;
        let last = if (0x3000..0x3F00).contains(&first) { 0x3EFF } else { first | 0x0FFF };
        let n = n.min(u64::from((last - first) / step)) as u16;
        for i in 0..n {
            self.write_vram(mapper, first + i * step, value);
        }
        self.v += n * step;
        if n > 0 {
            // The first write may have been the last of the frame before.
            self.drive_latch(0xFF, value);
        }
        n.into()
    }

    /// Store one byte at OAMADDR and advance it (also used by OAM DMA).
    pub fn write_oam(&mut self, value: u8) {
        let v = if self.oam_addr & 3 == 2 { value & 0xE3 } else { value };
        self.oam[usize::from(self.oam_addr)] = v;
        self.oam_addr = self.oam_addr.wrapping_add(1);
        self.oam_changed();
    }

    /// Debugger write to OAM (no attribute masking, OAMADDR unchanged).
    pub fn poke_oam(&mut self, index: u8, value: u8) {
        self.oam[usize::from(index)] = value;
        self.oam_changed();
    }

    fn oam_changed(&mut self) {
        self.oam_gen = self.oam_gen.wrapping_add(1);
        self.sprite_lines.valid = false;
        self.forget_status_forecast();
    }

    /// Object attribute memory (64 sprites × 4 bytes).
    pub fn oam(&self) -> &[u8] {
        &self.oam
    }
}

fn default_true() -> bool {
    true
}

fn empty_sprite_row() -> Box<[u8; 256]> {
    Box::new([0; 256])
}

/// The first x of a sprite at `sx` with attributes `attr` whose pixel is opaque in the row
/// `pixels` (pattern planes ORed) and `shown`.
fn first_opaque_pixel(sx: u8, attr: u8, pixels: u8, shown: impl Fn(u16) -> bool) -> Option<u16> {
    (0..8u16).map(|off| (off, u16::from(sx) + off)).take_while(|&(_, x)| x < 256).find_map(|(off, x)| {
        let bit = if attr & 0x40 != 0 { off } else { 7 - off };
        (pixels >> bit & 1 != 0 && shown(x)).then_some(x)
    })
}

/// Palette RAM index with the $3F10/$3F14/$3F18/$3F1C mirrors folded down.
#[inline]
fn palette_index(addr: u16) -> usize {
    let i = usize::from(addr & 0x1F);
    if i & 0x13 == 0x10 { i & 0x0F } else { i }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::Cartridge;
    use crate::clock::ConsoleRegion;

    #[test]
    fn dots_of_every_region() {
        for region in [ConsoleRegion::Ntsc, ConsoleRegion::Pal, ConsoleRegion::Dendy] {
            let timing = region.params();
            let ppu = Ppu::new(&timing);
            for ticks in (0..100).chain((1 << 32) - 50..(1 << 32) + 50).chain(1 << 45..(1 << 45) + 50) {
                assert_eq!(ppu.dots(ticks), ticks / timing.ppu_divider, "{region:?}: {ticks}");
            }
        }
    }

    /// Sprite evaluation as it was before the per-line lists: scan all 64 sprites. Returns the
    /// selected sprites, sprite 0 and the overflow flag.
    fn evaluate_by_scan(ppu: &Ppu, line: u16) -> (Vec<SpriteSlot>, bool, bool) {
        let height: u16 = if ppu.ctrl & CTRL_SPRITE_16 != 0 { 16 } else { 8 };
        let in_range = |y: u8| line.wrapping_sub(u16::from(y)) < height;
        let (mut sprites, mut sprite0, mut overflow) = (Vec::new(), false, false);
        let mut n = 0usize;
        while n < 64 && sprites.len() < 8 {
            let y = ppu.oam[n * 4];
            if in_range(y) {
                let attr = ppu.oam[n * 4 + 2];
                let mut row = (line - u16::from(y)) as u8;
                if attr & 0x80 != 0 {
                    row = (height as u8 - 1) - row;
                }
                sprites.push(SpriteSlot { x: ppu.oam[n * 4 + 3], attr, lo: 0, hi: 0, row, tile: ppu.oam[n * 4 + 1] });
                sprite0 |= n == 0;
            }
            n += 1;
        }
        let mut m = 0usize;
        while n < 64 {
            if in_range(ppu.oam[n * 4 + m]) {
                overflow = true;
                break;
            }
            n += 1;
            m = (m + 1) & 3;
        }
        (sprites, sprite0, overflow)
    }

    /// The per-line sprite lists must select what scanning OAM for every line selects,
    /// including the overflow bug, and follow OAM writes and sprite height changes.
    #[test]
    fn sprite_lists_match_scanning_oam() {
        let mut seed = 0x2545_F491u32;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut ppu = Ppu::new(&ConsoleRegion::Ntsc.params());
        let (mut full, mut overflows) = (0, 0);
        for round in 0..200 {
            // Crowd the sprites into a few lines now and then to reach eight per line.
            let spread = [256, 64, 24][round % 3];
            for i in 0..256u16 {
                ppu.oam_addr = i as u8;
                let v = if i % 4 == 0 { (rand() % spread) as u8 } else { rand() as u8 };
                ppu.write_oam(v);
            }
            // Alternate the order so that each round starts with the height the previous one
            // ended with: the new OAM alone must invalidate the lists.
            let heights = if round % 2 == 0 { [false, true, true] } else { [true, false, false] };
            for (pass, tall) in heights.into_iter().enumerate() {
                ppu.ctrl = if tall { CTRL_SPRITE_16 } else { 0 };
                if pass == 2 {
                    // A few single writes (moving sprites) without a height change.
                    for _ in 0..4 {
                        ppu.oam_addr = (rand() % 64 * 4) as u8;
                        ppu.write_oam((rand() % spread) as u8);
                    }
                }
                for line in 0..HEIGHT as u16 {
                    let (sprites, sprite0, overflow) = evaluate_by_scan(&ppu, line);
                    ppu.status = 0;
                    ppu.evaluate_sprites(line);
                    let count = usize::from(ppu.next_sprite_count);
                    assert_eq!(ppu.next_sprites[..count], sprites[..], "round {round}, tall {tall}, line {line}");
                    assert_eq!(ppu.next_has_sprite0, sprite0, "round {round}, line {line}");
                    assert_eq!(ppu.status & STATUS_OVERFLOW != 0, overflow, "round {round}, line {line}");
                    full += usize::from(count == 8);
                    overflows += usize::from(overflow);
                }
            }
        }
        assert!(full > 1000 && overflows > 1000, "{full} full lines, {overflows} overflows");
    }

    /// The table-driven expansion against the per-bit formula, for every pattern byte pair,
    /// that of a loaded tile against it, and the colours the pair table gives those pixels.
    #[test]
    fn bg_pixels_match_the_per_bit_formula() {
        let colors: [u16; 16] = std::array::from_fn(|i| 0x100 + i as u16 * 7);
        let table = BgPairs::new(colors);
        for lo in 0..=255u8 {
            for hi in 0..=255u8 {
                let (alo, ahi) = (lo.rotate_left(3) ^ hi, hi.wrapping_mul(29) ^ 0x5A);
                for at in 0..4u8 {
                    let fill = |bit: u8| if at & bit != 0 { 0xFF } else { 0 };
                    assert_eq!(tile_pixels(lo, hi, at), bg_pixels(lo, hi, fill(1), fill(2)), "loaded tile, at {at}");
                }
                let pixels = bg_pixels(lo, hi, alo, ahi);
                let got = opaque_pixels(pixels).to_le_bytes();
                let raw = pixels.to_le_bytes();
                for (j, &g) in got.iter().enumerate() {
                    let bit = 7 - j;
                    let p = ((hi >> bit) & 1) << 1 | ((lo >> bit) & 1);
                    let want = if p == 0 { 0 } else { ((ahi >> bit) & 1) << 3 | ((alo >> bit) & 1) << 2 | p };
                    assert_eq!(g, want, "lo {lo:02X} hi {hi:02X} alo {alo:02X} ahi {ahi:02X} pixel {j}");
                    let pair = table.pairs[usize::from(raw[j & !1] | raw[j | 1] << 4)];
                    let color = if j & 1 == 0 { pair as u16 } else { (pair >> 16) as u16 };
                    assert_eq!(color, colors[usize::from(want)], "colour of pixel {j}");
                }
            }
        }
    }

    /// [`Ppu::line_colors`] does not map the palette entries that mirror others, as pixels
    /// never take them: any background pixel against any sprite row entry.
    #[test]
    fn no_pixel_takes_a_mirrored_palette_entry() {
        for bg in 0..16u8 {
            for tag in 0..=255u8 {
                let index = sprite_priority(bg, tag) & 0x1F;
                assert_eq!(usize::from(index), palette_index(u16::from(index)), "bg {bg:X} tag {tag:02X}");
            }
        }
    }

    /// The effect of a line from its masks against every fetch of [`BUS_FETCH`] through the
    /// filter (dot by dot, so it does not rely on [`BUS_CHANGES`] either), for every pattern
    /// table choice and a range of filter states.
    #[test]
    fn a12_line_effect_matches_the_fetches() {
        for min_low in [0, 1, 3, 4, 5, 6, 10, 12, 13, 16, 20, 21, 30, 100, 400] {
            for bg in [false, true] {
                for sprites in 0..=255u8 {
                    for start_high in [false, true] {
                        for since_fall in [0, 1, 2, 4, 5, 9, 10, 11, 15, 16, 30, 1000] {
                            let (mut high, mut fall, mut rises, mut falls) = (start_high, None, Vec::new(), 0);
                            for dot in 0..DOTS {
                                let Some(level) = BUS_FETCH[usize::from(dot)].a12(bg, sprites) else { continue };
                                if level == high {
                                    continue;
                                }
                                high = level;
                                if !level {
                                    fall = Some(dot);
                                    falls += 1;
                                } else if fall.map_or(since_fall + u64::from(dot), |f| u64::from(dot - f)) >= min_low {
                                    rises.push(dot);
                                }
                            }
                            assert!(!high, "lines end low");
                            let effect = A12Line::new(bg, sprites).effect(start_high, since_fall, min_low);
                            let what = format!(
                                "min_low {min_low}, bg {bg}, sprites {sprites:08b}, high {start_high}, \
                                 since_fall {since_fall}"
                            );
                            assert_eq!((effect.counted, effect.fall), (rises.len() as u32, fall), "{what}");
                            assert_eq!(effect.falls, falls, "{what}");
                            let dots: Vec<u16> = (0..effect.counted).map(|n| effect.counted_rise(n)).collect();
                            assert_eq!(dots, rises, "{what}");
                        }
                    }
                }
            }
        }
    }

    /// The level a span reads from the mask is the fetch's, and the changes it replays are those
    /// of the list between its dots, for every pattern table choice and pair of dots.
    #[test]
    fn a12_span_lookups_match_the_fetches() {
        for bg in [false, true] {
            for sprites in 0..=255u8 {
                for fetch in BUS_FETCH {
                    if let Some(level) = fetch.a12(bg, sprites) {
                        assert_eq!(a12_levels(bg, sprites) >> fetch.a12_bit() & 1 != 0, level, "{fetch:?}");
                    }
                }
            }
        }
        for a in 0..=DOTS {
            for b in a..=DOTS {
                let listed: Vec<u16> = BUS_CHANGES.iter().map(|&(d, _)| d).filter(|d| (a..b).contains(d)).collect();
                let range = usize::from(CHANGES_BEFORE[usize::from(a)])..usize::from(CHANGES_BEFORE[usize::from(b)]);
                let sliced: Vec<u16> = BUS_CHANGES[range].iter().map(|&(d, _)| d).collect();
                assert_eq!(sliced, listed, "dots {a}..{b}");
            }
        }
    }

    /// [`Ppu::sprite_fetch_a12`] with the sprites of 8x16 lines found in OAM rather than in
    /// `sprite_lines`: the first eight in range, as sprite evaluation selects them.
    fn sprite_fetch_a12_from_oam(ppu: &Ppu, line: u16) -> u8 {
        if line == ppu.scanline && ppu.dot > 257 || ppu.ctrl & CTRL_SPRITE_16 == 0 {
            return ppu.sprite_fetch_a12(line);
        }
        let mut mask = 0xFF;
        if line < HEIGHT as u16 {
            let in_range = ppu.oam.chunks_exact(4).filter(|s| line.wrapping_sub(u16::from(s[0])) < 16);
            for (slot, s) in in_range.take(8).enumerate() {
                if s[1] & 1 == 0 {
                    mask &= !(1 << slot);
                }
            }
        }
        mask
    }

    /// The A12 forecast as it was before whole lines were skipped: every fetch of every line
    /// through the filter, those that repeat the source of the one before them too.
    fn a12_irq_time_per_fetch(ppu: &Ppu, f: &A12Forecast, horizon: u64) -> Option<u64> {
        if !ppu.rendering_enabled() {
            return None;
        }
        let div = ppu.ppu_divider;
        let bg = ppu.ctrl & CTRL_BG_TABLE != 0;
        let (mut high, mut fall, mut left) = (f.high, f.fall, f.clocks);
        let (mut line, mut first, mut odd) = (ppu.scanline, ppu.dot, ppu.odd_frame);
        let skipped = u64::from(ppu.dot == DOTS - 1 && ppu.line_dots() == u64::from(DOTS) - 1);
        let mut line_start = ppu.master / div - u64::from(ppu.dot) + skipped;
        loop {
            let short = line == ppu.prerender_line && ppu.skip_odd_dot && odd;
            if line < HEIGHT as u16 || line == ppu.prerender_line {
                let sprites = if first <= 320 { sprite_fetch_a12_from_oam(ppu, line) } else { 0 };
                for dot in (first..DOTS).filter(|&dot| !(short && dot == DOTS - 2)) {
                    let Some(level) = BUS_FETCH[usize::from(dot)].a12(bg, sprites) else { continue };
                    if level == high {
                        continue;
                    }
                    let t = line_start + u64::from(dot);
                    if (t + 1) * div > horizon {
                        return None;
                    }
                    high = level;
                    if !level {
                        fall = t;
                    }
                    let counted = if f.falls { !level } else { level && t.saturating_sub(fall) >= f.min_low };
                    if counted {
                        left -= 1;
                        if left == 0 {
                            return Some((t + 1) * div);
                        }
                    }
                }
            }
            line_start += if short { u64::from(DOTS) - 1 } else { u64::from(DOTS) };
            if line_start * div >= horizon {
                return None;
            }
            line += 1;
            if line == ppu.scanlines {
                line = 0;
                odd = !odd;
            }
            first = 0;
        }
    }

    /// Skipping whole lines, and taking 8x16 sprites from `sprite_lines`, must not change any
    /// forecast: random PPU states (position, pattern tables, sprite size, OAM, sprite lists
    /// out of date or built for the other size, NTSC/PAL) and filter states, against the
    /// per-fetch replay with sprites found in OAM.
    #[test]
    fn a12_forecast_matches_the_per_fetch_replay() {
        let mut seed = 0x9E37_79B9u32;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut found = 0;
        for case in 0..20_000 {
            let region = if case % 4 == 3 { ConsoleRegion::Pal } else { ConsoleRegion::Ntsc };
            let mut ppu = Ppu::new(&region.params());
            ppu.ctrl = rand() as u8 & (CTRL_BG_TABLE | CTRL_SPRITE_TABLE | CTRL_SPRITE_16);
            ppu.mask = [MASK_BG | MASK_SPRITES, MASK_BG, MASK_SPRITES][case % 3];
            for b in ppu.oam.iter_mut() {
                *b = rand() as u8;
            }
            ppu.evaluate_sprites(rand() as u16 % HEIGHT as u16);
            // The forecast brings the sprite lists up to date itself: lists out of date, built
            // for the other size, without `a12`, or with `a12` of other sprites.
            match rand() % 4 {
                0 => ppu.sprite_lines.valid = false,
                1 => ppu.build_sprite_lines(ppu.ctrl & CTRL_SPRITE_16 == 0),
                2 => {}
                _ => {
                    ppu.update_sprite_a12();
                    ppu.poke_oam(rand() as u8, rand() as u8);
                }
            }
            ppu.scanline = (rand() % u32::from(ppu.scanlines)) as u16;
            ppu.dot = (rand() % u32::from(DOTS)) as u16;
            ppu.odd_frame = rand() & 1 != 0;
            if case % 8 == 0 {
                // The end of the pre-render line, whose dot 339 is skipped in some frames.
                ppu.scanline = ppu.prerender_line;
                ppu.dot = [336, 337, 338, 340][(rand() % 4) as usize];
            }
            ppu.master = ppu.ppu_divider * (1_000_000 + u64::from(rand() % 1_000_000));
            let now = ppu.master / ppu.ppu_divider;
            let f = A12Forecast {
                high: rand() & 1 != 0,
                fall: now - u64::from(rand() % 400),
                min_low: [10, 3, 16][(rand() % 3) as usize],
                falls: case % 5 == 4,
                clocks: 1 + rand() % if case % 8 == 0 { 3 } else { 300 },
            };
            let horizon = ppu.master + ppu.ppu_divider * u64::from(rand() % 200_000);
            let want = a12_irq_time_per_fetch(&ppu, &f, horizon);
            assert_eq!(ppu.a12_irq_time(&f, horizon), want, "case {case}: {f:?}, horizon {horizon}");
            found += usize::from(want.is_some());
        }
        // Most cases must actually find the IRQ, or the comparison proves little.
        assert!(found > 10_000, "{found}");
    }

    fn mapper() -> Mapper {
        let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
        img.resize(16, 0);
        img.resize(16 + 0x4000 + 0x2000, 0);
        Mapper::new(&Cartridge::from_bytes(&img).unwrap()).unwrap()
    }

    #[test]
    fn palette_mirrors() {
        assert_eq!(palette_index(0x3F10), 0x00);
        assert_eq!(palette_index(0x3F14), 0x04);
        assert_eq!(palette_index(0x3F11), 0x11);
        assert_eq!(palette_index(0x3F2C), 0x0C);
    }

    /// With rendering off from power-on, the first frame shows the power-up colour at $3F00.
    #[test]
    fn power_up_frame_shows_the_power_up_backdrop() {
        let timing = ConsoleRegion::Ntsc.params();
        let mut ppu = Ppu::new(&timing);
        let mut m = mapper();
        while !ppu.frame_ready {
            let t = ppu.next_event_time();
            ppu.run_until(t, &mut m);
        }
        let backdrop = ppu.finish_color(POWER_UP_PALETTE[0]);
        assert_eq!(backdrop, 0x09);
        assert!(ppu.frame_buffer().iter().all(|&p| p == backdrop));
    }

    #[test]
    fn vblank_timing_and_frame_length() {
        let timing = ConsoleRegion::Ntsc.params();
        let mut ppu = Ppu::new(&timing);
        let mut m = mapper();
        let t = ppu.next_event_time();
        // (241, 1) is the 241*341 + 2nd dot from power-on.
        assert_eq!(t, (241 * 341 + 2) * 4);
        ppu.run_until(t - 1, &mut m);
        assert_eq!(ppu.status & STATUS_VBLANK, 0);
        ppu.run_until(t, &mut m);
        assert_ne!(ppu.status & STATUS_VBLANK, 0);
        assert!(ppu.frame_ready);
        // Next event: vblank end at the pre-render line, dot 1.
        assert_eq!(ppu.next_event_time(), t + 20 * 341 * 4);
    }

    #[test]
    fn odd_frames_are_shorter_with_rendering() {
        let timing = ConsoleRegion::Ntsc.params();
        let mut ppu = Ppu::new(&timing);
        let mut m = mapper();
        ppu.mask = MASK_BG;
        let mut last = 0;
        let mut lengths = Vec::new();
        for _ in 0..4 {
            // Run to the next vblank start.
            loop {
                let t = ppu.next_event_time();
                ppu.run_until(t, &mut m);
                if ppu.frame_ready {
                    ppu.frame_ready = false;
                    break;
                }
            }
            lengths.push(ppu.master / 4 - last);
            last = ppu.master / 4;
        }
        assert_eq!(&lengths[1..], &[89342, 89341, 89342]);
    }

    #[test]
    fn scroll_registers() {
        let timing = ConsoleRegion::Ntsc.params();
        let mut ppu = Ppu::new(&timing);
        let mut m = mapper();
        // Example from the nesdev scrolling page.
        ppu.write_register(0, 0x00, &mut m);
        ppu.read_register(2, &mut m);
        ppu.write_register(5, 0x7D, &mut m);
        assert_eq!((ppu.t, ppu.fine_x), (0x000F, 5));
        ppu.write_register(5, 0x5E, &mut m);
        assert_eq!(ppu.t, 0x616F);
        ppu.write_register(6, 0x3D, &mut m);
        assert_eq!(ppu.t, 0x3D6F);
        ppu.write_register(6, 0xF0, &mut m);
        assert_eq!((ppu.t, ppu.v), (0x3DF0, 0x3DF0));
    }

    #[test]
    fn ppudata_read_buffer() {
        let timing = ConsoleRegion::Ntsc.params();
        let mut ppu = Ppu::new(&timing);
        let mut m = mapper();
        ppu.write_register(6, 0x20, &mut m);
        ppu.write_register(6, 0x00, &mut m);
        ppu.write_register(7, 0xAB, &mut m);
        ppu.write_register(7, 0xCD, &mut m);
        ppu.write_register(6, 0x20, &mut m);
        ppu.write_register(6, 0x00, &mut m);
        let _stale = ppu.read_register(7, &mut m);
        assert_eq!(ppu.read_register(7, &mut m), 0xAB);
        assert_eq!(ppu.read_register(7, &mut m), 0xCD);
        // Horizontal mirroring: $2400 mirrors $2000.
        assert_eq!(ppu.peek_vram(&m, 0x2401), 0xCD);
    }

    #[test]
    fn sprite_row_is_rebuilt_after_deserializing() {
        let mut ppu = Ppu::new(&ConsoleRegion::Ntsc.params());
        ppu.line_sprites[0] = SpriteSlot { x: 100, attr: 0x41, lo: 0xF0, hi: 0x0F, row: 0, tile: 0 };
        ppu.line_sprite_count = 1;
        ppu.line_has_sprite0 = true;
        ppu.build_sprite_row();
        let mut loaded: Ppu = postcard::from_bytes(&postcard::to_allocvec(&ppu).unwrap()).unwrap();
        loaded.rebuild_after_load();
        assert!(ppu.sprite_row.iter().any(|&p| p != 0));
        assert_eq!(loaded.sprite_row, ppu.sprite_row);
    }

    /// Empty sprite slots fetch tile $FF as the $FF bytes of secondary OAM give it: flipped,
    /// at the row of Y = $FF. With 8x16 sprites that is the top half, tile $FE, on lines 7-14
    /// of every 16 (the lines where the nesdev wiki says the MMC2 switches to its $FE bank).
    #[test]
    fn empty_sprite_slots_fetch_the_row_of_y_ff() {
        let mut ppu = Ppu::new(&ConsoleRegion::Ntsc.params());
        ppu.next_sprite_count = 0;
        for line in 0..240u16 {
            ppu.scanline = line;
            ppu.ctrl = CTRL_SPRITE_16;
            let addr = ppu.sprite_pattern_addr(3);
            let top_half = (7..=14).contains(&(line % 16));
            let want = if top_half { 0x1FE0 + (14 - line % 16) } else { 0x1FF0 + (7 - (line + 1) % 16) };
            assert_eq!(addr, want, "8x16, line {line}");
            ppu.ctrl = CTRL_SPRITE_TABLE;
            assert_eq!(ppu.sprite_pattern_addr(3), 0x1FF0 + (7 - (line + 1) % 8), "8x8, line {line}");
        }
    }
}
