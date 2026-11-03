//! Namco 163 expansion audio: up to eight wavetable channels that live in 128 bytes of chip RAM.
//!
//! * $F800-$FFFF (write): RAM address (bits 0-6) and auto-increment (bit 7). The board uses
//!   the same register to write-protect PRG-RAM ([`crate::mapper::namco163`]).
//! * $4800-$4FFF: RAM data port. With auto-increment, every read and write advances the
//!   address, which stops at $7F instead of wrapping.
//! * $E000-$E7FF (write): bit 6 stops the sound; the board takes the other bits as a PRG bank.
//!
//! Channel n (1-8) keeps its registers at $40 + 8(n-1): an 18-bit frequency (bytes 0 and 2,
//! bits 0-1 of byte 4), a 24-bit phase (bytes 1, 3 and 5), the wave length (256 minus bits 2-7
//! of byte 4, in 4-bit samples), the wave address (byte 6, in samples) and the volume (bits 0-3
//! of byte 7). Bits 4-6 of $7F enable channels 8 down to 8 - C. Samples are packed two to a
//! byte, the low nibble first; RAM that enabled channels do not use holds waveforms.
//!
//! The chip updates one channel every 15 CPU cycles, from channel 8 down through the enabled
//! ones and around: it adds the frequency to the phase (modulo the length << 16), stores the
//! phase back in RAM and outputs (sample - 8) * volume for the sample at the new position,
//! until it updates the channel again. Games can read the phases back, and some keep their
//! saves in the RAM, so the updates run whether or not the board's audio is heard.
//!
//! The chip outputs one channel at a time rather than mixing them; with seven or eight
//! channels the switching rate is audible. Like most emulators, this mixes the outputs held by
//! the enabled channels and divides by their count, which is what the multiplexed output
//! averages to. How loud the result is against the APU depends on a resistor on the board
//! ([`Mixing`]).
//!
//! Most of the time nothing changes from one update to the next (frequency 0, or silence while
//! a game keeps its saves in the RAM): after a full round of updates that changed nothing,
//! the channels skip ahead to the next register access.
//!
//! Reference: <https://www.nesdev.org/wiki/Namco_163_audio>

use serde::{Deserialize, Serialize};

use super::Apu;

/// Size of the chip RAM.
pub const RAM_SIZE: usize = 0x80;
/// CPU cycles per channel update.
const UPDATE_CYCLES: u64 = 15;
/// Peak-to-peak level of the loudest APU pulse (one channel at volume 15) in mixer units.
const APU_PULSE_PEAK: f32 = 95.52 / (8128.0 / 15.0 + 100.0);
/// Peak-to-peak of a full-volume square on one channel: samples 0 and 15 at volume 15.
const SQUARE_PEAK: f32 = 225.0;

/// The board's mixing resistor, which the NES 2.0 submapper gives: how loud the channels are
/// against the APU, as measured on the cartridges (nesdev wiki).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mixing {
    /// No expansion sound (submappers 1 and 2): the channels run but are not heard.
    Silent,
    /// A full-volume square of one channel is this many tenths of a dB louder than the
    /// loudest APU pulse.
    Louder(u16),
}

impl Mixing {
    /// The resistor of an NES 2.0 submapper. Submapper 0 (unspecified, and every iNES 1.0
    /// image) gets the middle of the measured range, 16.5 dB, so that no game is off by more
    /// than about 4 dB.
    pub fn from_submapper(submapper: u8) -> Self {
        match submapper {
            1 | 2 => Mixing::Silent,
            3 => Mixing::Louder(120),
            5 => Mixing::Louder(188),
            _ => Mixing::Louder(165),
        }
    }

    /// Mixer units per unit of channel output (0 if not heard).
    pub fn gain(self) -> f32 {
        match self {
            Mixing::Silent => 0.0,
            Mixing::Louder(tenths) => APU_PULSE_PEAK * 10f32.powf(f32::from(tenths) / 200.0) / SQUARE_PEAK,
        }
    }
}

/// Namco 163 audio state, chip RAM included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Namco163Audio {
    /// The chip RAM: channel registers and waveforms.
    pub ram: Vec<u8>,
    /// $F800 bits 0-6.
    pub address: u8,
    /// $F800 bit 7.
    pub auto_increment: bool,
    /// $E000 bit 6: the update timer is stopped and the output held.
    pub disabled: bool,
    /// The channel (0-7 for channels 1-8) that the next update serves.
    channel: u8,
    /// Output of each channel since its last update: (sample - 8) * volume.
    outputs: [i8; 8],
    /// CPU cycles processed.
    cycle: u64,
    /// CPU cycle of the next update, while enabled.
    next: u64,
    /// While disabled: counted cycles left until the next update (1-15), the last one being
    /// the update's cycle.
    held: u8,
    /// Updates in a row that changed nothing (at most 8). Once every enabled channel has had
    /// one, none will until a register write.
    quiet: u8,
    /// Mix (sum of the enabled channels' outputs, channel count) last reported to the APU. Not
    /// saved: a restored APU starts its synthesis at the current level, so this is reset to the
    /// current mix.
    #[serde(skip)]
    last: (i16, u8),
}

/// The registers of a channel that its updates read.
#[derive(Debug, Clone, Copy)]
struct Channel {
    /// 18 bits.
    freq: u32,
    /// 24 bits.
    phase: u32,
    /// Wave length in samples, << 16.
    length: u32,
    /// Wave address in samples.
    wave: u32,
    volume: i8,
}

impl Channel {
    /// The registers of channel `ch` + 1.
    #[inline]
    fn load(ram: &[u8; RAM_SIZE], ch: usize) -> Self {
        let regs = &ram[0x40 + 8 * ch..0x48 + 8 * ch];
        Self {
            freq: u32::from(regs[0]) | u32::from(regs[2]) << 8 | u32::from(regs[4] & 3) << 16,
            phase: u32::from(regs[1]) | u32::from(regs[3]) << 8 | u32::from(regs[5]) << 16,
            length: (256 - u32::from(regs[4] & 0xFC)) << 16,
            wave: u32::from(regs[6]),
            volume: (regs[7] & 0x0F) as i8,
        }
    }
}

impl Default for Namco163Audio {
    fn default() -> Self {
        Self::new()
    }
}

impl Namco163Audio {
    /// Power-on state: RAM cleared, sound disabled. The hardware powers on with random RAM and
    /// possibly with the sound on, which games silence first thing; starting disabled keeps a
    /// battery-backed RAM's contents from being run as channels before the game says so.
    pub fn new() -> Self {
        Self {
            ram: vec![0; RAM_SIZE],
            address: 0,
            auto_increment: false,
            disabled: true,
            channel: 7,
            outputs: [0; 8],
            cycle: 0,
            next: 0,
            held: UPDATE_CYCLES as u8,
            quiet: 0,
            last: (0, 0),
        }
    }

    /// Power-on state that keeps the RAM (battery-backed boards).
    pub fn power_on_keeping_ram(&mut self) {
        let ram = std::mem::take(&mut self.ram);
        *self = Self { ram, ..Self::new() };
    }

    /// Does a CPU read (`write` false) or write of `addr` reach the chip's audio part?
    #[inline]
    pub fn decodes(addr: u16, write: bool) -> bool {
        match addr {
            0x4800..=0x4FFF => true,
            0xE000..=0xE7FF | 0xF800..=0xFFFF => write,
            _ => false,
        }
    }

    /// Is the RAM consistent (after deserializing)?
    pub fn is_consistent(&self) -> bool {
        self.ram.len() == RAM_SIZE && self.address < 0x80 && self.channel < 8 && (1..=15).contains(&self.held)
    }

    /// Number of enabled channels (1-8).
    #[inline]
    pub fn channels(&self) -> u8 {
        (self.ram[0x7F] >> 4 & 7) + 1
    }

    /// The enabled channels' outputs and their count.
    fn mix(&self) -> (i16, u8) {
        let count = self.channels();
        let sum = self.outputs[usize::from(8 - count)..].iter().map(|&o| i16::from(o)).sum();
        (sum, count)
    }

    fn level((sum, count): (i16, u8), gain: f32) -> f32 {
        if count == 0 { 0.0 } else { f32::from(sum) / f32::from(count) * gain }
    }

    /// Report a change of the mix to the APU at the current cycle.
    fn emit(&mut self, apu: &mut Apu, gain: f32) {
        let mix = self.mix();
        if mix != self.last {
            if gain != 0.0 {
                apu.add_expansion_delta(self.cycle, Self::level(mix, gain) - Self::level(self.last, gain));
            }
            self.last = mix;
        }
    }

    /// Forget the reported mix: the APU's synthesis was restarted at the current level
    /// (save state load).
    pub fn resync(&mut self) {
        self.last = self.mix();
    }

    /// Process the cycles before `target`, reporting the mix to `apu` with `gain` mixer units
    /// per unit of channel output.
    pub fn run_until(&mut self, target: u64, apu: &mut Apu, gain: f32) {
        if !self.disabled && self.next < target {
            let count = self.channels();
            if self.quiet < count {
                self.run_updates(target, count, apu, gain);
            }
            if self.quiet >= count && self.next < target {
                // Every update until the next write repeats one that changed nothing.
                let n = (target - 1 - self.next) / UPDATE_CYCLES + 1;
                self.next += n * UPDATE_CYCLES;
                let done = u64::from(7 - self.channel);
                self.channel = 7 - ((done + n) % u64::from(count)) as u8;
                self.quiet = (u64::from(self.quiet) + n).min(8) as u8;
            }
        }
        self.cycle = self.cycle.max(target);
    }

    /// Run the updates before `target` (at least one) with `count` channels enabled, stopping
    /// early once every enabled channel has had an update that changed nothing.
    ///
    /// While music plays, this runs about 2000 updates a frame. They write nothing but the
    /// phases, and no register access comes between them, so the other registers are read
    /// once, and the mix is kept as a running sum.
    fn run_updates(&mut self, target: u64, count: u8, apu: &mut Apu, gain: f32) {
        let lowest = 8 - count;
        let ram: &mut [u8; RAM_SIZE] = self.ram.as_mut_slice().try_into().expect("chip RAM");
        let mut channels: [Channel; 8] = std::array::from_fn(|ch| Channel::load(ram, ch));
        // Fewer channels enabled since the last update.
        let mut ch = if self.channel < lowest { 7 } else { self.channel };
        let mut outputs = self.outputs;
        let mut sum: i16 = outputs[usize::from(lowest)..].iter().map(|&o| i16::from(o)).sum();
        let mut level = Self::level(self.last, gain);
        let (mut last, mut quiet, mut at) = (self.last, self.quiet, self.next);
        while at < target {
            // `ch` is below 8; the mask lets the compiler see that.
            let c = usize::from(ch & 7);
            let channel = &mut channels[c];
            // (phase + freq) mod length. The sum wraps at most once unless the game wrote a
            // phase beyond the wave, so the division is rarely needed.
            let (phase, length) = (channel.phase, channel.length);
            let mut new_phase = phase + channel.freq;
            if new_phase >= length {
                new_phase = if new_phase < 2 * length { new_phase - length } else { new_phase % length };
            }
            let pos = ((new_phase >> 16) + channel.wave) & 0xFF;
            let byte = ram[(pos >> 1) as usize];
            let sample = i32::from(byte >> (4 * (pos & 1)) & 0x0F);
            let out = ((sample - 8) * i32::from(channel.volume)) as i8;
            // The sample is fetched before the phase is stored, which matters when a waveform
            // overlaps the phase bytes. Storing each phase as it changes keeps such waveforms
            // right.
            let r = 0x40 + 8 * c;
            ram[r + 1] = new_phase as u8;
            ram[r + 3] = (new_phase >> 8) as u8;
            ram[r + 5] = (new_phase >> 16) as u8;
            channel.phase = new_phase;
            let changed = (new_phase != phase) | (out != outputs[c]);
            sum += i16::from(out) - i16::from(outputs[c]);
            outputs[c] = out;
            ch = if ch > lowest { ch - 1 } else { 7 };
            quiet = if changed { 0 } else { (quiet + 1).min(8) };
            // The new output is heard from the cycle after the update.
            let mix = (sum, count);
            if mix != last {
                let new_level = Self::level(mix, gain);
                if gain != 0.0 {
                    apu.add_expansion_delta(at + 1, new_level - level);
                }
                (last, level) = (mix, new_level);
            }
            at += UPDATE_CYCLES;
            if quiet >= count {
                break;
            }
        }
        self.channel = ch;
        self.outputs = outputs;
        (self.last, self.quiet, self.next) = (last, quiet, at);
    }

    /// Advance the address after a data port access.
    fn data_port_done(&mut self) {
        if self.auto_increment && self.address < 0x7F {
            self.address += 1;
        }
    }

    /// CPU write to an audio register (the channels must be run up to the write first).
    pub fn write(&mut self, addr: u16, v: u8, apu: &mut Apu, gain: f32) {
        match addr {
            0x4800..=0x4FFF => {
                self.ram[usize::from(self.address)] = v;
                self.data_port_done();
            }
            0xE000..=0xE7FF => {
                let disabled = v & 0x40 != 0;
                if disabled && !self.disabled {
                    self.held = (self.next + 1 - self.cycle) as u8;
                } else if !disabled && self.disabled {
                    self.next = self.cycle + u64::from(self.held) - 1;
                }
                self.disabled = disabled;
            }
            0xF800..=0xFFFF => {
                self.address = v & 0x7F;
                self.auto_increment = v & 0x80 != 0;
            }
            _ => return,
        }
        self.quiet = 0;
        // A write to $7F can change the channel count, and so the mix.
        self.emit(apu, gain);
    }

    /// CPU read of the data port; `None` elsewhere (open bus).
    pub fn read(&mut self, addr: u16) -> Option<u8> {
        let v = self.peek(addr);
        if v.is_some() {
            self.data_port_done();
        }
        v
    }

    /// Side-effect-free [`Namco163Audio::read`].
    pub fn peek(&self, addr: u16) -> Option<u8> {
        (0x4800..=0x4FFF).contains(&addr).then(|| self.ram[usize::from(self.address)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ConsoleRegion;

    const GAIN: f32 = 0.004;

    /// Update the next channel, the way the chip does it, one at a time. Returns whether that
    /// changed anything.
    fn update(a: &mut Namco163Audio) -> bool {
        let lowest = 8 - a.channels();
        if a.channel < lowest {
            // Fewer channels enabled since the last update.
            a.channel = 7;
        }
        let ch = usize::from(a.channel);
        let regs: &mut [u8; 8] = (&mut a.ram[0x40 + 8 * ch..0x48 + 8 * ch]).try_into().expect("8 registers");
        let freq = u32::from(regs[0]) | u32::from(regs[2]) << 8 | u32::from(regs[4] & 3) << 16;
        let phase = u32::from(regs[1]) | u32::from(regs[3]) << 8 | u32::from(regs[5]) << 16;
        let length = (256 - u32::from(regs[4] & 0xFC)) << 16;
        let (wave, volume) = (u32::from(regs[6]), (regs[7] & 0x0F) as i8);
        // (phase + freq) mod length. The sum wraps at most once unless the game wrote a phase
        // beyond the wave, so the division is rarely needed.
        let mut new_phase = phase + freq;
        if new_phase >= length {
            new_phase = if new_phase < 2 * length { new_phase - length } else { new_phase % length };
        }
        let pos = ((new_phase >> 16) + wave) & 0xFF;
        let byte = a.ram[(pos >> 1) as usize];
        let sample = if pos & 1 != 0 { byte >> 4 } else { byte & 0x0F };
        let out = (sample as i8 - 8) * volume;
        // The sample is fetched before the phase is stored, which matters when a waveform
        // overlaps the phase bytes.
        let r = 0x40 + 8 * ch;
        a.ram[r + 1] = new_phase as u8;
        a.ram[r + 3] = (new_phase >> 8) as u8;
        a.ram[r + 5] = (new_phase >> 16) as u8;
        let changed = new_phase != phase || out != a.outputs[ch];
        a.outputs[ch] = out;
        a.channel = if a.channel > lowest { a.channel - 1 } else { 7 };
        changed
    }

    /// Stepping cycle by cycle without skipping, as a reference for the event loop.
    fn run_per_cycle(a: &mut Namco163Audio, target: u64, apu: &mut Apu) {
        while a.cycle < target {
            let c = a.cycle;
            if !a.disabled && a.next == c {
                a.quiet = if update(a) { 0 } else { (a.quiet + 1).min(8) };
                a.next += UPDATE_CYCLES;
                a.cycle = c + 1;
                a.emit(apu, GAIN);
            }
            a.cycle = c + 1;
        }
    }

    fn write_ram(a: &mut Namco163Audio, addr: u8, bytes: &[u8], apu: &mut Apu) {
        a.write(0xF800, 0x80 | addr, apu, GAIN);
        for &b in bytes {
            a.write(0x4800, b, apu, GAIN);
        }
    }

    #[test]
    fn data_port_auto_increments_and_stops_at_the_end() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Namco163Audio::new();
        write_ram(&mut a, 0x7D, &[1, 2, 3, 4], &mut apu);
        assert_eq!(&a.ram[0x7D..], &[1, 2, 4], "the last writes all land at $7F");
        a.write(0xF800, 0x7D, &mut apu, GAIN);
        assert_eq!([a.read(0x4800), a.read(0x4FFF)], [Some(1), Some(1)], "no auto-increment");
        a.write(0xF800, 0xFD, &mut apu, GAIN);
        assert_eq!([a.read(0x4800), a.read(0x4800), a.read(0x4800), a.read(0x4800)], [1, 2, 4, 4].map(Some));
        assert_eq!(a.peek(0x5000), None);
    }

    #[test]
    fn channel_steps_through_its_waveform() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Namco163Audio::new();
        // Waveform at sample 0: 8 samples 0, 1, ..., 7 (bytes $10, $32, $54, $76).
        write_ram(&mut a, 0x00, &[0x10, 0x32, 0x54, 0x76], &mut apu);
        // Channel 8: frequency $10000 (one sample per update), length 8, address 0, volume 2,
        // one channel enabled.
        write_ram(&mut a, 0x78, &[0x00, 0, 0x00, 0, 0xF8 | 1, 0, 0, 0x02], &mut apu);
        a.write(0xE000, 0x00, &mut apu, GAIN);
        let start = a.cycle;
        let mut seen = Vec::new();
        for k in 1..=10 {
            a.run_until(start + 15 * k, &mut apu, GAIN);
            seen.push(a.outputs[7]);
        }
        // Phase 1, 2, ... (mod 8): (sample - 8) * 2.
        assert_eq!(seen, [-14, -12, -10, -8, -6, -4, -2, -16, -14, -12]);
        assert_eq!(a.ram[0x7D], 2, "phase stored back");
    }

    #[test]
    fn channels_take_turns_and_disabling_holds_the_timer() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut a = Namco163Audio::new();
        // Four channels, each one sample per update.
        for ch in 4..8u8 {
            write_ram(&mut a, 0x40 + 8 * ch, &[0, 0, 0, 0, 0xF9, 0, 0, 0x30], &mut apu);
        }
        a.write(0xE000, 0x00, &mut apu, GAIN);
        let start = a.cycle;
        a.run_until(start + 15 * 6, &mut apu, GAIN);
        // Updates went to channels 8, 7, 6, 5, 8, 7.
        let phases: Vec<u8> = (4..8).map(|ch| a.ram[0x45 + 8 * ch]).collect();
        assert_eq!(phases, [1, 1, 2, 2]);
        // Stopped 5 cycles into the wait, the timer resumes with 10 to go.
        a.run_until(start + 15 * 6 + 5, &mut apu, GAIN);
        a.write(0xE000, 0x40, &mut apu, GAIN);
        a.run_until(start + 10_000, &mut apu, GAIN);
        a.write(0xE000, 0x00, &mut apu, GAIN);
        a.run_until(start + 10_000 + 9, &mut apu, GAIN);
        // Channel 6's phase (high byte at $40 + 8 * 5 + 5) is next.
        assert_eq!(a.ram[0x6D], 1, "channel 6 not updated yet");
        a.run_until(start + 10_000 + 10, &mut apu, GAIN);
        assert_eq!(a.ram[0x6D], 2);
    }

    #[test]
    fn event_loop_matches_per_cycle_stepping() {
        let mut seed = 0x1630_5EEDu32;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut heard = 0;
        for round in 0..30 {
            let (mut fast, mut slow) = (Namco163Audio::new(), Namco163Audio::new());
            let mut apu_fast = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut apu_slow = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut t = 0u64;
            for _ in 0..400 {
                t += u64::from(rand() % 3000);
                // The APUs run too, as the console runs them after the cartridge, so that they
                // turn the changes into samples.
                fast.run_until(t, &mut apu_fast, GAIN);
                apu_fast.run_until(t);
                run_per_cycle(&mut slow, t, &mut apu_slow);
                apu_slow.run_until(t);
                let (addr, mut v) = match rand() % 8 {
                    0 => (0xE000, (rand() as u8) & 0x40),
                    1 | 2 => (0xF800, rand() as u8),
                    _ => (0x4800, rand() as u8),
                };
                // Mostly static channels (frequency 0), which the event loop skips over.
                if addr == 0x4800 && fast.address < 0x78 && rand() % 2 == 0 {
                    v = 0;
                }
                fast.write(addr, v, &mut apu_fast, GAIN);
                slow.write(addr, v, &mut apu_slow, GAIN);
                assert_eq!(fast, slow, "round {round}");
            }
            apu_fast.end_audio_frame();
            apu_slow.end_audio_frame();
            let samples = apu_fast.take_samples();
            assert_eq!(samples, apu_slow.take_samples(), "round {round}: audio differs");
            heard += usize::from(samples.iter().any(|&s| s.abs() > 1e-3));
        }
        // Silent rounds would compare nothing; most rounds enable some channels.
        assert!(heard >= 15, "only {heard} of 30 rounds made a sound");
    }

    #[test]
    fn mixing_levels() {
        // 16.5 dB is a factor of 6.68 in amplitude.
        let ratio = Mixing::from_submapper(4).gain() * SQUARE_PEAK / APU_PULSE_PEAK;
        assert!((ratio - 6.683).abs() < 0.01, "{ratio}");
        assert_eq!(Mixing::from_submapper(0), Mixing::from_submapper(4));
        assert_eq!(Mixing::from_submapper(2).gain(), 0.0);
        assert!(Mixing::from_submapper(5).gain() > Mixing::from_submapper(3).gain());
    }
}
