//! The SN76489 in the VDP: three square waves and noise.
//!
//! Reference: <https://www.smspower.org/Development/SN76489>

use serde::{Deserialize, Serialize};

/// Master clocks per step of the counters: 16 of the chip's clocks, which is the Z80's.
pub const STEP: u32 = 16 * 15;

/// Steps that are run at once at most, where no channel is heard.
const LONGEST: u32 = 0x1_0000;

/// The level of a channel by its attenuation: 2 dB less for each step, and nothing at 15.
const LEVELS: [i32; 16] = [4096, 3254, 2584, 2053, 1631, 1295, 1029, 817, 649, 516, 410, 325, 258, 205, 163, 0];

/// The chip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Psg {
    /// The periods of the square waves, and the noise's control in the last.
    pub tones: [u16; 4],
    pub attenuations: [u8; 4],
    /// The register that a byte without bit 7 goes on with: the channel, and whether its
    /// attenuation.
    latch: (u8, bool),
    counters: [u16; 4],
    high: [bool; 4],
    noise: u16,
    /// Master clocks since the last step.
    clocks: u32,
    /// What came out since the last sample, and how many steps of it.
    sum: i32,
    steps: i32,
    /// The last sample, for one in which no step falls.
    last: i32,
    /// Channels that are not heard, for the debugger.
    #[serde(skip)]
    pub muted: u8,
}

impl Default for Psg {
    fn default() -> Self {
        Psg {
            tones: [0; 4],
            attenuations: [15; 4],
            latch: (0, false),
            counters: [0; 4],
            high: [false; 4],
            noise: 0x8000,
            clocks: 0,
            sum: 0,
            steps: 0,
            last: 0,
            muted: 0,
        }
    }
}

impl Psg {
    pub fn write(&mut self, v: u8) {
        if v & 0x80 != 0 {
            self.latch = (v >> 5 & 3, v & 0x10 != 0);
        }
        let (channel, attenuation) = self.latch;
        let channel = usize::from(channel);
        if attenuation {
            self.attenuations[channel] = v & 15;
        } else if channel == 3 {
            self.tones[3] = u16::from(v & 7);
            self.noise = 0x8000;
        } else if v & 0x80 != 0 {
            self.tones[channel] = self.tones[channel] & 0x3F0 | u16::from(v & 15);
        } else {
            self.tones[channel] = self.tones[channel] & 15 | u16::from(v & 0x3F) << 4;
        }
    }

    /// Runs for `clocks` master clocks. No channel changes what another does, so each goes through all
    /// steps on its own, from one turn of its wave to the next.
    pub fn run(&mut self, clocks: u32) {
        self.clocks += clocks;
        let steps = self.clocks / STEP;
        self.clocks %= STEP;
        let on = [self.run_tone(0, steps), self.run_tone(1, steps), self.run_tone(2, steps), self.run_noise(steps)];
        for (channel, on) in on.into_iter().enumerate() {
            if self.muted >> channel & 1 == 0 {
                self.sum += LEVELS[usize::from(self.attenuations[channel])] * on as i32;
            }
        }
        self.steps += steps as i32;
    }

    /// Runs a square wave for `steps` steps: gives in how many of them it is high.
    fn run_tone(&mut self, channel: usize, mut steps: u32) -> u32 {
        let period = self.tones[channel];
        let (mut counter, mut high, mut on) = (self.counters[channel], self.high[channel], 0);
        // One of period 0 or 1 is too fast to be a wave, and stays high: that of an unused channel.
        while !(period <= 1 && high && counter == period) {
            // It turns in the last of so many steps.
            let left = u32::from(counter.max(1));
            if steps < left {
                counter -= steps as u16;
                break;
            }
            on += u32::from(high) * (left - 1);
            steps -= left;
            counter = period;
            high = !high || period <= 1;
            on += u32::from(high);
        }
        (self.counters[channel], self.high[channel]) = (counter, high);
        on + u32::from(high) * steps
    }

    /// Runs the noise likewise.
    fn run_noise(&mut self, mut steps: u32) -> u32 {
        let period = match self.tones[3] & 3 {
            3 => self.tones[2],
            rate => 0x10 << rate,
        };
        let white = self.tones[3] >> 2 & 1;
        let (mut counter, mut high, mut noise, mut on) = (self.counters[3], self.high[3], self.noise, 0);
        loop {
            let out = u32::from(noise & 1);
            let left = u32::from(counter.max(1));
            if steps < left {
                (self.counters[3], self.high[3], self.noise) = (counter - steps as u16, high, noise);
                return on + out * steps;
            }
            on += out * (left - 1);
            steps -= left;
            counter = period;
            high = !high;
            if high {
                noise = noise >> 1 | ((noise ^ noise >> 3 & white) & 1) << 15;
            }
            on += u32::from(noise & 1);
        }
    }

    /// Runs for `count` times `clocks` master clocks, a step or more each, and puts what [`Psg::sample`]
    /// gives after each into `out`. As long as no channel that is heard turns, all of them are alike.
    pub fn samples(&mut self, mut count: u32, clocks: u32, out: &mut Vec<i32>) {
        while count != 0 {
            let still = self.still_steps().saturating_mul(STEP).saturating_add(STEP - 1 - self.clocks);
            // One at a time where the first of them ends in what another call began, or a channel turns.
            let alike = if self.steps != 0 { 1 } else { (still / clocks).clamp(1, count) };
            self.run(alike * clocks);
            let sample = self.sample();
            out.extend(std::iter::repeat_n(sample, alike as usize));
            count -= alike;
        }
    }

    /// The steps before a channel that is heard turns next.
    fn still_steps(&self) -> u32 {
        let heard = |channel: usize| self.muted >> channel & 1 == 0 && self.attenuations[channel] != 15;
        let turns = (0..4).filter(|&channel| heard(channel)).map(|channel| u32::from(self.counters[channel].max(1)));
        turns.min().map_or(LONGEST, |turn| turn - 1)
    }

    /// What came out on average since the last call.
    pub fn sample(&mut self) -> i32 {
        if self.steps != 0 {
            self.last = self.sum / self.steps;
            self.sum = 0;
            self.steps = 0;
        }
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tone_has_its_period() {
        let mut psg = Psg::default();
        // Channel 1, period $0FE, full volume.
        for v in [0x8E, 0x0F, 0x90] {
            psg.write(v);
        }
        assert_eq!(psg.tones[0], 0xFE);
        let samples: Vec<i32> = (0..10 * 2 * 0xFE)
            .map(|_| {
                psg.run(STEP);
                psg.sample()
            })
            .collect();
        assert_eq!(samples.windows(2).filter(|w| w[0] < w[1]).count(), 9);
        assert_eq!(samples.iter().max(), Some(&LEVELS[0]));
    }

    /// A step of all channels.
    fn step_together(psg: &mut Psg) {
        for i in 0..3 {
            psg.counters[i] = psg.counters[i].saturating_sub(1);
            if psg.counters[i] == 0 {
                psg.counters[i] = psg.tones[i];
                // A wave of period 0 or 1 is too fast to be one, and stays high.
                psg.high[i] = !psg.high[i] || psg.tones[i] <= 1;
            }
        }
        psg.counters[3] = psg.counters[3].saturating_sub(1);
        if psg.counters[3] == 0 {
            psg.counters[3] = match psg.tones[3] & 3 {
                3 => psg.tones[2],
                rate => 0x10 << rate,
            };
            psg.high[3] = !psg.high[3];
            if psg.high[3] {
                let white = psg.tones[3] & 4 != 0;
                let bit = if white { psg.noise ^ psg.noise >> 3 } else { psg.noise } & 1;
                psg.noise = psg.noise >> 1 | bit << 15;
            }
        }
        for i in 0..4 {
            let on = if i == 3 { psg.noise & 1 != 0 } else { psg.high[i] };
            if on && psg.muted >> i & 1 == 0 {
                psg.sum += LEVELS[usize::from(psg.attenuations[i])];
            }
        }
        psg.steps += 1;
    }

    #[test]
    fn channels_run_on_their_own_as_they_do_together() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        for round in 0..200 {
            let mut psg = Psg::default();
            let mut by_steps = psg.clone();
            for step in 0..500 {
                // Any byte, or one that makes a period short, or 0 or 1: its lower or its upper bits.
                let v = match random(4) {
                    0 => 0x80 | random(4) << 5 | random(3),
                    1 => random(2),
                    _ => random(0x100),
                };
                let clocks = [0, random(3 * STEP), 1008, random(60 * STEP), random(3000 * STEP)][random(5) as usize];
                let muted = if random(8) == 0 { random(16) as u8 } else { 0 };
                for psg in [&mut psg, &mut by_steps] {
                    psg.write(v as u8);
                    psg.muted = muted;
                }
                psg.run(clocks);
                by_steps.clocks += clocks;
                while by_steps.clocks >= STEP {
                    by_steps.clocks -= STEP;
                    step_together(&mut by_steps);
                }
                assert_eq!(psg, by_steps, "round {round}, step {step}");
                if random(2) == 0 {
                    assert_eq!(psg.sample(), by_steps.sample(), "round {round}, step {step}");
                }
            }
        }
    }

    #[test]
    fn samples_made_together_are_those_made_one_by_one() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut heard = 0;
        for round in 0..200 {
            let mut psg = Psg::default();
            let mut one_by_one = psg.clone();
            for step in 0..200 {
                let v = match random(4) {
                    // An attenuation, often of a channel that is then not heard.
                    0 => 0x90 | random(4) << 5 | if random(2) == 0 { 15 } else { random(16) },
                    1 => random(4),
                    _ => random(0x100),
                };
                let muted = if random(8) == 0 { random(16) as u8 } else { 0 };
                let (clocks, count) = ([1008, STEP][random(2) as usize], random(200));
                // What a write in the middle of a sample leaves of it.
                let part = if random(2) == 0 { random(1008) } else { 0 };
                for psg in [&mut psg, &mut one_by_one] {
                    psg.run(part);
                    psg.write(v as u8);
                    psg.muted = muted;
                }
                let mut samples = Vec::new();
                psg.samples(count, clocks, &mut samples);
                let expected: Vec<i32> = (0..count)
                    .map(|_| {
                        one_by_one.run(clocks);
                        one_by_one.sample()
                    })
                    .collect();
                heard += expected.iter().filter(|&&s| s != 0).count();
                assert_eq!(samples, expected, "round {round}, step {step}");
                assert_eq!(psg, one_by_one, "round {round}, step {step}");
            }
        }
        assert!(heard > 1_000_000, "{heard}");
    }

    #[test]
    fn an_unused_chip_is_silent() {
        let mut psg = Psg::default();
        psg.run(1008);
        assert_eq!(psg.sample(), 0);
    }
}
