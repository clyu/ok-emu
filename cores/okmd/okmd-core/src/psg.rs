//! The SN76489 in the VDP: three square waves and noise.
//!
//! Reference: <https://www.smspower.org/Development/SN76489>

use serde::{Deserialize, Serialize};

/// Master clocks per step of the counters: 16 of the chip's clocks, which is the Z80's.
pub const STEP: u32 = 16 * 15;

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

    /// Runs for `clocks` master clocks.
    pub fn run(&mut self, clocks: u32) {
        self.clocks += clocks;
        while self.clocks >= STEP {
            self.clocks -= STEP;
            self.step();
        }
    }

    fn step(&mut self) {
        for i in 0..3 {
            self.counters[i] = self.counters[i].saturating_sub(1);
            if self.counters[i] == 0 {
                self.counters[i] = self.tones[i];
                // A wave of period 0 or 1 is too fast to be one, and stays high.
                self.high[i] = !self.high[i] || self.tones[i] <= 1;
            }
        }
        self.counters[3] = self.counters[3].saturating_sub(1);
        if self.counters[3] == 0 {
            self.counters[3] = match self.tones[3] & 3 {
                3 => self.tones[2],
                rate => 0x10 << rate,
            };
            self.high[3] = !self.high[3];
            if self.high[3] {
                let white = self.tones[3] & 4 != 0;
                let bit = if white { self.noise ^ self.noise >> 3 } else { self.noise } & 1;
                self.noise = self.noise >> 1 | bit << 15;
            }
        }
        for i in 0..4 {
            let on = if i == 3 { self.noise & 1 != 0 } else { self.high[i] };
            if on && self.muted >> i & 1 == 0 {
                self.sum += LEVELS[usize::from(self.attenuations[i])];
            }
        }
        self.steps += 1;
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

    #[test]
    fn an_unused_chip_is_silent() {
        let mut psg = Psg::default();
        psg.run(1008);
        assert_eq!(psg.sample(), 0);
    }
}
