//! MMC5 expansion audio: two pulse channels and an 8-bit PCM channel.
//!
//! * $5000-$5003 / $5004-$5007: pulse 1 / pulse 2, laid out like the APU's $4000-$4003
//!   without the sweep register ($5001 / $5005 do nothing).
//! * $5010: PCM mode (bit 0, 1 = read mode) and IRQ enable (bit 7); reads return the IRQ flag
//!   in bit 7 and acknowledge it.
//! * $5011: PCM level. Writing 0 leaves the level alone and raises the PCM IRQ flag instead.
//! * $5015: pulse length counter enables (bits 0-1), read back as "length counter > 0".
//!
//! The pulses differ from the APU's: periods below 8 still sound (there is no sweep unit to
//! mute them), and the envelope and length counter are clocked together at a fixed M2/7424
//! (about 241 Hz) rather than by the APU frame counter. The PCM read mode, in which the DAC
//! follows CPU reads of $8000-$BFFF, is not emulated: fastmem reads cannot be watched, and the
//! only game that uses the PCM channel writes $5011.
//!
//! The channels sit on the cartridge, so their state belongs to the mapper and its save state
//! snapshot. Their output is added to the APU's band-limited synthesis as level changes
//! (`Apu::add_expansion_delta`); the console runs them up to a cycle before the APU closes
//! an audio frame there. Like the APU, they only process the cycles in which something can
//! change, which for silent pulses means only the length/envelope clocks.
//!
//! Reference: <https://www.nesdev.org/wiki/MMC5_audio>

use serde::{Deserialize, Serialize};

use super::{Apu, DUTY_TABLE, Envelope, ExpansionAudio, LengthCounter};

/// CPU cycles between two envelope / length counter clocks.
const FRAME_PERIOD: u64 = 7424;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Pulse {
    duty: u8,
    /// Sequencer position; it counts down, like the APU's.
    step: u8,
    period: u16,
    /// CPU cycle in which the sequencer steps next. Period writes leave it alone: a new period
    /// takes effect when the timer reloads, as on the APU.
    next: u64,
    env: Envelope,
    len: LengthCounter,
}

impl Pulse {
    /// CPU cycles between two sequencer steps.
    fn interval(&self) -> u64 {
        2 * (u64::from(self.period) + 1)
    }

    /// Apply the sequencer steps due in the cycles before `to`.
    fn catch_up(&mut self, to: u64) {
        if self.next < to {
            let n = (to - 1 - self.next) / self.interval() + 1;
            self.step = ((u64::from(self.step) + 8 - n % 8) % 8) as u8;
            self.next += n * self.interval();
        }
    }

    /// Can the output change when the sequencer steps?
    fn audible(&self) -> bool {
        self.len.value > 0 && self.env.output() > 0
    }

    fn output(&self) -> u8 {
        if self.len.value == 0 || DUTY_TABLE[usize::from(self.duty)][usize::from(self.step)] == 0 {
            0
        } else {
            self.env.output()
        }
    }

    fn write(&mut self, reg: u16, v: u8) {
        match reg & 3 {
            0 => {
                self.duty = v >> 6;
                self.len.halt = v & 0x20 != 0;
                self.env.write(v);
            }
            1 => {}
            2 => self.period = (self.period & 0x0700) | u16::from(v),
            _ => {
                self.period = (self.period & 0x00FF) | (u16::from(v & 7) << 8);
                self.len.load(v);
                self.step = 0;
                self.env.start = true;
            }
        }
    }
}

/// MMC5 audio state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mmc5Audio {
    pulse: [Pulse; 2],
    /// $5010 bit 0: PCM read mode ($5011 writes are ignored).
    pcm_read_mode: bool,
    /// $5010 bit 7.
    pcm_irq_enabled: bool,
    /// Raised by writing 0 to $5011, acknowledged by reading $5010.
    pcm_irq: bool,
    pcm: u8,
    /// CPU cycles processed.
    cycle: u64,
    /// Cycle of the next envelope / length counter clock.
    frame_next: u64,
    /// Output (pulse sum, PCM level) last reported to the APU. Not saved: a restored APU
    /// starts its synthesis at the current level, so this is reset to the current output.
    #[serde(skip)]
    last: (u8, u8),
}

impl Default for Mmc5Audio {
    fn default() -> Self {
        Self::new()
    }
}

impl Mmc5Audio {
    /// Power-on state: silent, PCM IRQ disabled.
    pub fn new() -> Self {
        Self {
            pulse: [Pulse::default(); 2],
            pcm_read_mode: false,
            pcm_irq_enabled: false,
            pcm_irq: false,
            pcm: 0,
            cycle: 0,
            frame_next: FRAME_PERIOD,
            last: (0, 0),
        }
    }

    /// The console's reset button: the MMC5 notices it and clears $5010.
    pub fn reset(&mut self) {
        self.pcm_read_mode = false;
        self.pcm_irq_enabled = false;
        self.pcm_irq = false;
    }

    /// Is `addr` one of the audio registers?
    #[inline]
    pub fn is_register(addr: u16) -> bool {
        matches!(addr, 0x5000..=0x5007 | 0x5010 | 0x5011 | 0x5015)
    }

    /// IRQ output (the PCM IRQ).
    #[inline]
    pub fn irq(&self) -> bool {
        self.pcm_irq && self.pcm_irq_enabled
    }

    fn output(&self) -> (u8, u8) {
        (self.pulse[0].output() + self.pulse[1].output(), self.pcm)
    }

    /// Mixer level of an output. The pulses go through a DAC like the APU's pulse DAC and the
    /// PCM channel through one like the DMC's, at the same volume as those for the same
    /// values; the MMC5's outputs have the opposite polarity to the APU's.
    fn level((pulses, pcm): (u8, u8)) -> f32 {
        let pulse = if pulses == 0 { 0.0 } else { 95.52 / (8128.0 / f32::from(pulses) + 100.0) };
        let pcm = if pcm == 0 { 0.0 } else { 163.67 / (24329.0 / f32::from(pcm) + 100.0) };
        -(pulse + pcm)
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
    /// (power-on, save state load).
    pub fn resync(&mut self) {
        self.last = self.output();
    }

    /// Process the cycles before `target`.
    pub fn run_until(&mut self, target: u64, apu: &mut Apu) {
        loop {
            // The next cycle in which the output or the counters can change.
            let mut at = self.frame_next;
            for p in &self.pulse {
                if p.audible() {
                    at = at.min(p.next);
                }
            }
            if at >= target {
                break;
            }
            for p in &mut self.pulse {
                p.catch_up(at);
                if p.next == at {
                    p.step = (p.step + 7) & 7;
                    p.next += p.interval();
                }
            }
            if self.frame_next == at {
                for p in &mut self.pulse {
                    p.env.clock();
                    p.len.clock();
                }
                self.frame_next += FRAME_PERIOD;
            }
            self.cycle = at + 1;
            self.emit(apu);
        }
        self.cycle = self.cycle.max(target);
    }

    /// CPU write to an audio register (the channels must be run up to the write first).
    pub fn write(&mut self, addr: u16, v: u8, apu: &mut Apu) {
        match addr {
            0x5000..=0x5007 => {
                let p = &mut self.pulse[usize::from(addr >> 2 & 1)];
                p.catch_up(self.cycle);
                p.write(addr, v);
            }
            0x5010 => {
                self.pcm_read_mode = v & 0x01 != 0;
                self.pcm_irq_enabled = v & 0x80 != 0;
            }
            0x5011 if !self.pcm_read_mode => {
                if v == 0 {
                    self.pcm_irq = true;
                } else {
                    self.pcm = v;
                    self.pcm_irq = false;
                }
            }
            0x5015 => {
                for (i, p) in self.pulse.iter_mut().enumerate() {
                    p.catch_up(self.cycle);
                    p.len.set_enabled(v >> i & 1 != 0);
                }
            }
            _ => {}
        }
        self.emit(apu);
    }

    /// CPU read of an audio register; `None` for the write-only ones (open bus).
    pub fn read(&mut self, addr: u16) -> Option<u8> {
        let v = self.peek(addr);
        if addr == 0x5010 {
            self.pcm_irq = false;
        }
        v
    }

    /// Side-effect-free [`Mmc5Audio::read`].
    pub fn peek(&self, addr: u16) -> Option<u8> {
        match addr {
            // Bit 0 is the chip revision: 0 for the original MMC5 that the released games use.
            0x5010 => Some(u8::from(self.irq()) << 7),
            0x5015 => Some(u8::from(self.pulse[0].len.value > 0) | u8::from(self.pulse[1].len.value > 0) << 1),
            _ => None,
        }
    }
}

impl ExpansionAudio for Mmc5Audio {
    fn decodes(&self, addr: u16, _write: bool) -> bool {
        Self::is_register(addr)
    }

    fn run_until(&mut self, target: u64, apu: &mut Apu) {
        Mmc5Audio::run_until(self, target, apu);
    }

    fn read(&mut self, addr: u16) -> Option<u8> {
        Mmc5Audio::read(self, addr)
    }

    fn peek(&self, addr: u16) -> Option<u8> {
        Mmc5Audio::peek(self, addr)
    }

    /// The length counters, which $5015 reads, run out as the channels run.
    fn peek_at(&self, addr: u16, target: u64, apu: &mut Apu) -> Option<u8> {
        let mut audio = self.clone();
        audio.run_until(target, apu);
        audio.peek(addr)
    }

    fn write(&mut self, addr: u16, value: u8, apu: &mut Apu) {
        Mmc5Audio::write(self, addr, value, apu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ConsoleRegion;

    /// Stepping cycle by cycle, as a reference for the event loop.
    fn run_per_cycle(a: &mut Mmc5Audio, target: u64, apu: &mut Apu) {
        while a.cycle < target {
            let c = a.cycle;
            for p in &mut a.pulse {
                if p.next == c {
                    p.step = (p.step + 7) & 7;
                    p.next += p.interval();
                }
            }
            if a.frame_next == c {
                for p in &mut a.pulse {
                    p.env.clock();
                    p.len.clock();
                }
                a.frame_next += FRAME_PERIOD;
            }
            a.cycle = c + 1;
            a.emit(apu);
        }
    }

    #[test]
    fn event_loop_matches_per_cycle_stepping() {
        let mut seed = 0x0BAD_5EEDu32;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..30 {
            let (mut fast, mut slow) = (Mmc5Audio::new(), Mmc5Audio::new());
            let mut apu_fast = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut apu_slow = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut t = 0u64;
            for _ in 0..300 {
                t += u64::from(rand() % 4000);
                fast.run_until(t, &mut apu_fast);
                run_per_cycle(&mut slow, t, &mut apu_slow);
                let addr = [0x5000, 0x5002, 0x5003, 0x5004, 0x5006, 0x5007, 0x5011, 0x5015][(rand() % 8) as usize];
                let mut v = rand() as u8;
                if addr & 3 == 3 {
                    v &= 0xF9; // short periods now and then
                }
                fast.write(addr, v, &mut apu_fast);
                slow.write(addr, v, &mut apu_slow);
                // Inaudible pulses lag in the event loop; bring them up for the comparison.
                for p in &mut fast.pulse {
                    p.catch_up(fast.cycle);
                }
                assert_eq!(fast, slow, "round {round}");
            }
            apu_fast.end_audio_frame();
            apu_slow.end_audio_frame();
            assert_eq!(apu_fast.take_samples(), apu_slow.take_samples(), "round {round}: audio differs");
        }
    }

    #[test]
    fn length_counters_run_at_the_fixed_rate() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Mmc5Audio::new();
        a.write(0x5015, 0x01, &mut apu);
        a.write(0x5000, 0x10, &mut apu); // constant volume 0, length counter not halted
        a.write(0x5003, 0x18, &mut apu); // length index 3: 2 clocks
        assert_eq!(a.peek(0x5015), Some(0x01));
        a.run_until(FRAME_PERIOD + 1, &mut apu);
        assert_eq!(a.peek(0x5015), Some(0x01));
        a.run_until(2 * FRAME_PERIOD + 1, &mut apu);
        assert_eq!(a.peek(0x5015), Some(0x00));
    }

    #[test]
    fn pcm_writes_and_irq() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Mmc5Audio::new();
        a.write(0x5011, 0x40, &mut apu);
        assert_eq!(a.pcm, 0x40);
        // Writing 0 keeps the level and trips the IRQ, which needs the enable.
        a.write(0x5011, 0x00, &mut apu);
        assert_eq!(a.pcm, 0x40);
        assert!(!a.irq());
        a.write(0x5010, 0x80, &mut apu);
        assert!(a.irq());
        assert_eq!(a.read(0x5010), Some(0x80));
        assert!(!a.irq());
        // Read mode ignores $5011.
        a.write(0x5010, 0x01, &mut apu);
        a.write(0x5011, 0x22, &mut apu);
        assert_eq!(a.pcm, 0x40);
    }
}
