//! 2A03 APU: two pulse channels, triangle, noise, DMC, and the frame counter.
//!
//! Like the PPU, the APU is advanced lazily: [`Apu::run_until`] steps it one CPU cycle at a
//! time up to the requested cycle. Everything the CPU can observe asynchronously (frame IRQ,
//! DMC IRQ, DMC DMA) has a predictable time, reported through [`Apu::next_event_cycle`] so the
//! system scheduler can wake up exactly then.
//!
//! Audio is produced with band-limited step synthesis ([`blip::Blip`]). Cartridges with sound
//! channels of their own ([`ExpansionAudio`]) add their output changes to it.
//!
//! Stretches in which no output, IRQ or DMA request can change are skipped in bulk. Games
//! often silence the triangle by setting its period to 0 or 1 while it keeps running: it then
//! steps every cycle or two, a 28-56 kHz tone that the console's filters reduce to its average
//! level. The mixer outputs that average directly, which is also what band-limited synthesis
//! at the output rate would leave of the tone, so such stretches can still be skipped.
//!
//! Reference: <https://www.nesdev.org/wiki/APU>

pub mod blip;
pub mod mmc5;
pub mod namco163;
pub mod sunsoft5b;
pub mod vrc6;
pub mod vrc7;

use serde::{Deserialize, Serialize};

use crate::clock::{ConsoleRegion, TimingParams};
use blip::Blip;

/// Sound channels on a cartridge ([`mmc5::Mmc5Audio`], and those of the Namco 163, the
/// Sunsoft 5B, the VRC6 and the VRC7 through [`crate::mapper::Namco163`],
/// [`crate::mapper::Fme7`], [`crate::mapper::Vrc6`] and [`crate::mapper::Vrc7`]).
///
/// Their state belongs to the mapper and its save state snapshot. The console runs them along
/// with the APU, before the APU closes an audio frame, and they report their output changes to
/// it ([`Apu::add_expansion_delta`]). CPU accesses to their registers are made in the cycle
/// that the console has run them up to.
pub trait ExpansionAudio {
    /// Does a CPU read (`write` false) or write of `addr` reach the channels? Writes also go
    /// to the board, which may share the register.
    fn decodes(&self, addr: u16, write: bool) -> bool;
    /// Process the CPU cycles before `target`.
    fn run_until(&mut self, target: u64, apu: &mut Apu);
    /// CPU read of a register that [`ExpansionAudio::decodes`]; `None` for open bus.
    fn read(&mut self, addr: u16) -> Option<u8>;
    /// Side-effect-free [`ExpansionAudio::read`].
    fn peek(&self, addr: u16) -> Option<u8>;
    /// [`ExpansionAudio::peek`] as of CPU cycle `target`, for a debugger, which reads as of now
    /// while the channels lag behind: a copy of them runs up to it, reporting its output to
    /// `apu`, a copy that makes no sound ([`Apu::silent_copy`]). Running the channels
    /// themselves would change the order in which their output and the APU's are summed, and
    /// so the last bits of the samples. By default the registers read the same whenever the
    /// channels run, and this is `peek`.
    fn peek_at(&self, addr: u16, _target: u64, _apu: &mut Apu) -> Option<u8> {
        self.peek(addr)
    }
    /// CPU write to a register that [`ExpansionAudio::decodes`].
    fn write(&mut self, addr: u16, value: u8, apu: &mut Apu);
}

const LENGTH_TABLE: [u8; 32] = [
    10, 254, 20, 2, 40, 4, 80, 6, 160, 8, 60, 10, 14, 12, 26, 14, 12, 16, 24, 18, 48, 20, 96, 22, 192, 24, 72, 26, 16,
    28, 32, 30,
];

const DUTY_TABLE: [[u8; 8]; 4] =
    [[0, 1, 0, 0, 0, 0, 0, 0], [0, 1, 1, 0, 0, 0, 0, 0], [0, 1, 1, 1, 1, 0, 0, 0], [1, 0, 0, 1, 1, 1, 1, 1]];

const TRIANGLE_SEQ: [u8; 32] =
    [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

const NOISE_NTSC: [u16; 16] = [4, 8, 16, 32, 64, 96, 128, 160, 202, 254, 380, 508, 762, 1016, 2034, 4068];
const NOISE_PAL: [u16; 16] = [4, 8, 14, 30, 60, 88, 118, 148, 188, 236, 354, 472, 708, 944, 1890, 3778];

const DMC_NTSC: [u16; 16] = [428, 380, 340, 320, 286, 254, 226, 214, 190, 160, 142, 128, 106, 84, 72, 54];
const DMC_PAL: [u16; 16] = [398, 354, 316, 298, 276, 236, 210, 198, 176, 148, 132, 118, 98, 78, 66, 50];

/// Frame counter step times in CPU cycles, for the 4-step and 5-step sequences.
const FRAME_STEPS_NTSC: [[u32; 6]; 2] =
    [[7457, 14913, 22371, 29828, 29829, 29830], [7457, 14913, 22371, 29829, 37281, 37282]];
const FRAME_STEPS_PAL: [[u32; 6]; 2] =
    [[8313, 16627, 24939, 33252, 33253, 33254], [8313, 16627, 24939, 33253, 41565, 41566]];

/// Which units a frame-counter step clocks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameClock {
    None,
    Quarter,
    Half,
}

const FRAME_CLOCKS: [[FrameClock; 6]; 2] = [
    [FrameClock::Quarter, FrameClock::Half, FrameClock::Quarter, FrameClock::None, FrameClock::Half, FrameClock::None],
    [FrameClock::Quarter, FrameClock::Half, FrameClock::Quarter, FrameClock::None, FrameClock::Half, FrameClock::None],
];

// ---------------------------------------------------------------------- shared units

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Envelope {
    start: bool,
    looping: bool,
    constant: bool,
    volume: u8,
    divider: u8,
    decay: u8,
}

impl Envelope {
    fn write(&mut self, v: u8) {
        self.looping = v & 0x20 != 0;
        self.constant = v & 0x10 != 0;
        self.volume = v & 0x0F;
    }

    fn clock(&mut self) {
        if self.start {
            self.start = false;
            self.decay = 15;
            self.divider = self.volume;
        } else if self.divider == 0 {
            self.divider = self.volume;
            if self.decay > 0 {
                self.decay -= 1;
            } else if self.looping {
                self.decay = 15;
            }
        } else {
            self.divider -= 1;
        }
    }

    fn output(&self) -> u8 {
        if self.constant { self.volume } else { self.decay }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct LengthCounter {
    enabled: bool,
    halt: bool,
    value: u8,
}

impl LengthCounter {
    fn load(&mut self, index: u8) {
        if self.enabled {
            self.value = LENGTH_TABLE[usize::from(index >> 3)];
        }
    }

    fn clock(&mut self) {
        if !self.halt && self.value > 0 {
            self.value -= 1;
        }
    }

    fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.value = 0;
        }
    }
}

// ---------------------------------------------------------------------- channels

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Pulse {
    /// Pulse 1 uses ones' complement negation in the sweep unit.
    ones_complement: bool,
    duty: u8,
    step: u8,
    period: u16,
    timer: u16,
    env: Envelope,
    len: LengthCounter,
    sweep_enabled: bool,
    sweep_period: u8,
    sweep_negate: bool,
    sweep_shift: u8,
    sweep_reload: bool,
    sweep_divider: u8,
}

impl Pulse {
    fn target_period(&self) -> u16 {
        let change = self.period >> self.sweep_shift;
        if self.sweep_negate {
            self.period.wrapping_sub(change).wrapping_sub(u16::from(self.ones_complement))
        } else {
            self.period + change
        }
    }

    fn muted(&self) -> bool {
        self.period < 8 || (!self.sweep_negate && self.target_period() > 0x7FF)
    }

    fn write(&mut self, reg: u16, v: u8) {
        match reg & 3 {
            0 => {
                self.duty = v >> 6;
                self.len.halt = v & 0x20 != 0;
                self.env.write(v);
            }
            1 => {
                self.sweep_enabled = v & 0x80 != 0;
                self.sweep_period = (v >> 4) & 7;
                self.sweep_negate = v & 0x08 != 0;
                self.sweep_shift = v & 7;
                self.sweep_reload = true;
            }
            2 => self.period = (self.period & 0x0700) | u16::from(v),
            _ => {
                self.period = (self.period & 0x00FF) | (u16::from(v & 7) << 8);
                self.len.load(v);
                self.step = 0;
                self.env.start = true;
            }
        }
    }

    /// Clocked every CPU cycle; the sequencer advances every 2*(period+1) cycles.
    #[inline]
    fn clock_timer(&mut self) {
        if self.timer == 0 {
            self.timer = self.reload();
        } else {
            self.timer -= 1;
        }
    }

    /// The timer reached 0: step the sequencer; returns the timer's new value.
    #[inline]
    fn reload(&mut self) -> u16 {
        self.step = (self.step + 7) & 7;
        self.reload_value()
    }

    #[inline]
    fn reload_value(&self) -> u16 {
        self.period * 2 + 1
    }

    /// The effect of `n` reloads.
    fn skip_reloads(&mut self, n: u64) {
        self.step = ((u64::from(self.step) + 8 - n % 8) % 8) as u8;
    }

    fn clock_sweep(&mut self) {
        if self.sweep_divider == 0 && self.sweep_enabled && self.sweep_shift > 0 && !self.muted() {
            self.period = self.target_period();
        }
        if self.sweep_divider == 0 || self.sweep_reload {
            self.sweep_divider = self.sweep_period;
            self.sweep_reload = false;
        } else {
            self.sweep_divider -= 1;
        }
    }

    /// Can the output change when the sequencer steps?
    fn audible(&self) -> bool {
        self.len.value > 0 && !self.muted() && self.env.output() > 0
    }

    #[inline]
    fn output(&self) -> u8 {
        if self.len.value == 0 || self.muted() || DUTY_TABLE[usize::from(self.duty)][usize::from(self.step)] == 0 {
            0
        } else {
            self.env.output()
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct Triangle {
    period: u16,
    timer: u16,
    step: u8,
    len: LengthCounter,
    linear_reload_value: u8,
    linear: u8,
    linear_reload: bool,
}

impl Triangle {
    fn write(&mut self, reg: u16, v: u8) {
        match reg & 3 {
            0 => {
                self.len.halt = v & 0x80 != 0;
                self.linear_reload_value = v & 0x7F;
            }
            1 => {}
            2 => self.period = (self.period & 0x0700) | u16::from(v),
            _ => {
                self.period = (self.period & 0x00FF) | (u16::from(v & 7) << 8);
                self.len.load(v);
                self.linear_reload = true;
            }
        }
    }

    /// The sequencer advances (both counters nonzero).
    #[inline]
    fn active(&self) -> bool {
        self.len.value > 0 && self.linear > 0
    }

    /// Running at an ultrasonic rate (period 0 or 1): the mixer uses the average level. A new
    /// period only takes effect when the timer reloads, so while the timer counts down an
    /// older, longer period the triangle still holds its step; the average takes over in the
    /// last cycle or two of that countdown.
    #[inline]
    fn ultrasonic(&self) -> bool {
        self.ultrasonic_at(u64::from(self.timer))
    }

    /// [`Triangle::ultrasonic`] with the timer at `timer`.
    #[inline]
    fn ultrasonic_at(&self, timer: u64) -> bool {
        self.period < 2 && timer < 2 && self.active()
    }

    #[inline]
    fn clock_timer(&mut self) {
        if self.timer == 0 {
            self.timer = self.reload();
        } else {
            self.timer -= 1;
        }
    }

    /// The timer reached 0: step the sequencer if it runs; returns the timer's new value.
    #[inline]
    fn reload(&mut self) -> u16 {
        if self.active() {
            self.step = (self.step + 1) & 31;
        }
        self.reload_value()
    }

    #[inline]
    fn reload_value(&self) -> u16 {
        self.period
    }

    /// The effect of `n` reloads.
    fn skip_reloads(&mut self, n: u64) {
        if self.active() {
            self.step = ((u64::from(self.step) + n) % 32) as u8;
        }
    }

    fn clock_linear(&mut self) {
        if self.linear_reload {
            self.linear = self.linear_reload_value;
        } else if self.linear > 0 {
            self.linear -= 1;
        }
        // The control flag doubles as the length-counter halt flag.
        if !self.len.halt {
            self.linear_reload = false;
        }
    }

    #[inline]
    fn output(&self) -> u8 {
        TRIANGLE_SEQ[usize::from(self.step)]
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Noise {
    mode: bool,
    period: u16,
    timer: u16,
    shift: u16,
    env: Envelope,
    len: LengthCounter,
}

impl Default for Noise {
    fn default() -> Self {
        Self {
            mode: false,
            period: NOISE_NTSC[0],
            timer: 0,
            shift: 1,
            env: Envelope::default(),
            len: LengthCounter::default(),
        }
    }
}

impl Noise {
    fn write(&mut self, reg: u16, v: u8, table: &[u16; 16]) {
        match reg & 3 {
            0 => {
                self.len.halt = v & 0x20 != 0;
                self.env.write(v);
            }
            1 => {}
            2 => {
                self.mode = v & 0x80 != 0;
                self.period = table[usize::from(v & 0x0F)];
            }
            _ => {
                self.len.load(v);
                self.env.start = true;
            }
        }
    }

    #[inline]
    fn clock_timer(&mut self) {
        if self.timer == 0 {
            self.timer = self.reload();
        } else {
            self.timer -= 1;
        }
    }

    /// The timer reached 0: step the shift register; returns the timer's new value.
    #[inline]
    fn reload(&mut self) -> u16 {
        let tap = if self.mode { 6 } else { 1 };
        let feedback = (self.shift ^ (self.shift >> tap)) & 1;
        self.shift = (self.shift >> 1) | (feedback << 14);
        self.reload_value()
    }

    #[inline]
    fn reload_value(&self) -> u16 {
        self.period - 1
    }

    /// Audible: the output follows the shift register.
    fn audible(&self) -> bool {
        self.len.value > 0 && self.env.output() > 0
    }

    #[inline]
    fn output(&self) -> u8 {
        if self.shift & 1 != 0 || self.len.value == 0 { 0 } else { self.env.output() }
    }

    /// Step the shift register `n` times, as `n` timer reloads would. A silent channel's
    /// timer keeps running (every 4 cycles at the shortest period), so this is how most of its
    /// steps are taken, several at once.
    fn skip_reloads(&mut self, mut n: u64) {
        let tap: u32 = if self.mode { 6 } else { 1 };
        // During the first 15 - tap steps, bits 0 and `tap` still hold original bits (the
        // bits shifted in have not reached them), so feedback i is bit i of s ^ (s >> tap) and
        // ends up at bit 15 - k + i after k steps.
        let chunk = 15 - tap;
        let mut s = u32::from(self.shift);
        while n > 0 {
            let k = n.min(u64::from(chunk)) as u32;
            let feedback = (s ^ (s >> tap)) & ((1 << k) - 1);
            s = (s >> k) | feedback << (15 - k);
            n -= u64::from(k);
        }
        self.shift = s as u16;
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Dmc {
    irq_enabled: bool,
    looping: bool,
    period: u16,
    timer: u16,
    level: u8,
    sample_addr: u16,
    sample_len: u16,
    current_addr: u16,
    bytes_remaining: u16,
    buffer: u8,
    buffer_empty: bool,
    shift: u8,
    bits_remaining: u8,
    silence: bool,
    irq: bool,
}

impl Default for Dmc {
    fn default() -> Self {
        Self {
            irq_enabled: false,
            looping: false,
            period: DMC_NTSC[0],
            timer: DMC_NTSC[0] - 1,
            level: 0,
            sample_addr: 0xC000,
            sample_len: 1,
            current_addr: 0xC000,
            bytes_remaining: 0,
            buffer: 0,
            buffer_empty: true,
            shift: 0,
            bits_remaining: 8,
            silence: true,
            irq: false,
        }
    }
}

impl Dmc {
    fn write(&mut self, reg: u16, v: u8, table: &[u16; 16]) {
        match reg & 3 {
            0 => {
                self.irq_enabled = v & 0x80 != 0;
                if !self.irq_enabled {
                    self.irq = false;
                }
                self.looping = v & 0x40 != 0;
                self.period = table[usize::from(v & 0x0F)];
            }
            1 => self.level = v & 0x7F,
            2 => self.sample_addr = 0xC000 | (u16::from(v) << 6),
            _ => self.sample_len = (u16::from(v) << 4) | 1,
        }
    }

    fn restart(&mut self) {
        self.current_addr = self.sample_addr;
        self.bytes_remaining = self.sample_len;
    }

    #[inline]
    fn clock_timer(&mut self) {
        if self.timer == 0 {
            self.timer = self.reload();
        } else {
            self.timer -= 1;
        }
    }

    /// The timer reached 0: clock the output unit; returns the timer's new value.
    #[inline]
    fn reload(&mut self) -> u16 {
        self.clock_output();
        self.reload_value()
    }

    #[inline]
    fn reload_value(&self) -> u16 {
        self.period - 1
    }

    /// The effect of `n` reloads while idle (not [`Dmc::active`]): silent output clocks that
    /// keep reloading from an empty buffer.
    fn skip_reloads(&mut self, n: u64) {
        debug_assert!(!self.active());
        if n > 0 {
            self.shift = if n >= 8 { 0 } else { self.shift >> n };
            let b = i64::from(self.bits_remaining) - 1 - n as i64;
            self.bits_remaining = (b.rem_euclid(8) + 1) as u8;
        }
    }

    fn clock_output(&mut self) {
        if !self.silence {
            if self.shift & 1 != 0 {
                if self.level <= 125 {
                    self.level += 2;
                }
            } else if self.level >= 2 {
                self.level -= 2;
            }
        }
        self.shift >>= 1;
        self.bits_remaining -= 1;
        if self.bits_remaining == 0 {
            self.bits_remaining = 8;
            if self.buffer_empty {
                self.silence = true;
            } else {
                self.silence = false;
                self.shift = self.buffer;
                self.buffer_empty = true;
            }
        }
    }

    /// Does an output clock have any effect besides advancing the bit counter?
    fn active(&self) -> bool {
        !self.silence || !self.buffer_empty || self.bytes_remaining > 0
    }

    /// The memory reader wants a byte (a DMA is due).
    #[inline]
    fn dma_pending(&self) -> bool {
        self.buffer_empty && self.bytes_remaining > 0
    }

    /// CPU cycles from now until the sample buffer empties (only if it is full).
    fn cycles_until_buffer_empties(&self) -> Option<u64> {
        if self.buffer_empty || self.bytes_remaining == 0 {
            return None;
        }
        Some(u64::from(self.timer) + 1 + u64::from(self.bits_remaining - 1) * u64::from(self.period))
    }

    fn dma_complete(&mut self, byte: u8) {
        self.buffer = byte;
        self.buffer_empty = false;
        self.current_addr = self.current_addr.wrapping_add(1) | 0x8000;
        self.bytes_remaining -= 1;
        if self.bytes_remaining == 0 {
            if self.looping {
                self.restart();
            } else if self.irq_enabled {
                self.irq = true;
            }
        }
    }
}

/// Reloads of a timer that reloads in cycle `*next` and then every `period` cycles, in the
/// cycles before `to`; moves `*next` to the first reload at or after `to`.
fn reloads_before(next: &mut u64, period: u64, to: u64) -> u64 {
    if *next >= to {
        return 0;
    }
    let rest = to - 1 - *next;
    let n = if rest < period {
        1 // The usual case.
    } else {
        // Lagging channels catch up at every frame counter step, a few thousand cycles
        // apart, so `rest` fits 32 bits, whose division is several times faster than a 64-bit
        // one on many CPUs.
        1 + match u32::try_from(rest) {
            Ok(r) => u64::from(r / period as u32),
            Err(_) => rest / period,
        }
    };
    *next += n * period;
    n
}

// ---------------------------------------------------------------------- APU

/// Mixer lookup tables (nonlinear DAC approximation from the nesdev wiki).
#[derive(Debug, Clone)]
struct MixTables {
    pulse: [f32; 31],
    /// Indexed by `3 * triangle + 2 * noise + dmc`.
    tnd: [f32; 203],
    /// Indexed by `2 * noise + dmc`: `tnd` averaged over the triangle sequence, for an
    /// ultrasonic triangle.
    tnd_ultrasonic: [f32; 158],
}

impl MixTables {
    fn new() -> Self {
        let mut pulse = [0f32; 31];
        for (n, v) in pulse.iter_mut().enumerate().skip(1) {
            *v = 95.52 / (8128.0 / n as f32 + 100.0);
        }
        let mut tnd = [0f32; 203];
        for (n, v) in tnd.iter_mut().enumerate().skip(1) {
            *v = 163.67 / (24329.0 / n as f32 + 100.0);
        }
        let mut tnd_ultrasonic = [0f32; 158];
        for (n, v) in tnd_ultrasonic.iter_mut().enumerate() {
            *v = TRIANGLE_SEQ.iter().map(|&t| tnd[3 * usize::from(t) + n]).sum::<f32>() / 32.0;
        }
        Self { pulse, tnd, tnd_ultrasonic }
    }
}

impl Default for MixTables {
    fn default() -> Self {
        Self::new()
    }
}

/// APU state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Apu {
    region: ConsoleRegion,
    pulse: [Pulse; 2],
    triangle: Triangle,
    noise: Noise,
    dmc: Dmc,
    /// CPU cycles processed.
    pub cycle: u64,
    // Frame counter.
    five_step: bool,
    irq_inhibit: bool,
    frame_irq: bool,
    frame_step: usize,
    frame_cycle: u32,
    /// Pending $4017 write: (value, cycles until it takes effect).
    pending_4017: Option<(u8, u8)>,
    // Audio.
    sample_rate: u32,
    audio_frame_start: u64,
    last_out: f32,
    #[serde(skip)]
    mix: MixTables,
    #[serde(skip)]
    blip: Option<Blip>,
    #[serde(skip)]
    samples: Vec<f32>,
}

/// Maximum number of buffered samples kept when nobody drains them (2 seconds at 48 kHz).
const MAX_BUFFERED_SAMPLES: usize = 96_000;

/// CPU cycles after which the synthesized audio is flushed even if nobody asks for it.
const AUDIO_FRAME_CLOCKS: u64 = 150_000;

/// Channels with a timer, in the order used by [`Apu::run_until`]: pulse 1, pulse 2, then
/// the indices below.
const CHANNELS: usize = 5;
const TRIANGLE: usize = 2;
const NOISE: usize = 3;

impl Apu {
    pub fn new(region: ConsoleRegion, sample_rate: u32) -> Self {
        let mut apu = Self {
            region,
            pulse: [Pulse { ones_complement: true, ..Pulse::default() }, Pulse::default()],
            triangle: Triangle::default(),
            noise: Noise { period: Self::noise_table_for(region)[0], ..Noise::default() },
            dmc: Dmc::default(),
            cycle: 0,
            five_step: false,
            irq_inhibit: false,
            frame_irq: false,
            frame_step: 0,
            frame_cycle: 0,
            pending_4017: None,
            sample_rate,
            audio_frame_start: 0,
            last_out: 0.0,
            mix: MixTables::new(),
            blip: None,
            samples: Vec::new(),
        };
        apu.dmc.period = Self::dmc_table_for(region)[0];
        apu.dmc.timer = apu.dmc.period - 1;
        apu.rebuild_audio();
        apu
    }

    fn noise_table_for(region: ConsoleRegion) -> &'static [u16; 16] {
        if region == ConsoleRegion::Ntsc { &NOISE_NTSC } else { &NOISE_PAL }
    }

    fn dmc_table_for(region: ConsoleRegion) -> &'static [u16; 16] {
        if region == ConsoleRegion::Ntsc { &DMC_NTSC } else { &DMC_PAL }
    }

    fn frame_steps(&self) -> &'static [[u32; 6]; 2] {
        if self.region == ConsoleRegion::Ntsc { &FRAME_STEPS_NTSC } else { &FRAME_STEPS_PAL }
    }

    /// Recreate the audio pipeline (after construction or loading a save state).
    pub fn rebuild_audio(&mut self) {
        let params: TimingParams = self.region.params();
        self.mix = MixTables::new();
        self.blip = Some(Blip::new(params.cpu_hz(), self.sample_rate, 200_000));
        self.audio_frame_start = self.cycle;
        // The synthesis only sees changes of the mixer output, so it must start from the
        // current level. Starting from 0 would turn the steady level of the channels (a stopped
        // triangle holds its step, 15 at power-on) into a step that the high-pass filters make
        // an audible pop.
        self.last_out = self.mix_level();
    }

    /// Output sample rate in Hz.
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// The console region, whose CPU clock sets the pace of the APU.
    pub fn region(&self) -> ConsoleRegion {
        self.region
    }

    /// Warm reset.
    ///
    /// $4015 is cleared (the triangle keeps its length counter), the other length counters
    /// lose their halt flag, the DMC stops, and the frame counter restarts in its current mode
    /// with the IRQ enabled and the IRQ flag clear.
    pub fn reset(&mut self) {
        let [p0, p1] = &mut self.pulse;
        for len in [&mut p0.len, &mut p1.len, &mut self.noise.len] {
            len.enabled = false;
            len.halt = false;
            len.value = 0;
        }
        self.triangle.len.enabled = false;
        let dmc_table = Self::dmc_table_for(self.region);
        self.dmc = Dmc {
            sample_addr: self.dmc.sample_addr,
            sample_len: self.dmc.sample_len,
            period: dmc_table[0],
            timer: dmc_table[0] - 1,
            ..Dmc::default()
        };
        self.irq_inhibit = false;
        self.frame_irq = false;
        self.pending_4017 = None;
        self.frame_step = 0;
        self.frame_cycle = 0;
    }

    // ------------------------------------------------------------------ time

    /// Step the APU until `target` CPU cycles have been processed.
    ///
    /// Only the cycles in which something observable can happen are processed (see
    /// [`Apu::due`]); the result is identical to stepping every cycle. While this runs, the
    /// channel timers are held as the cycles of their next reloads: a cycle in which one
    /// channel reloads leaves the others alone, and channels that cannot be heard fall behind
    /// and catch up in bulk. Before returning, everything is brought up to `target` and the
    /// countdowns are stored back, so the state seen from outside (and saved) is the same as
    /// with per-cycle stepping.
    pub fn run_until(&mut self, target: u64) {
        if self.cycle >= target {
            return;
        }
        let mut next = self.timers().map(|t| self.cycle + u64::from(t));
        let mut due: [u64; CHANNELS] = std::array::from_fn(|ch| self.due(ch, &next, self.cycle));
        let mut frame_at = self.frame_counter_due();
        // The first cycle is always processed: a register write since the last run may have
        // changed the output, which is only looked at after a processed cycle.
        let mut cycle = self.cycle;
        while cycle < target {
            self.skip_frame_counter(cycle - self.cycle);
            self.cycle = cycle;
            let frame_event = cycle == frame_at;
            if frame_event {
                // Frame counter clocks change what can be heard (and whether the triangle
                // steps), so lagging channels catch up first and are sorted again below.
                for (ch, next) in next.iter_mut().enumerate() {
                    self.catch_up(ch, next, cycle);
                }
                self.clock_frame_counter();
            } else {
                self.skip_frame_counter(1);
            }
            for (ch, next) in next.iter_mut().enumerate() {
                if *next == cycle {
                    *next = cycle + 1 + u64::from(self.reload(ch));
                }
            }
            self.cycle = cycle + 1;
            let ultrasonic = self.triangle.ultrasonic_at(next[TRIANGLE].saturating_sub(self.cycle));
            self.output(self.mix_level_with(ultrasonic));
            if frame_event {
                frame_at = self.frame_counter_due();
            }
            for (ch, d) in due.iter_mut().enumerate() {
                if frame_event || *d == cycle {
                    *d = self.due(ch, &next, self.cycle);
                }
            }
            let audio_at = self.audio_frame_start + AUDIO_FRAME_CLOCKS - 1;
            let others = (due.iter().enumerate())
                .filter(|&(ch, _)| ch != NOISE)
                .fold(frame_at.min(audio_at).min(target), |m, (_, &d)| m.min(d));
            // Noise at a short period is often the only channel due for many reloads in a row.
            if due[NOISE] < others {
                self.run_noise_alone(&mut next, others);
                due[NOISE] = next[NOISE];
            }
            cycle = others.min(due[NOISE]);
        }
        self.skip_frame_counter(target - self.cycle);
        self.cycle = target;
        for (ch, next) in next.iter_mut().enumerate() {
            self.catch_up(ch, next, target);
        }
        self.set_timers(next.map(|n| (n - target) as u16));
    }

    /// Process the reloads of the noise channel, which is due in cycle `next[NOISE]`, in the
    /// cycles before `until`, when nothing else is due before then (see [`Apu::run_until`]).
    ///
    /// Drums and hi-hats run the noise at short periods, a reload every 4 to 100 or so cycles,
    /// and those reloads are most of the processed cycles while they play. With the other
    /// outputs fixed until `until`, the mixer has one level for each value of the noise output
    /// bit, so a reload takes just the shift register step and, if the bit changed, the
    /// band-limited step, instead of a whole pass of the event loop. The result is the same:
    /// the other channels' reloads that the event loop would make in these cycles are those
    /// of channels that cannot be heard, which catch up later anyway.
    fn run_noise_alone(&mut self, next: &mut [u64; CHANNELS], until: u64) {
        let first = next[NOISE];
        // The triangle only turns ultrasonic in a cycle in which it is due (see `Apu::due`),
        // so it stays as it is from the first reload until `until`.
        let ultrasonic = self.triangle.ultrasonic_at(next[TRIANGLE].saturating_sub(first + 1));
        // Noise that is due is audible, so its output is the envelope while bit 0 is clear.
        let levels = [self.mix_level_noise(ultrasonic, self.noise.env.output()), self.mix_level_noise(ultrasonic, 0)];
        let period = u64::from(self.noise.reload_value()) + 1;
        let start = self.audio_frame_start;
        // The level for the current bit 0: the event loop set it in the last processed cycle,
        // and nothing that can be heard has changed since.
        let mut last = self.last_out;
        let mut blip = self.blip.as_mut();
        let reloads = (until - 1 - first) / period + 1;
        let mut done = 0;
        while done < reloads {
            // After its j-th reload, for j up to 14, the output bit is bit j of the register
            // as it is now (the feedback enters at bit 14), whatever the tap. So the reloads
            // that change the output are found in one go, which spares an unpredictable branch
            // on every reload. Bit i of `changes` stands for reload i + 1.
            let k = (reloads - done).min(14) as u32;
            let s = u32::from(self.noise.shift);
            let mut changes = (s ^ (s >> 1)) & ((1 << k) - 1);
            let at = first + done * period;
            while changes != 0 {
                let i = changes.trailing_zeros();
                changes &= changes - 1;
                let level = levels[((s >> (i + 1)) & 1) as usize];
                if level != last {
                    if let Some(b) = blip.as_mut() {
                        b.add_delta(at + u64::from(i) * period + 1 - start, level - last);
                    }
                    last = level;
                }
            }
            self.noise.skip_reloads(u64::from(k));
            done += u64::from(k);
        }
        self.last_out = last;
        next[NOISE] = first + reloads * period;
    }

    /// Reference implementation: step every cycle (used to test the fast path).
    pub fn run_until_per_cycle(&mut self, target: u64) {
        while self.cycle < target {
            self.step();
        }
    }

    /// One CPU cycle.
    fn step(&mut self) {
        self.clock_frame_counter();
        self.pulse[0].clock_timer();
        self.pulse[1].clock_timer();
        self.triangle.clock_timer();
        self.noise.clock_timer();
        self.dmc.clock_timer();
        self.cycle += 1;
        self.output(self.mix_level());
    }

    /// The channel timers (countdowns), indexed like [`CHANNELS`].
    fn timers(&self) -> [u16; CHANNELS] {
        [self.pulse[0].timer, self.pulse[1].timer, self.triangle.timer, self.noise.timer, self.dmc.timer]
    }

    fn set_timers(&mut self, t: [u16; CHANNELS]) {
        [self.pulse[0].timer, self.pulse[1].timer, self.triangle.timer, self.noise.timer, self.dmc.timer] = t;
    }

    /// Reload channel `ch`'s timer (see the channels' `reload`).
    #[inline]
    fn reload(&mut self, ch: usize) -> u16 {
        match ch {
            0 | 1 => self.pulse[ch].reload(),
            TRIANGLE => self.triangle.reload(),
            NOISE => self.noise.reload(),
            _ => self.dmc.reload(),
        }
    }

    /// Apply the reloads of channel `ch` in the cycles before `to` that it lags behind, its
    /// next one being in cycle `*next`. Only for channels that cannot be heard (see
    /// [`Apu::due`]): the bulk effects assume that.
    fn catch_up(&mut self, ch: usize, next: &mut u64, to: u64) {
        let reload = match ch {
            0 | 1 => self.pulse[ch].reload_value(),
            TRIANGLE => self.triangle.reload_value(),
            NOISE => self.noise.reload_value(),
            _ => self.dmc.reload_value(),
        };
        let n = reloads_before(next, u64::from(reload) + 1, to);
        if n > 0 {
            match ch {
                0 | 1 => self.pulse[ch].skip_reloads(n),
                TRIANGLE => self.triangle.skip_reloads(n),
                NOISE => self.noise.skip_reloads(n),
                _ => self.dmc.skip_reloads(n),
            }
        }
    }

    /// The next cycle in which channel `ch` must be processed by itself, or `u64::MAX` if
    /// its reloads cannot change the output (nor anything else observable) until the frame
    /// counter or a register write changes it. `next` holds the cycles of the channels' next
    /// reloads, the state being that after cycle `now - 1`.
    fn due(&self, ch: usize, next: &[u64; CHANNELS], now: u64) -> u64 {
        let audible = match ch {
            0 | 1 => self.pulse[ch].audible(),
            TRIANGLE => {
                // An ultrasonic triangle keeps stepping, but its mixer level does not change.
                // After a write of period 0 or 1, the level changes when the old countdown
                // drops below 2.
                let t = &self.triangle;
                let timer = next[TRIANGLE].saturating_sub(now);
                if t.active() && !t.ultrasonic_at(timer) {
                    return if t.period < 2 { next[TRIANGLE] - 2 } else { next[TRIANGLE] };
                }
                false
            }
            NOISE => self.noise.audible(),
            _ => self.dmc.active(),
        };
        if audible { next[ch] } else { u64::MAX }
    }

    /// The cycle in which the frame counter next does more than count.
    fn frame_counter_due(&self) -> u64 {
        // Each value is "cycles until the event's cycle".
        let mut q = u64::MAX;
        if let Some((_, delay)) = self.pending_4017 {
            q = q.min(u64::from(delay) - 1);
        }
        let mode = usize::from(self.five_step);
        let step_at = self.frame_steps()[mode][self.frame_step];
        q = q.min(u64::from(step_at.saturating_sub(self.frame_cycle)).saturating_sub(1));
        self.cycle + q
    }

    /// `n` cycles of the frame counter in which it only counts (see
    /// [`Apu::frame_counter_due`]).
    fn skip_frame_counter(&mut self, n: u64) {
        if let Some((v, delay)) = self.pending_4017 {
            self.pending_4017 = Some((v, delay - n as u8));
        }
        self.frame_cycle += n as u32;
    }

    /// The frame counter's part of a CPU cycle.
    fn clock_frame_counter(&mut self) {
        // The sequencer restarts on the cycle a delayed $4017 write takes effect; that cycle
        // counts as cycle 0 of the new sequence.
        let mut restarted = false;
        if let Some((v, delay)) = self.pending_4017 {
            if delay <= 1 {
                self.pending_4017 = None;
                self.five_step = v & 0x80 != 0;
                self.frame_step = 0;
                self.frame_cycle = 0;
                restarted = true;
                if self.five_step {
                    self.clock_quarter();
                    self.clock_half();
                }
            } else {
                self.pending_4017 = Some((v, delay - 1));
            }
        }

        if !restarted {
            self.frame_cycle += 1;
        }
        let mode = usize::from(self.five_step);
        if !restarted && self.frame_cycle >= self.frame_steps()[mode][self.frame_step] {
            if !self.five_step && self.frame_step >= 3 && !self.irq_inhibit {
                self.frame_irq = true;
            }
            match FRAME_CLOCKS[mode][self.frame_step] {
                FrameClock::Quarter => self.clock_quarter(),
                FrameClock::Half => {
                    self.clock_quarter();
                    self.clock_half();
                }
                FrameClock::None => {}
            }
            if self.frame_step == 5 {
                self.frame_step = 0;
                self.frame_cycle = 0;
            } else {
                self.frame_step += 1;
            }
        }
    }

    /// Feed the mixer level after a processed cycle to the synthesis, and close the audio
    /// frame when it is full.
    #[inline]
    fn output(&mut self, out: f32) {
        if out != self.last_out {
            let delta = out - self.last_out;
            self.last_out = out;
            let clock = self.cycle - self.audio_frame_start;
            if let Some(b) = self.blip.as_mut() {
                b.add_delta(clock, delta);
            }
        }
        if self.cycle - self.audio_frame_start >= AUDIO_FRAME_CLOCKS {
            self.end_audio_frame();
        }
    }

    /// Mixer output for the current channel outputs.
    #[inline]
    fn mix_level(&self) -> f32 {
        self.mix_level_with(self.triangle.ultrasonic())
    }

    /// [`Apu::mix_level`], given whether the triangle is ultrasonic.
    #[inline]
    fn mix_level_with(&self, ultrasonic: bool) -> f32 {
        self.mix_level_noise(ultrasonic, self.noise.output())
    }

    /// [`Apu::mix_level_with`], with `noise` as the noise output.
    #[inline]
    fn mix_level_noise(&self, ultrasonic: bool, noise: u8) -> f32 {
        let noise_dmc = usize::from(2 * noise + self.dmc.level);
        let tnd = if ultrasonic {
            self.mix.tnd_ultrasonic[noise_dmc]
        } else {
            self.mix.tnd[3 * usize::from(self.triangle.output()) + noise_dmc]
        };
        self.mix.pulse[usize::from(self.pulse[0].output() + self.pulse[1].output())] + tnd
    }

    fn clock_quarter(&mut self) {
        self.pulse[0].env.clock();
        self.pulse[1].env.clock();
        self.noise.env.clock();
        self.triangle.clock_linear();
    }

    fn clock_half(&mut self) {
        self.pulse[0].len.clock();
        self.pulse[1].len.clock();
        self.triangle.len.clock();
        self.noise.len.clock();
        self.pulse[0].clock_sweep();
        self.pulse[1].clock_sweep();
    }

    /// Flush synthesized audio up to the current cycle into the sample queue.
    pub fn end_audio_frame(&mut self) {
        let clocks = self.cycle - self.audio_frame_start;
        if let Some(b) = self.blip.as_mut() {
            b.end_frame(clocks, &mut self.samples);
        }
        self.audio_frame_start = self.cycle;
        if self.samples.len() > MAX_BUFFERED_SAMPLES {
            let excess = self.samples.len() - MAX_BUFFERED_SAMPLES;
            self.samples.drain(..excess);
        }
    }

    /// Add a change of the cartridge's audio output ([`ExpansionAudio`]) at CPU cycle
    /// `cycle`, which must not precede the start of the current audio frame: expansion audio
    /// is run up to a cycle before the APU closes a frame there.
    pub(crate) fn add_expansion_delta(&mut self, cycle: u64, delta: f32) {
        let clock = cycle.saturating_sub(self.audio_frame_start);
        if let Some(b) = self.blip.as_mut() {
            b.add_delta(clock, delta);
        }
    }

    /// Take all finished samples (mono, `sample_rate` Hz).
    pub fn take_samples(&mut self) -> Vec<f32> {
        std::mem::take(&mut self.samples)
    }

    /// A copy without the audio output or its samples, to run ahead and look at.
    pub fn silent_copy(&self) -> Apu {
        Apu {
            region: self.region,
            pulse: self.pulse,
            triangle: self.triangle,
            noise: self.noise,
            dmc: self.dmc,
            cycle: self.cycle,
            five_step: self.five_step,
            irq_inhibit: self.irq_inhibit,
            frame_irq: self.frame_irq,
            frame_step: self.frame_step,
            frame_cycle: self.frame_cycle,
            pending_4017: self.pending_4017,
            sample_rate: self.sample_rate,
            audio_frame_start: self.audio_frame_start,
            last_out: self.last_out,
            mix: self.mix.clone(),
            blip: None,
            samples: Vec::new(),
        }
    }

    // ------------------------------------------------------------------ interrupts & DMA

    /// IRQ output (frame counter or DMC).
    #[inline]
    pub fn irq(&self) -> bool {
        self.frame_irq || self.dmc.irq
    }

    /// CPU cycle of the next asynchronous event (IRQ assertion or DMC DMA), if any.
    pub fn next_event_cycle(&self) -> Option<u64> {
        let mut best: Option<u64> = None;
        let mut consider = |c: u64| best = Some(best.map_or(c, |b: u64| b.min(c)));
        if self.dmc.dma_pending() {
            consider(self.cycle);
        } else if let Some(n) = self.dmc.cycles_until_buffer_empties() {
            consider(self.cycle + n);
        }
        if let Some((_, delay)) = self.pending_4017 {
            consider(self.cycle + u64::from(delay));
        } else if !self.five_step && !self.irq_inhibit && !self.frame_irq {
            let steps = &self.frame_steps()[0];
            // Steps 3, 4 and 5 of the 4-step sequence all assert the IRQ.
            let target = steps[self.frame_step.max(3)];
            consider(self.cycle + u64::from(target.saturating_sub(self.frame_cycle)));
        }
        best
    }

    /// Address the DMC wants to fetch, if a DMA is due now.
    pub fn dmc_dma_request(&self) -> Option<u16> {
        self.dmc.dma_pending().then_some(self.dmc.current_addr)
    }

    /// Deliver the byte fetched by the DMC DMA.
    pub fn dmc_dma_complete(&mut self, byte: u8) {
        self.dmc.dma_complete(byte);
    }

    // ------------------------------------------------------------------ registers

    /// CPU write to $4000–$4013, $4015 or $4017 (the APU must be caught up).
    pub fn write(&mut self, addr: u16, v: u8) {
        match addr {
            0x4000..=0x4003 => self.pulse[0].write(addr, v),
            0x4004..=0x4007 => self.pulse[1].write(addr, v),
            0x4008..=0x400B => self.triangle.write(addr, v),
            0x400C..=0x400F => self.noise.write(addr, v, Self::noise_table_for(self.region)),
            0x4010..=0x4013 => self.dmc.write(addr, v, Self::dmc_table_for(self.region)),
            0x4015 => {
                self.pulse[0].len.set_enabled(v & 0x01 != 0);
                self.pulse[1].len.set_enabled(v & 0x02 != 0);
                self.triangle.len.set_enabled(v & 0x04 != 0);
                self.noise.len.set_enabled(v & 0x08 != 0);
                self.dmc.irq = false;
                if v & 0x10 == 0 {
                    self.dmc.bytes_remaining = 0;
                } else if self.dmc.bytes_remaining == 0 {
                    self.dmc.restart();
                }
            }
            0x4017 => {
                self.irq_inhibit = v & 0x40 != 0;
                if self.irq_inhibit {
                    self.frame_irq = false;
                }
                // Takes effect 3 or 4 CPU cycles later depending on the APU cycle parity.
                let delay = if self.cycle & 1 == 1 { 4 } else { 3 };
                self.pending_4017 = Some((v, delay));
            }
            _ => {}
        }
    }

    /// CPU read of $4015 (clears the frame IRQ flag).
    pub fn read_status(&mut self) -> u8 {
        let v = self.peek_status();
        self.frame_irq = false;
        v
    }

    /// Side-effect-free $4015.
    pub fn peek_status(&self) -> u8 {
        u8::from(self.pulse[0].len.value > 0)
            | u8::from(self.pulse[1].len.value > 0) << 1
            | u8::from(self.triangle.len.value > 0) << 2
            | u8::from(self.noise.len.value > 0) << 3
            | u8::from(self.dmc.bytes_remaining > 0) << 4
            | u8::from(self.frame_irq) << 6
            | u8::from(self.dmc.irq) << 7
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_irq_fires_at_step_four() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        apu.write(0x4017, 0x00);
        apu.run_until(10);
        let due = apu.next_event_cycle().unwrap();
        apu.run_until(due - 1);
        assert!(!apu.irq());
        apu.run_until(due);
        assert!(apu.irq());
        assert_eq!(apu.read_status() & 0x40, 0x40);
        assert!(!apu.irq());
    }

    #[test]
    fn length_counter_and_status() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        apu.write(0x4015, 0x01);
        apu.write(0x4003, 0x08); // length index 1 → 254
        assert_eq!(apu.peek_status() & 1, 1);
        apu.write(0x4015, 0x00);
        assert_eq!(apu.peek_status() & 1, 0);
    }

    #[test]
    fn dmc_dma_prediction() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        apu.write(0x4017, 0x40);
        // Let the delayed $4017 write take effect so the only pending event is the DMC's.
        apu.run_until(10);
        apu.write(0x4010, 0x0F); // fastest rate (54 cycles)
        apu.write(0x4012, 0x00);
        apu.write(0x4013, 0x01); // 17 bytes
        apu.write(0x4015, 0x10);
        // Buffer empty → DMA due immediately.
        assert_eq!(apu.dmc_dma_request(), Some(0xC000));
        assert_eq!(apu.next_event_cycle(), Some(apu.cycle));
        apu.dmc_dma_complete(0xAA);
        // The next fetch happens when the output unit takes the buffer.
        let due = apu.next_event_cycle().unwrap();
        apu.run_until(due - 1);
        assert_eq!(apu.dmc_dma_request(), None);
        apu.run_until(due);
        assert_eq!(apu.dmc_dma_request(), Some(0xC001));
    }

    /// The event-driven `run_until` must match stepping every cycle, including the audio.
    #[test]
    fn event_loop_matches_per_cycle_stepping() {
        let mut seed = 0x1234_5678u32;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..40 {
            let mut fast = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut slow = Apu::new(ConsoleRegion::Ntsc, 48_000);
            let mut t = 0u64;
            for _ in 0..400 {
                t += u64::from(rand() % 3000);
                fast.run_until(t);
                slow.run_until_per_cycle(t);
                let reg = match rand() % 8 {
                    0 => 0x4015,
                    1 => 0x4017,
                    _ => 0x4000 + u16::from((rand() % 0x14) as u8),
                };
                let mut v = rand() as u8;
                // Often select an ultrasonic triangle period (0 or 1).
                if rand() % 2 == 0 {
                    match reg {
                        0x400A => v &= 1,
                        0x400B => v &= 0xF8,
                        _ => {}
                    }
                }
                fast.write(reg, v);
                slow.write(reg, v);
                if rand() % 50 == 0 {
                    // Feed the DMC like the bus would.
                    if fast.dmc_dma_request().is_some() {
                        let b = rand() as u8;
                        fast.dmc_dma_complete(b);
                        slow.dmc_dma_complete(b);
                    }
                }
                assert_eq!(
                    postcard::to_allocvec(&fast).unwrap(),
                    postcard::to_allocvec(&slow).unwrap(),
                    "round {round}"
                );
            }
            fast.end_audio_frame();
            slow.end_audio_frame();
            assert_eq!(fast.take_samples(), slow.take_samples(), "round {round}: audio differs");
        }
    }

    /// The cycle in which `run_until` would next process the triangle by itself.
    fn triangle_due(apu: &Apu) -> u64 {
        let next = apu.timers().map(|t| apu.cycle + u64::from(t));
        apu.due(TRIANGLE, &next, apu.cycle)
    }

    /// A running triangle with period `period` (0 or 1: ultrasonic) and nothing else audible.
    fn running_triangle(period: u8) -> Apu {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        apu.write(0x4017, 0x40);
        apu.write(0x4015, 0x04);
        apu.write(0x4008, 0xFF); // linear counter 127, kept reloaded
        apu.write(0x400A, period);
        apu.write(0x400B, 0x08); // length counter loaded, period high bits 0
        // The linear counter is loaded at the first quarter-frame clock.
        apu.run_until(8000);
        assert!(apu.triangle.active());
        apu
    }

    #[test]
    fn ultrasonic_triangle_keeps_stepping_at_its_average_level() {
        let mut apu = running_triangle(0);
        assert!(apu.triangle.ultrasonic());
        let (step, level) = (apu.triangle.step, apu.last_out);
        assert_eq!(level, apu.mix.tnd_ultrasonic[0]);
        let (low, high) = (apu.mix.tnd[0], apu.mix.tnd[45]);
        assert!(low < level && level < high);
        // Its reloads change nothing audible, so they are not processed one by one.
        assert_eq!(triangle_due(&apu), u64::MAX);
        apu.run_until(apu.cycle + 101);
        assert_eq!(apu.triangle.step, (step + 101) % 32, "period 0 steps every cycle");
        assert_eq!(apu.last_out, level);
        // A period 0 written while the timer counts down a long period only takes over at the
        // end of that countdown; until then the triangle holds its step.
        apu.write(0x400A, 0x80);
        apu.run_until(apu.cycle + 10);
        let held = apu.triangle.output();
        apu.write(0x400A, 0x00);
        let left = u64::from(apu.triangle.timer);
        assert!(left > 50, "{left}");
        apu.run_until(apu.cycle + left - 2);
        assert!(!apu.triangle.ultrasonic());
        assert_eq!(apu.last_out, apu.mix.tnd[3 * usize::from(held)]);
        apu.run_until(apu.cycle + 1);
        assert!(apu.triangle.ultrasonic());
        assert_eq!(apu.last_out, level);
        // An audible period uses the sequence again.
        apu.write(0x400A, 0x80);
        assert!(!apu.triangle.ultrasonic());
        apu.run_until(apu.cycle + 1);
        assert_eq!(apu.last_out, apu.mix.tnd[3 * usize::from(apu.triangle.output())]);
        let mut slow = running_triangle(1);
        assert!(slow.triangle.ultrasonic() && triangle_due(&slow) == u64::MAX);
        let step = slow.triangle.step;
        slow.run_until(slow.cycle + 100);
        assert_eq!(slow.triangle.step, (step + 50) % 32, "period 1 steps every other cycle");
    }

    /// Running with an ultrasonic triangle must match stepping every cycle, including the
    /// audio, while the period, the other channels and the counters change.
    #[test]
    fn ultrasonic_triangle_event_loop_matches_per_cycle_stepping() {
        let mut fast = running_triangle(0);
        let mut slow = fast.clone();
        let script: &[(u64, u16, u8)] = &[
            (3000, 0x400A, 0x01),  // period 1
            (5000, 0x400C, 0x3F),  // noise: constant volume 15
            (10, 0x400E, 0x00),    // shortest noise period
            (10, 0x4015, 0x0C),    // triangle + noise
            (10, 0x400F, 0x08),    // noise length
            (7000, 0x400A, 0x00),  // period 0
            (9000, 0x4000, 0xBF),  // pulse 1: duty 2, constant volume 15
            (10, 0x4002, 0x40),    // pulse 1 period
            (10, 0x4015, 0x0D),    // + pulse 1
            (10, 0x4003, 0x08),    // pulse 1 length
            (10, 0x4011, 0x7F),    // DMC level 127 (largest mixer index)
            (20000, 0x400A, 0x40), // audible period
            (5000, 0x400A, 0x00),  // ultrasonic again
            (5000, 0x4008, 0x10),  // linear counter 16, counting down: the triangle stops
            (40000, 0x400B, 0x08), // restarts it
            (30000, 0x4015, 0x00), // everything off
            (10000, 0x4011, 0x00),
        ];
        let mut t = fast.cycle;
        for (i, &(delay, reg, v)) in script.iter().enumerate() {
            t += delay;
            fast.run_until(t);
            slow.run_until_per_cycle(t);
            fast.write(reg, v);
            slow.write(reg, v);
            let state = |apu: &Apu| postcard::to_allocvec(apu).unwrap();
            assert_eq!(state(&fast), state(&slow), "after step {i}");
        }
        fast.end_audio_frame();
        slow.end_audio_frame();
        assert_eq!(fast.take_samples(), slow.take_samples(), "audio differs");
    }

    /// Noise at short periods, which runs alone between the events of the other channels,
    /// must match stepping every cycle, including the audio, in both modes and while its
    /// envelope, its length counter and the other channels change.
    #[test]
    fn noise_alone_matches_per_cycle_stepping() {
        let mut fast = Apu::new(ConsoleRegion::Ntsc, 48_000);
        let mut slow = fast.clone();
        let script: &[(u64, u16, u8)] = &[
            (10, 0x4015, 0x0F),    // pulses, triangle and noise
            (10, 0x400C, 0x3F),    // noise: constant volume 15, length halted
            (10, 0x400E, 0x00),    // shortest period
            (10, 0x400F, 0x08),    // length
            (9000, 0x4000, 0xBF),  // pulse 1: duty 2, constant volume 15
            (10, 0x4002, 0xFF),    // long period
            (10, 0x4003, 0x09),    // length
            (9000, 0x400E, 0x83),  // short mode
            (9000, 0x4011, 0x50),  // DMC level
            (9000, 0x400C, 0x02),  // decaying envelope, length counting
            (10, 0x400E, 0x02),    // long mode again
            (10, 0x400F, 0x18),    // restarts the envelope
            (40000, 0x4008, 0xFF), // triangle: linear counter 127, kept reloaded
            (10, 0x400A, 0xC0),    // long period
            (10, 0x400B, 0x08),    // length
            (20000, 0x400C, 0x3A), // constant volume 10, length halted
            (10, 0x400F, 0x00),    // restarts the envelope
            (10, 0x400A, 0x00),    // ultrasonic triangle
            (20000, 0x4017, 0x80), // 5-step frame counter
            (20000, 0x400E, 0x81), // short mode
            (20000, 0x4015, 0x00), // everything off
            (10000, 0x4011, 0x00),
        ];
        let mut t = fast.cycle;
        for (i, &(delay, reg, v)) in script.iter().enumerate() {
            t += delay;
            fast.run_until(t);
            slow.run_until_per_cycle(t);
            fast.write(reg, v);
            slow.write(reg, v);
            let state = |apu: &Apu| postcard::to_allocvec(apu).unwrap();
            assert_eq!(state(&fast), state(&slow), "after step {i}");
        }
        fast.end_audio_frame();
        slow.end_audio_frame();
        assert_eq!(fast.take_samples(), slow.take_samples(), "audio differs");
    }

    /// Largest sample magnitude produced by running `apu` for `cycles` more cycles.
    fn peak_after(apu: &mut Apu, cycles: u64) -> f32 {
        apu.end_audio_frame();
        apu.take_samples();
        apu.run_until(apu.cycle + cycles);
        apu.end_audio_frame();
        apu.take_samples().iter().fold(0f32, |m, v| m.max(v.abs()))
    }

    #[test]
    fn power_on_is_silent() {
        // The stopped triangle holds step 0 (level 15): a steady level, not a change.
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        assert!(apu.mix_level() > 0.2);
        let peak = peak_after(&mut apu, 30_000);
        assert!(peak < 1e-4, "pop at power-on: {peak}");
    }

    #[test]
    fn restoring_a_state_is_silent() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        apu.write(0x4011, 0x7F); // DMC level 127: a large steady level
        apu.run_until(100_000);
        assert!(peak_after(&mut apu, 30_000) < 1e-4, "settled");
        // What a save state load does: deserialize, then rebuild the audio pipeline.
        let mut restored: Apu = postcard::from_bytes(&postcard::to_allocvec(&apu).unwrap()).unwrap();
        restored.rebuild_audio();
        let peak = peak_after(&mut restored, 30_000);
        assert!(peak < 1e-4, "pop after restoring: {peak}");
        // Changes after the restore are still heard.
        restored.write(0x4011, 0x00);
        assert!(peak_after(&mut restored, 30_000) > 0.1);
    }

    #[test]
    fn produces_audio() {
        let mut apu = Apu::new(ConsoleRegion::Ntsc, 48_000);
        apu.write(0x4015, 0x01);
        apu.write(0x4000, 0xBF); // duty 2, constant volume 15
        apu.write(0x4002, 0xFD);
        apu.write(0x4003, 0x08);
        apu.run_until(29_781);
        apu.end_audio_frame();
        let s = apu.take_samples();
        assert!((790..=810).contains(&s.len()), "{} samples", s.len());
        assert!(s.iter().any(|v| v.abs() > 0.05));
    }

    /// Multi-step noise advances against single steps, in both modes, from every state.
    #[test]
    fn noise_shift_advances_like_single_steps() {
        for mode in [false, true] {
            for start in 1..0x8000u16 {
                let mut bulk = Noise { mode, shift: start, ..Noise::default() };
                let mut single = bulk;
                let n = u64::from(start % 61);
                bulk.skip_reloads(n);
                for _ in 0..n {
                    single.reload();
                }
                assert_eq!(bulk.shift, single.shift, "mode {mode} start {start:#06x} n {n}");
            }
        }
    }

    /// Reload counting against a timer counting down one clock at a time.
    #[test]
    fn reloads_before_counts_reloads() {
        for reload in [0u16, 1, 3, 7, 54, 428, 0x7FF * 2 + 1] {
            for timer in [0, 1, reload / 2, reload] {
                // The reference counts down one clock at a time; compare after every clock.
                // After `n` clocks it reloads next in clock n + its countdown.
                let (mut single, mut count) = (timer, 0);
                for n in 0..=150_000u64 {
                    if n <= 3 * u64::from(reload) + 8 || n == 150_000 {
                        let mut next = u64::from(timer);
                        let reloads = reloads_before(&mut next, u64::from(reload) + 1, n);
                        let want = n + u64::from(single);
                        assert_eq!((next, reloads), (want, count), "reload {reload} timer {timer} n {n}");
                    }
                    if single == 0 {
                        single = reload;
                        count += 1;
                    } else {
                        single -= 1;
                    }
                }
            }
        }
    }
}
