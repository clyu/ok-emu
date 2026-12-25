//! The two sound chips on the time of the console, and what comes out of them together.
//!
//! They are run up to a time when something reaches for them, and each makes its samples only when
//! a write to it changes them, or [`Sound::settle`] puts them together. A sample is made every 1008
//! master clocks, as the YM2612 does; the PSG's output is averaged over that time.

use serde::{Deserialize, Serialize};

use crate::fm::{self, Fm};
use crate::psg::Psg;

/// Master clocks per sample.
const SAMPLE: u64 = fm::CPU_CLOCKS as u64 * crate::clock::CPU_DIVIDER;

/// Samples a second that [`Sound::take`] gives: those of a console with 60 frames a second.
pub const SAMPLE_RATE: u32 = (crate::clock::NTSC_CLOCK / SAMPLE) as u32;

/// Samples kept for [`Sound::take`] at most, a second of them, for a run that takes none.
const KEPT: usize = SAMPLE_RATE as usize;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sound {
    pub fm: Fm,
    pub psg: Psg,
    /// The master clock at which the next sample starts,
    time: u64,
    /// and up to which the PSG has run.
    psg_time: u64,
    /// The YM2612 is busy with a write until then.
    busy: u64,
    /// The level that the sound swings around, which the console's amplifier takes away.
    level: [f32; 2],
    /// Samples of the PSG that wait for the YM2612's,
    #[serde(skip)]
    psg_samples: Vec<i32>,
    /// and of both together.
    #[serde(skip)]
    samples: Vec<[f32; 2]>,
    /// Samples made since power-on.
    made: u64,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            fm: Fm::default(),
            psg: Psg::default(),
            time: 0,
            psg_time: 0,
            busy: 0,
            level: [0.0; 2],
            psg_samples: Vec::new(),
            samples: Vec::new(),
            made: 0,
        }
    }
}

impl Sound {
    /// Runs up to a master clock, for whatever the game can see of it.
    pub fn run(&mut self, until: u64) {
        if until < self.time + SAMPLE {
            return;
        }
        let samples = (until - self.time) / SAMPLE;
        self.time += samples * SAMPLE;
        self.made += samples;
        self.fm.run(samples as u32);
    }

    /// Makes the samples that are left to make.
    pub fn settle(&mut self) {
        self.make_psg();
        let sums = self.fm.take();
        if self.samples.len() + sums.len() > KEPT {
            self.samples.clear();
        }
        // A sound that has moved no level, and what came of it: so it does again. In silence the level
        // ends at some 1e-42, where the CPU takes over 100 cycles for each product.
        let mut still = None;
        self.samples.extend(sums.zip(self.psg_samples.drain(..)).map(|(out, psg)| {
            let sound = out.map(|out| out + psg);
            if let Some((before, sample)) = still
                && before == sound
            {
                return sample;
            }
            let level = self.level.map(f32::to_bits);
            let sample = std::array::from_fn(|side| {
                // Six channels of the YM2612 at their loudest are some 49,000.
                let v = sound[side] as f32 / 40_000.0;
                self.level[side] += (v - self.level[side]) * 0.000_7;
                (v - self.level[side]).clamp(-1.0, 1.0)
            });
            still = (level == self.level.map(f32::to_bits)).then_some((sound, sample));
            sample
        }));
    }

    /// The sound with all samples made, for what looks at it from outside.
    pub fn settled(&self) -> Sound {
        let mut sound = self.clone();
        sound.settle();
        sound
    }

    /// Makes the PSG's samples up to the time that the YM2612 has got to.
    fn make_psg(&mut self) {
        let due = (self.fm.due() - self.psg_samples.len()) as u32;
        if due != 0 {
            // It may have begun the first of them.
            let others = due - 1;
            self.run_psg(self.time - u64::from(others) * SAMPLE);
            self.psg_samples.push(self.psg.sample());
            self.psg.samples(others, SAMPLE as u32, &mut self.psg_samples);
            self.psg_time = self.time;
        }
    }

    fn run_psg(&mut self, until: u64) {
        if until > self.psg_time {
            self.psg.run((until - self.psg_time) as u32);
            self.psg_time = until;
        }
    }

    pub fn write_psg(&mut self, now: u64, v: u8) {
        self.run(now);
        self.make_psg();
        self.run_psg(now);
        self.psg.write(v);
    }

    /// Writes to one of the YM2612's four ports.
    pub fn write_fm(&mut self, now: u64, port: u8, v: u8) {
        self.run(now);
        self.fm.write(port, v);
        if port & 1 != 0 {
            self.busy = now + u64::from(fm::BUSY_CLOCKS) * crate::clock::CPU_DIVIDER;
        }
    }

    /// Reads the YM2612's status: the timers' flags, and in bit 7 whether it is busy.
    pub fn read_fm(&mut self, now: u64) -> u8 {
        self.run(now);
        self.fm.status | if now < self.busy { 0x80 } else { 0 }
    }

    /// Takes the samples made since the last call, left and right in turn. A console with 50
    /// frames a second runs its chips 1% slower: its samples are spread over
    /// [`SAMPLE_RATE`]'s.
    pub fn take(&mut self, pal: bool) -> Vec<f32> {
        self.settle();
        let samples = std::mem::take(&mut self.samples);
        if !pal || samples.is_empty() {
            return samples.into_flattened();
        }
        let step = crate::clock::PAL_CLOCK as f64 / crate::clock::NTSC_CLOCK as f64;
        let count = (samples.len() as f64 / step).round() as usize;
        let last = samples.len() - 1;
        (0..count)
            .flat_map(|i| {
                let at = i as f64 * step;
                let (from, part) = ((at as usize).min(last), at.fract() as f32);
                let (a, b) = (samples[from], samples[(from + 1).min(last)]);
                [a[0] + (b[0] - a[0]) * part, a[1] + (b[1] - a[1]) * part]
            })
            .collect()
    }

    /// Samples made since power-on.
    pub fn samples_made(&self) -> u64 {
        self.made
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Makes the samples up to a master clock as they come.
    fn run_one_by_one(sound: &mut Sound, until: u64) {
        while sound.time + SAMPLE <= until {
            sound.time += SAMPLE;
            sound.made += 1;
            sound.run_psg(sound.time);
            let psg = sound.psg.sample();
            sound.fm.run(1);
            let out = sound.fm.take().next().unwrap();
            let sample = [0, 1].map(|side| {
                let v = (out[side] + psg) as f32 / 40_000.0;
                sound.level[side] += (v - sound.level[side]) * 0.000_7;
                (v - sound.level[side]).clamp(-1.0, 1.0)
            });
            sound.samples.push(sample);
        }
    }

    #[test]
    fn samples_made_late_are_those_made_at_once() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        for round in 0..20 {
            let mut late = Sound::default();
            let mut at_once = Sound::default();
            let mut now = 0;
            for step in 0..5000 {
                let most = [10, 3000, 40_000][random(3) as usize];
                now += u64::from(random(most));
                let (what, v) = (random(6), random(0x100) as u8);
                run_one_by_one(&mut at_once, now);
                let read = [&mut late, &mut at_once].map(|sound| {
                    match what {
                        0 => sound.write_psg(now, v),
                        1..=3 => sound.write_fm(now, what as u8, v),
                        // Many of the values of the DAC, and the timers with short periods.
                        4 => {
                            let (register, v) =
                                [(0x2A, v), (0x2B, 0x80), (0x24, 0xFF), (0x27, 0x05)][usize::from(v & 3)];
                            sound.write_fm(now, 0, register);
                            sound.write_fm(now, 1, v);
                        }
                        _ => return sound.read_fm(now),
                    }
                    0
                });
                assert_eq!(read[0], read[1], "round {round}, step {step}");
                if random(100) == 0 {
                    let settled = late.settled();
                    assert_eq!(settled.samples, at_once.samples, "round {round}, step {step}");
                    let state = |sound: &Sound| postcard::to_stdvec(sound).unwrap();
                    assert_eq!(state(&settled), state(&at_once), "round {round}, step {step}");
                }
                if random(300) == 0 {
                    assert_eq!(late.take(false), at_once.take(false), "round {round}, step {step}");
                }
            }
        }
    }

    #[test]
    fn silence_that_moves_no_level_ends_with_the_next_sound() {
        // Only the DAC sounds, loud and then not for four seconds, after which it does again.
        let mut sound = Sound::default();
        let mut level = 0.0_f32;
        let mut now = 0;
        let write = |sound: &mut Sound, now, register, v| {
            sound.write_fm(now, 0, register);
            sound.write_fm(now, 1, v);
        };
        write(&mut sound, 0, 0x2B, 0x80);
        for (value, samples) in [(0xFF, 50_000), (0x80, 4 * KEPT as u64), (0x81, 20), (0x80, 3000)] {
            write(&mut sound, now, 0x2A, value);
            for _ in 0..samples / 10 {
                now += 10 * SAMPLE;
                sound.run(now);
                if (now / SAMPLE).is_multiple_of(1000) {
                    sound.settle();
                }
            }
            let last = sound.take(false);
            let v = ((i32::from(value) - 0x80) << 6) as f32 / 40_000.0;
            let expected: Vec<f32> = (0..samples)
                .flat_map(|_| {
                    level += (v - level) * 0.000_7;
                    [v - level; 2]
                })
                .collect();
            assert!(expected.ends_with(&last) && last.len() >= 40, "{value:02X}");
            if samples > 50_000 {
                assert!(level.is_subnormal() && expected.ends_with(&[-level; 100]), "{level:e}");
            }
        }
    }

    #[test]
    fn no_more_than_a_second_is_kept() {
        let mut sound = Sound::default();
        for _ in 0..100 {
            sound.run(sound.time + 1000 * SAMPLE);
            sound.settle();
            assert!(sound.samples.len() <= KEPT);
        }
        assert_eq!(sound.samples_made(), 100_000);
    }
}
