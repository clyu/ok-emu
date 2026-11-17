//! Band-limited step synthesis (in the spirit of Shay Green's blip_buf).
//!
//! The APU reports amplitude *changes* at CPU-clock resolution. Each change is added to an
//! output-rate buffer as a windowed-sinc impulse at its exact fractional position; integrating
//! the buffer then yields a band-limited waveform without aliasing, at a cost proportional to
//! the number of changes rather than to the 1.79 MHz input rate.

/// Kernel taps per impulse.
const TAPS: usize = 16;
/// Sub-sample phases of the kernel.
const PHASES: usize = 64;

/// First-order filter state.
#[derive(Debug, Clone, Copy, Default)]
struct OnePole {
    prev_in: f32,
    prev_out: f32,
}

/// Band-limited synthesis buffer.
#[derive(Debug, Clone)]
pub struct Blip {
    /// Output samples per input clock.
    ratio: f64,
    /// Fractional output position of input clock 0 of the current frame.
    frac: f64,
    /// Delta accumulation buffer (output rate).
    buf: Vec<f32>,
    kernel: Box<[[f32; TAPS]; PHASES]>,
    /// Running sum (the reconstructed waveform).
    level: f32,
    hp90: OnePole,
    hp440: OnePole,
    lp14k: f32,
    a90: f32,
    a440: f32,
    b14k: f32,
}

impl Blip {
    /// Create a buffer converting `clock_hz` input clocks to `sample_rate` output samples,
    /// able to hold frames of up to `max_clocks` input clocks.
    pub fn new(clock_hz: f64, sample_rate: u32, max_clocks: u64) -> Self {
        let ratio = f64::from(sample_rate) / clock_hz;
        let len = (max_clocks as f64 * ratio) as usize + TAPS + 2;
        let mut kernel = Box::new([[0f32; TAPS]; PHASES]);
        // Cutoff at 45% of the output rate (90% of Nyquist), Blackman window.
        let fc = 0.9f64;
        for (phase, row) in kernel.iter_mut().enumerate() {
            let frac = phase as f64 / PHASES as f64;
            let mut sum = 0.0;
            for (k, tap) in row.iter_mut().enumerate() {
                let t = k as f64 - (TAPS / 2) as f64 - frac + 1.0;
                let x = std::f64::consts::PI * fc * t;
                let sinc = if x.abs() < 1e-9 { 1.0 } else { x.sin() / x };
                let n = (t + (TAPS / 2) as f64) / TAPS as f64;
                let w = if (0.0..=1.0).contains(&n) {
                    0.42 - 0.5 * (2.0 * std::f64::consts::PI * n).cos() + 0.08 * (4.0 * std::f64::consts::PI * n).cos()
                } else {
                    0.0
                };
                *tap = (sinc * w) as f32;
                sum += sinc * w;
            }
            for tap in row.iter_mut() {
                *tap = (f64::from(*tap) / sum) as f32;
            }
        }
        let rc = |hz: f64| 1.0 / (2.0 * std::f64::consts::PI * hz);
        let dt = 1.0 / f64::from(sample_rate);
        let hp = |hz: f64| (rc(hz) / (rc(hz) + dt)) as f32;
        Self {
            ratio,
            frac: 0.0,
            buf: vec![0.0; len],
            kernel,
            level: 0.0,
            hp90: OnePole::default(),
            hp440: OnePole::default(),
            lp14k: 0.0,
            a90: hp(90.0),
            a440: hp(440.0),
            b14k: (dt / (rc(14_000.0) + dt)) as f32,
        }
    }

    /// Add an amplitude change of `delta` at input clock `clock` (relative to frame start).
    #[inline]
    pub fn add_delta(&mut self, clock: u64, delta: f32) {
        // The conversions go through i64, whose conversions to and from f64 are single
        // instructions on x86-64 (the unsigned ones are not); the values are the same, as
        // clocks and positions are far below 2^53.
        let pos = self.frac + clock as i64 as f64 * self.ratio;
        let i = pos as i64 as usize;
        if i + TAPS > self.buf.len() {
            return; // Frame overran the buffer; drop rather than corrupt.
        }
        // The sub-sample phase floor((pos - i) * PHASES). PHASES is a power of two, so
        // pos * PHASES is exact and the phase is floor(pos * PHASES) - i * PHASES, which waits
        // for one conversion instead of three in a row.
        let phase = ((pos * PHASES as f64) as i64 as usize - i * PHASES).min(PHASES - 1);
        // A local copy of the kernel row cannot alias the buffer, so the loop is vectorized.
        let k = self.kernel[phase];
        for (b, w) in self.buf[i..i + TAPS].iter_mut().zip(k) {
            *b += delta * w;
        }
    }

    /// Close a frame of `clocks` input clocks and append the finished samples to `out`.
    pub fn end_frame(&mut self, clocks: u64, out: &mut Vec<f32>) {
        let end = self.frac + clocks as f64 * self.ratio;
        let n = (end as usize).min(self.buf.len() - TAPS);
        // Run the filters on locals: kept in `self`, their state would be stored and reloaded
        // for every sample, as the writes into `out` might alias it for all the compiler knows.
        let (mut level, mut hp90, mut hp440, mut lp14k) = (self.level, self.hp90, self.hp440, self.lp14k);
        let (a90, a440, b14k) = (self.a90, self.a440, self.b14k);
        out.extend(self.buf[..n].iter().map(|&delta| {
            level += delta;
            let x = level;
            let y1 = a90 * (hp90.prev_out + x - hp90.prev_in);
            hp90 = OnePole { prev_in: x, prev_out: y1 };
            let y2 = a440 * (hp440.prev_out + y1 - hp440.prev_in);
            hp440 = OnePole { prev_in: y1, prev_out: y2 };
            lp14k += (y2 - lp14k) * b14k;
            lp14k
        }));
        (self.level, self.hp90, self.hp440, self.lp14k) = (level, hp90, hp440, lp14k);
        self.buf.copy_within(n.., 0);
        let len = self.buf.len();
        self.buf[len - n..].fill(0.0);
        self.frac = end - n as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_wave_has_expected_sample_count_and_no_dc() {
        let clock = 1_789_773.0;
        let mut b = Blip::new(clock, 48_000, 40_000);
        let mut out = Vec::new();
        // 440 Hz square wave for 60 frames of 29781 clocks.
        let half = (clock / 880.0) as u64;
        let mut t_abs = 0u64;
        let mut level = 0.5f32;
        let mut next = half;
        for _ in 0..60 {
            let frame = 29_781u64;
            while next < t_abs + frame {
                level = -level;
                b.add_delta(next - t_abs, level * 2.0);
                next += half;
            }
            b.end_frame(frame, &mut out);
            t_abs += frame;
        }
        let expected = (60.0 * 29_781.0 * 48_000.0 / clock) as usize;
        assert!(out.len().abs_diff(expected) <= 1, "{} vs {}", out.len(), expected);
        let tail = &out[out.len() / 2..];
        let mean: f32 = tail.iter().sum::<f32>() / tail.len() as f32;
        let peak = tail.iter().fold(0f32, |m, &v| m.max(v.abs()));
        assert!(mean.abs() < 0.02, "DC offset {mean}");
        assert!(peak > 0.5, "signal too quiet: {peak}");
    }
}
