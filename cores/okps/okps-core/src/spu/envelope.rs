//! Levels that rise and fall by themselves: the envelopes of the voices, and volumes that sweep.

use serde::{Deserialize, Serialize};

use super::AT_ONCE;

/// Samples whose levels are written together.
pub const SHORT: usize = 8;
/// The level above which exponential rises are slower.
const SLOW: i32 = 0x6000;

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

/// What the steps of a level have in common.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// What the counter goes on by with a sample: the level changes once it has got to $8000. It is a power
    /// of 2, or 0 if the level stays.
    increment: u32,
    /// How much the level changes then, or would at the top if it falls exponentially.
    change: i32,
}

impl Rate {
    /// Its steps, or where it `slows` those near the top.
    #[inline(always)]
    fn pace(self, slows: bool) -> Pace {
        let (shift, step) = (u32::from(self.bits >> 2 & 0x1F), i32::from(self.bits & 3));
        let slower = if slows { shift.saturating_sub(9).min(2) } else { 0 };
        let increment = 0x8000 >> shift.saturating_sub(11) >> slower;
        let mut change = 7 - step;
        if self.down != self.negative {
            change = !change;
        }
        change <<= 11u32.saturating_sub(shift);
        if slows {
            change >>= 11u32.saturating_sub(shift).min(2);
        }
        Pace { increment: if self.bits & self.mask != self.mask { increment.max(1) } else { increment }, change }
    }

    /// What a step makes of `level`.
    #[inline(always)]
    fn after(self, level: i32, pace: Pace) -> i32 {
        let falls = self.exponential && self.down;
        let level = level + if falls { (pace.change * level) >> 15 } else { pace.change };
        match (self.down, self.negative) {
            (false, _) => level.clamp(-0x8000, 0x7FFF),
            (_, true) => level.clamp(-0x8000, 0),
            _ => level.max(0),
        }
    }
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
        rate.exponential && !rate.down && self.level > SLOW
    }

    /// Goes on by a sample.
    #[inline]
    pub fn step(&mut self, rate: Rate) {
        let pace = rate.pace(self.slows(rate));
        self.counter += pace.increment;
        if self.counter >= 0x8000 {
            (self.level, self.counter) = (rate.after(self.level, pace), 0);
        }
    }

    /// Goes on by the samples from `done` on, up to `count`, but no further than to the one after which
    /// the level gets out of `within`, both ends left out, or to where it slows or no longer does: up to
    /// which. Puts the level of each into `levels`, where [`SHORT`] more may change.
    ///
    /// [`Level::step`] comes to the same, but works out for each sample what this does once.
    #[inline(never)]
    pub fn run(
        &mut self,
        rate: Rate,
        within: (i32, i32),
        levels: &mut [i32; AT_ONCE + SHORT],
        mut done: usize,
        count: usize,
    ) -> usize {
        let slows = self.slows(rate);
        let pace = rate.pace(slows);
        let (mut low, mut high) = within;
        if slows {
            low = low.max(SLOW);
        } else if rate.exponential && !rate.down {
            high = high.min(SLOW + 1);
        }
        let mut fill = |from: usize, count: usize, level: i32| {
            // Chance has it how many of a few there are: all of them are written.
            levels[from..][..SHORT].fill(level);
            if count > SHORT {
                levels[from + SHORT..from + count].fill(level);
            }
        };
        let left = (count - done) as u32;
        if self.counter + left * pace.increment < 0x8000 {
            self.counter += left * pace.increment;
            fill(done, count - done, self.level);
            return count;
        }
        // The samples up to the one after which the counter has got there, first and then from 0 on. All
        // increments are powers of 2, and divisions would take longer than all else here.
        let by = pace.increment.trailing_zeros();
        let mut part = ((0x8000 - self.counter + pace.increment - 1) >> by) as usize;
        let mut level = self.level;
        loop {
            let next = rate.after(level, pace);
            if next == level {
                // It is where it stays, and each step leaves it there.
                self.counter = ((count - done - part) as u32 * pace.increment) & 0x7FFF;
                fill(done, count - done, level);
                done = count;
                break;
            }
            fill(done, part, level);
            (level, done) = (next, done + part);
            part = 0x8000 >> by;
            if level <= low || level >= high {
                self.counter = 0;
                break;
            }
            if count - done < part {
                self.counter = (count - done) as u32 * pace.increment;
                fill(done, count - done, level);
                done = count;
                break;
            }
        }
        self.level = level;
        done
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
        let mut rng = Rng(1);
        let (mut stays, mut changes, mut ends, mut slowed) = (0, 0, 0, 0);
        for n in 0..100_000 {
            let flag = |bit: u32| n >> bit & 1 != 0;
            let mask = if flag(0) { 0x7F } else { 0x7C };
            // Every other rate is one of the fast ones, whose steps come with each sample or a few.
            let bits = (rng.next() & if flag(1) { 0x3F } else { 0x7F }) as u16 & mask;
            let rate = Rate { bits, mask, exponential: flag(2), down: flag(3), negative: flag(4) };
            let level = [0x7FFF, 0, -0x8000, i32::from(rng.next() as i16)][rng.next() as usize % 4];
            let mut together = Level { level, counter: rng.next() % 0x8000 };
            let mut alone = together.clone();
            let within = match rng.next() % 4 {
                0 => (i32::MIN, 0x7FFF),
                1 => (0, i32::MAX),
                2 => (i32::from(rng.next() as i16), i32::MAX),
                _ => (i32::MIN, i32::MAX),
            };
            let from = rng.next() as usize % AT_ONCE;
            let count = from + 1 + rng.next() as usize % (AT_ONCE - from);
            let mut levels = [i32::MIN; AT_ONCE + SHORT];
            let mut done = from;
            while done < count {
                let before = done;
                done = together.run(rate, within, &mut levels, done, count);
                assert!((before + 1..=count).contains(&done), "{before}, {done} of {count}, {rate:?}");
                for (i, &level) in levels.iter().enumerate().take(done).skip(before) {
                    assert_eq!(level, alone.level, "sample {i} of {before} to {done}, {rate:?}");
                    let was = alone.clone();
                    alone.step(rate);
                    stays += u32::from(alone.counter == 0 && was.counter > 0 && alone.level == was.level);
                    let changed = alone.level != was.level;
                    changes += u32::from(changed);
                    let (over, slows) =
                        (alone.level <= within.0 || alone.level >= within.1, was.slows(rate) != alone.slows(rate));
                    assert!(i + 1 == done || !changed || !over && !slows, "sample {i} of {before} to {done}, {rate:?}");
                    ends += u32::from(changed && over);
                    slowed += u32::from(slows);
                }
                assert_eq!(together, alone, "{before} to {done} of {count}, {rate:?}");
            }
            assert!(levels[..from].iter().all(|&v| v == i32::MIN));
        }
        assert!(
            stays > 10_000 && changes > 10_000 && ends > 5000 && slowed > 50,
            "{stays}, {changes}, {ends}, {slowed}"
        );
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
