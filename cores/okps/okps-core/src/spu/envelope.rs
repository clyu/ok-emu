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

    /// Goes on by a sample.
    #[inline]
    pub fn step(&mut self, rate: Rate) {
        let (shift, step) = (u32::from(rate.bits >> 2 & 0x1F), i32::from(rate.bits & 3));
        let mut change = 7 - step;
        if rate.down != rate.negative {
            change = !change;
        }
        change <<= 11u32.saturating_sub(shift);
        let mut increment = 0x8000 >> shift.saturating_sub(11);
        if rate.exponential && !rate.down && self.level > 0x6000 {
            match shift {
                ..10 => change >>= 2,
                10 => {
                    change >>= 1;
                    increment >>= 1;
                }
                _ => increment >>= 2,
            }
        } else if rate.exponential && rate.down {
            change = (change * self.level) >> 15;
        }
        if rate.bits & rate.mask != rate.mask {
            increment = increment.max(1);
        }
        self.counter += increment;
        if self.counter & 0x8000 == 0 {
            return;
        }
        self.counter = 0;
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
    /// The volume for the next sample, with `register` as the register is.
    #[inline(always)]
    pub fn step(&mut self, register: u16) -> i32 {
        if register & 0x8000 == 0 {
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
}
