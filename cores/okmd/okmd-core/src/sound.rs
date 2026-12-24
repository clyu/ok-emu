//! The two sound chips on the time of the console, and what comes out of them together.
//!
//! They are run up to a time when something reaches for them. A sample is made every 1008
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
            samples: Vec::new(),
            made: 0,
        }
    }
}

impl Sound {
    /// Makes the samples up to a master clock.
    pub fn run(&mut self, until: u64) {
        while self.time + SAMPLE <= until {
            self.time += SAMPLE;
            self.run_psg(self.time);
            let psg = self.psg.sample();
            let out = self.fm.sample();
            self.made += 1;
            if self.samples.len() >= KEPT {
                self.samples.clear();
            }
            let sample = std::array::from_fn(|side| {
                // Six channels of the YM2612 at their loudest are some 49,000.
                let v = (out[side] + psg) as f32 / 40_000.0;
                self.level[side] += (v - self.level[side]) * 0.000_7;
                (v - self.level[side]).clamp(-1.0, 1.0)
            });
            self.samples.push(sample);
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
