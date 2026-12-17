//! The clocks: the S-CPU and the PPUs run on the master clock, the S-SMP and the S-DSP on the
//! APU's own oscillator, the µPD77C25 of a DSP-n cartridge and the Cx4 on the board's. Times
//! are counted in master cycles since power-on; the S-SMP's, the µPD77C25's and the Cx4's in
//! their own cycles, which [`Timing::smp_cycles`], [`Timing::upd77c25_cycles`] and
//! [`Timing::cx4_cycles`] convert to.

use crate::cart::Region;

/// The NTSC master clock: 6 times the colour subcarrier of 315/88 MHz.
pub const NTSC_MASTER_HZ: f64 = 236_250_000.0 / 11.0;
/// The PAL master clock: 4.8 times the colour subcarrier of 4.43361875 MHz.
pub const PAL_MASTER_HZ: f64 = 21_281_370.0;
/// The APU's oscillator. Its nominal 24.576 MHz runs faster on consoles, whose S-DSP
/// measures at about 32040 samples a second; this is that rate times 768.
pub const APU_HZ: u32 = 32_040 * 768;
/// S-SMP cycles a second: the oscillator divided by 24.
pub const SMP_HZ: u32 = APU_HZ / 24;
/// Samples a second of the S-DSP: one every 32 S-SMP cycles.
pub const DSP_RATE: u32 = SMP_HZ / 32;

/// The oscillator of the boards with a µPD77C25 (DSP-n), which runs an instruction a cycle.
pub const UPD77C25_HZ: u32 = 7_600_000;

/// Master cycles of a line, but for the short and long lines (see [`Timing::line_cycles`]).
pub const LINE_CYCLES: u64 = 1364;

/// The timing of a region's consoles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub region: Region,
}

impl Timing {
    pub fn new(region: Region) -> Self {
        Self { region }
    }

    pub fn master_hz(self) -> f64 {
        match self.region {
            Region::Ntsc => NTSC_MASTER_HZ,
            Region::Pal => PAL_MASTER_HZ,
        }
    }

    /// Lines of a frame: 262 or 312, and one more in a field of interlaced video whose field
    /// bit is clear.
    pub fn lines(self, interlace: bool, field: bool) -> u16 {
        let base = match self.region {
            Region::Ntsc => 262,
            Region::Pal => 312,
        };
        base + u16::from(interlace && !field)
    }

    /// Master cycles of line `v`: 1364, but 1360 for line 240 of an NTSC frame without
    /// interlace whose field bit is set, and 1368 for line 311 of an interlaced PAL frame
    /// whose field bit is set.
    pub fn line_cycles(self, v: u16, interlace: bool, field: bool) -> u64 {
        match self.region {
            Region::Ntsc if !interlace && field && v == 240 => LINE_CYCLES - 4,
            Region::Pal if interlace && field && v == 311 => LINE_CYCLES + 4,
            _ => LINE_CYCLES,
        }
    }

    /// Frames a second, of non-interlaced video: two frames, one with the short line.
    pub fn frame_rate(self) -> f64 {
        let two_frames: u64 = (0..2)
            .map(|f| (0..self.lines(false, f == 1)).map(|v| self.line_cycles(v, false, f == 1)).sum::<u64>())
            .sum();
        self.master_hz() * 2.0 / two_frames as f64
    }

    /// S-SMP cycles in the first `master` master cycles: their ratio of clocks, reduced
    /// (NTSC 15664/328125, PAL 34176/709379), rounded down.
    pub fn smp_cycles(self, master: u64) -> u64 {
        let (num, den) = self.smp_ratio();
        scale(master, num, den)
    }

    /// The master cycle at which S-SMP cycle `smp` has started, rounded up.
    pub fn master_of_smp(self, smp: u64) -> u64 {
        let (num, den) = self.smp_ratio();
        (u128::from(smp) * u128::from(den)).div_ceil(u128::from(num)) as u64
    }

    /// Cycles of a DSP-n board's µPD77C25 in the first `master` master cycles: their ratio of
    /// clocks, reduced (NTSC 1672/4725, PAL 760000/2128137), rounded down.
    pub fn upd77c25_cycles(self, master: u64) -> u64 {
        let (num, den) = match self.region {
            // 7600000 / (236250000 / 11)
            Region::Ntsc => (1_672, 4_725),
            // 7600000 / 21281370
            Region::Pal => (760_000, 2_128_137),
        };
        scale(master, num, den)
    }

    /// Cycles of a Cx4 board's 20 MHz oscillator ([`crate::cx4::HZ`]) in the first `master`
    /// master cycles: their ratio of clocks, reduced (NTSC 176/189, PAL 2000000/2128137),
    /// rounded down.
    pub fn cx4_cycles(self, master: u64) -> u64 {
        let (num, den) = self.cx4_ratio();
        scale(master, num, den)
    }

    /// The master cycle at which Cx4 cycle `cycle` has started, rounded up.
    pub fn master_of_cx4(self, cycle: u64) -> u64 {
        let (num, den) = self.cx4_ratio();
        (u128::from(cycle) * u128::from(den)).div_ceil(u128::from(num)) as u64
    }

    fn cx4_ratio(self) -> (u64, u64) {
        match self.region {
            // 20000000 / (236250000 / 11)
            Region::Ntsc => (176, 189),
            // 20000000 / 21281370
            Region::Pal => (2_000_000, 2_128_137),
        }
    }

    /// Ticks of a clock chip's 32.768 kHz crystal (the RTC-4513's or the S-RTC's) in the first
    /// `master` master cycles: their ratio of clocks, reduced (NTSC 22528/14765625, PAL
    /// 16384/10640685), rounded down.
    pub fn rtc_ticks(self, master: u64) -> u64 {
        let (num, den) = match self.region {
            // 32768 / (236250000 / 11)
            Region::Ntsc => (22_528, 14_765_625),
            // 32768 / 21281370
            Region::Pal => (16_384, 10_640_685),
        };
        scale(master, num, den)
    }

    fn smp_ratio(self) -> (u64, u64) {
        match self.region {
            // 1025280 / (236250000 / 11)
            Region::Ntsc => (15_664, 328_125),
            // 1025280 / 21281370
            Region::Pal => (34_176, 709_379),
        }
    }
}

/// `x * num / den` rounded down, for a ratio below 1 whose `num * den` fits in 64 bits: as
/// `x / den * num` plus what the remainder makes, in 64 bits, so that a constant `den`, as each
/// region's is once this is inlined, divides by a multiplication rather than a call to divide
/// 128-bit numbers.
#[inline(always)]
fn scale(x: u64, num: u64, den: u64) -> u64 {
    debug_assert!(num < den && num.checked_mul(den).is_some(), "{num}/{den}");
    x / den * num + x % den * num / den
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_have_their_lines() {
        let ntsc = Timing::new(Region::Ntsc);
        assert_eq!(ntsc.lines(false, false), 262);
        assert_eq!(ntsc.lines(true, false), 263);
        assert_eq!(ntsc.lines(true, true), 262);
        assert_eq!(ntsc.line_cycles(240, false, true), 1360);
        assert_eq!(ntsc.line_cycles(240, true, true), 1364);
        assert!((ntsc.frame_rate() - 60.0988).abs() < 1e-4, "{}", ntsc.frame_rate());
        let pal = Timing::new(Region::Pal);
        assert_eq!(pal.lines(false, false), 312);
        assert!((pal.frame_rate() - 50.0070).abs() < 1e-4, "{}", pal.frame_rate());
    }

    #[test]
    fn the_smp_clock_keeps_its_ratio() {
        for region in [Region::Ntsc, Region::Pal] {
            let t = Timing::new(region);
            let second = t.master_hz().round() as u64;
            let smp = t.smp_cycles(second);
            assert!(smp.abs_diff(u64::from(SMP_HZ)) <= 1, "{region}: {smp} S-SMP cycles a second");
            for n in [0, 1, 1000, 123_456_789] {
                let m = t.master_of_smp(n);
                assert!(t.smp_cycles(m) >= n && (m == 0 || t.smp_cycles(m - 1) < n), "{region} {n}");
            }
        }
    }

    #[test]
    fn scaling_rounds_down_as_128_bits_do() {
        // The ratios of the S-SMP, the µPD77C25, the Cx4 and the RTC-4513 to the master clock.
        let ratios = [
            (15_664, 328_125),
            (34_176, 709_379),
            (1_672, 4_725),
            (760_000, 2_128_137),
            (176, 189),
            (2_000_000, 2_128_137),
            (22_528, 14_765_625),
            (16_384, 10_640_685),
        ];
        let mut x = 0x9E37_79B9_7F4A_7C15_u64;
        for (num, den) in ratios {
            let near = [0, 1, den - 1, den, den + 1, u64::MAX / den * den, u64::MAX - 1, u64::MAX];
            let random = (0..1000).map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x >> (x % 64)
            });
            for m in near.into_iter().chain(random) {
                let exact = (u128::from(m) * u128::from(num) / u128::from(den)) as u64;
                assert_eq!(scale(m, num, den), exact, "{m} * {num} / {den}");
            }
        }
    }

    #[test]
    fn the_upd77c25_clock_keeps_its_ratio() {
        for region in [Region::Ntsc, Region::Pal] {
            let t = Timing::new(region);
            let cycles = t.upd77c25_cycles(t.master_hz().round() as u64);
            assert!(cycles.abs_diff(u64::from(UPD77C25_HZ)) <= 1, "{region}: {cycles} cycles a second");
        }
    }

    #[test]
    fn the_cx4_clock_keeps_its_ratio() {
        for region in [Region::Ntsc, Region::Pal] {
            let t = Timing::new(region);
            let cycles = t.cx4_cycles(t.master_hz().round() as u64);
            assert!(cycles.abs_diff(u64::from(crate::cx4::HZ)) <= 1, "{region}: {cycles} cycles a second");
            for n in [0, 1, 175, 176, 1000, 123_456_789] {
                let m = t.master_of_cx4(n);
                assert!(t.cx4_cycles(m) >= n && (m == 0 || t.cx4_cycles(m - 1) < n), "{region} {n}");
            }
        }
    }
}
