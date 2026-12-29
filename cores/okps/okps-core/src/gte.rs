//! The Geometry Transformation Engine, coprocessor 2.
//!
//! The registers are held as the processor reads them (a 16-bit one extended to 32 bits), so
//! that a move from most of them is a copy. The sums are of 44 bits (MAC1 to MAC3) and 32 bits
//! (MAC0): what does not fit sets a flag and wraps after each addition.

use serde::{Deserialize, Serialize};

/// Data registers, by their numbers.
mod d {
    pub const RGBC: usize = 6;
    pub const OTZ: usize = 7;
    pub const IR0: usize = 8;
    pub const SXY0: usize = 12;
    pub const SXY1: usize = 13;
    pub const SXY2: usize = 14;
    pub const SXYP: usize = 15;
    pub const SZ0: usize = 16;
    pub const SZ3: usize = 19;
    pub const RGB0: usize = 20;
    pub const RGB2: usize = 22;
    pub const MAC0: usize = 24;
    pub const IRGB: usize = 28;
    pub const ORGB: usize = 29;
    pub const LZCS: usize = 30;
    pub const LZCR: usize = 31;
}

/// Control registers, by their numbers.
mod c {
    pub const TR: usize = 5;
    pub const BK: usize = 13;
    pub const FC: usize = 21;
    pub const OFX: usize = 24;
    pub const OFY: usize = 25;
    pub const H: usize = 26;
    pub const DQA: usize = 27;
    pub const DQB: usize = 28;
    pub const ZSF3: usize = 29;
    pub const ZSF4: usize = 30;
    pub const FLAG: usize = 31;
}

/// The matrices of a command: the first control register of the rotation, light and colour ones.
const ROTATION: usize = 0;
const LIGHT: usize = 8;
const COLOUR: usize = 16;

/// The flags that bit 31 of FLAG is set for.
const ERRORS: u32 = 0x7F87_E000;

/// The reciprocals that the division starts from.
static UNR: [u8; 0x101] = {
    let mut table = [0; 0x101];
    let mut i = 0;
    while i < 0x101 {
        let v = (0x4_0000 / (i as i32 + 0x100) + 1) / 2 - 0x101;
        table[i] = if v > 0 { v as u8 } else { 0 };
        i += 1;
    }
    table
};

/// The GTE's registers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct Gte {
    pub data: [u32; 32],
    pub control: [u32; 32],
}

/// The two halves of a register, the lower first.
fn halves(v: u32) -> [i64; 2] {
    [i64::from(v as i16), i64::from((v >> 16) as i16)]
}

/// Cycles that `command` takes: the processor waits as long before it reads a register or gives
/// another command.
pub fn cycles(command: u32) -> u64 {
    match command & 0x3F {
        0x01 => 15,
        0x06 => 8,
        0x0C => 6,
        0x10 | 0x11 | 0x12 | 0x29 => 8,
        0x13 => 19,
        0x14 => 13,
        0x16 => 44,
        0x1B => 17,
        0x1C => 11,
        0x1E => 14,
        0x20 => 30,
        0x2A => 17,
        0x28 | 0x2D | 0x3D | 0x3E => 5,
        0x2E => 6,
        0x30 => 23,
        0x3F => 39,
        _ => 5,
    }
}

impl Gte {
    /// Data register `n`, as MFC2 and SWC2 read it.
    #[inline]
    pub fn read_data(&self, n: usize) -> u32 {
        match n {
            d::SXYP => self.data[d::SXY2],
            d::IRGB | d::ORGB => {
                let five = |n| ((self.data[d::IR0 + n] as i32) >> 7).clamp(0, 0x1F) as u32;
                five(1) | five(2) << 5 | five(3) << 10
            }
            _ => self.data[n],
        }
    }

    /// Writes data register `n`, as MTC2 and LWC2 do.
    #[inline]
    pub fn write_data(&mut self, n: usize, v: u32) {
        match n {
            1 | 3 | 5 | d::IR0..=11 => self.data[n] = v as i16 as u32,
            d::OTZ | d::SZ0..=d::SZ3 => self.data[n] = v & 0xFFFF,
            d::SXYP => self.push_xy(v),
            d::IRGB => {
                for i in 0..3 {
                    self.data[d::IR0 + 1 + i] = (v >> (5 * i) & 0x1F) << 7;
                }
            }
            d::ORGB | d::LZCR => {}
            d::LZCS => {
                self.data[d::LZCS] = v;
                self.data[d::LZCR] = if v as i32 >= 0 { v.leading_zeros() } else { v.leading_ones() };
            }
            _ => self.data[n] = v,
        }
    }

    /// Control register `n`, as CFC2 reads it.
    #[inline]
    pub fn read_control(&self, n: usize) -> u32 {
        self.control[n]
    }

    /// Writes control register `n`, as CTC2 does.
    #[inline]
    pub fn write_control(&mut self, n: usize, v: u32) {
        self.control[n] = match n {
            4 | 12 | 20 | c::H | c::DQA | c::ZSF3 | c::ZSF4 => v as i16 as u32,
            c::FLAG => v & 0x7FFF_F000 | u32::from(v & ERRORS != 0) << 31,
            _ => v,
        };
    }

    /// Runs a command, the lower 25 bits of its instruction.
    pub fn command(&mut self, op: u32) {
        self.control[c::FLAG] = 0;
        let sf = if op & 1 << 19 != 0 { 12 } else { 0 };
        let lm = op & 1 << 10 != 0;
        match op & 0x3F {
            0x01 => self.perspective(0, sf, lm, true),
            0x06 => self.normal_clip(),
            0x0C => self.cross_product(sf, lm),
            0x10 => self.depth_cue(self.data[d::RGBC], sf, lm),
            0x11 => {
                let mac = self.ir().map(|v| v << 12);
                self.interpolate(mac, sf, lm);
                self.push_colour();
            }
            0x12 => self.multiply(op, sf, lm),
            0x13 => self.normal_colour(0, sf, lm, Shade::DepthCue),
            0x14 => self.colour(sf, lm, Shade::DepthCue),
            0x16 => (0..3).for_each(|v| self.normal_colour(v, sf, lm, Shade::DepthCue)),
            0x1B => self.normal_colour(0, sf, lm, Shade::Colour),
            0x1C => self.colour(sf, lm, Shade::Colour),
            0x1E => self.normal_colour(0, sf, lm, Shade::Light),
            0x20 => (0..3).for_each(|v| self.normal_colour(v, sf, lm, Shade::Light)),
            0x28 => {
                let squares = self.ir().map(|v| v * v);
                self.set_mac_ir(squares, sf, lm);
            }
            0x29 => {
                let mac = self.lit();
                self.interpolate(mac, sf, lm);
                self.push_colour();
            }
            0x2A => (0..3).for_each(|_| self.depth_cue(self.data[d::RGB0], sf, lm)),
            0x2D => self.average_z(c::ZSF3, 1),
            0x2E => self.average_z(c::ZSF4, 0),
            0x30 => (0..3).for_each(|v| self.perspective(v, sf, lm, v == 2)),
            0x3D => self.general(sf, lm, false),
            0x3E => self.general(sf, lm, true),
            0x3F => (0..3).for_each(|v| self.normal_colour(v, sf, lm, Shade::Colour)),
            _ => {}
        }
        if self.control[c::FLAG] & ERRORS != 0 {
            self.control[c::FLAG] |= 1 << 31;
        }
    }

    fn flag(&mut self, bit: u32) {
        self.control[c::FLAG] |= 1 << bit;
    }

    // ------------------------------------------------------------------ operands

    fn ir0(&self) -> i64 {
        i64::from(self.data[d::IR0] as i32)
    }

    fn ir(&self) -> [i64; 3] {
        [1, 2, 3].map(|i| i64::from(self.data[d::IR0 + i] as i32))
    }

    /// Vector `n`, V0 to V2.
    fn vector(&self, n: usize) -> [i64; 3] {
        let [x, y] = halves(self.data[2 * n]);
        [x, y, i64::from(self.data[2 * n + 1] as i32)]
    }

    /// The matrix in the control registers from `first` on.
    fn matrix(&self, first: usize) -> [[i64; 3]; 3] {
        let r = &self.control[first..first + 5];
        let [[a, b], [c, d], [e, f], [g, h], [i, _]] = [r[0], r[1], r[2], r[3], r[4]].map(halves);
        [[a, b, c], [d, e, f], [g, h, i]]
    }

    /// The three 32-bit control registers from `first` on.
    fn translation(&self, first: usize) -> [i64; 3] {
        [0, 1, 2].map(|i| i64::from(self.control[first + i] as i32))
    }

    // ------------------------------------------------------------------ results

    /// The sum `v` for MAC`n`, 44 bits of it, with the flag of what does not fit.
    fn mac44(&mut self, n: usize, v: i64) -> i64 {
        if v >= 1 << 43 {
            self.flag(31 - n as u32);
        } else if v < -(1 << 43) {
            self.flag(28 - n as u32);
        }
        v << 20 >> 20
    }

    /// Sets MAC0 to the sum `v`, of which it keeps 32 bits.
    fn set_mac0(&mut self, v: i64) {
        if v > i64::from(i32::MAX) {
            self.flag(16);
        } else if v < i64::from(i32::MIN) {
            self.flag(15);
        }
        self.data[d::MAC0] = v as u32;
    }

    /// `v` as IR`n` holds it, with the flag if it does not fit.
    fn saturate_ir(&mut self, n: usize, v: i64, lm: bool) -> i64 {
        let to = v.clamp(if lm { 0 } else { -0x8000 }, 0x7FFF);
        if to != v {
            self.flag(25 - n as u32);
        }
        to
    }

    /// Sets MAC1 to MAC3 and IR1 to IR3 from `sums`, shifted right by `sf`.
    fn set_mac_ir(&mut self, sums: [i64; 3], sf: u32, lm: bool) {
        for (i, sum) in sums.into_iter().enumerate() {
            let mac = (sum >> sf) as i32;
            self.data[d::MAC0 + 1 + i] = mac as u32;
            self.data[d::IR0 + 1 + i] = self.saturate_ir(i + 1, i64::from(mac), lm) as u32;
        }
    }

    fn push_xy(&mut self, v: u32) {
        self.data[d::SXY0] = self.data[d::SXY1];
        self.data[d::SXY1] = self.data[d::SXY2];
        self.data[d::SXY2] = v;
    }

    /// Puts MAC1 to MAC3 over 16 into the colours, with RGBC's code.
    fn push_colour(&mut self) {
        let mut rgb = self.data[d::RGBC] & 0xFF00_0000;
        for i in 0..3 {
            let v = (self.data[d::MAC0 + 1 + i] as i32) >> 4;
            let to = v.clamp(0, 0xFF);
            if to != v {
                self.flag(21 - i as u32);
            }
            rgb |= (to as u32) << (8 * i);
        }
        self.data[d::RGB0] = self.data[d::RGB0 + 1];
        self.data[d::RGB0 + 1] = self.data[d::RGB2];
        self.data[d::RGB2] = rgb;
    }

    // ------------------------------------------------------------------ calculations

    /// `matrix * vector + translation * 1000h`, each sum checked as it grows.
    #[inline(always)]
    fn transform(&mut self, matrix: &[[i64; 3]; 3], vector: [i64; 3], translation: [i64; 3]) -> [i64; 3] {
        // The products have 31 bits: with less than 31 in the translation too, as nearly all programs have
        // it, no sum gets near 44.
        if translation.iter().any(|t| !(-1 << 30..1 << 30).contains(t)) {
            return self.transform_far(matrix, vector, translation);
        }
        [0, 1, 2].map(|i| {
            let [a, b, c] = matrix[i];
            (translation[i] << 12) + a * vector[0] + b * vector[1] + c * vector[2]
        })
    }

    /// [`Gte::transform`] for any translation.
    #[cold]
    #[inline(never)]
    fn transform_far(&mut self, matrix: &[[i64; 3]; 3], vector: [i64; 3], translation: [i64; 3]) -> [i64; 3] {
        let mut out = [0; 3];
        for i in 0..3 {
            let row = &matrix[i];
            let mut sum = self.mac44(i + 1, (translation[i] << 12) + row[0] * vector[0]);
            sum = self.mac44(i + 1, sum + row[1] * vector[1]);
            out[i] = self.mac44(i + 1, sum + row[2] * vector[2]);
        }
        out
    }

    /// H / SZ3 with 16 bits of fraction, as near as the hardware's division comes.
    fn divide(&mut self) -> i64 {
        let (h, z) = (self.control[c::H] & 0xFFFF, self.data[d::SZ3]);
        if h >= 2 * z {
            self.flag(17);
            return 0x1_FFFF;
        }
        let shift = (z as u16).leading_zeros();
        let (n, z) = (u64::from(h) << shift, z << shift);
        let u = i64::from(UNR[(z as usize - 0x7FC0) >> 7]) + 0x101;
        let z = i64::from(z);
        let r = (0x200_0080 - z * u) >> 8;
        let r = (0x80 + r * u) >> 8;
        ((n as i64 * r + 0x8000) >> 16).min(0x1_FFFF)
    }

    /// RTPS of vector `v`, and with `depth` its last step, the depth cueing.
    fn perspective(&mut self, v: usize, sf: u32, lm: bool, depth: bool) {
        let sums = self.transform(&self.matrix(ROTATION), self.vector(v), self.translation(c::TR));
        for (i, &sum) in sums[..2].iter().enumerate() {
            let mac = (sum >> sf) as i32;
            self.data[d::MAC0 + 1 + i] = mac as u32;
            self.data[d::IR0 + 1 + i] = self.saturate_ir(i + 1, i64::from(mac), lm) as u32;
        }
        // The flag of IR3 is that of the sum shifted by 12, whatever the command says.
        let (mac, z) = ((sums[2] >> sf) as i32, sums[2] >> 12);
        self.data[d::MAC0 + 3] = mac as u32;
        self.saturate_ir(3, i64::from(z as i32), false);
        self.data[d::IR0 + 3] = mac.clamp(if lm { 0 } else { -0x8000 }, 0x7FFF) as u32;
        self.data.copy_within(d::SZ0 + 1..=d::SZ3, d::SZ0);
        self.data[d::SZ3] = self.saturate_z(z);

        let ratio = self.divide();
        let mut xy = [0; 2];
        for (i, offset) in [c::OFX, c::OFY].into_iter().enumerate() {
            let sum = i64::from(self.control[offset] as i32) + ratio * self.ir()[i];
            self.set_mac0(sum);
            let v = sum >> 16;
            xy[i] = v.clamp(-0x400, 0x3FF);
            if xy[i] != v {
                self.flag(14 - i as u32);
            }
        }
        self.push_xy(xy[0] as u32 & 0xFFFF | (xy[1] as u32) << 16);
        if depth {
            let sum = i64::from(self.control[c::DQB] as i32) + ratio * i64::from(self.control[c::DQA] as i32);
            self.set_mac0(sum);
            let v = sum >> 12;
            let to = v.clamp(0, 0x1000);
            if to != v {
                self.flag(12);
            }
            self.data[d::IR0] = to as u32;
        }
    }

    fn saturate_z(&mut self, v: i64) -> u32 {
        let to = v.clamp(0, 0xFFFF);
        if to != v {
            self.flag(18);
        }
        to as u32
    }

    fn normal_clip(&mut self) {
        let [[x0, y0], [x1, y1], [x2, y2]] = [d::SXY0, d::SXY1, d::SXY2].map(|n| halves(self.data[n]));
        self.set_mac0(x0 * y1 + x1 * y2 + x2 * y0 - x0 * y2 - x1 * y0 - x2 * y1);
    }

    /// OTZ from the depths `first` to 3, scaled by control register `factor`.
    fn average_z(&mut self, factor: usize, first: usize) {
        let sum: i64 = (first..4).map(|i| i64::from(self.data[d::SZ0 + i])).sum();
        let v = sum * i64::from(self.control[factor] as i32);
        self.set_mac0(v);
        self.data[d::OTZ] = self.saturate_z(v >> 12);
    }

    fn cross_product(&mut self, sf: u32, lm: bool) {
        let ([x, y, z], m) = (self.ir(), self.matrix(ROTATION));
        let (a, b, c) = (m[0][0], m[1][1], m[2][2]);
        self.set_mac_ir([z * b - y * c, x * c - z * a, y * a - x * b], sf, lm);
    }

    /// MVMVA.
    fn multiply(&mut self, op: u32, sf: u32, lm: bool) {
        let matrix = match op >> 17 & 3 {
            0 => self.matrix(ROTATION),
            1 => self.matrix(LIGHT),
            2 => self.matrix(COLOUR),
            // No matrix: what the multipliers happen to get.
            _ => {
                let r = i64::from(self.data[d::RGBC] & 0xFF) << 4;
                let m = self.matrix(ROTATION);
                [[-r, r, self.ir0()], [m[0][2]; 3], [m[1][1]; 3]]
            }
        };
        let vector = match op >> 15 & 3 {
            3 => self.ir(),
            n => self.vector(n as usize),
        };
        let sums = match op >> 13 & 3 {
            0 => self.transform(&matrix, vector, self.translation(c::TR)),
            1 => self.transform(&matrix, vector, self.translation(c::BK)),
            3 => self.transform(&matrix, vector, [0; 3]),
            // The far colour is added to the first product, which only sets flags.
            _ => {
                let far = self.translation(c::FC);
                let mut out = [0; 3];
                for i in 0..3 {
                    let lost = self.mac44(i + 1, (far[i] << 12) + matrix[i][0] * vector[0]);
                    self.saturate_ir(i + 1, i64::from((lost >> sf) as i32), false);
                    let sum = self.mac44(i + 1, matrix[i][1] * vector[1]);
                    out[i] = self.mac44(i + 1, sum + matrix[i][2] * vector[2]);
                }
                out
            }
        };
        self.set_mac_ir(sums, sf, lm);
    }

    /// `mac + (FC - mac) * IR0`, into MAC1 to MAC3 and IR1 to IR3.
    fn interpolate(&mut self, mac: [i64; 3], sf: u32, lm: bool) {
        let (far, ir0) = (self.translation(c::FC), self.ir0());
        let mut sums = [0; 3];
        for i in 0..3 {
            let to = self.mac44(i + 1, (far[i] << 12) - mac[i]);
            let ir = self.saturate_ir(i + 1, i64::from((to >> sf) as i32), false);
            sums[i] = self.mac44(i + 1, ir * ir0 + mac[i]);
        }
        self.set_mac_ir(sums, sf, lm);
    }

    fn depth_cue(&mut self, rgb: u32, sf: u32, lm: bool) {
        let mac = [0, 8, 16].map(|shift| i64::from(rgb >> shift & 0xFF) << 16);
        self.interpolate(mac, sf, lm);
        self.push_colour();
    }

    /// The colour of RGBC times IR1 to IR3.
    fn lit(&self) -> [i64; 3] {
        let (rgb, ir) = (self.data[d::RGBC], self.ir());
        [0, 1, 2].map(|i| (i64::from(rgb >> (8 * i) & 0xFF) * ir[i]) << 4)
    }

    /// The light of vector `v` as a normal, then its colour.
    fn normal_colour(&mut self, v: usize, sf: u32, lm: bool, shade: Shade) {
        let sums = self.transform(&self.matrix(LIGHT), self.vector(v), [0; 3]);
        self.set_mac_ir(sums, sf, lm);
        self.colour(sf, lm, shade);
    }

    /// The colour of the light in IR1 to IR3.
    fn colour(&mut self, sf: u32, lm: bool, shade: Shade) {
        let sums = self.transform(&self.matrix(COLOUR), self.ir(), self.translation(c::BK));
        self.set_mac_ir(sums, sf, lm);
        match shade {
            Shade::Light => {}
            Shade::Colour => {
                let mac = self.lit();
                self.set_mac_ir(mac, sf, lm);
            }
            Shade::DepthCue => {
                let mac = self.lit();
                self.interpolate(mac, sf, lm);
            }
        }
        self.push_colour();
    }

    /// GPF, and with `base` GPL.
    fn general(&mut self, sf: u32, lm: bool, base: bool) {
        let (ir, ir0) = (self.ir(), self.ir0());
        let mut sums = [0; 3];
        for i in 0..3 {
            let mac = if base { i64::from(self.data[d::MAC0 + 1 + i] as i32) << sf } else { 0 };
            sums[i] = self.mac44(i + 1, ir[i] * ir0 + mac);
        }
        self.set_mac_ir(sums, sf, lm);
        self.push_colour();
    }
}

/// What a light becomes in the commands NCS, NCCS, NCDS and the like.
#[derive(Debug, Clone, Copy)]
enum Shade {
    /// The colour itself.
    Light,
    /// RGBC lit by it.
    Colour,
    /// That, between it and the far colour.
    DepthCue,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn registers_read_back_as_the_hardware_has_them() {
        let mut g = Gte::default();
        g.write_data(1, 0x1234_8765);
        assert_eq!(g.read_data(1), 0xFFFF_8765);
        g.write_data(7, 0xFFFF_8765);
        assert_eq!(g.read_data(7), 0x8765);
        g.write_control(26, 0x8000);
        assert_eq!(g.read_control(26), 0xFFFF_8000, "H reads back signed");
        for (v, n) in [(0, 32), (1, 31), (0xFFFF_FFFF, 32), (0x8000_0000, 1), (0x7FFF_FFFF, 1)] {
            g.write_data(30, v);
            assert_eq!(g.read_data(31), n);
        }
        g.write_data(28, 0x7FFF);
        assert_eq!((g.read_data(9), g.read_data(29)), (0xF80, 0x7FFF));
        for i in 1..=3 {
            g.write_data(15, i);
        }
        assert_eq!([12, 13, 14, 15].map(|n| g.read_data(n)), [1, 2, 3, 3]);
    }

    #[test]
    fn division_overflows_when_the_vertex_is_too_near() {
        let mut g = Gte::default();
        g.control[c::H] = 200;
        g.data[d::SZ3] = 100;
        assert_eq!((g.divide(), g.control[c::FLAG]), (0x1_FFFF, 1 << 17));
        g.control[c::FLAG] = 0;
        g.data[d::SZ3] = 200;
        assert_eq!((g.divide(), g.control[c::FLAG]), (0x1_0000, 0));
    }

    #[test]
    fn transforms_near_and_far_are_alike() {
        let mut rng = Rng(1);
        let (mut near, mut flagged) = (0, 0);
        for n in 0..200_000 {
            let mut factor = || match rng.next() % 4 {
                0 => -0x8000,
                1 => 0x7FFF,
                _ => i64::from(rng.next() as i16),
            };
            let matrix = [(); 3].map(|()| [(); 3].map(|()| factor()));
            let vector = [(); 3].map(|()| factor());
            // Where the checks begin, where sums get to 44 bits, or anywhere.
            let translation = [(); 3].map(|()| {
                let by = i64::from(rng.next() % 0x10_0000);
                let v = match (n + rng.next() % 2) % 5 {
                    0 => (1 << 30) + by - 0x8_0000,
                    1 => i64::from(i32::MAX) - by,
                    2 => i64::from(rng.next() as i32),
                    _ => by - 0x8_0000,
                };
                if rng.next().is_multiple_of(2) { v } else { -v }
            });
            let (mut gte, mut checked) = (Gte::default(), Gte::default());
            let sums = gte.transform(&matrix, vector, translation);
            assert_eq!(
                sums,
                checked.transform_far(&matrix, vector, translation),
                "{matrix:?} {vector:?} {translation:?}"
            );
            assert_eq!(gte, checked, "{matrix:?} {vector:?} {translation:?}");
            near += u32::from(translation.iter().all(|t| t.abs() < 1 << 30));
            flagged += u32::from(checked.control[c::FLAG] != 0);
        }
        assert!(near > 10_000 && flagged > 10_000, "{near}, {flagged}");
    }
}
