//! Sunsoft 5B expansion audio: a YM2149F inside the mapper chip, with three square-wave tone
//! channels, a noise generator and an envelope generator.
//!
//! Two registers reach it: $C000-$DFFF selects one of the 16 internal registers (bits 0-3;
//! while bits 4-7 are not all 0, as on the YM2149F, writes do not reach it), and
//! $E000-$FFFF writes the selected one:
//!
//! * $00-$05: the 12-bit tone periods of channels A, B and C (low byte, then bits 8-11).
//! * $06: the 5-bit noise period.
//! * $07: bits 0-2 turn the tone of channels A-C off, bits 3-5 the noise.
//! * $08-$0A: the channels' volume (bits 0-3), or with bit 4 set, the envelope's level.
//! * $0B, $0C: the 16-bit envelope period.
//! * $0D: the envelope shape (bits 0-3: hold, alternate, attack, continue). A write starts
//!   the envelope again.
//! * $0E, $0F: the I/O ports, which the 5B leaves unconnected.
//!
//! The chip runs from the CPU clock (M2) with its clock divider on, so its generators advance
//! once every 16 cycles (a tick). Each tone channel counts ticks up to its period and then
//! flips its square wave and starts again: the square has a period of 32 × P cycles. A
//! counter already past a shortened period flips at the next tick, and a period of 0 acts as a
//! period of 1. The noise generator counts the same way to its own period; every second time
//! it gets there, its 17-bit LFSR (taps at bits 16 and 13) shifts, a new random bit every
//! 32 × P cycles. The envelope counts ticks to its period and then takes a step: it ramps
//! through 32 levels, up or down, and then holds, ramps again or turns around, as the shape
//! says. Nothing stops the generators: they keep running while no channel is heard.
//!
//! A channel is on while its tone (or its tone bit in $07) and its noise (or its noise bit)
//! are both high; then it outputs its 5-bit level, otherwise nothing. A volume V is level
//! 2V + 1, so the envelope has twice its resolution. The DAC is logarithmic, 1.5 dB per
//! level; levels 0 and 1 (volume 0) are silent. The three channels are mixed linearly.
//!
//! A channel at volume 12 is 1.3 dB quieter than an APU pulse at volume 15 (the default mix of
//! the nesdev wiki's NSFe page, from bbbradsmith's measurements with nes-audio-tests; the 5B
//! is compared at 12 because its amplifier is not linear at higher levels). Not emulated: that
//! amplifier's distortion and filtering, which are still being investigated.
//!
//! The generators only process the ticks in which a channel that can be heard may change: a
//! flip of its tone, a shift of its noise or a step of its envelope. The other ticks are
//! counted in bulk on the way.
//!
//! References: <https://www.nesdev.org/wiki/Sunsoft_5B_audio>, the YM2149F datasheet.

use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use super::Apu;

/// Peak level of the loudest APU pulse (one channel at volume 15) in mixer units.
const APU_PULSE_PEAK: f32 = 95.52 / (8128.0 / 15.0 + 100.0);
/// How much quieter a channel at volume 12 (level 25) is than that pulse, in dB.
const VOLUME_12_DB: f32 = -1.3;
/// CPU cycles per tick of the generators.
const TICK: u64 = 16;
/// Envelope levels per ramp.
const RAMP: u64 = 32;
/// $08-$0A bit 4: the channel takes the envelope's level.
const VOLUME_ENVELOPE: u8 = 0x10;
/// $0D bits.
const SHAPE_HOLD: u8 = 0x01;
const SHAPE_ALTERNATE: u8 = 0x02;
const SHAPE_ATTACK: u8 = 0x04;
const SHAPE_CONTINUE: u8 = 0x08;

/// The output in mixer units at each 5-bit level: 1.5 dB per level, levels 0 and 1 silent.
static LEVELS: LazyLock<[f32; 32]> = LazyLock::new(|| {
    std::array::from_fn(|l| {
        if l < 2 { 0.0 } else { APU_PULSE_PEAK * 10f32.powf((VOLUME_12_DB + 1.5 * (l as f32 - 25.0)) / 20.0) }
    })
});

/// The output in mixer units of channels at the 5-bit `levels`.
fn mix(levels: [u8; 3]) -> f32 {
    levels.iter().map(|&l| LEVELS[usize::from(l)]).sum()
}

/// Count `n` ticks of a counter at `count` that wraps to 0 when a tick takes it to `period`
/// (at least 1) or beyond; returns how often it wrapped.
#[inline]
fn count(count: &mut u16, period: u16, n: u64) -> u64 {
    let first = ticks_to_wrap(*count, period);
    if n < first {
        *count += n as u16;
        return 0;
    }
    let (rest, period) = (n - first, u64::from(period));
    *count = (rest % period) as u16;
    1 + rest / period
}

/// Ticks until a counter at `count` next wraps.
#[inline]
fn ticks_to_wrap(count: u16, period: u16) -> u64 {
    u64::from(period.saturating_sub(count).max(1))
}

/// A tone channel's square wave generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tone {
    /// Ticks counted towards the period.
    pub counter: u16,
    /// The square wave's level.
    pub high: bool,
}

/// The noise generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Noise {
    /// Ticks counted towards the period.
    pub counter: u16,
    /// Toggled each time the counter gets to the period; the LFSR shifts when it clears.
    pub half: bool,
    /// The 17-bit LFSR; bit 0 is the output.
    pub lfsr: u32,
}

impl Noise {
    /// Shift the LFSR `n` times. Its feedback (bits 0 and 3 of the right-shifting register)
    /// only reaches 3 bits along, so 14 shifts at a time come from the bits already there.
    fn shift(&mut self, mut n: u64) {
        let mut s = self.lfsr;
        while n >= 14 {
            s = s >> 14 | ((s ^ s >> 3) & 0x3FFF) << 3;
            n -= 14;
        }
        for _ in 0..n {
            s = s >> 1 | ((s ^ s >> 3) & 1) << 16;
        }
        self.lfsr = s;
    }
}

/// The envelope generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// Ticks counted towards the period.
    pub counter: u16,
    /// Steps taken in the current ramp (0-31).
    pub step: u8,
    /// The ramp goes up.
    pub rising: bool,
    /// The ramp is over and the level held.
    pub holding: bool,
}

impl Envelope {
    /// The 5-bit level.
    pub fn level(&self) -> u8 {
        if self.rising { self.step } else { 31 - self.step }
    }

    /// Start again with `shape` ($0D).
    fn restart(&mut self, shape: u8) {
        *self = Self { counter: 0, step: 0, rising: shape & SHAPE_ATTACK != 0, holding: false };
    }

    /// Take `n` steps with `shape`.
    fn advance(&mut self, shape: u8, n: u64) {
        if self.holding || n == 0 {
            return;
        }
        let to = u64::from(self.step) + n;
        if to < RAMP {
            self.step = to as u8;
            return;
        }
        if shape & SHAPE_CONTINUE == 0 || shape & SHAPE_HOLD != 0 {
            // Held at 0 without continue; with hold, at the ramp's last level, or the other
            // end with alternate. `step` 31 makes `level` the held one.
            let top = shape & SHAPE_CONTINUE != 0 && self.rising != (shape & SHAPE_ALTERNATE != 0);
            *self = Self { counter: self.counter, step: 31, rising: top, holding: true };
            return;
        }
        // Ramps again from the other end, turning around with alternate.
        let ramps = to / RAMP;
        self.step = (to % RAMP) as u8;
        if shape & SHAPE_ALTERNATE != 0 && ramps % 2 == 1 {
            self.rising = !self.rising;
        }
    }
}

/// Sunsoft 5B audio state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sunsoft5bAudio {
    /// The last value written to $C000-$DFFF: bits 0-3 select the register, and writes reach
    /// it only while bits 4-7 are 0.
    pub select: u8,
    /// The 16 internal registers as written.
    pub regs: [u8; 16],
    pub tones: [Tone; 3],
    pub noise: Noise,
    pub envelope: Envelope,
    /// CPU cycles processed. The generators tick at the end of every cycle whose count is 15
    /// modulo 16.
    cycle: u64,
    /// The channels' levels as last reported to the APU. Not saved: a restored APU starts its
    /// synthesis at the current level, so this is reset to the current output.
    #[serde(skip)]
    last: [u8; 3],
}

impl Default for Sunsoft5bAudio {
    fn default() -> Self {
        Self::new()
    }
}

impl Sunsoft5bAudio {
    /// Power-on state: all registers 0 (every channel silent), the envelope held at 0.
    pub fn new() -> Self {
        Self {
            select: 0,
            regs: [0; 16],
            tones: [Tone { counter: 0, high: false }; 3],
            noise: Noise { counter: 0, half: false, lfsr: 1 },
            envelope: Envelope { counter: 0, step: 31, rising: false, holding: true },
            cycle: 0,
            last: [0; 3],
        }
    }

    /// Is the state one that the generators can be in (after deserializing)?
    pub fn is_consistent(&self) -> bool {
        let lfsr = self.noise.lfsr != 0 && self.noise.lfsr < 1 << 17;
        let env = self.envelope.step < 32;
        lfsr && env
    }

    /// The 12-bit period of tone channel `ch` (0-2).
    pub fn tone_period(&self, ch: usize) -> u16 {
        u16::from(self.regs[2 * ch]) | u16::from(self.regs[2 * ch + 1] & 0x0F) << 8
    }

    /// The 5-bit noise period.
    pub fn noise_period(&self) -> u16 {
        u16::from(self.regs[6] & 0x1F)
    }

    /// The 16-bit envelope period.
    pub fn envelope_period(&self) -> u16 {
        u16::from(self.regs[0x0B]) | u16::from(self.regs[0x0C]) << 8
    }

    /// The envelope shape ($0D bits 0-3).
    pub fn envelope_shape(&self) -> u8 {
        self.regs[0x0D] & 0x0F
    }

    /// The tone of channel `ch` is heard ($07).
    pub fn tone_on(&self, ch: usize) -> bool {
        self.regs[7] & 1 << ch == 0
    }

    /// The noise is heard on channel `ch` ($07).
    pub fn noise_on(&self, ch: usize) -> bool {
        self.regs[7] & 8 << ch == 0
    }

    /// Channel `ch` takes the envelope's level.
    pub fn uses_envelope(&self, ch: usize) -> bool {
        self.regs[8 + ch] & VOLUME_ENVELOPE != 0
    }

    /// The 5-bit level of channel `ch` while it is on.
    pub fn level(&self, ch: usize) -> u8 {
        if self.uses_envelope(ch) { self.envelope.level() } else { (self.regs[8 + ch] & 0x0F) * 2 + 1 }
    }

    /// The 5-bit level that channel `ch` outputs now (0 while it is off).
    pub fn output_level(&self, ch: usize) -> u8 {
        let tone = self.tones[ch].high || !self.tone_on(ch);
        let noise = self.noise.lfsr & 1 != 0 || !self.noise_on(ch);
        if tone && noise { self.level(ch) } else { 0 }
    }

    /// The levels that the channels output now, with level 1 as 0: both are silent, and
    /// changes between them, which the event loop skips, must not count as output changes.
    fn output_levels(&self) -> [u8; 3] {
        std::array::from_fn(|ch| match self.output_level(ch) {
            1 => 0,
            l => l,
        })
    }

    /// Report an output change to the APU at the current cycle.
    fn emit(&mut self, apu: &mut Apu) {
        let out = self.output_levels();
        if out != self.last {
            apu.add_expansion_delta(self.cycle, mix(out) - mix(self.last));
            self.last = out;
        }
    }

    /// Forget the reported output: the APU's synthesis was restarted at the current level
    /// (save state load).
    pub fn resync(&mut self) {
        self.last = self.output_levels();
    }

    /// Count `n` ticks of all generators.
    fn advance(&mut self, n: u64) {
        for ch in 0..3 {
            let period = self.tone_period(ch).max(1);
            let t = &mut self.tones[ch];
            t.high ^= count(&mut t.counter, period, n) % 2 == 1;
        }
        let period = self.noise_period().max(1);
        let wraps = count(&mut self.noise.counter, period, n);
        // Every wrap toggles `half`; those that clear it shift the LFSR.
        let shifts = (wraps + u64::from(self.noise.half)) / 2;
        self.noise.half ^= wraps % 2 == 1;
        self.noise.shift(shifts);
        let (period, shape) = (self.envelope_period().max(1), self.envelope_shape());
        let steps = count(&mut self.envelope.counter, period, n);
        self.envelope.advance(shape, steps);
    }

    /// Ticks until the next one that may change what a channel outputs, if any.
    fn ticks_to_change(&self) -> Option<u64> {
        let mut next = None::<u64>;
        let mut at = |ticks: u64| next = Some(next.map_or(ticks, |n| n.min(ticks)));
        let envelope = !self.envelope.holding;
        for ch in 0..3 {
            let heard = if self.uses_envelope(ch) {
                envelope || self.envelope.level() > 1
            } else {
                self.regs[8 + ch] & 0x0F != 0
            };
            if !heard {
                continue;
            }
            if self.tone_on(ch) {
                at(ticks_to_wrap(self.tones[ch].counter, self.tone_period(ch).max(1)));
            }
            if self.noise_on(ch) {
                let period = self.noise_period().max(1);
                let wrap = ticks_to_wrap(self.noise.counter, period);
                at(if self.noise.half { wrap } else { wrap + u64::from(period) });
            }
            if self.uses_envelope(ch) && envelope {
                at(ticks_to_wrap(self.envelope.counter, self.envelope_period().max(1)));
            }
        }
        next
    }

    /// Process the CPU cycles before `target`.
    pub fn run_until(&mut self, target: u64, apu: &mut Apu) {
        if self.cycle >= target {
            return;
        }
        // Ticks happen at the end of cycles 15, 31, ...: there are x / 16 before cycle x.
        let mut ticks = target / TICK - self.cycle / TICK;
        while let Some(k) = self.ticks_to_change().filter(|&k| k <= ticks) {
            self.advance(k);
            // The new output is heard from the cycle after the tick.
            self.cycle = (self.cycle / TICK + k) * TICK;
            ticks -= k;
            self.emit(apu);
        }
        self.advance(ticks);
        self.cycle = target;
    }

    /// CPU write to $C000-$FFFF (the generators must be run up to the write first).
    pub fn write(&mut self, addr: u16, v: u8, apu: &mut Apu) {
        if addr < 0xE000 {
            self.select = v;
            return;
        }
        if self.select & 0xF0 != 0 {
            return;
        }
        let reg = usize::from(self.select & 0x0F);
        self.regs[reg] = v;
        if reg == 0x0D {
            self.envelope.restart(v);
        }
        self.emit(apu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ConsoleRegion;

    /// One tick of every generator, as the chip makes it.
    fn tick(a: &mut Sunsoft5bAudio) {
        for ch in 0..3 {
            let period = a.tone_period(ch).max(1);
            let t = &mut a.tones[ch];
            t.counter += 1;
            if t.counter >= period {
                t.counter = 0;
                t.high = !t.high;
            }
        }
        let n = &mut a.noise;
        n.counter += 1;
        if n.counter >= (a.regs[6] & 0x1F).max(1).into() {
            n.counter = 0;
            n.half = !n.half;
            if !n.half {
                let bit = (n.lfsr ^ n.lfsr >> 3) & 1;
                n.lfsr = n.lfsr >> 1 | bit << 16;
            }
        }
        let (period, shape) = (a.envelope_period().max(1), a.envelope_shape());
        let e = &mut a.envelope;
        e.counter += 1;
        if e.counter >= period {
            e.counter = 0;
            if !e.holding {
                if e.step < 31 {
                    e.step += 1;
                } else if shape & SHAPE_CONTINUE == 0 {
                    (e.holding, e.rising) = (true, false);
                } else if shape & SHAPE_HOLD != 0 {
                    e.holding = true;
                    e.rising ^= shape & SHAPE_ALTERNATE != 0;
                } else {
                    e.step = 0;
                    e.rising ^= shape & SHAPE_ALTERNATE != 0;
                }
            }
        }
    }

    /// Stepping cycle by cycle, as the chip does, as a reference for the event loop.
    fn run_per_cycle(a: &mut Sunsoft5bAudio, target: u64, apu: &mut Apu) {
        while a.cycle < target {
            if a.cycle % TICK == TICK - 1 {
                tick(a);
            }
            a.cycle += 1;
            a.emit(apu);
        }
    }

    fn rng(mut seed: u32) -> impl FnMut() -> u32 {
        move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        }
    }

    fn apu() -> Apu {
        Apu::new(ConsoleRegion::Ntsc, 48_000)
    }

    /// Write `v` to internal register `reg`.
    fn set(a: &mut Sunsoft5bAudio, reg: u8, v: u8, apu: &mut Apu) {
        a.write(0xC000, reg, apu);
        a.write(0xE000, v, apu);
    }

    #[test]
    fn event_loop_matches_per_cycle_stepping() {
        let mut rand = rng(0x5B5B_1234);
        let mut heard = 0;
        for round in 0..40 {
            let (mut fast, mut slow) = (Sunsoft5bAudio::new(), Sunsoft5bAudio::new());
            let (mut apu_fast, mut apu_slow) = (apu(), apu());
            let mut t = 0u64;
            for _ in 0..300 {
                t += u64::from(rand() % 3000);
                // The APUs run too, as the console runs them after the cartridge, so that they
                // turn the changes into samples.
                fast.run_until(t, &mut apu_fast);
                apu_fast.run_until(t);
                run_per_cycle(&mut slow, t, &mut apu_slow);
                apu_slow.run_until(t);
                assert_eq!(fast, slow, "round {round}");
                let reg = (rand() % 14) as u8;
                let mut v = rand() as u8;
                match reg {
                    // Short periods now and then.
                    1 | 3 | 5 | 0x0C => v &= if rand().is_multiple_of(3) { 0 } else { 0x03 },
                    0x0B if rand().is_multiple_of(2) => v &= 0x07,
                    // Mostly the tones alone, now and then the noise.
                    7 => v |= if rand().is_multiple_of(3) { 0 } else { 0x38 },
                    _ => {}
                }
                // Now and then a select that keeps the write from the register.
                let select = if rand().is_multiple_of(10) { reg | 0x10 } else { reg };
                fast.write(0xC000, select, &mut apu_fast);
                slow.write(0xC000, select, &mut apu_slow);
                fast.write(0xE000, v, &mut apu_fast);
                slow.write(0xE000, v, &mut apu_slow);
            }
            apu_fast.end_audio_frame();
            apu_slow.end_audio_frame();
            let samples = apu_fast.take_samples();
            assert_eq!(samples, apu_slow.take_samples(), "round {round}: audio differs");
            heard += usize::from(samples.iter().any(|&s| s.abs() > 1e-3));
        }
        assert!(heard >= 30, "only {heard} of 40 rounds made a sound");
    }

    /// The level that channel A outputs at the end of each of the next `n` ticks.
    fn levels(a: &mut Sunsoft5bAudio, n: usize) -> Vec<u8> {
        let mut apu = apu();
        (0..n)
            .map(|_| {
                a.run_until((a.cycle / TICK + 1) * TICK, &mut apu);
                a.output_level(0)
            })
            .collect()
    }

    #[test]
    fn tone_flips_every_period_and_0_acts_as_1() {
        let mut apu = apu();
        let mut a = Sunsoft5bAudio::new();
        set(&mut a, 7, 0x3E, &mut apu); // tone A only
        set(&mut a, 8, 0x0F, &mut apu);
        set(&mut a, 0, 3, &mut apu);
        // A tick every 16 cycles; the square flips every third: 96 cycles for a period of 3.
        assert_eq!(levels(&mut a, 7), [0, 0, 31, 31, 31, 0, 0]);
        set(&mut a, 0, 0, &mut apu);
        assert_eq!(levels(&mut a, 4), [31, 0, 31, 0]);
        set(&mut a, 0, 1, &mut apu);
        assert_eq!(levels(&mut a, 4), [31, 0, 31, 0]);
        // A counter past a shortened period flips at the next tick.
        set(&mut a, 0, 200, &mut apu);
        levels(&mut a, 50);
        set(&mut a, 0, 10, &mut apu);
        let before = a.output_level(0);
        assert_ne!(levels(&mut a, 1)[0], before);
        // Tone and noise off: the channel outputs its level all the time.
        set(&mut a, 7, 0x3F, &mut apu);
        set(&mut a, 8, 0x0C, &mut apu);
        assert_eq!(levels(&mut a, 20), [25; 20]);
        // Volume 0 is silent.
        set(&mut a, 8, 0x00, &mut apu);
        assert_eq!(mix(a.output_levels()), 0.0);
    }

    #[test]
    fn noise_shifts_every_second_wrap() {
        let mut apu = apu();
        let mut a = Sunsoft5bAudio::new();
        set(&mut a, 6, 2, &mut apu);
        let mut seq = Sunsoft5bAudio::new().noise;
        // The LFSR shifts every 4 ticks with a period of 2.
        for _ in 0..10 {
            a.run_until(a.cycle + 4 * TICK, &mut apu);
            seq.shift(1);
            assert_eq!(a.noise.lfsr, seq.lfsr);
        }
        // It repeats after 2^17 - 1 shifts.
        let start = seq.lfsr;
        seq.shift((1 << 17) - 1);
        assert_eq!(seq.lfsr, start);
        let mut one_by_one = Noise { counter: 0, half: false, lfsr: 0x1ABCD };
        let mut bulk = one_by_one;
        for _ in 0..100 {
            one_by_one.shift(1);
        }
        bulk.shift(100);
        assert_eq!(bulk, one_by_one);
    }

    #[test]
    fn envelope_shapes() {
        // The level after each of 70 steps of a period-1 envelope (a step every tick).
        let run = |shape: u8| {
            let mut apu = apu();
            let mut a = Sunsoft5bAudio::new();
            set(&mut a, 7, 0x3F, &mut apu);
            set(&mut a, 8, 0x10, &mut apu);
            set(&mut a, 0x0B, 1, &mut apu);
            set(&mut a, 0x0D, shape, &mut apu);
            let first = a.output_level(0);
            let mut levels = vec![first];
            levels.extend(super::tests::levels(&mut a, 70));
            levels
        };
        let down: Vec<u8> = (0..32).rev().collect();
        let up: Vec<u8> = (0..32).collect();
        let hold = |v: u8, n: usize| vec![v; n];
        let cat = |parts: &[&[u8]]| parts.concat()[..71].to_vec();
        for shape in 0..4 {
            assert_eq!(run(shape), cat(&[&down, &hold(0, 40)]), "shape {shape}");
        }
        for shape in 4..8 {
            assert_eq!(run(shape), cat(&[&up, &hold(0, 40)]), "shape {shape}");
        }
        assert_eq!(run(0x8), cat(&[&down, &down, &down]));
        assert_eq!(run(0x9), cat(&[&down, &hold(0, 40)]));
        assert_eq!(run(0xA), cat(&[&down, &up, &down]));
        assert_eq!(run(0xB), cat(&[&down, &hold(31, 40)]));
        assert_eq!(run(0xC), cat(&[&up, &up, &up]));
        assert_eq!(run(0xD), cat(&[&up, &hold(31, 40)]));
        assert_eq!(run(0xE), cat(&[&up, &down, &up]));
        assert_eq!(run(0xF), cat(&[&up, &hold(0, 40)]));
    }

    #[test]
    fn select_with_high_bits_keeps_writes_out() {
        let mut apu = apu();
        let mut a = Sunsoft5bAudio::new();
        set(&mut a, 0x18, 0x0F, &mut apu);
        assert_eq!(a.regs[8], 0);
        set(&mut a, 0x08, 0x0F, &mut apu);
        assert_eq!(a.regs[8], 0x0F);
        // The selection stays for further writes.
        a.write(0xFFFF, 0x07, &mut apu);
        assert_eq!(a.regs[8], 0x07);
    }

    #[test]
    fn volume_12_is_1_3_db_below_a_full_apu_pulse() {
        let t = *LEVELS;
        let db = 20.0 * (t[25] / APU_PULSE_PEAK).log10();
        assert!((db + 1.3).abs() < 1e-3, "{db}");
        // 1.5 dB per level, 3 dB per volume step.
        assert!((20.0 * (t[31] / t[29]).log10() - 3.0).abs() < 1e-3);
        assert_eq!([t[0], t[1]], [0.0, 0.0]);
    }
}
