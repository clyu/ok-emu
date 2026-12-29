//! Levels that rise and fall by themselves: the envelopes of the voices, and volumes that sweep.

use serde::{Deserialize, Serialize};

/// How fast and which way a level changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    /// The shift in bits 2 to 6, the step in bits 0 and 1.
    pub bits: u16,
    /// Bits that all being set stop it.
    pub mask: u16,
    pub exponential: bool,
    pub down: bool,
    /// The level is negative, and gets away from 0 by falling.
    pub negative: bool,
}

/// A level and what it has waited for its next step.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Level {
    pub level: i32,
    counter: u32,
}

impl Level {
    /// Starts a new phase.
    pub fn restart(&mut self) {
        self.counter = 0;
    }

    /// Whether it rises more slowly, near the top.
    fn slows(&self, rate: Rate) -> bool {
        rate.exponential && !rate.down && self.level > 0x6000
    }

    /// What the counter goes on by with a sample: the level changes once it has got to $8000.
    #[inline]
    fn increment(&self, rate: Rate) -> u32 {
        let shift = u32::from(rate.bits >> 2 & 0x1F);
        let slower = if self.slows(rate) { shift.saturating_sub(9).min(2) } else { 0 };
        let increment = 0x8000 >> shift.saturating_sub(11) >> slower;
        if rate.bits & rate.mask != rate.mask { increment.max(1) } else { increment }
    }

    /// The level after its next step.
    #[inline]
    fn next(&self, rate: Rate) -> i32 {
        let (shift, step) = (u32::from(rate.bits >> 2 & 0x1F), i32::from(rate.bits & 3));
        let mut change = 7 - step;
        if rate.down != rate.negative {
            change = !change;
        }
        change <<= 11u32.saturating_sub(shift);
        if self.slows(rate) {
            change >>= 11u32.saturating_sub(shift).min(2);
        } else if rate.exponential && rate.down {
            change = (change * self.level) >> 15;
        }
        let level = self.level + change;
        match (rate.down, rate.negative) {
            (false, _) => level.clamp(-0x8000, 0x7FFF),
            (_, true) => level.clamp(-0x8000, 0),
            _ => level.max(0),
        }
    }

    /// Goes on by a sample.
    #[inline]
    pub fn step(&mut self, rate: Rate) {
        self.go_on(rate, 1);
    }

    /// Goes on by samples up to the one after which the level changes, or by `most`, above 0: how many.
    #[inline(always)]
    pub fn go_on(&mut self, rate: Rate, most: u32) -> u32 {
        let increment = self.increment(rate);
        let counter = self.counter + increment * most;
        if counter < 0x8000 {
            self.counter = counter;
            return most;
        }
        // Up to the one after which the counter has got there. All increments are powers of 2, and a
        // division would take longer than all else here.
        let samples = (0x8000 - self.counter + increment - 1) >> increment.trailing_zeros();
        let level = self.next(rate);
        if level == self.level {
            // It is where it stays, such as at the top, and each step leaves it there. After a step the
            // counter starts from 0, and all increments divide $8000.
            self.counter = ((most - samples) * increment) & 0x7FFF;
            return most;
        }
        (self.level, self.counter) = (level, 0);
        samples
    }
}

/// A volume register, which holds a volume or how it sweeps.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Volume(Level);

impl Volume {
    /// Whether a register has it sweep, rather than the same volume for every sample.
    #[inline(always)]
    pub fn sweeps(register: u16) -> bool {
        register & 0x8000 != 0
    }

    /// The volume for the next sample, with `register` as the register is.
    #[inline(always)]
    pub fn step(&mut self, register: u16) -> i32 {
        if !Self::sweeps(register) {
            self.0.level = i32::from((register << 1) as i16);
        } else {
            self.0.step(Rate {
                bits: register & 0x7F,
                mask: 0x7F,
                exponential: register & 0x4000 != 0,
                down: register & 0x2000 != 0,
                negative: register & 0x1000 != 0,
            });
        }
        self.0.level
    }

    pub fn level(&self) -> i32 {
        self.0.level
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    #[test]
    fn rates_take_their_time() {
        let up = |bits| Rate { bits, mask: 0x7F, exponential: false, down: false, negative: false };
        let samples = |rate: Rate, to: i32| {
            let mut l = Level::default();
            (1..1_000_000).find(|_| {
                l.step(rate);
                l.level >= to
            })
        };
        assert_eq!(samples(up(0), 0x7FFF), Some(3), "the fastest: $3800 a step");
        // Each step of 4 in the shift's bits halves the speed.
        let (a, b) = (samples(up(0x40), 0x7FFF).unwrap(), samples(up(0x44), 0x7FFF).unwrap());
        assert_eq!(2 * a, b);
        assert_eq!(samples(up(0x7F), 1), None);
        let mut l = Level { level: 0x7FFF, counter: 0 };
        let down = Rate { bits: 0x20, exponential: true, down: true, ..up(0) };
        for _ in 0..20_000 {
            l.step(down);
        }
        assert_eq!(l.level, 0);
    }

    #[test]
    fn samples_gone_on_by_together_are_steps() {
        let sample = |l: &mut Level, rate: Rate| {
            l.counter += l.increment(rate);
            if l.counter >= 0x8000 {
                (l.level, l.counter) = (l.next(rate), 0);
            }
        };
        let mut rng = Rng(1);
        let (mut stays, mut changes) = (0, 0);
        for n in 0..100_000 {
            let flag = |bit: u32| n >> bit & 1 != 0;
            let mask = if flag(0) { 0x7F } else { 0x7C };
            // Every other rate is one of the fast ones, whose steps come with each sample or a few.
            let bits = (rng.next() & if flag(1) { 0x3F } else { 0x7F }) as u16 & mask;
            let rate = Rate { bits, mask, exponential: flag(2), down: flag(3), negative: flag(4) };
            let level = [0x7FFF, 0, -0x8000, i32::from(rng.next() as i16)][rng.next() as usize % 4];
            let mut together = Level { level, counter: rng.next() % 0x8000 };
            let mut alone = together.clone();
            let mut left = 1 + rng.next() % 64;
            while left > 0 {
                let samples = together.go_on(rate, left);
                assert!((1..=left).contains(&samples), "{samples} of {left}, {rate:?}");
                for i in 1..=samples {
                    let before = alone.clone();
                    sample(&mut alone, rate);
                    assert!(i == samples || alone.level == before.level, "step {i} of {samples}, {rate:?}");
                    stays += u32::from(i < samples && alone.counter == 0 && before.counter > 0);
                    changes += u32::from(alone.level != before.level);
                }
                assert_eq!(together, alone, "{samples} samples, {rate:?}");
                left -= samples;
            }
        }
        assert!(stays > 10_000 && changes > 10_000, "{stays}, {changes}");
    }

    #[test]
    fn exponential_rises_are_4_times_slower_near_the_top() {
        // The level's steps get smaller, or come later, or both.
        for shift in [8, 10, 12] {
            let samples = |exponential: bool| {
                let rate = Rate { bits: shift << 2, mask: 0x7F, exponential, down: false, negative: false };
                let mut l = Level { level: 0x6001, counter: 0 };
                (1..100_000i32).find(|_| {
                    l.step(rate);
                    l.level >= 0x7F00
                })
            };
            let (linear, exponential) = (samples(false).unwrap(), samples(true).unwrap());
            assert!((4 * linear).abs_diff(exponential) < 8, "shift {shift}: {linear}, {exponential}");
        }
    }
}
