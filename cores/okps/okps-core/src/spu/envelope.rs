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

    /// How many of the next `samples`, above 0, come before the level changes, or are the one after
    /// which it does.
    #[inline]
    pub fn within(&self, rate: Rate, samples: u32) -> u32 {
        let increment = self.increment(rate);
        let unchanged = self.counter + increment * (samples - 1) < 0x8000;
        if unchanged { samples } else { (0x8000 - self.counter).div_ceil(increment) }
    }

    /// Goes on by a sample.
    #[inline]
    pub fn step(&mut self, rate: Rate) {
        self.go_on(rate, 1);
    }

    /// Goes on by `samples`, above 0, before the last of which the level does not change.
    #[inline]
    pub fn go_on(&mut self, rate: Rate, samples: u32) {
        self.counter += self.increment(rate) * samples;
        if self.counter & 0x8000 == 0 {
            return;
        }
        self.counter = 0;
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
        self.level = match (rate.down, rate.negative) {
            (false, _) => level.clamp(-0x8000, 0x7FFF),
            (_, true) => level.clamp(-0x8000, 0),
            _ => level.max(0),
        };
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
