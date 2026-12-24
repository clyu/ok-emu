//! The PPU (the two chips, PPU1 and PPU2): its memories (VRAM with its tiles' rows decoded,
//! [`vram`], CGRAM with its colours as the dots of BGs take them, [`cgram`], and OAM with the
//! lines it places the sprites on, [`oam`]), the registers the S-CPU reaches at $2100-$213F,
//! the counters it latches, and the picture it draws ([`render`]).
//!
//! References: fullsnes ("SNES Picture Processing Unit"), the SNESdev wiki ("PPU registers",
//! "Timing").

pub mod cgram;
pub mod oam;
pub mod render;
pub mod vram;

use serde::{Deserialize, Serialize};

use crate::clock::LINE_CYCLES;
use crate::counters::PpuCounters;
#[cfg(any(feature = "counters", debug_assertions))]
use crate::counters::Uncompared;
use crate::savestate::words;

/// Width and lines of the picture: 256 dots, lines 0-239 (line 0 is never drawn).
pub const WIDTH: usize = 256;
pub const HEIGHT: usize = 240;
/// The line at which vblank starts with overscan, and at the latest.
pub const OVERSCAN_VBLANK: u16 = 240;

/// The PPUs' versions in $213E and $213F.
pub const PPU1_VERSION: u8 = 1;
pub const PPU2_VERSION: u8 = 3;

/// The registers that a frame's picture depends on, as the S-CPU last wrote them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Regs {
    /// $2100: forced blank (bit 7), brightness.
    pub inidisp: u8,
    /// $2101: sprite sizes, name select and base.
    pub obsel: u8,
    /// $2105: BG mode, BG3 priority, tile sizes.
    pub bgmode: u8,
    /// $2106: mosaic size and the BGs it applies to.
    pub mosaic: u8,
    /// $2107-$210A: tilemap address and size of each BG.
    pub bgsc: [u8; 4],
    /// $210B-$210C: tile data base of each BG.
    pub nba: [u8; 2],
    /// $210D-$2114: scroll of each BG, 10 bits (13 for Mode 7's).
    pub hofs: [u16; 4],
    pub vofs: [u16; 4],
    /// $211A: Mode 7's screen flips and what is outside its field.
    pub m7sel: u8,
    /// $211B-$2120: Mode 7's matrix and center.
    pub m7: [i16; 4],
    pub m7x: i16,
    pub m7y: i16,
    pub m7hofs: i16,
    pub m7vofs: i16,
    /// $2123-$212B: window settings.
    pub w12sel: u8,
    pub w34sel: u8,
    pub wobjsel: u8,
    pub wh: [u8; 4],
    pub wbglog: u8,
    pub wobjlog: u8,
    /// $212C-$212F: layers on the main and sub screens, and where windows mask them.
    pub tm: u8,
    pub ts: u8,
    pub tmw: u8,
    pub tsw: u8,
    /// $2130-$2132: colour math.
    pub cgwsel: u8,
    pub cgadsub: u8,
    /// The fixed colour, BGR555.
    pub coldata: u16,
    /// $2133: interlace, sprite interlace, overscan, pseudo-hires, EXTBG.
    pub setini: u8,
}

/// The PPU.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ppu {
    pub r: Regs,
    /// 32K words of video memory.
    pub vram: vram::Vram,
    /// 256 colours, BGR555.
    pub cgram: cgram::Cgram,
    /// 544 bytes: 128 sprites of 4 bytes, then 2 bits more of each.
    pub oam: oam::Oam,
    /// $2115: address increment and remapping.
    pub vmain: u8,
    /// $2116-$2117: the word address.
    pub vram_addr: u16,
    /// The word that $2139-$213A read, fetched as the address changes.
    pub vram_latch: u16,
    /// $2102-$2103 as written: the word address and priority rotation.
    pub oam_addr_reload: u16,
    pub oam_priority: bool,
    /// The byte address in OAM, 10 bits.
    pub oam_addr: u16,
    /// The even byte of the low table that waits for its odd one.
    pub oam_latch: u8,
    /// $2121: the colour; the byte of it next ($2122 writes and $213B reads take two).
    pub cg_addr: u8,
    pub cg_high: bool,
    pub cg_latch: u8,
    /// The previous byte of the two-write registers ($210D-$2114 and $211B-$2120 share one,
    /// and the BG scroll's horizontal half another).
    pub bg_latch: u8,
    pub hofs_latch: u8,
    pub m7_latch: u8,
    /// The H and V counters that $2137 or the I/O port latched, the flip-flops of their
    /// two reads, and the flag that $213F clears.
    pub latched_h: u16,
    pub latched_v: u16,
    pub h_high: bool,
    pub v_high: bool,
    pub latched: bool,
    /// The last bytes read from each chip, which their unused bits show.
    pub mdr1: u8,
    pub mdr2: u8,
    /// $213E: more than 32 sprites (range over) or 34 tiles (time over) on a line.
    pub range_over: bool,
    pub time_over: bool,
    /// The console is a PAL one ($213F bit 4).
    pub pal: bool,
    /// The lines drawn ([`render`]): rows of 512 dots, 480 of them for interlaced frames,
    /// and which are hi-res.
    #[serde(with = "words")]
    pub lines: Box<[u16]>,
    pub line_hires: Vec<bool>,
    /// The dots of the line being drawn that are drawn already, 0-256: a register written in
    /// the middle of a line draws them before it changes.
    pub drawn: u16,
    /// The frame being drawn has a hi-res line, is interlaced, and is of the odd field.
    pub frame_hires: bool,
    pub interlace_frame: bool,
    pub field: bool,
    /// The last frame's picture ([`Ppu::picture`]), in rows of 512 as its lines were drawn,
    /// and its size. As a frame ends, the buffer of its lines and this one change places.
    #[serde(with = "words")]
    pub frame: Box<[u16]>,
    pub frame_width: usize,
    pub frame_height: usize,
    /// Buffers a draw of a line works in ([`render::LineScratch`]).
    #[serde(skip)]
    scratch: render::LineScratch,
    /// What the PPU did since the emulator was built, in builds that keep counters (kept
    /// across state loads and power cycles).
    #[cfg(any(feature = "counters", debug_assertions))]
    #[serde(skip)]
    pub counters: Uncompared<PpuCounters>,
}

impl Ppu {
    pub fn new(pal: bool) -> Self {
        Self {
            r: Regs { inidisp: 0x80, ..Regs::default() },
            vram: vram::Vram::new(),
            cgram: cgram::Cgram::new(),
            oam: oam::Oam::new(),
            vmain: 0x80,
            vram_addr: 0,
            vram_latch: 0,
            oam_addr_reload: 0,
            oam_priority: false,
            oam_addr: 0,
            oam_latch: 0,
            cg_addr: 0,
            cg_high: false,
            cg_latch: 0,
            bg_latch: 0,
            hofs_latch: 0,
            m7_latch: 0,
            latched_h: 0,
            latched_v: 0,
            h_high: false,
            v_high: false,
            latched: false,
            mdr1: 0,
            mdr2: 0,
            range_over: false,
            time_over: false,
            pal,
            lines: vec![0; render::LINE_STRIDE * render::MAX_ROWS].into_boxed_slice(),
            line_hires: vec![false; render::MAX_ROWS],
            drawn: 0,
            frame_hires: false,
            interlace_frame: false,
            field: false,
            frame: vec![0; render::LINE_STRIDE * render::MAX_ROWS].into_boxed_slice(),
            frame_width: WIDTH,
            frame_height: HEIGHT,
            scratch: render::LineScratch::default(),
            #[cfg(any(feature = "counters", debug_assertions))]
            counters: Uncompared::default(),
        }
    }

    /// What the PPU did since the emulator was built, all 0 in builds that keep no counters
    /// ([`crate::counters::ENABLED`]).
    pub fn counters(&self) -> PpuCounters {
        #[cfg(any(feature = "counters", debug_assertions))]
        let counters = *self.counters;
        #[cfg(not(any(feature = "counters", debug_assertions)))]
        let counters = PpuCounters::default();
        counters
    }

    pub fn forced_blank(&self) -> bool {
        self.r.inidisp & 0x80 != 0
    }

    /// Lines 1-239 are shown with SETINI's overscan, 1-224 without.
    pub fn overscan(&self) -> bool {
        self.r.setini & 0x04 != 0
    }

    pub fn interlace(&self) -> bool {
        self.r.setini & 0x01 != 0
    }

    /// The line at which vblank starts.
    pub fn vblank_line(&self) -> u16 {
        if self.overscan() { OVERSCAN_VBLANK } else { 225 }
    }

    /// The VRAM word address of the CPU's accesses: the address with its bits rearranged by
    /// VMAIN's remapping.
    fn vram_word(&self) -> usize {
        let a = self.vram_addr;
        let remapped = match self.vmain >> 2 & 3 {
            0 => a,
            1 => (a & 0xFF00) | (a << 3 & 0xF8) | (a >> 5 & 7),
            2 => (a & 0xFE00) | (a << 3 & 0x1F8) | (a >> 6 & 7),
            _ => (a & 0xFC00) | (a << 3 & 0x3F8) | (a >> 7 & 7),
        };
        usize::from(remapped & 0x7FFF)
    }

    /// Write `bytes` to $2118 and $2119 in turn, the first to $2119 if `high`, as [`Ppu::write`]
    /// would one at a time.
    pub fn write_vram(&mut self, mut high: bool, mut bytes: &[u8], vblank: bool) {
        // Whole words, one address after another: a step of 1 after the high byte.
        if self.vmain & 0x8F == 0x80 && (vblank || self.forced_blank()) {
            if let (true, [first, rest @ ..]) = (high, bytes) {
                self.write(0x19, *first, vblank);
                (high, bytes) = (false, rest);
            }
            let (words, rest) = bytes.as_chunks();
            for &word in words {
                self.vram.set(usize::from(self.vram_addr & 0x7FFF), u16::from_le_bytes(word));
                self.vram_addr = self.vram_addr.wrapping_add(1);
            }
            bytes = rest;
        }
        for &v in bytes {
            self.write(0x18 + u8::from(high), v, vblank);
            high = !high;
        }
    }

    fn vram_step(&mut self) {
        let step = match self.vmain & 3 {
            0 => 1,
            1 => 32,
            _ => 128,
        };
        self.vram_addr = self.vram_addr.wrapping_add(step);
    }

    /// The H counter at master cycle `h` of a line of `line_cycles`: dots of 4 cycles but for
    /// dots 323 and 327, which take 6, except on the short line of 1360 (340 dots of 4). The
    /// long line of 1368 has a dot 340.
    pub fn dot(h: u64, line_cycles: u64) -> u16 {
        let d = if line_cycles == LINE_CYCLES - 4 {
            h / 4
        } else {
            match h {
                0..1292 => h / 4,
                1292..1298 => 323,
                1298..1310 => 324 + (h - 1298) / 4,
                1310..1316 => 327,
                _ => 328 + (h - 1316) / 4,
            }
        };
        d as u16
    }

    /// Latch the counters at line `v`, master cycle `h` of the line.
    pub fn latch_counters(&mut self, v: u16, h: u64, line_cycles: u64) {
        self.latched_h = Self::dot(h, line_cycles);
        self.latched_v = v;
        self.latched = true;
    }

    /// Write register $21`reg` (`reg` below $34); `vblank` tells whether the PPU is in
    /// vertical blanking, where VRAM takes writes (and in forced blank).
    pub fn write(&mut self, reg: u8, value: u8, vblank: bool) {
        let r = &mut self.r;
        match reg {
            0x00 => r.inidisp = value,
            0x01 => r.obsel = value,
            0x02 => {
                self.oam_addr_reload = (self.oam_addr_reload & 0x100) | u16::from(value);
                self.oam_addr = self.oam_addr_reload << 1;
            }
            0x03 => {
                self.oam_addr_reload = (self.oam_addr_reload & 0xFF) | u16::from(value & 1) << 8;
                self.oam_priority = value & 0x80 != 0;
                self.oam_addr = self.oam_addr_reload << 1;
            }
            0x04 => self.oam_write(value),
            0x05 => r.bgmode = value,
            0x06 => r.mosaic = value,
            0x07..=0x0A => r.bgsc[usize::from(reg - 0x07)] = value,
            0x0B | 0x0C => r.nba[usize::from(reg - 0x0B)] = value,
            0x0D..=0x14 => {
                let bg = usize::from(reg - 0x0D) / 2;
                if reg & 1 == 1 {
                    // Horizontal: the low 3 bits come from the previous write to this half.
                    r.hofs[bg] =
                        (u16::from(value) << 8 | u16::from(self.bg_latch & !7) | u16::from(self.hofs_latch & 7))
                            & 0x3FF;
                    self.hofs_latch = value;
                } else {
                    r.vofs[bg] = (u16::from(value) << 8 | u16::from(self.bg_latch)) & 0x3FF;
                }
                self.bg_latch = value;
                if reg == 0x0D {
                    r.m7hofs = m7_value(value, self.m7_latch);
                    self.m7_latch = value;
                } else if reg == 0x0E {
                    r.m7vofs = m7_value(value, self.m7_latch);
                    self.m7_latch = value;
                }
            }
            0x15 => self.vmain = value,
            0x16 | 0x17 => {
                self.vram_addr = if reg == 0x16 {
                    (self.vram_addr & 0xFF00) | u16::from(value)
                } else {
                    (self.vram_addr & 0x00FF) | u16::from(value) << 8
                };
                self.vram_latch = self.vram[self.vram_word()];
            }
            0x18 | 0x19 => {
                let high = reg == 0x19;
                if vblank || self.forced_blank() {
                    let a = self.vram_word();
                    let word = self.vram[a];
                    self.vram.set(
                        a,
                        if high { (word & 0x00FF) | u16::from(value) << 8 } else { (word & 0xFF00) | u16::from(value) },
                    );
                }
                if high == (self.vmain & 0x80 != 0) {
                    self.vram_step();
                }
            }
            0x1A => r.m7sel = value,
            0x1B..=0x1E => {
                r.m7[usize::from(reg - 0x1B)] = i16::from_le_bytes([self.m7_latch, value]);
                self.m7_latch = value;
            }
            0x1F => {
                r.m7x = m7_value(value, self.m7_latch);
                self.m7_latch = value;
            }
            0x20 => {
                r.m7y = m7_value(value, self.m7_latch);
                self.m7_latch = value;
            }
            0x21 => {
                self.cg_addr = value;
                self.cg_high = false;
            }
            0x22 => {
                if self.cg_high {
                    let c = u16::from_le_bytes([self.cg_latch, value & 0x7F]);
                    self.cgram.set(usize::from(self.cg_addr), c);
                    self.cg_addr = self.cg_addr.wrapping_add(1);
                } else {
                    self.cg_latch = value;
                }
                self.cg_high = !self.cg_high;
            }
            0x23 => r.w12sel = value,
            0x24 => r.w34sel = value,
            0x25 => r.wobjsel = value,
            0x26..=0x29 => r.wh[usize::from(reg - 0x26)] = value,
            0x2A => r.wbglog = value,
            0x2B => r.wobjlog = value,
            0x2C => r.tm = value,
            0x2D => r.ts = value,
            0x2E => r.tmw = value,
            0x2F => r.tsw = value,
            0x30 => r.cgwsel = value,
            0x31 => r.cgadsub = value,
            0x32 => {
                let c = u16::from(value & 0x1F);
                for (bit, shift) in [(0x20, 0), (0x40, 5), (0x80, 10)] {
                    if value & bit != 0 {
                        r.coldata = (r.coldata & !(0x1F << shift)) | c << shift;
                    }
                }
            }
            0x33 => r.setini = value,
            _ => {}
        }
    }

    fn oam_write(&mut self, value: u8) {
        let addr = usize::from(self.oam_addr);
        if addr & 1 == 0 {
            self.oam_latch = value;
        }
        if addr >= 0x200 {
            // The high table: written at once, repeated over the rest of the 1 KiB space.
            self.oam.set(0x200 + (addr & 0x1F), value);
        } else if addr & 1 == 1 {
            // The low table: a word at a time.
            self.oam.set(addr - 1, self.oam_latch);
            self.oam.set(addr, value);
        }
        self.oam_addr = (self.oam_addr + 1) & 0x3FF;
    }

    /// Read register $21`reg` (`reg` below $40, not $37), in field `field`; `None` for a
    /// register that reads the S-CPU's open bus.
    pub fn read(&mut self, reg: u8, field: bool) -> Option<u8> {
        let value = match reg {
            0x34..=0x36 => {
                let product = i32::from(self.r.m7[0]) * i32::from((self.r.m7[1] >> 8) as i8);
                let v = (product >> (8 * (reg - 0x34))) as u8;
                self.mdr1 = v;
                v
            }
            0x38 => {
                let addr = usize::from(self.oam_addr);
                let v = if addr >= 0x200 { self.oam[0x200 + (addr & 0x1F)] } else { self.oam[addr] };
                self.oam_addr = (self.oam_addr + 1) & 0x3FF;
                self.mdr1 = v;
                v
            }
            0x39 | 0x3A => {
                let high = reg == 0x3A;
                let v = if high { (self.vram_latch >> 8) as u8 } else { self.vram_latch as u8 };
                if high == (self.vmain & 0x80 != 0) {
                    self.vram_latch = self.vram[self.vram_word()];
                    self.vram_step();
                }
                self.mdr1 = v;
                v
            }
            0x3B => {
                let c = self.cgram[usize::from(self.cg_addr)];
                let v = if self.cg_high {
                    self.cg_addr = self.cg_addr.wrapping_add(1);
                    (self.mdr2 & 0x80) | (c >> 8) as u8
                } else {
                    c as u8
                };
                self.cg_high = !self.cg_high;
                self.mdr2 = v;
                v
            }
            0x3C => {
                let v =
                    if self.h_high { (self.mdr2 & 0xFE) | (self.latched_h >> 8) as u8 } else { self.latched_h as u8 };
                self.h_high = !self.h_high;
                self.mdr2 = v;
                v
            }
            0x3D => {
                let v =
                    if self.v_high { (self.mdr2 & 0xFE) | (self.latched_v >> 8) as u8 } else { self.latched_v as u8 };
                self.v_high = !self.v_high;
                self.mdr2 = v;
                v
            }
            0x3E => {
                let v =
                    u8::from(self.time_over) << 7 | u8::from(self.range_over) << 6 | (self.mdr1 & 0x10) | PPU1_VERSION;
                self.mdr1 = v;
                v
            }
            0x3F => {
                // The field (bit 7), the latch flag (6), the region (4: PAL), the version.
                let v = u8::from(field) << 7
                    | u8::from(self.latched) << 6
                    | (self.mdr2 & 0x20)
                    | u8::from(self.pal) << 4
                    | PPU2_VERSION;
                self.latched = false;
                self.h_high = false;
                self.v_high = false;
                self.mdr2 = v;
                v
            }
            // The write-only registers at $21x4-$21x6 and $21x8-$21xA read PPU1's open bus.
            r if r < 0x34 && matches!(r & 0x0F, 0x4..=0x6 | 0x8..=0xA) => self.mdr1,
            _ => return None,
        };
        Some(value)
    }

    /// The start of a frame, interlaced or not, of field `field`: out of forced blank, the
    /// sprite overflow flags clear.
    pub fn frame_start(&mut self, interlace: bool, field: bool) {
        self.interlace_frame = interlace;
        self.field = field;
        self.frame_hires = false;
        if !self.forced_blank() {
            self.range_over = false;
            self.time_over = false;
        }
    }

    /// The start of vblank: the frame's picture is done, and the OAM address goes back to
    /// what $2102-$2103 set.
    pub fn vblank(&mut self) {
        self.finish_frame(self.vblank_line());
        if !self.forced_blank() {
            self.oam_addr = self.oam_addr_reload << 1;
        }
    }
}

/// A 13-bit signed Mode 7 value from its two writes.
fn m7_value(high: u8, low: u8) -> i16 {
    (i16::from_le_bytes([low, high]) << 3) >> 3
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With every step and remapping of the address, from either port, in vblank and out of it.
    #[test]
    fn vram_takes_bytes_at_once_as_one_at_a_time() {
        let bytes: Vec<u8> = (0..301).map(|i| (i * 7 + i / 256 + 1) as u8).collect();
        for vmain in (0..0x10).chain(0x80..0x90) {
            for (vblank, high, len) in [(true, false, 301), (true, true, 300), (true, true, 1), (false, false, 300)] {
                let mut p = Ppu::new(false);
                p.write(0x00, 0x0F, true);
                p.write(0x15, vmain, true);
                // Up to the last word and on from the first.
                p.write(0x16, 0xC0, true);
                p.write(0x17, 0x7F, true);
                let mut one = p.clone();
                p.write_vram(high, &bytes[..len], vblank);
                for (i, &v) in bytes[..len].iter().enumerate() {
                    one.write(0x18 + u8::from(high != (i % 2 == 1)), v, vblank);
                }
                assert!(p == one, "VMAIN {vmain:02X}, vblank {vblank}, {len} bytes, high first: {high}");
            }
        }
    }

    #[test]
    fn vram_takes_writes_in_vblank_and_steps_its_address() {
        let mut p = Ppu::new(false);
        p.write(0x15, 0x80, true);
        p.write(0x16, 0x00, true);
        p.write(0x17, 0x10, true);
        for (i, w) in [0x1234u16, 0x5678].into_iter().enumerate() {
            p.write(0x18, w as u8, true);
            p.write(0x19, (w >> 8) as u8, true);
            assert_eq!(p.vram[0x1000 + i], w);
        }
        // Rendering: writes do nothing, the address still steps.
        p.write(0x00, 0x0F, true);
        p.write(0x18, 0xAA, false);
        p.write(0x19, 0xBB, false);
        assert_eq!(p.vram[0x1002], 0);
        assert_eq!(p.vram_addr, 0x1003);
        // Reads come from the word fetched when the address was set.
        p.write(0x16, 0x00, true);
        p.write(0x17, 0x10, true);
        let lo = p.read(0x39, false).unwrap();
        let hi = p.read(0x3A, false).unwrap();
        assert_eq!(u16::from_le_bytes([lo, hi]), 0x1234);
    }

    #[test]
    fn cgram_and_oam_take_pairs_of_bytes() {
        let mut p = Ppu::new(false);
        p.write(0x21, 5, true);
        p.write(0x22, 0xFF, true);
        assert_eq!(p.cgram[5], 0, "the first byte waits for the second");
        p.write(0x22, 0xFF, true);
        assert_eq!(p.cgram[5], 0x7FFF);
        p.write(0x02, 1, true);
        p.write(0x03, 0, true);
        for b in [1, 2, 3, 4] {
            p.write(0x04, b, true);
        }
        assert_eq!(&p.oam[2..6], [1, 2, 3, 4]);
        p.write(0x02, 0x10, true);
        p.write(0x03, 1, true);
        p.write(0x04, 0x99, true);
        assert_eq!(p.oam[0x220 - 0x20], 0x99, "the high table at once, repeated past $21F");
    }

    #[test]
    fn scroll_registers_take_two_writes() {
        let mut p = Ppu::new(false);
        p.write(0x0D, 0x34, true);
        p.write(0x0D, 0x12, true);
        assert_eq!(p.r.hofs[0], 0x234);
        assert_eq!(p.r.m7hofs, 0x1234 - 0x2000, "Mode 7 keeps 13 bits, signed");
        p.write(0x10, 0x78, true);
        p.write(0x10, 0x03, true);
        assert_eq!(p.r.vofs[1], 0x378);
    }

    #[test]
    fn the_long_dots_of_a_line() {
        assert_eq!(Ppu::dot(0, 1364), 0);
        assert_eq!(Ppu::dot(1291, 1364), 322);
        assert_eq!(Ppu::dot(1297, 1364), 323);
        assert_eq!(Ppu::dot(1310, 1364), 327);
        assert_eq!(Ppu::dot(1363, 1364), 339);
        assert_eq!(Ppu::dot(1359, 1360), 339);
        assert_eq!(Ppu::dot(1367, 1368), 340);
    }

    #[test]
    fn the_multiplier_takes_m7a_and_the_high_byte_of_m7b() {
        let mut p = Ppu::new(false);
        for v in [0x00, 0x10] {
            p.write(0x1B, v, true);
        }
        for v in [0x00, 0xFE] {
            p.write(0x1C, v, true);
        }
        let product = [0x34, 0x35, 0x36].map(|r| p.read(r, false).unwrap());
        assert_eq!(product, [0x00, 0xE0, 0xFF], "$1000 × -2");
    }
}
