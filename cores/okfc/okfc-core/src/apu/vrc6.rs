//! VRC6 expansion audio: two pulse channels and a sawtooth.
//!
//! Registers, as mapper 24 numbers them ([`crate::mapper::Vrc6`] translates mapper 26's):
//!
//! * $9000, $A000: pulse 1 / 2: bits 0-3 volume, bits 4-6 duty D, bit 7 mode (the volume is
//!   output all the time, whatever the duty).
//! * $B000: the sawtooth's accumulator rate (bits 0-5).
//! * $9001, $A001, $B001: bits 0-7 of the 12-bit period.
//! * $9002, $A002, $B002: bits 8-11 of the period (bits 0-3) and the channel enable (bit 7).
//! * $9003: bit 0 halts all three channels where they are; bit 1 shifts their periods right
//!   by 4 and bit 2, which overrides it, by 8. The games write 0 at power-on and leave it.
//!
//! Each channel has a divider that the CPU clock (M2) counts down; when it runs out, it
//! reloads with the (shifted) period + 1 and steps the channel. A new period thus takes effect
//! at the next reload. A pulse steps down from 15 through 0 and around, and outputs its volume
//! while the step is at most D, D + 1 of 16 steps. The sawtooth counts 14 steps: at each even
//! one it adds the rate to an 8-bit accumulator, at step 0 it clears it instead, and it outputs
//! the top 5 bits. A disabled channel outputs 0, holds its divider, and starts its sequence
//! again (pulses at step 15, the sawtooth at step 0 with the accumulator cleared).
//!
//! The chip sums the three outputs (0-61) in a linear DAC. A pulse at volume 15 is about as
//! loud as one of the APU's at 15, with the opposite polarity (nesdev wiki).
//!
//! Like the MMC5's channels, they only process the cycles in which an output changes: a pulse
//! when its step crosses D or wraps around, the sawtooth at its even steps. The other steps of
//! all channels are counted in bulk on the way.
//!
//! Reference: <https://www.nesdev.org/wiki/VRC6_audio>

use serde::{Deserialize, Serialize};

use super::Apu;

/// Peak level of the loudest APU pulse (one channel at volume 15) in mixer units.
const APU_PULSE_PEAK: f32 = 95.52 / (8128.0 / 15.0 + 100.0);
/// Mixer units per unit of the chip's output: a pulse at 15 as loud as the APU's.
const GAIN: f32 = APU_PULSE_PEAK / 15.0;
/// Sawtooth steps per period.
const SAW_STEPS: u64 = 14;

/// Count `n` cycles (at least 1) of a divider that runs out after `timer` more cycles and then
/// every `reload`; returns how often it ran out.
#[inline]
fn divide(timer: &mut u16, reload: u16, n: u64) -> u64 {
    let t = u64::from(*timer);
    if n < t {
        *timer = (t - n) as u16;
        return 0;
    }
    let (rest, reload) = (n - t, u64::from(reload));
    *timer = (reload - rest % reload) as u16;
    1 + rest / reload
}

/// A pulse channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pulse {
    pub volume: u8,
    pub duty: u8,
    /// Mode bit: the volume is output whatever the step.
    pub constant: bool,
    pub period: u16,
    pub enabled: bool,
    /// 15 down to 0.
    pub step: u8,
    /// Cycles until the divider runs out, counting the one in which it does (1-4096).
    timer: u16,
}

impl Pulse {
    const fn new() -> Self {
        Self { volume: 0, duty: 0, constant: false, period: 0, enabled: false, step: 15, timer: 1 }
    }

    pub fn output(&self) -> u8 {
        if self.enabled && (self.constant || self.step <= self.duty) { self.volume } else { 0 }
    }

    /// Steps until the output changes, if it can change.
    fn steps_to_change(&self) -> Option<u64> {
        if !self.enabled || self.constant || self.volume == 0 {
            return None;
        }
        // Down to D (the output turns on), or past 0 (it turns off).
        Some(if self.step > self.duty { u64::from(self.step - self.duty) } else { u64::from(self.step) + 1 })
    }

    fn advance(&mut self, steps: u64) {
        self.step = ((u64::from(self.step) + 16 - steps % 16) % 16) as u8;
    }

    fn write(&mut self, reg: u16, v: u8) {
        match reg & 3 {
            0 => {
                self.volume = v & 0x0F;
                self.duty = v >> 4 & 7;
                self.constant = v & 0x80 != 0;
            }
            1 => self.period = self.period & 0x0F00 | u16::from(v),
            _ => {
                self.period = self.period & 0x00FF | u16::from(v & 0x0F) << 8;
                self.enabled = v & 0x80 != 0;
                if !self.enabled {
                    self.step = 15;
                }
            }
        }
    }
}

/// The sawtooth channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Saw {
    pub rate: u8,
    pub period: u16,
    pub enabled: bool,
    /// 0-13.
    pub step: u8,
    pub accumulator: u8,
    /// As for the pulses.
    timer: u16,
}

impl Saw {
    const fn new() -> Self {
        Self { rate: 0, period: 0, enabled: false, step: 0, accumulator: 0, timer: 1 }
    }

    pub fn output(&self) -> u8 {
        if self.enabled { self.accumulator >> 3 } else { 0 }
    }

    /// Steps until the accumulator may change, if it can: the next even step.
    fn steps_to_change(&self) -> Option<u64> {
        if !self.enabled || (self.rate == 0 && self.accumulator == 0) {
            return None;
        }
        Some(if self.step % 2 == 1 { 1 } else { 2 })
    }

    fn advance(&mut self, steps: u64) {
        let (step, rate) = (u64::from(self.step), u64::from(self.rate));
        let to = step + steps;
        if to >= SAW_STEPS {
            // Cleared at step 0, then the rate added at each even step up to the last one.
            let to = to % SAW_STEPS;
            self.accumulator = (rate * (to / 2)) as u8;
            self.step = to as u8;
        } else {
            self.accumulator = self.accumulator.wrapping_add((rate * (to / 2 - step / 2)) as u8);
            self.step = to as u8;
        }
    }

    fn write(&mut self, reg: u16, v: u8) {
        match reg & 3 {
            0 => self.rate = v & 0x3F,
            1 => self.period = self.period & 0x0F00 | u16::from(v),
            _ => {
                self.period = self.period & 0x00FF | u16::from(v & 0x0F) << 8;
                self.enabled = v & 0x80 != 0;
                if !self.enabled {
                    self.step = 0;
                    self.accumulator = 0;
                }
            }
        }
    }
}

/// VRC6 audio state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vrc6Audio {
    pub pulse: [Pulse; 2],
    pub saw: Saw,
    /// $9003 bits 0-2.
    pub control: u8,
    /// CPU cycles processed.
    cycle: u64,
    /// Output (sum of the channels) last reported to the APU. Not saved: a restored APU starts
    /// its synthesis at the current level, so this is reset to the current output.
    #[serde(skip)]
    last: u8,
}

impl Default for Vrc6Audio {
    fn default() -> Self {
        Self::new()
    }
}

impl Vrc6Audio {
    /// Power-on state: all channels disabled.
    pub fn new() -> Self {
        Self { pulse: [Pulse::new(); 2], saw: Saw::new(), control: 0, cycle: 0, last: 0 }
    }

    /// Is `reg` (as mapper 24 numbers it) one of the audio registers?
    #[inline]
    pub fn is_register(reg: u16) -> bool {
        matches!(reg, 0x9000..=0x9003 | 0xA000..=0xA002 | 0xB000..=0xB002)
    }

    /// Is the state one that the channels can be in (after deserializing)?
    pub fn is_consistent(&self) -> bool {
        // A divider holds at most the longest reload, 4096 cycles.
        let timer = |t: u16| (1..=0x1000).contains(&t);
        self.pulse.iter().all(|p| p.step < 16 && p.duty < 8 && p.period < 0x1000 && timer(p.timer))
            && u64::from(self.saw.step) < SAW_STEPS
            && self.saw.period < 0x1000
            && timer(self.saw.timer)
    }

    /// $9003 bit 0: the channels are halted.
    pub fn halted(&self) -> bool {
        self.control & 1 != 0
    }

    /// The right shift that $9003 applies to the periods.
    pub fn period_shift(&self) -> u8 {
        if self.control & 4 != 0 {
            8
        } else if self.control & 2 != 0 {
            4
        } else {
            0
        }
    }

    /// What the dividers reload with for `period`.
    fn reload(&self, period: u16) -> u16 {
        (period >> self.period_shift()) + 1
    }

    /// Outputs of pulse 1, pulse 2 and the sawtooth.
    pub fn outputs(&self) -> [u8; 3] {
        [self.pulse[0].output(), self.pulse[1].output(), self.saw.output()]
    }

    fn output(&self) -> u8 {
        self.outputs().iter().sum()
    }

    fn level(output: u8) -> f32 {
        -f32::from(output) * GAIN
    }

    /// Report an output change to the APU at the current cycle.
    fn emit(&mut self, apu: &mut Apu) {
        let out = self.output();
        if out != self.last {
            apu.add_expansion_delta(self.cycle, Self::level(out) - Self::level(self.last));
            self.last = out;
        }
    }

    /// Forget the reported output: the APU's synthesis was restarted at the current level
    /// (save state load).
    pub fn resync(&mut self) {
        self.last = self.output();
    }

    /// Count `n` cycles of the running channels' dividers and steps.
    fn advance(&mut self, n: u64) {
        for i in 0..2 {
            let reload = self.reload(self.pulse[i].period);
            let p = &mut self.pulse[i];
            if p.enabled {
                let steps = divide(&mut p.timer, reload, n);
                p.advance(steps);
            }
        }
        let reload = self.reload(self.saw.period);
        let s = &mut self.saw;
        if s.enabled {
            let steps = divide(&mut s.timer, reload, n);
            s.advance(steps);
        }
    }

    /// The cycle in which the step that changes a channel's output happens, if any.
    fn next_change(&self) -> Option<u64> {
        let at = |timer: u16, period: u16, steps: Option<u64>| {
            steps.map(|k| self.cycle + u64::from(timer) - 1 + (k - 1) * u64::from(self.reload(period)))
        };
        let [p1, p2] = self.pulse.map(|p| at(p.timer, p.period, p.steps_to_change()));
        let saw = at(self.saw.timer, self.saw.period, self.saw.steps_to_change());
        [p1, p2, saw].into_iter().flatten().min()
    }

    /// Process the cycles before `target`.
    pub fn run_until(&mut self, target: u64, apu: &mut Apu) {
        if self.cycle >= target {
            return;
        }
        if !self.halted() {
            while let Some(at) = self.next_change().filter(|&at| at < target) {
                self.advance(at + 1 - self.cycle);
                // The new output is heard from the cycle after the step.
                self.cycle = at + 1;
                self.emit(apu);
            }
            self.advance(target - self.cycle);
        }
        self.cycle = target;
    }

    /// CPU write to an audio register `reg`, as mapper 24 numbers it (the channels must be run
    /// up to the write first).
    pub fn write(&mut self, reg: u16, v: u8, apu: &mut Apu) {
        match reg {
            0x9003 => self.control = v & 7,
            0x9000..=0x9002 => self.pulse[0].write(reg, v),
            0xA000..=0xA002 => self.pulse[1].write(reg, v),
            0xB000..=0xB002 => self.saw.write(reg, v),
            _ => return,
        }
        self.emit(apu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ConsoleRegion;

    /// Stepping cycle by cycle, as the chip does, as a reference for the event loop.
    fn run_per_cycle(a: &mut Vrc6Audio, target: u64, apu: &mut Apu) {
        while a.cycle < target {
            if !a.halted() {
                for i in 0..2 {
                    let reload = a.reload(a.pulse[i].period);
                    let p = &mut a.pulse[i];
                    if p.enabled {
                        p.timer -= 1;
                        if p.timer == 0 {
                            p.timer = reload;
                            p.step = (p.step + 15) % 16;
                        }
                    }
                }
                let reload = a.reload(a.saw.period);
                let s = &mut a.saw;
                if s.enabled {
                    s.timer -= 1;
                    if s.timer == 0 {
                        s.timer = reload;
                        s.step = (s.step + 1) % 14;
                        if s.step == 0 {
                            s.accumulator = 0;
                        } else if s.step.is_multiple_of(2) {
                            s.accumulator = s.accumulator.wrapping_add(s.rate);
                        }
                    }
                }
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

    #[test]
    fn event_loop_matches_per_cycle_stepping() {
        let mut rand = rng(0x0F06_5EED);
        let mut heard = 0;
        for round in 0..40 {
            let (mut fast, mut slow) = (Vrc6Audio::new(), Vrc6Audio::new());
            let mut apu_fast = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut apu_slow = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut t = 0u64;
            for _ in 0..300 {
                t += u64::from(rand() % 4000);
                // The APUs run too, as the console runs them after the cartridge, so that they
                // turn the changes into samples.
                fast.run_until(t, &mut apu_fast);
                apu_fast.run_until(t);
                run_per_cycle(&mut slow, t, &mut apu_slow);
                apu_slow.run_until(t);
                assert_eq!(fast, slow, "round {round}");
                let regs = [0x9000, 0x9001, 0x9002, 0x9003, 0xA000, 0xA001, 0xA002, 0xB000, 0xB001, 0xB002];
                let reg = regs[(rand() % regs.len() as u32) as usize];
                let mut v = rand() as u8;
                match reg {
                    // Short periods now and then; mostly enabled.
                    0x9002 | 0xA002 | 0xB002 => v = v & 0x81 | if rand().is_multiple_of(4) { 0 } else { 0x80 },
                    // Mostly running, now and then halted or shifted.
                    0x9003 => v = if rand().is_multiple_of(3) { v } else { 0 },
                    _ => {}
                }
                fast.write(reg, v, &mut apu_fast);
                slow.write(reg, v, &mut apu_slow);
            }
            apu_fast.end_audio_frame();
            apu_slow.end_audio_frame();
            let samples = apu_fast.take_samples();
            assert_eq!(samples, apu_slow.take_samples(), "round {round}: audio differs");
            heard += usize::from(samples.iter().any(|&s| s.abs() > 1e-3));
        }
        assert!(heard >= 30, "only {heard} of 40 rounds made a sound");
    }

    /// The output after each of `n` steps of a channel with period 0 (a step every cycle).
    fn outputs(a: &mut Vrc6Audio, n: usize, channel: usize) -> Vec<u8> {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        (0..n)
            .map(|_| {
                a.run_until(a.cycle + 1, &mut apu);
                a.outputs()[channel]
            })
            .collect()
    }

    #[test]
    fn sawtooth_adds_the_rate_at_even_steps() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Vrc6Audio::new();
        a.write(0xB000, 0x08, &mut apu);
        a.write(0xB001, 0x00, &mut apu);
        a.write(0xB002, 0x80, &mut apu);
        // The wiki's table for a rate of 8: steps 1-13 and around.
        assert_eq!(outputs(&mut a, 16, 2), [0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 0, 0, 1]);
        // Disabling clears the accumulator and starts over.
        a.write(0xB002, 0x00, &mut apu);
        assert_eq!(outputs(&mut a, 3, 2), [0, 0, 0]);
        a.write(0xB002, 0x80, &mut apu);
        assert_eq!(outputs(&mut a, 4, 2), [0, 1, 1, 2]);
        // A rate above 42 wraps the accumulator.
        a.write(0xB000, 0x30, &mut apu);
        a.write(0xB002, 0x00, &mut apu);
        a.write(0xB002, 0x80, &mut apu);
        assert_eq!(outputs(&mut a, 13, 2), [0, 6, 6, 12, 12, 18, 18, 24, 24, 30, 30, 4, 4]);
    }

    #[test]
    fn pulse_duty_and_mode() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Vrc6Audio::new();
        a.write(0x9000, 0x2F, &mut apu); // duty 2: 3 of 16 steps, volume 15
        a.write(0x9001, 0x00, &mut apu);
        a.write(0x9002, 0x80, &mut apu);
        let mut expected = vec![0; 12];
        expected.extend([15, 15, 15, 0]);
        assert_eq!(outputs(&mut a, 16, 0), expected, "steps 14 down to 0, then 15");
        // The mode bit outputs the volume all the time.
        a.write(0x9000, 0x87, &mut apu);
        assert_eq!(outputs(&mut a, 16, 0), [7; 16]);
        // Halted, the steps hold; the period shift slows them down.
        a.write(0x9000, 0x7F, &mut apu); // duty 7: half
        a.write(0x9001, 0x10, &mut apu);
        a.write(0x9003, 0x01, &mut apu);
        let held = a.pulse[0].step;
        a.run_until(a.cycle + 1000, &mut apu);
        assert_eq!(a.pulse[0].step, held);
        a.write(0x9003, 0x02, &mut apu); // period $010 >> 4 = 1: a step every 2 cycles
        // The first step comes when the divider runs out, the others every 2 cycles.
        let first = a.cycle + u64::from(a.pulse[0].timer) - 1;
        a.run_until(first + 2 * 15, &mut apu);
        assert_eq!(a.pulse[0].step, (held + 1) % 16, "15 steps later");
        a.run_until(first + 2 * 15 + 1, &mut apu);
        assert_eq!(a.pulse[0].step, held, "16 steps later");
    }

    #[test]
    fn a_full_pulse_is_as_loud_as_the_apus() {
        // Volume 15 against the APU's pulse at 15, opposite polarity.
        let level = Vrc6Audio::level(15);
        assert!((level + APU_PULSE_PEAK).abs() < 1e-6, "{level}");
        assert_eq!(Vrc6Audio::level(0), 0.0);
    }
}
