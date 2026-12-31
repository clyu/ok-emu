//! The GPU: its commands, VRAM, and the picture that it sends to the screen.
//!
//! A command draws as soon as its last word has come. What it takes the hardware is kept as the
//! time at which the GPU is ready again, which its status shows and DMA waits for.

pub mod raster;
pub mod timing;

use std::io;

use serde::{Deserialize, Serialize};

use self::raster::{Span, Style, Vertex, to_15};
use self::timing::Video;
use crate::counters::GpuCounters;

/// VRAM's size in halfwords, a dot each in the frame buffers.
pub const WIDTH: usize = 1024;
pub const HEIGHT: usize = 512;

/// The most dots of a line of the picture,
pub const MAX_COLUMNS: usize = 640;
/// and its most lines: those of a PAL field, twice.
pub const MAX_ROWS: usize = 576;
/// Halfwords from a line of [`Gpu::picture`] to the next: a dot of 24 bits has two.
pub const STRIDE: usize = 2 * MAX_COLUMNS;

/// Lines that a picture shows without interlacing, for NTSC and for PAL,
pub const ROWS: [u32; 2] = [240, 288];
/// and the field's line that is the first of them.
const FIRST_ROW: [u32; 2] = [16, 20];

/// What the next word to GP0 is.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Expect {
    /// A command, or a parameter of the one in the buffer.
    #[default]
    Command,
    /// The next point of a line of several, until the end code.
    Polyline,
    /// Two dots for VRAM.
    Image(Transfer),
}

/// A copy between VRAM and the processor under way.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Transfer {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    /// Dots copied.
    done: u32,
}

impl Transfer {
    fn new(at: u32, size: u32) -> Self {
        let (width, height) = copy_size(size);
        Self { x: at & 0x3FF, y: at >> 16 & 0x1FF, width, height, done: 0 }
    }

    /// Where in VRAM the next dot is.
    fn next(&mut self) -> usize {
        let (line, x) = self.place();
        self.done += 1;
        line + x
    }

    /// Where in VRAM the line of the next dot starts, and which of its dots that is.
    fn place(&self) -> (usize, usize) {
        let (line, x, _) = self.run(1);
        (line, x)
    }

    /// [`Transfer::place`], and how many of the next `most` dots lie behind each other: up to the end
    /// of the copy's line, or of VRAM's, at which it goes on at its start.
    #[inline(always)]
    fn run(&self, most: usize) -> (usize, usize, usize) {
        // The processor's words come one by one, and a division takes as long as the rest of one's way.
        // Most images are as wide as a power of two.
        let row = match self.width {
            width if width.is_power_of_two() => self.done >> width.trailing_zeros(),
            width => self.done / width,
        };
        let column = self.done - row * self.width;
        let (x, y) = ((self.x + column) as usize % WIDTH, (self.y + row) as usize % HEIGHT);
        (y * WIDTH, x, most.min((self.width - column) as usize).min(WIDTH - x))
    }

    fn ended(&self) -> bool {
        self.done >= self.width * self.height
    }

    fn words_left(&self) -> u32 {
        (self.width * self.height - self.done).div_ceil(2)
    }
}

/// The size of a copy, of which 0 is the most.
fn copy_size(size: u32) -> (u32, u32) {
    ((size & 0xFFFF).wrapping_sub(1) % 0x400 + 1, (size >> 16).wrapping_sub(1) % 0x200 + 1)
}

/// The texture page and window, and the colours of the last colour table used, which the GPU
/// keeps: writes to VRAM do not change them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Texture {
    /// The page's first halfword and line.
    page: (usize, usize),
    /// 0, 1 or 2 and 3: 4, 8 or 16 bits a texel.
    depth: u8,
    window_and: (u8, u8),
    window_or: (u8, u8),
    #[serde(with = "crate::arrays::items")]
    clut: [u16; 256],
    /// What was loaded: the table's place, and the number of its colours above. `u32::MAX` if
    /// nothing.
    clut_key: u32,
}

/// The GPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Gpu {
    #[serde(with = "crate::arrays::halfwords")]
    pub vram: Box<[u16; WIDTH * HEIGHT]>,
    pub video: Video,

    /// The words of the command that is coming in, and how many it has.
    buffer: [u32; 12],
    received: u8,
    expect: Expect,
    /// The style and the last point of a line of several.
    polyline: (u32, u32, u32),
    /// The copy to the processor under way.
    reading: Option<Transfer>,
    /// What GP0 reads when nothing is copied.
    latch: u32,
    /// The cycle at which what it draws is done.
    busy_until: u64,

    /// GP0's $E1 to $E6 as they were written, for reading back.
    settings: [u32; 6],
    texture: Texture,
    /// The drawing area: left, top, right and bottom, all included.
    area: (i32, i32, i32, i32),
    offset: (i32, i32),
    blend_mode: u8,
    dither: bool,
    draw_to_display: bool,
    /// Rectangles read their texture from right to left, from bottom to top.
    flip: (bool, bool),
    /// Bit 15, if it is set in every dot drawn, and if dots that have it are left as they are.
    mask_set: u16,
    mask_check: u16,

    /// GP1's $09 lets $E1 and polygons turn textures off.
    textures_can_be_off: bool,
    /// GP1's $08 as it was written.
    mode: u32,
    display_off: bool,
    pub dma_direction: u32,
    pub irq: bool,
    /// The first dot shown, in VRAM.
    origin: (u32, u32),
    /// GP1's $06 as it was written.
    range: u32,
    /// The field shown is that of the frame buffer's odd lines.
    shows_odd_lines: bool,

    /// The picture shown last. The lines of the one that is being shown go over it if nobody looks at it before
    /// it has them all,
    #[serde(skip, default = "blank_picture")]
    front: Box<[u16]>,
    /// and else into a copy, which then takes its place.
    #[serde(skip, default = "blank_picture")]
    back: Box<[u16]>,
    /// Nobody looks at the picture until the next one is done.
    #[serde(skip)]
    unseen: bool,
    /// The picture that is being shown is in the copy.
    #[serde(skip)]
    apart: bool,
    size: Size,
    drawing: Size,
    /// Pictures finished.
    pub frames: u64,
    /// Room for those of a primitive.
    #[serde(skip, default = "raster::no_spans")]
    spans: Box<[Span]>,
    #[serde(skip)]
    pub counters: GpuCounters,
}

/// The bit of $E1 that turns textures off.
const TEXTURES_OFF: u32 = 1 << 11;

/// The size of a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
    /// A dot has 24 bits, in two halfwords, red and green in the first.
    pub deep: bool,
}

impl Size {
    /// The halfwords of a line.
    fn halfwords(self) -> usize {
        self.width as usize * if self.deep { 2 } else { 1 }
    }
}

const SIZE: Size = Size { width: 320, height: ROWS[0], deep: false };

fn blank_picture() -> Box<[u16]> {
    vec![0; STRIDE * MAX_ROWS].into()
}

/// The mean cost of drawing, in parts of 256 of a cycle, as programs measured it on a console.
mod cost {
    pub const PART: u32 = 256;
    /// A dot without a texture, and what mixing it with the one behind adds.
    pub const DOT: u32 = 135;
    pub const BLENDED: u32 = 69;
    /// A dot of a rectangle with a texture.
    pub const TEXEL: u32 = 270;
    /// What a dot of a polygon with a texture of 4, 8 and 16 bits a texel costs.
    pub const POLYGON_TEXEL: [u32; 4] = [320, 400, 713, 713];
    /// A dot that is filled, or copied within VRAM.
    pub const FILLED: u32 = 22;
    pub const COPIED: u32 = 343;
    /// Cycles for each line of a primitive,
    pub const LINE: u32 = 2;
    /// and to set one up.
    pub const POLYGON: u32 = 60;
    pub const TEXTURED: u32 = 60;
    pub const SHADED: u32 = 60;
    pub const OTHER: u32 = 16;
}

impl Gpu {
    pub fn new(pal_console: bool) -> Self {
        let mut gpu = Self {
            vram: vec![0; WIDTH * HEIGHT].into_boxed_slice().try_into().expect("its size"),
            video: Video::new(pal_console),
            buffer: [0; 12],
            received: 0,
            expect: Expect::Command,
            polyline: (0, 0, 0),
            reading: None,
            latch: 0,
            busy_until: 0,
            settings: [0; 6],
            texture: Texture {
                page: (0, 0),
                depth: 0,
                window_and: (0xFF, 0xFF),
                window_or: (0, 0),
                clut: [0; 256],
                clut_key: u32::MAX,
            },
            area: (0, 0, 0, 0),
            offset: (0, 0),
            blend_mode: 0,
            dither: false,
            draw_to_display: false,
            flip: (false, false),
            mask_set: 0,
            mask_check: 0,
            textures_can_be_off: false,
            mode: 0,
            display_off: true,
            dma_direction: 0,
            irq: false,
            origin: (0, 0),
            range: 0,
            shows_odd_lines: false,
            front: blank_picture(),
            back: blank_picture(),
            unseen: false,
            apart: false,
            size: SIZE,
            drawing: SIZE,
            frames: 0,
            spans: raster::no_spans(),
            counters: GpuCounters::default(),
        };
        gpu.write_gp1(0);
        gpu
    }

    // ------------------------------------------------------------------ registers

    /// Whether the picture has the lines of two fields.
    fn lines_doubled(&self) -> bool {
        self.mode & 0x24 == 0x24
    }

    /// What GP1 reads at `now`.
    pub fn status(&self, now: u64) -> u32 {
        let e1 = self.settings[0];
        let ready = now >= self.busy_until;
        let idle = ready && self.received == 0 && self.expect == Expect::Command;
        // While a copy into VRAM waits for words, the buffer has room for them.
        let empties = match self.expect {
            Expect::Image(_) => ready,
            _ => idle,
        };
        let mut v = e1 & 0x7FF
            | (self.settings[5] & 3) << 11
            | u32::from(!self.video.interlaced || self.video.odd) << 13
            | (e1 >> 11 & 1) << 15
            | (self.mode >> 6 & 1) << 16
            | (self.mode & 0x3F) << 17
            | u32::from(self.display_off) << 23
            | u32::from(self.irq) << 24
            | u32::from(idle) << 26
            | u32::from(self.reading.is_some()) << 27
            | u32::from(empties) << 28
            | self.dma_direction << 29;
        v |= match self.dma_direction {
            0 => 0,
            1 => u32::from(ready),
            2 => v >> 28 & 1,
            _ => v >> 27 & 1,
        } << 25;
        let odd = if self.lines_doubled() { self.shows_odd_lines } else { self.video.line & 1 != 0 };
        v | u32::from(odd && !self.video.vblank()) << 31
    }

    /// When the GPU has drawn everything that it was sent.
    pub fn busy_until(&self) -> u64 {
        self.busy_until
    }

    /// Reads GP0: dots copied from VRAM, or what GP1 was asked for.
    pub fn read_gp0(&mut self) -> u32 {
        if let Some(t) = &mut self.reading {
            let low = self.vram[t.next()];
            let high = if t.ended() { 0 } else { self.vram[t.next()] };
            self.latch = u32::from(low) | u32::from(high) << 16;
            if t.ended() {
                self.reading = None;
            }
        }
        self.latch
    }

    /// Reads words from GP0 that are fetched together, as those of DMA are.
    pub fn read_all(&mut self, words: &mut [u32]) {
        let copied = self.read_image(words);
        if let Some(&last) = words[..copied].last() {
            self.latch = last;
        }
        words[copied..].fill(self.latch);
    }

    /// Copies words from VRAM if a copy to the processor is under way, up to its end: how many it gave.
    fn read_image(&mut self, words: &mut [u32]) -> usize {
        let Some(t) = &mut self.reading else { return 0 };
        let count = words.len().min(t.words_left() as usize);
        let mut buffer = [0; 128];
        for words in words[..count].chunks_mut(buffer.len() / 2) {
            // The last word may have a dot too many, which is 0.
            let left = (t.width * t.height - t.done) as usize;
            let (mut dots, none) = buffer[..2 * words.len()].split_at_mut(left.min(2 * words.len()));
            none.fill(0);
            while !dots.is_empty() {
                let (line, x, length) = t.run(dots.len());
                let (part, rest) = dots.split_at_mut(length);
                part.copy_from_slice(&self.vram[line + x..][..length]);
                t.done += length as u32;
                dots = rest;
            }
            for (word, dots) in words.iter_mut().zip(buffer.as_chunks().0) {
                let [low, high] = dots.map(u32::from);
                *word = low | high << 16;
            }
        }
        if t.ended() {
            self.reading = None;
        }
        count
    }

    pub fn peek_gp0(&self) -> u32 {
        self.latch
    }

    /// Writes a command to GP1.
    pub fn write_gp1(&mut self, v: u32) {
        match v >> 24 & 0x3F {
            0x00 => {
                self.reset_commands();
                self.irq = false;
                self.display_off = true;
                self.dma_direction = 0;
                self.origin = (0, 0);
                self.set_range(0x200 | (0x200 + 256 * 10) << 12);
                self.video.shown_lines = (0x10, 0x10 + 240);
                self.set_mode(0);
                self.textures_can_be_off = false;
                for command in 0xE1..=0xE6 {
                    self.set(command << 24);
                }
            }
            0x01 => self.reset_commands(),
            0x02 => self.irq = false,
            0x03 => self.display_off = v & 1 != 0,
            0x04 => self.dma_direction = v & 3,
            0x05 => self.origin = (v & 0x3FF, v >> 10 & 0x1FF),
            0x06 => self.set_range(v),
            0x07 => self.video.shown_lines = (v & 0x3FF, v >> 10 & 0x3FF),
            0x08 => self.set_mode(v),
            0x09 => self.textures_can_be_off = v & 1 != 0,
            0x10..=0x1F => match v & 0xF {
                n @ 2..=5 => {
                    self.latch = self.settings[n as usize - 1] & 0xF_FFFF
                        | self.settings[4] & [0, 0x30_0000][usize::from(n == 5)]
                }
                7 => self.latch = 2,
                8 => self.latch = 0,
                _ => {}
            },
            _ => {}
        }
    }

    fn reset_commands(&mut self) {
        self.received = 0;
        self.expect = Expect::Command;
        self.reading = None;
        self.busy_until = 0;
        self.texture.clut_key = u32::MAX;
    }

    fn set_range(&mut self, v: u32) {
        self.range = v;
        self.video.shown = (v & 0xFFF, v >> 12 & 0xFFF);
    }

    fn set_mode(&mut self, v: u32) {
        self.mode = v & 0xFF;
        self.video.pal = v & 8 != 0;
        self.video.interlaced = v & 0x20 != 0;
        self.video.dot = if v & 0x40 != 0 { 7 } else { [10, 8, 5, 4][v as usize & 3] };
    }

    // ------------------------------------------------------------------ commands

    /// Writes a word to GP0 at `now`; whether it requested an interrupt.
    pub fn write_gp0(&mut self, v: u32, now: u64) -> bool {
        match &mut self.expect {
            Expect::Image(t) => {
                let (set, check) = (self.mask_set, self.mask_check);
                let (line, x, length) = t.run(2);
                let dots = [v as u16, (v >> 16) as u16];
                if length == 2 && set | check == 0 {
                    self.vram[line + x..][..2].copy_from_slice(&dots);
                    t.done += 2;
                } else {
                    for dot in dots {
                        // The last word may have a dot too many.
                        if !t.ended() {
                            let to = &mut self.vram[t.next()];
                            if *to & check == 0 {
                                *to = dot | set;
                            }
                        }
                    }
                }
                if t.ended() {
                    self.expect = Expect::Command;
                }
                return false;
            }
            Expect::Polyline => {
                self.add_point(v, now);
                return false;
            }
            Expect::Command => {}
        }
        self.buffer[usize::from(self.received)] = v;
        self.received += 1;
        let command = self.buffer[0] >> 24;
        if self.received < words(command) {
            return false;
        }
        self.received = 0;
        self.run(command, now)
    }

    /// Writes words to GP0 that come together, as those of DMA do; whether one of them requested an
    /// interrupt.
    pub fn write_all(&mut self, mut words: &[u32], now: u64) -> bool {
        let mut raised = false;
        while let Some((&first, rest)) = words.split_first() {
            let taken = match self.expect {
                Expect::Image(_) => self.write_image(words),
                Expect::Command if self.received == 0 => {
                    // Most commands come whole, and need not wait in the buffer for one word after another.
                    let command = first >> 24;
                    let whole = words.get(..self::words(command).into());
                    if let Some(whole) = whole {
                        self.buffer[..whole.len()].copy_from_slice(whole);
                        raised |= self.run(command, now);
                    }
                    whole.map_or(0, <[u32]>::len)
                }
                _ => 0,
            };
            if taken > 0 {
                words = &words[taken..];
            } else {
                raised |= self.write_gp0(first, now);
                words = rest;
            }
        }
        raised
    }

    /// Copies words into VRAM if a copy waits for them, up to its end: how many it took.
    fn write_image(&mut self, words: &[u32]) -> usize {
        let Expect::Image(t) = &mut self.expect else { return 0 };
        let (set, check) = (self.mask_set, self.mask_check);
        let words = &words[..words.len().min(t.words_left() as usize)];
        let mut buffer = [0; 128];
        for words in words.chunks(buffer.len() / 2) {
            for (dots, word) in buffer.as_chunks_mut().0.iter_mut().zip(words) {
                *dots = [*word as u16, (word >> 16) as u16];
            }
            // The last word may have a dot too many.
            let left = (t.width * t.height - t.done) as usize;
            let mut dots = &buffer[..left.min(2 * words.len())];
            while !dots.is_empty() {
                let (line, x, length) = t.run(dots.len());
                let (part, rest) = dots.split_at(length);
                let to = &mut self.vram[line + x..][..length];
                if set | check == 0 {
                    to.copy_from_slice(part);
                } else {
                    for (to, dot) in to.iter_mut().zip(part) {
                        if *to & check == 0 {
                            *to = dot | set;
                        }
                    }
                }
                t.done += length as u32;
                dots = rest;
            }
        }
        if t.ended() {
            self.expect = Expect::Command;
        }
        words.len()
    }

    /// The words that a copy into VRAM still waits for.
    pub fn image_words_left(&self) -> u32 {
        match &self.expect {
            Expect::Image(t) => t.words_left(),
            _ => 0,
        }
    }

    /// Has the GPU work for `cycles` more from `now` on.
    fn work(&mut self, now: u64, cycles: u32) {
        self.busy_until = self.busy_until.max(now) + u64::from(cycles);
    }

    /// Runs the command whose words are in the buffer.
    ///
    /// They have just come in, in parts smaller than the loads that would copy them all, and such a load waits
    /// until the parts have left the host's store buffer. So the words are read one by one, here and in the
    /// functions that draw, and the vertices, which are made right before the triangles are drawn, stay where
    /// they are too.
    fn run(&mut self, command: u32, now: u64) -> bool {
        let b = &self.buffer;
        match command {
            0x01 => self.texture.clut_key = u32::MAX,
            0x02 => self.fill(now),
            0x1F => {
                let raised = !self.irq;
                self.irq = true;
                return raised;
            }
            0x20..=0x3F => self.polygon(command, now),
            0x40..=0x5F => {
                let shaded = command & 0x10 != 0;
                let (second, point) = if shaded { (b[2], b[3]) } else { (b[0], b[2]) };
                self.line(command, (b[0], b[1]), (second, point), now);
                if command & 8 != 0 {
                    self.polyline = (command, second, point);
                    self.expect = Expect::Polyline;
                }
            }
            0x60..=0x7F => self.rectangle(command, now),
            0x80..=0x9F => self.copy(now),
            0xA0..=0xBF => {
                self.expect = Expect::Image(Transfer::new(b[1], b[2]));
                self.work(now, cost::OTHER);
            }
            0xC0..=0xDF => {
                self.reading = Some(Transfer::new(b[1], b[2]));
                self.work(now, cost::OTHER);
            }
            0xE1..=0xE6 => self.set(b[0]),
            _ => {}
        }
        false
    }

    /// The settings that GP0's commands $E1 to $E6 make.
    fn set(&mut self, v: u32) {
        let n = (v >> 24) as usize - 0xE1;
        self.settings[n] = v & 0xFF_FFFF;
        match n {
            0 => {
                self.set_page(v);
                self.dither = v & 1 << 9 != 0;
                self.draw_to_display = v & 1 << 10 != 0;
                self.flip = (v & 1 << 12 != 0, v & 1 << 13 != 0);
            }
            1 => {
                let window = |mask: u32, offset: u32| {
                    let (mask, offset) = ((v >> mask & 0x1F) << 3, (v >> offset & 0x1F) << 3);
                    (!mask as u8, (offset & mask) as u8)
                };
                let ((and_x, or_x), (and_y, or_y)) = (window(0, 10), window(5, 15));
                self.texture.window_and = (and_x, and_y);
                self.texture.window_or = (or_x, or_y);
            }
            2 => (self.area.0, self.area.1) = ((v & 0x3FF) as i32, (v >> 10 & 0x1FF) as i32),
            3 => (self.area.2, self.area.3) = ((v & 0x3FF) as i32, (v >> 10 & 0x1FF) as i32),
            4 => self.offset = (signed_11(v), signed_11(v >> 11)),
            _ => {
                self.mask_set = if v & 1 != 0 { 0x8000 } else { 0 };
                self.mask_check = if v & 2 != 0 { 0x8000 } else { 0 };
            }
        }
    }

    /// The part of $E1 that polygons with a texture change too.
    fn set_page(&mut self, v: u32) {
        let v = if self.textures_can_be_off { v } else { v & !TEXTURES_OFF };
        self.settings[0] = self.settings[0] & !0x9FF | v & 0x9FF;
        self.texture.page = ((v & 0xF) as usize * 64, (v >> 4 & 1) as usize * 256);
        self.texture.depth = (v >> 7 & 3) as u8;
        self.blend_mode = (v >> 5 & 3) as u8;
    }

    /// Loads the colour table at `place`, unless the GPU has it.
    fn load_clut(&mut self, place: u32) {
        let colours = match self.texture.depth {
            0 => 16,
            1 => 256,
            _ => return,
        };
        let place = place & 0x7FFF;
        let (had, count) = (self.texture.clut_key & 0xFFFF, self.texture.clut_key >> 16);
        if had == place && count >= colours {
            return;
        }
        let line = (place >> 6) as usize * WIDTH;
        for i in 0..colours as usize {
            self.texture.clut[i] = self.vram[line + ((place & 0x3F) as usize * 16 + i) % WIDTH];
        }
        self.texture.clut_key = place | colours << 16;
    }

    fn vertex(&self, at: u32, rgb: u32, uv: u32) -> Vertex {
        Vertex {
            x: signed_11(at) + self.offset.0,
            y: signed_11(at >> 16) + self.offset.1,
            u: uv as u8,
            v: (uv >> 8) as u8,
            rgb: rgb & 0xFF_FFFF,
        }
    }

    fn polygon(&mut self, command: u32, now: u64) {
        let (shaded, quad, textured) = (command & 0x10 != 0, command & 8 != 0, command & 4 != 0);
        let modulated = command & 1 == 0;
        let step = 1 + usize::from(shaded) + usize::from(textured);
        let b = &self.buffer;
        let mut v = [Vertex::default(); 4];
        // Without shading, only the first vertex has a colour before it.
        let first = usize::from(!shaded);
        for (i, v) in v.iter_mut().enumerate().take(3 + usize::from(quad)) {
            let at = first + i * step + usize::from(shaded);
            let rgb = if shaded { b[at - 1] } else { b[0] };
            *v = self.vertex(b[at], rgb, if textured { b[at + 1] } else { 0 });
        }
        if textured {
            let [clut, page] = [0, step].map(|vertex| b[first + vertex + usize::from(shaded) + 1] >> 16);
            self.set_page(page);
            self.load_clut(clut);
        }
        let textured = textured && self.settings[0] & TEXTURES_OFF == 0;
        let style = Style { textured, modulated, shaded, blended: command & 2 != 0, dithered: self.dither };
        let ([upper @ .., _], [_, lower @ ..]) = (&v, &v);
        let (mut dots, mut lines) = self.draw_triangle(upper, style);
        if quad {
            let second = self.draw_triangle(lower, style);
            dots += second.0;
            lines += second.1;
        }
        let mut dot = if textured { cost::POLYGON_TEXEL[usize::from(self.texture.depth)] } else { cost::DOT };
        if style.blended && !textured {
            dot += cost::BLENDED;
        }
        let setup = cost::POLYGON + if textured { cost::TEXTURED } else { 0 } + if shaded { cost::SHADED } else { 0 };
        self.work(now, setup * (1 + u32::from(quad)) + lines * cost::LINE + dots * dot / cost::PART);
        self.counters.polygons += 1 + u64::from(quad);
        self.counters.dots += u64::from(dots);
    }

    fn rectangle(&mut self, command: u32, now: u64) {
        let textured = command & 4 != 0;
        let b = &self.buffer;
        let (v, clut) = (self.vertex(b[1], b[0], if textured { b[2] } else { 0 }), b[2] >> 16);
        let (width, height) = match command >> 3 & 3 {
            0 => {
                let size = b[2 + usize::from(textured)];
                (size & 0x3FF, size >> 16 & 0x1FF)
            }
            1 => (1, 1),
            2 => (8, 8),
            _ => (16, 16),
        };
        if textured {
            self.load_clut(clut);
        }
        let textured = textured && self.settings[0] & TEXTURES_OFF == 0;
        let style =
            Style { textured, modulated: command & 1 == 0, shaded: false, blended: command & 2 != 0, dithered: false };
        // Like a vertex, the place wraps at 11 bits after the offset.
        let v = Vertex { x: signed_11(v.x as u32), y: signed_11(v.y as u32), ..v };
        let (dots, lines) = self.draw_rectangle(&v, width as i32, height as i32, style);
        let dot = match (textured, style.blended) {
            (true, _) => cost::TEXEL,
            (_, false) => cost::DOT,
            _ => cost::DOT + cost::BLENDED,
        };
        self.work(now, cost::OTHER + lines * cost::LINE + dots * dot / cost::PART);
        self.counters.rectangles += 1;
        self.counters.dots += u64::from(dots);
    }

    fn line(&mut self, command: u32, (rgb_a, a): (u32, u32), (rgb_b, b): (u32, u32), now: u64) {
        let (a, b) = (self.vertex(a, rgb_a, 0), self.vertex(b, rgb_b, 0));
        let style = Style {
            textured: false,
            modulated: false,
            shaded: command & 0x10 != 0,
            blended: command & 2 != 0,
            dithered: self.dither,
        };
        let dots = self.draw_line(&a, &b, style);
        self.work(now, cost::OTHER + dots);
        self.counters.lines += 1;
        self.counters.dots += u64::from(dots);
    }

    /// A word of a line of several points: the colour of the next, or the next, or the end.
    fn add_point(&mut self, v: u32, now: u64) {
        let (command, rgb, point) = self.polyline;
        let shaded = command & 0x10 != 0;
        if self.received == 0 {
            if v & 0xF000_F000 == 0x5000_5000 {
                self.expect = Expect::Command;
                return;
            }
            if shaded {
                self.buffer[0] = v;
                self.received = 1;
                return;
            }
        }
        self.received = 0;
        let next = if shaded { self.buffer[0] } else { rgb };
        self.line(command, (rgb, point), (next, v), now);
        self.polyline = (command, next, v);
    }

    fn fill(&mut self, now: u64) {
        let [rgb, at, size, ..] = self.buffer;
        let (x, y) = ((at & 0x3F0) as usize, (at >> 16 & 0x1FF) as usize);
        let (width, height) = ((((size & 0x3FF) + 0xF) & !0xF) as usize, (size >> 16 & 0x1FF) as usize);
        let (colour, skipped) = (to_15(rgb), self.skipped_field());
        for row in 0..height {
            let row = (y + row) % HEIGHT;
            if row as i32 & 1 == skipped {
                continue;
            }
            let line = &mut self.vram[row * WIDTH..][..WIDTH];
            let end = x + width;
            line[x..end.min(WIDTH)].fill(colour);
            line[..end.saturating_sub(WIDTH)].fill(colour);
        }
        self.work(now, cost::OTHER + (width * height) as u32 * cost::FILLED / cost::PART);
        self.counters.dots += (width * height) as u64;
    }

    /// Copies within VRAM. Each line is read in parts of 128 dots before they are written, which
    /// shows where the two places overlap.
    fn copy(&mut self, now: u64) {
        let [_, from, to, size, ..] = self.buffer;
        let ((sx, sy), (dx, dy)) = (split(from), split(to));
        let (width, height) = copy_size(size);
        let (width, height) = (width as usize, height as usize);
        let (set, check) = (self.mask_set, self.mask_check);
        let mut part = [0; 128];
        for row in 0..height {
            let (from, to) = ((sy + row) % HEIGHT * WIDTH, (dy + row) % HEIGHT * WIDTH);
            for start in (0..width).step_by(part.len()) {
                let part = &mut part[..(width - start).min(128)];
                let (first, place) = ((sx + start) % WIDTH, (dx + start) % WIDTH);
                if set | check == 0 && first.max(place) + part.len() <= WIDTH {
                    // This reads all of it before it writes, too.
                    self.vram.copy_within(from + first..from + first + part.len(), to + place);
                    continue;
                }
                for (i, dot) in part.iter_mut().enumerate() {
                    *dot = self.vram[from + (sx + start + i) % WIDTH];
                }
                for (i, &dot) in part.iter().enumerate() {
                    let at = to + (dx + start + i) % WIDTH;
                    if self.vram[at] & check == 0 {
                        self.vram[at] = dot | set;
                    }
                }
            }
        }
        self.work(now, cost::OTHER + (width * height) as u32 * cost::COPIED / cost::PART);
    }

    // ------------------------------------------------------------------ the picture

    /// Nobody looks at the picture until the next one is done.
    pub fn go_unseen(&mut self) {
        self.unseen = true;
    }

    /// A line of a field starts: it is copied from VRAM into the picture, as it is then.
    pub fn show_line(&mut self) {
        let line = self.video.line;
        let pal = usize::from(self.video.pal);
        let doubled = self.lines_doubled();
        if line == 0 {
            self.shows_odd_lines = self.video.odd;
            let width = if self.mode & 0x40 != 0 { 368 } else { [256, 320, 512, 640][self.mode as usize & 3] };
            let height = ROWS[pal] * if doubled { 2 } else { 1 };
            let size = Size { width, height, deep: self.mode & 0x10 != 0 };
            if size != self.drawing {
                self.drawing = size;
                self.apart = true;
                let lines = self.back.chunks_exact_mut(STRIDE).take(height as usize);
                lines.for_each(|line| line[..size.halfwords()].fill(0));
            }
        }
        let row = line.wrapping_sub(FIRST_ROW[pal]);
        if row >= self.drawing.height / if self.drawing.height > ROWS[1] { 2 } else { 1 } {
            return;
        }
        // In an interlaced picture, a field has every second line, and the others stay.
        let (row, step) =
            if self.drawing.height > ROWS[1] { (2 * row + u32::from(self.shows_odd_lines), 2) } else { (row, 1) };
        if !self.unseen && !self.apart {
            self.apart = true;
            let lines = self.back.chunks_exact_mut(STRIDE).zip(self.front.chunks_exact(STRIDE));
            let length = self.drawing.halfwords();
            lines
                .take(self.drawing.height as usize)
                .for_each(|(to, line)| to[..length].copy_from_slice(&line[..length]));
        }
        let Size { width, deep, .. } = self.drawing;
        let halfwords = if deep { 2 } else { 1 };
        let picture = if self.apart { &mut self.back } else { &mut self.front };
        let out = &mut picture[row as usize * STRIDE..][..self.drawing.halfwords()];
        let (top, bottom) = self.video.shown_lines;
        if self.display_off || !(top..bottom).contains(&line) {
            out.fill(0);
            return;
        }
        let (left, right) = self.video.shown;
        let dots = ((right.saturating_sub(left) / self.video.dot + 2) & !3) as i32;
        // The place on the screen, moved so that a picture that fits is seen whole.
        let width = width as i32;
        let place = (left as i32 - 608) / self.video.dot as i32;
        let place = if dots <= width { place.clamp(0, width - dots) } else { place.clamp(width - dots, 0) };
        let (from, to) = (place.max(0) as usize, (place + dots).clamp(0, width) as usize);
        let skip = (-place).max(0) as usize;
        let first = if step == 2 { (line - top) << 1 | u32::from(self.shows_odd_lines) } else { line - top };
        let source = &self.vram[(self.origin.1 + first) as usize % HEIGHT * WIDTH..][..WIDTH];
        let (from, to) = (from * halfwords, to * halfwords);
        out[..from].fill(0);
        out[to..].fill(0);
        show_dots(source, self.origin.0 as usize, skip, deep, &mut out[from..to]);
    }

    /// The line after the last that a picture shows.
    pub fn last_line(&self) -> u32 {
        let pal = usize::from(self.video.pal);
        FIRST_ROW[pal] + ROWS[pal]
    }

    /// The picture is done.
    pub fn end_picture(&mut self) {
        self.frames += 1;
        self.size = self.drawing;
        self.unseen = false;
        if std::mem::take(&mut self.apart) {
            std::mem::swap(&mut self.front, &mut self.back);
        }
    }

    /// The picture shown last: its lines, [`STRIDE`] halfwords apart, and its size. Beyond that may be
    /// parts of others.
    pub fn picture(&self) -> (&[u16], Size) {
        (&self.front, self.size)
    }

    /// Has the host map the pages of VRAM and of the picture now.
    pub(crate) fn populate(&mut self) -> io::Result<()> {
        ok_vmem::populate(&mut self.vram[..])?;
        ok_vmem::populate(&mut self.front)
    }

    /// Puts the picture of `other` here, which a state does not hold.
    pub fn keep_picture(&mut self, other: &mut Self) {
        std::mem::swap(&mut self.front, &mut other.front);
        self.counters = other.counters;
    }

    /// The part of VRAM that is shown: its first dot, and its size.
    pub fn display_area(&self) -> (u32, u32, u32, u32) {
        let (left, right) = self.video.shown;
        let (top, bottom) = self.video.shown_lines;
        let lines = bottom.saturating_sub(top) * if self.lines_doubled() { 2 } else { 1 };
        (self.origin.0, self.origin.1, (right.saturating_sub(left) / self.video.dot + 2) & !3, lines)
    }

    /// The drawing area, left, top, right and bottom, and the drawing offset.
    pub fn drawing_area(&self) -> ((i32, i32, i32, i32), (i32, i32)) {
        (self.area, self.offset)
    }

    /// GP1's command $08 as it was written last, and whether the display is on.
    pub fn display_mode(&self) -> (u32, bool) {
        (self.mode, !self.display_off)
    }

    /// GP0's commands $E1 to $E6 as they were written last.
    pub fn draw_settings(&self) -> [u32; 6] {
        self.settings
    }
}

/// Puts dots of a line of VRAM into `out`, one of two halfwords each if they are `deep`: those after the
/// first `skip` from the halfword `x` on. After the line's end comes its start.
fn show_dots(line: &[u16], x: usize, skip: usize, deep: bool, out: &mut [u16]) {
    if !deep {
        let (mut left, mut x) = (out, (x + skip) % WIDTH);
        while !left.is_empty() {
            let (part, rest) = left.split_at_mut(left.len().min(WIDTH - x));
            part.iter_mut().zip(&line[x..]).for_each(|(out, dot)| *out = dot & 0x7FFF);
            (left, x) = (rest, 0);
        }
        return;
    }
    let mut shown = [0; 3 * WIDTH / 2];
    let (mut left, mut x) = (&mut shown[..(3 * (skip + out.len() / 2)).div_ceil(2)], x);
    while !left.is_empty() {
        let (part, rest) = left.split_at_mut(left.len().min(WIDTH - x));
        part.copy_from_slice(&line[x..][..part.len()]);
        (left, x) = (rest, 0);
    }
    let bytes = shown.map(u16::to_le_bytes);
    let dots = bytes.as_flattened()[3 * skip..].as_chunks().0;
    for (out, &[r, g, b]) in out.as_chunks_mut().0.iter_mut().zip(dots) {
        *out = [u16::from_le_bytes([r, g]), b.into()];
    }
}

/// The words of a command.
fn words(command: u32) -> u8 {
    match command {
        0x02 => 3,
        0x20..=0x3F => {
            let (shaded, quad, textured) = (command >> 4 & 1, command >> 3 & 1, command >> 2 & 1);
            let vertices = 3 + quad;
            (1 + vertices * (1 + textured) + shaded * (vertices - 1)) as u8
        }
        0x40..=0x5F => 3 + (command >> 4 & 1) as u8,
        0x60..=0x7F => 2 + (command >> 2 & 1) as u8 + u8::from(command >> 3 & 3 == 0),
        0x80..=0x9F => 4,
        0xA0..=0xDF => 3,
        _ => 1,
    }
}

fn split(at: u32) -> (usize, usize) {
    ((at & 0x3FF) as usize, (at >> 16 & 0x1FF) as usize)
}

/// The lower 11 bits, signed.
fn signed_11(v: u32) -> i32 {
    (v << 21) as i32 >> 21
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    fn gpu() -> Gpu {
        let mut gpu = Gpu::new(false);
        send(&mut gpu, &[0xE300_0000, 0xE400_0000 | 511 << 10 | 1023, 0xE100_0400]);
        gpu
    }

    fn send(gpu: &mut Gpu, words: &[u32]) {
        for &w in words {
            gpu.write_gp0(w, 0);
        }
    }

    fn drawn(gpu: &Gpu, x: std::ops::Range<usize>, y: std::ops::Range<usize>) -> Vec<String> {
        y.map(|y| x.clone().map(|x| if gpu.vram[y * WIDTH + x] != 0 { '#' } else { '.' }).collect()).collect()
    }

    #[test]
    fn triangles_leave_out_their_right_and_bottom() {
        let mut gpu = gpu();
        send(&mut gpu, &[0x20FF_FFFF, 0, 4, 4 << 16]);
        assert_eq!(drawn(&gpu, 0..5, 0..5), ["####.", "###..", "##...", "#....", "....."]);
        // The two halves of a quad share no dot and leave none out.
        send(&mut gpu, &[0x0200_0000, 0, 16 << 16 | 16]);
        send(&mut gpu, &[0x2A80_8080, 0, 8, 8 << 16, 8 << 16 | 8]);
        assert!(gpu.vram[..8].iter().all(|&v| v == gpu.vram[0]) && gpu.vram[8] == 0);
    }

    /// A vertex has its colour before it, if the polygon is shaded, and its texel's place after it, with the colour
    /// table above that at the first vertex and the page at the second.
    #[test]
    fn polygons_are_the_triangles_that_their_words_tell_of() {
        let mut rng = Rng(23);
        let mut gpu = gpu();
        gpu.vram.fill_with(|| rng.next() as u16);
        for n in 0..320 {
            let command = 0x20 + n % 0x20;
            let (shaded, quad, textured) = (command & 0x10 != 0, command & 8 != 0, command & 4 != 0);
            let mut to = |most: u32| rng.next() % most;
            let rgb = to(0x100_0000);
            let v = [(); 4].map(|()| Vertex {
                x: to(200) as i32,
                y: to(200) as i32,
                u: if textured { to(256) as u8 } else { 0 },
                v: if textured { to(256) as u8 } else { 0 },
                rgb: if shaded { to(0x100_0000) } else { rgb },
            });
            let (table, page) = (to(0x8000), to(0x200));
            let above = [table, page, to(0x1_0000), to(0x1_0000)];
            let mut words = Vec::new();
            for (i, v) in v.iter().enumerate().take(if quad { 4 } else { 3 }) {
                if shaded || i == 0 {
                    words.push(v.rgb);
                }
                words.push((v.y << 16 | v.x) as u32);
                if textured {
                    words.push(above[i] << 16 | u32::from(v.v) << 8 | u32::from(v.u));
                }
            }
            words[0] |= command << 24;

            let mut expected = gpu.clone();
            if textured {
                expected.set_page(page);
                expected.load_clut(table);
            }
            let (modulated, blended) = (command & 1 == 0, command & 2 != 0);
            let style = Style { textured, modulated, shaded, blended, dithered: false };
            for corners in v.windows(3).take(if quad { 2 } else { 1 }) {
                expected.draw_triangle(corners.try_into().unwrap(), style);
            }
            send(&mut gpu, &words);
            assert!(gpu.vram == expected.vram, "{words:08X?}");
        }
    }

    #[test]
    fn lines_have_both_ends() {
        let mut gpu = gpu();
        send(&mut gpu, &[0x40FF_FFFF, 1 << 16, 1 << 16 | 3]);
        send(&mut gpu, &[0x48FF_FFFF, 0, 0, 0x5555_5555]);
        assert_eq!(drawn(&gpu, 0..5, 0..3), ["#....", "####.", "....."]);
    }

    #[test]
    fn images_wrap_and_respect_the_mask() {
        let mut gpu = gpu();
        gpu.vram[0] = 0x8001;
        send(&mut gpu, &[0xE600_0002, 0xA000_0000, 1023, 1 << 16 | 3, 0x0022_0011, 0x0000_0033]);
        assert_eq!((gpu.vram[1023], gpu.vram[0], gpu.vram[1]), (0x11, 0x8001, 0x33));
        send(&mut gpu, &[0xC000_0000, 1023, 1 << 16 | 3]);
        assert_eq!((gpu.read_gp0(), gpu.read_gp0()), (0x8001_0011, 0x33));
        assert!(gpu.reading.is_none());
    }

    #[test]
    fn copies_within_vram_read_128_dots_before_they_write_them() {
        let mut rng = Rng(29);
        let mut gpu = gpu();
        gpu.vram.fill_with(|| rng.next() as u16);
        let (mut plain, mut around, mut overlapping) = (0, 0, 0);
        for n in 0..1500 {
            let mut to = |most: u32| rng.next() % most;
            let (sx, sy, dy) = (to(1024), to(512), to(512));
            // Half of the copies go to the lines that they come from, most of those to near by.
            let (dx, dy) = match to(4) {
                0 => (sx + to(301) + 1024 - 150, sy),
                1 => (to(1024), sy),
                _ => (to(1024), dy),
            };
            let dx = dx % 1024;
            let (width, height) = (1 + to([20, 400, 1024][n % 3]), 1 + to(12));
            let mask = if to(2) == 0 { 0 } else { to(4) };

            let mut expected = gpu.vram.clone();
            for row in 0..height {
                let (from, to) = [sy, dy].map(|y| (y + row) as usize % HEIGHT * WIDTH).into();
                for first in (0..width).step_by(128) {
                    let dots = first..width.min(first + 128);
                    let read: Vec<u16> = dots.clone().map(|x| expected[from + (sx + x) as usize % WIDTH]).collect();
                    for (x, dot) in dots.zip(read) {
                        let to = &mut expected[to + (dx + x) as usize % WIDTH];
                        if mask & 2 == 0 || *to & 0x8000 == 0 {
                            *to = dot | (mask as u16 & 1) << 15;
                        }
                    }
                }
            }
            send(&mut gpu, &[0xE600_0000 | mask, 0x8000_0000, sy << 16 | sx, dy << 16 | dx, height << 16 | width]);
            assert!(gpu.vram == expected, "{width} by {height} from {sx}, {sy} to {dx}, {dy}, mask {mask}");
            plain += u32::from(mask == 0);
            around += u32::from(mask == 0 && sx.max(dx) + width > 1024);
            overlapping += u32::from(mask == 0 && sy == dy && sx.abs_diff(dx) < width.min(128));
        }
        assert!(plain > 500 && around > 100 && overlapping > 50, "{plain}, {around}, {overlapping}");
    }

    #[test]
    fn words_that_are_read_together_are_those_read_alone() {
        let mut rng = Rng(3);
        let (mut together, mut alone) = (gpu(), gpu());
        together.vram.iter_mut().for_each(|dot| *dot = rng.next() as u16);
        alone.vram.clone_from(&together.vram);
        for _ in 0..600 {
            // Images of all shapes, many over VRAM's edges, some with half a word at their end, some of
            // which are not read whole, and others beyond their end.
            let most = [(4, 60), (64, 8), (0x400, 3)][rng.next() as usize % 3];
            let (width, height) = (1 + rng.next() % most.0, 1 + rng.next() % most.1);
            let command = [0xC000_0000, rng.next(), height << 16 | width];
            [&mut together, &mut alone].into_iter().for_each(|gpu| send(gpu, &command));
            let mut left = (width * height / 2 + rng.next() % 40) as usize;
            while left > 0 {
                let mut words = vec![0; left.min(1 + rng.next() as usize % 200)];
                together.read_all(&mut words);
                let expected: Vec<u32> = words.iter().map(|_| alone.read_gp0()).collect();
                assert_eq!(words, expected, "{command:08X?}");
                assert_eq!((&together.reading, together.latch), (&alone.reading, alone.latch));
                left -= words.len();
            }
        }
    }

    /// [`Gpu::write_all`] a word, and of images a dot, at a time.
    fn write_one_by_one(gpu: &mut Gpu, words: &[u32]) -> bool {
        let mut raised = false;
        for &w in words {
            let Expect::Image(t) = &mut gpu.expect else {
                raised |= gpu.write_gp0(w, 0);
                continue;
            };
            for dot in [w as u16, (w >> 16) as u16] {
                if !t.ended() {
                    let (x, y) = ((t.x + t.done % t.width) as usize, (t.y + t.done / t.width) as usize);
                    let at = y % HEIGHT * WIDTH + x % WIDTH;
                    t.done += 1;
                    if gpu.vram[at] & gpu.mask_check == 0 {
                        gpu.vram[at] = dot | gpu.mask_set;
                    }
                }
            }
            if t.ended() {
                gpu.expect = Expect::Command;
            }
        }
        raised
    }

    #[test]
    fn words_that_come_together_do_as_they_do_alone() {
        let mut rng = Rng(1);
        let (mut together, mut by_words, mut alone) = (gpu(), gpu(), gpu());
        let (mut requests, mut cut) = (0, 0);
        for n in 0..300 {
            // Images of all shapes, many over VRAM's edges, some with a word that is half used, with
            // other commands between them.
            let mut words = vec![0xE600_0000 | rng.next() & rng.next() & 3];
            for _ in 0..1 + rng.next() % 4 {
                let most = [(4, 60), (64, 8), (0x400, 3)][rng.next() as usize % 3];
                let (width, height) = (1 + rng.next() % most.0, 1 + rng.next() % most.1);
                words.extend([0xA000_0000, rng.next(), height << 16 | width]);
                words.extend((0..(width * height).div_ceil(2)).map(|_| rng.next()));
                if rng.next().is_multiple_of(4) {
                    words.push(0x1F00_0000);
                }
                for _ in 0..rng.next() % 4 {
                    let command = 0x20 + rng.next() % 0x60;
                    let mut small = || rng.next() & 0x3F_003F;
                    words.push(command << 24 | small());
                    words.extend((1..self::words(command)).map(|_| small()));
                    if (0x48..0x50).contains(&command) || (0x58..0x60).contains(&command) {
                        // More points, each with a colour before it if they have one, and the end.
                        words.extend((0..small() % 4 * (1 + (command >> 4 & 1))).map(|_| small()));
                        words.push(0x5555_5555);
                    }
                }
            }
            let mut left = &words[..];
            while !left.is_empty() {
                let (part, rest) = left.split_at(left.len().min(1 + rng.next() as usize % 200));
                let raised = together.write_all(part, 0);
                assert_eq!(raised, write_one_by_one(&mut alone, part));
                assert_eq!(raised, part.iter().fold(false, |raised, &w| raised | by_words.write_gp0(w, 0)));
                requests += u32::from(raised);
                cut += u32::from(alone.received > 0);
                for gpu in [&mut together, &mut by_words] {
                    assert_eq!((&gpu.expect, gpu.received), (&alone.expect, alone.received));
                    assert_eq!((gpu.buffer, gpu.busy_until), (alone.buffer, alone.busy_until));
                    gpu.write_gp1(0x0200_0000);
                }
                alone.write_gp1(0x0200_0000);
                left = rest;
            }
            assert!(together.vram == alone.vram && by_words.vram == alone.vram, "round {n}");
        }
        assert!(requests > 50 && cut > 50, "{requests}, {cut}");
    }

    #[test]
    fn lines_are_shown_as_dot_by_dot() {
        let mut rng = Rng(2);
        let line: Vec<u16> = (0..WIDTH).map(|_| rng.next() as u16).collect();
        for _ in 0..2000 {
            // At most the dots of the longest line, of which the left and the right may be cut off.
            let skip = rng.next() as usize % 0x180;
            let (x, dots) = (rng.next() as usize % WIDTH, rng.next() as usize % (MAX_COLUMNS + 1));
            let byte = |at: usize| line[(x + at / 2) % WIDTH].to_le_bytes()[at % 2];
            let deep: Vec<u16> = (skip..skip + dots)
                .flat_map(|dot| [0, 1, 2].map(|i| byte(3 * dot + i)))
                .collect::<Vec<u8>>()
                .chunks(3)
                .flat_map(|rgb| [u16::from(rgb[0]) | u16::from(rgb[1]) << 8, rgb[2].into()])
                .collect();
            let plain: Vec<u16> = (skip..skip + dots).map(|dot| line[(x + dot) % WIDTH] & 0x7FFF).collect();
            for (is_deep, expected) in [(true, deep), (false, plain)] {
                let mut out = vec![0xAAAA; expected.len()];
                show_dots(&line, x, skip, is_deep, &mut out);
                assert!(out == expected, "from {x}, {skip} left out, {dots} dots, deep: {is_deep}");
            }
        }
    }

    #[test]
    fn beside_a_narrow_picture_is_black() {
        let mut rng = Rng(3);
        let mut gpu = gpu();
        gpu.vram.fill(0x0101);
        gpu.write_gp1(0x0300_0000);
        let mut beside = [0, 0];
        for _ in 0..500 {
            gpu.write_gp1(0x0800_0000 | rng.next() & 0x53);
            let (left, right) = (rng.next() % 0xD00, rng.next() % 0xD00);
            gpu.write_gp1(0x0600_0000 | right << 12 | left);
            while gpu.video.line != 0 {
                gpu.video.start_line();
            }
            gpu.show_line();
            while gpu.video.line != 100 {
                gpu.video.start_line();
            }
            gpu.back.fill(0xAAAA);
            gpu.show_line();
            let length = gpu.drawing.halfwords();
            let dots = (gpu.display_area().2 as usize * length / gpu.drawing.width as usize).min(length);
            let line = gpu.back.chunks(STRIDE).find(|line| line[0] != 0xAAAA).expect("a line is shown");
            let line = &line[..length];
            let from = line.iter().position(|&dot| dot != 0).unwrap_or(length - dots);
            let shows = |at: usize| (from..from + dots).contains(&at);
            assert!(
                line.iter().enumerate().all(|(at, &dot)| (dot != 0) == shows(at) && dot & !0x0101 == 0),
                "{line:X?}"
            );
            beside[0] += usize::from(from > 0);
            beside[1] += usize::from(from + dots < length);
        }
        assert!(beside.iter().all(|&n| n > 100), "{beside:?}");
    }

    #[test]
    fn colour_tables_stay_loaded() {
        let mut gpu = gpu();
        gpu.vram[WIDTH] = 0x1234;
        let dot = |gpu: &mut Gpu, y: u32| {
            send(gpu, &[0x6D80_8080, y << 16, 1 << 22]);
            gpu.vram[y as usize * WIDTH]
        };
        assert_eq!(dot(&mut gpu, 10), 0x1234);
        gpu.vram[WIDTH] = 0x4321;
        assert_eq!(dot(&mut gpu, 11), 0x1234, "the table that the GPU has");
        send(&mut gpu, &[0x0100_0000]);
        assert_eq!(dot(&mut gpu, 12), 0x4321);
    }

    #[test]
    fn drawing_leaves_out_the_field_that_is_shown_or_comes_next() {
        let mut gpu = gpu();
        gpu.write_gp1(0x0800_0027);
        send(&mut gpu, &[0xE100_0000]);
        for (odd, line, rows) in [
            (true, 100, ["####", "....", "####", "...."]),
            (true, 256, ["....", "####", "....", "####"]),
            (false, 100, ["....", "####", "....", "####"]),
            (false, 256, ["####", "....", "####", "...."]),
        ] {
            while (gpu.video.odd, gpu.video.line) != (odd, line) {
                gpu.video.start_line();
                gpu.show_line();
            }
            for command in [[0x02FF_FFFF, 0, 4 << 16 | 4], [0x60FF_FFFF, 0, 4 << 16 | 4]] {
                gpu.vram.fill(0);
                send(&mut gpu, &command);
                assert_eq!(drawn(&gpu, 0..4, 0..4), rows, "${:X}, odd: {odd}, line {line}", command[0]);
            }
        }
        send(&mut gpu, &[0xE100_0400, 0x60FF_FFFF, 0, 4 << 16 | 4]);
        assert_eq!(drawn(&gpu, 0..4, 0..4), ["####"; 4], "drawing on the field shown is allowed");
    }

    #[test]
    fn a_picture_is_what_its_fields_have_shown() {
        let mut rng = Rng(7);
        let mut gpu = gpu();
        gpu.vram.iter_mut().for_each(|dot| *dot = rng.next() as u16);
        gpu.write_gp1(0x0300_0000);
        // The lines of the picture as they were shown last. Those that were not since it has its size are black there.
        let mut lines: Vec<Option<Vec<u16>>> = Vec::new();
        let (mut doubled, mut black, mut unseen, mut seen) = (0, 0, 0, 0);
        let mut state = gpu.clone();
        for _ in 0..1000 {
            // A state holds no picture: the next one goes over that which was shown before it was loaded.
            match rng.next() % 8 {
                0 => state = gpu.clone(),
                1 => {
                    let mut shown = std::mem::replace(&mut gpu, state.clone());
                    let rows = shown.picture().0.chunks(STRIDE).take(gpu.drawing.height as usize);
                    lines = rows.map(|row| Some(row[..gpu.drawing.halfwords()].to_vec())).collect();
                    gpu.keep_picture(&mut shown);
                }
                _ => {}
            }
            // Another mode now and then; an interlaced one stays long enough for both fields. Where the mode
            // changes within a picture, lines are left out, or its end is.
            if rng.next().is_multiple_of(4) {
                gpu.write_gp1(0x0800_0000 | rng.next() & 0x7F);
            }
            let changes = (rng.next().is_multiple_of(8)).then(|| rng.next() % 256);
            // The same field may come again.
            gpu.video.odd ^= rng.next().is_multiple_of(4);
            gpu.write_gp1(0x0500_0000 | rng.next() & 0x7_FFFF);
            // From some line on, or never, nobody looks at the picture; before, the last one is there.
            let hides = [0, 0, rng.next() % 300, u32::MAX][rng.next() as usize % 4];
            let last = (gpu.picture().0.to_vec(), gpu.picture().1);
            let mut hidden = false;
            loop {
                gpu.video.start_line();
                let (line, was) = (gpu.video.line, gpu.drawing);
                if line >= hides && !hidden {
                    hidden = true;
                    gpu.go_unseen();
                }
                gpu.show_line();
                let size = gpu.drawing;
                if size != was || lines.is_empty() {
                    lines = vec![None; size.height as usize];
                }
                let row = line.wrapping_sub(FIRST_ROW[usize::from(gpu.video.pal)]);
                let interlaced = size.height > ROWS[1];
                let row = if interlaced { row.wrapping_mul(2) | u32::from(gpu.shows_odd_lines) } else { row };
                if row < size.height {
                    let picture = if gpu.apart { &gpu.back } else { &gpu.front };
                    lines[row as usize] = Some(picture[row as usize * STRIDE..][..size.halfwords()].to_vec());
                }
                if !hidden && line % 64 == 20 {
                    assert!(gpu.picture() == (&last.0[..], last.1), "line {line} of {size:?}");
                    seen += 1;
                }
                if Some(line) == changes {
                    gpu.write_gp1(0x0800_0000 | rng.next() & 0x7F);
                }
                if line == gpu.last_line() {
                    break;
                }
            }
            unseen += u32::from(hidden && !gpu.apart);
            gpu.end_picture();
            let (picture, size) = gpu.picture();
            assert_eq!(size, gpu.drawing);
            for (row, line) in lines.iter().enumerate() {
                let shown = &picture[row * STRIDE..][..size.halfwords()];
                assert!(
                    line.as_ref().map_or(shown.iter().all(|&dot| dot == 0), |line| shown == line),
                    "line {row} of {size:?}"
                );
            }
            doubled += u32::from(size.height > ROWS[1]);
            black += u32::from(size.height > ROWS[1] && lines.contains(&None));
        }
        assert!((100..900).contains(&doubled) && black > 10, "{doubled}, {black}");
        assert!(unseen > 200 && seen > 1000, "{unseen}, {seen}");
    }

    #[test]
    fn a_reset_gives_the_documented_status() {
        let gpu = Gpu::new(false);
        assert_eq!(gpu.status(0), 0x1480_2000);
    }
}
