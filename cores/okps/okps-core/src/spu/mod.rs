//! The SPU: 24 voices that play compressed samples from 512 KiB of its own RAM, noise, reverb,
//! and the CD's audio, mixed 44100 times a second.
//!
//! It is left behind until something needs it: an access to its registers, a transfer, or its
//! interrupt, for which it runs sample by sample while that is enabled.

mod envelope;
mod reverb;
mod tables;
mod voice;

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use self::envelope::Volume;
use self::reverb::{Echoes, Places, Reverb};
use self::voice::Voice;
pub(crate) use self::voice::decode_block;

/// Cycles of the processor for a sample.
pub const SAMPLE_CYCLES: u64 = 768;
/// Samples a second.
pub const SAMPLE_RATE: u32 = 44_100;
/// Halfwords of its RAM.
pub const RAM_SIZE: usize = 0x4_0000;
pub const VOICES: usize = 24;

/// The most samples made at a time: those of each voice one after the other.
const AT_ONCE: usize = 64;
const FEW: usize = 5;

/// Halfwords of each of the four capture buffers, at the start of RAM.
const CAPTURED: usize = 0x200;

/// Halfwords that wait to be written to RAM, at most.
const FIFO: usize = 32;

/// Its registers' offsets from $1F801C00, in halfwords.
pub mod reg {
    pub const MAIN_VOLUME: usize = 0xC0;
    pub const REVERB_VOLUME: usize = 0xC2;
    pub const KEY_ON: usize = 0xC4;
    pub const KEY_OFF: usize = 0xC6;
    pub const PITCH_MODULATION: usize = 0xC8;
    pub const NOISE: usize = 0xCA;
    pub const REVERB: usize = 0xCC;
    pub const ENDED: usize = 0xCE;
    pub const REVERB_START: usize = 0xD1;
    pub const IRQ_ADDRESS: usize = 0xD2;
    pub const TRANSFER_ADDRESS: usize = 0xD3;
    pub const DATA: usize = 0xD4;
    pub const CONTROL: usize = 0xD5;
    pub const TRANSFER_KIND: usize = 0xD6;
    pub const STATUS: usize = 0xD7;
    pub const CD_VOLUME: usize = 0xD8;
    pub const MAIN_LEVEL: usize = 0xDC;
    pub const REVERB_REGISTERS: usize = 0xE0;
    pub const VOICE_LEVELS: usize = 0x100;
}

/// Bits of the control register.
mod control {
    pub const ENABLE: u16 = 1 << 15;
    pub const UNMUTE: u16 = 1 << 14;
    pub const REVERB: u16 = 1 << 7;
    pub const IRQ: u16 = 1 << 6;
    pub const CD_REVERB: u16 = 1 << 2;
    pub const CD: u16 = 1 << 0;
}

/// What the parts that read and write its RAM share: the RAM, and the address whose accesses
/// request an interrupt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Memory {
    #[serde(with = "crate::arrays::halfwords")]
    ram: Box<[u16; RAM_SIZE]>,
    /// In units of 4 halfwords; `u32::MAX` while no interrupt is enabled.
    irq_address: u32,
    /// The address was reached.
    hit: bool,
}

impl Memory {
    /// Something reads or writes at the halfword `at`.
    #[inline(always)]
    fn touch(&mut self, at: usize) {
        if at as u32 >> 2 == self.irq_address {
            self.hit = true;
        }
    }

    #[inline(always)]
    fn read(&mut self, at: usize) -> i32 {
        self.touch(at);
        i32::from(self.ram[at % RAM_SIZE] as i16)
    }

    #[inline(always)]
    fn write(&mut self, at: usize, v: i32) {
        self.touch(at);
        self.ram[at % RAM_SIZE] = v as u16;
    }

    /// Writes `data` from the halfword `at` on, and from the start of RAM after its end; where the next goes.
    fn write_all(&mut self, mut at: usize, mut data: &[u16]) -> usize {
        while !data.is_empty() {
            let (part, rest) = data.split_at(data.len().min(RAM_SIZE - at));
            let end = at + part.len();
            self.ram[at..end].copy_from_slice(part);
            self.hit |= (at as u32 >> 2..=(end - 1) as u32 >> 2).contains(&self.irq_address);
            (at, data) = (end % RAM_SIZE, rest);
        }
        at
    }
}

/// The RAM that the capture buffers and the reverb write while some samples are made. A voice that
/// reads it for one of them has to find there what was written for those before.
#[derive(Debug)]
struct Written {
    /// The first halfword of each capture buffer, and how many follow it.
    captured: (usize, usize),
    echoes: Option<Echoes>,
}

impl Written {
    /// Whether some of the 8 halfwords from `block` on may be written.
    #[inline(never)]
    fn has(&self, block: usize) -> bool {
        let (at, count) = self.captured;
        let from = |a: usize, b: usize| b.wrapping_sub(a) % CAPTURED;
        block < 4 * CAPTURED && (from(at, block) < count || from(block, at) < 8)
            || self.echoes.as_ref().is_some_and(|e| e.has(block))
    }
}

/// The product of two values with 15 bits of fraction.
#[inline(always)]
fn times(a: i32, b: i32) -> i32 {
    (a * b) >> 15
}

pub(crate) fn clamp(v: i32) -> i32 {
    v.clamp(-0x8000, 0x7FFF)
}

/// The sum of the samples `v`, a multiple of 16, each times its weight. It has to fit, and not all of
/// two samples behind each other and their weights may be -$8000.
#[inline(always)]
pub(crate) fn weighed<const N: usize>(v: &[i16; N], weights: &[i16; N]) -> i32 {
    const { assert!(N.is_multiple_of(16)) }
    #[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
    {
        use std::arch::x86_64::{
            _mm_add_epi32, _mm_cvtsi128_si32, _mm_shuffle_epi32, _mm256_add_epi32, _mm256_castsi256_si128,
            _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_madd_epi16, _mm256_setzero_si256,
        };
        // SAFETY: the build enables AVX2 (see the cfg above); each load reads the 32 bytes of an array,
        // with no alignment.
        unsafe {
            let mut sums = _mm256_setzero_si256();
            for (v, weights) in v.as_chunks::<16>().0.iter().zip(weights.as_chunks::<16>().0) {
                let (v, weights) = (_mm256_loadu_si256(v.as_ptr().cast()), _mm256_loadu_si256(weights.as_ptr().cast()));
                sums = _mm256_add_epi32(sums, _mm256_madd_epi16(v, weights));
            }
            let sums = _mm_add_epi32(_mm256_castsi256_si128(sums), _mm256_extracti128_si256::<1>(sums));
            let sums = _mm_add_epi32(sums, _mm_shuffle_epi32::<0b01_00_11_10>(sums));
            _mm_cvtsi128_si32(_mm_add_epi32(sums, _mm_shuffle_epi32::<0b10_11_00_01>(sums)))
        }
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "avx2")))]
    v.iter().zip(weights).map(|(&v, &w)| i32::from(v) * i32::from(w)).sum()
}

/// The SPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spu {
    memory: Memory,
    /// The registers as they were written.
    #[serde(with = "crate::arrays::items")]
    regs: [u16; 0x200],
    #[serde(with = "crate::arrays::items")]
    voices: [Voice; VOICES],
    main: [Volume; 2],
    reverb: Reverb,
    /// Voices to start and to release with the next sample, by their bits.
    key_on: u32,
    key_off: u32,
    /// Voices that reached the end of their sample.
    ended: u32,
    noise_level: u16,
    noise_timer: i32,
    /// The control register's bits that the status shows, a sample late.
    applied: u16,
    irq_flag: bool,

    /// The halfword that a transfer reads or writes next.
    transfer: usize,
    fifo: VecDeque<u16>,
    /// The cycle at which a transfer is done.
    busy_until: u64,

    /// The halfword of the capture buffers that is written next.
    capture: usize,
    /// The CD's samples that have not been played.
    cd: VecDeque<[i16; 2]>,

    /// The cycle at which the next sample is made.
    next: u64,
    /// The samples made and not taken, left and right in turn.
    #[serde(skip)]
    pub samples: Vec<i16>,
    /// Voices that a debugger silences, by their bits, and the CD's audio in bit 24.
    #[serde(skip)]
    pub muted: u32,
}

impl Default for Spu {
    fn default() -> Self {
        Self {
            memory: Memory {
                ram: vec![0; RAM_SIZE].into_boxed_slice().try_into().expect("its size"),
                irq_address: u32::MAX,
                hit: false,
            },
            regs: [0; 0x200],
            voices: std::array::from_fn(|_| Voice::default()),
            main: Default::default(),
            reverb: Reverb::default(),
            key_on: 0,
            key_off: 0,
            ended: 0,
            noise_level: 0,
            noise_timer: 0,
            applied: 0,
            irq_flag: false,
            transfer: 0,
            fifo: VecDeque::new(),
            busy_until: 0,
            capture: 0,
            cd: VecDeque::new(),
            next: SAMPLE_CYCLES,
            samples: Vec::new(),
            muted: 0,
        }
    }
}

impl Spu {
    fn flags(&self, at: usize) -> u32 {
        u32::from(self.regs[at]) | u32::from(self.regs[at + 1]) << 16
    }

    fn control(&self) -> u16 {
        self.regs[reg::CONTROL]
    }

    pub fn ram(&self) -> &[u16; RAM_SIZE] {
        &self.memory.ram
    }

    pub fn ram_mut(&mut self) -> &mut [u16; RAM_SIZE] {
        &mut self.memory.ram
    }

    /// When it may next request an interrupt, if it may.
    pub fn next_irq(&self) -> Option<u64> {
        (self.memory.irq_address != u32::MAX && !self.irq_flag).then_some(self.next)
    }

    /// The CD's audio that waits, in samples.
    pub fn cd_waiting(&self) -> usize {
        self.cd.len()
    }

    /// Queues audio of the CD. The SPU has to have run up to now.
    pub fn play_cd(&mut self, samples: impl IntoIterator<Item = [i16; 2]>) {
        self.cd.extend(samples);
    }

    /// Makes the samples up to `now`; whether an interrupt is requested.
    #[must_use]
    pub fn run(&mut self, now: u64) -> bool {
        let mut most = AT_ONCE;
        while self.next <= now {
            let left = (now - self.next) / SAMPLE_CYCLES + 1;
            let count = (most as u64).min(left) as usize;
            // Few are sooner made one by one. With its interrupt enabled, the SPU always makes one.
            let made = if count < FEW { self.make::<1>(1) } else { self.make::<AT_ONCE>(count) };
            self.next += made as u64 * SAMPLE_CYCLES;
            // Where voices read what is written, they mostly go on to.
            most = if count >= FEW && made < count { made } else { (2 * most).min(AT_ONCE) };
        }
        self.take_hit()
    }

    fn take_hit(&mut self) -> bool {
        let raised = std::mem::take(&mut self.memory.hit) && !self.irq_flag;
        self.irq_flag |= raised;
        raised
    }

    /// Makes `count` samples, `N` at most, or fewer if a voice reads what is written for one of them;
    /// how many.
    fn make<const N: usize>(&mut self, mut count: usize) -> usize {
        let (mut dry, mut wet, mut captured) = ([[0; N]; 2], [[0; N]; 2], [[0; N]; 2]);
        if N == 1 {
            self.play_voices(1, &mut dry, &mut wet, &mut captured).expect("nothing is written before the first");
        } else {
            // Where a voice stops, all start again, for the samples up to there. The ends that they got
            // to and the interrupt's address stay noted: the samples after these are made in the same run.
            let before = (self.voices.clone(), self.regs);
            let (on, off) = (self.key_on, self.key_off);
            let noise = (self.noise_level, self.noise_timer);
            while let Err(fewer) = self.play_voices(count, &mut dry, &mut wet, &mut captured) {
                (self.voices, self.regs) = before.clone();
                (self.key_on, self.key_off) = (on, off);
                (self.noise_level, self.noise_timer) = noise;
                count = fewer;
            }
        }
        self.finish(count, dry, wet, captured);
        count
    }

    /// The sums of the voices' samples, left and right, and of those that go to the reverb; and the
    /// samples of voices 1 and 3. If one reads what is written meanwhile, the number of the sample.
    #[inline(always)]
    fn play_voices<const N: usize>(
        &mut self,
        count: usize,
        dry: &mut [[i32; N]; 2],
        wet: &mut [[i32; N]; 2],
        captured: &mut [[i32; N]; 2],
    ) -> Result<(), usize> {
        (*dry, *wet) = ([[0; N]; 2], [[0; N]; 2]);
        let (on, off) = (std::mem::take(&mut self.key_on), std::mem::take(&mut self.key_off));
        let modulated = self.flags(reg::PITCH_MODULATION);
        let noisy = self.flags(reg::NOISE);
        let echoed = self.flags(reg::REVERB);
        let mut noise = [0; N];
        for v in &mut noise[..count] {
            self.step_noise();
            *v = i32::from(self.noise_level as i16);
        }
        let writes = self.control() & control::REVERB != 0;
        let echoes = (writes && N > 1).then(|| self.reverb.echoes(self.reverb_registers(), count));
        let written = Written { captured: (self.capture, count), echoes };

        let (mut before, mut samples) = ([0; N], [0; N]);
        for (n, voice) in self.voices.iter_mut().enumerate() {
            let bit = 1 << n;
            let r: &mut [u16; 8] = self.regs[8 * n..].first_chunk_mut().expect("its registers");
            if on & bit != 0 {
                voice.start(r);
                self.ended &= !bit;
            } else if off & bit != 0 {
                voice.release();
            }
            let is_off = voice.is_off();
            std::mem::swap(&mut before, &mut samples);
            let modulator = (modulated & bit != 0 && n > 0).then_some(&before);
            let noise = (noisy & bit != 0).then_some(&noise);
            if voice.play(r, &mut self.memory, &written, modulator, noise, &mut samples, count)? {
                self.ended |= bit;
            }
            voice.last = samples[count - 1];
            if n == 1 || n == 3 {
                captured[n / 2] = samples;
            }
            if is_off {
                voice.pass(r, count);
                continue;
            }
            let heard = self.muted & bit == 0;
            voice.add_to(r, &samples[..count], dry, wet, (heard, heard && echoed & bit != 0));
        }
        Ok(())
    }

    fn reverb_registers(&self) -> &[u16; 32] {
        self.regs[reg::REVERB_REGISTERS..].first_chunk().expect("32 of them")
    }

    /// What comes after the voices: the CD, the capture buffers, the reverb and the main volume.
    #[inline(always)]
    fn finish<const N: usize>(
        &mut self,
        count: usize,
        mut dry: [[i32; N]; 2],
        mut wet: [[i32; N]; 2],
        captured: [[i32; N]; 2],
    ) {
        let control = self.control();
        self.applied = control & 0x3F;
        if control & control::UNMUTE == 0 {
            (dry, wet) = ([[0; N]; 2], [[0; N]; 2]);
        }
        let mut cd = [[0; N]; 2];
        let waiting = self.cd.len().min(count);
        for (i, sample) in self.cd.drain(..waiting).enumerate() {
            (cd[0][i], cd[1][i]) = (sample[0].into(), sample[1].into());
        }
        if control & control::CD != 0 && self.muted & 1 << VOICES == 0 {
            for side in 0..2 {
                let volume = i32::from(self.regs[reg::CD_VOLUME + side] as i16);
                for i in 0..count {
                    let v = times(cd[side][i], volume);
                    dry[side][i] += v;
                    if control & control::CD_REVERB != 0 {
                        wet[side][i] += v;
                    }
                }
            }
        }

        let registers = *self.reverb_registers();
        let mut places = [Places::default(); 2];
        let side = self.reverb.side();
        for side in [side, side ^ 1].into_iter().take(count) {
            places[side] = self.reverb.places(&registers, side);
        }
        let volumes = [0, 1].map(|side| i32::from(self.regs[reg::REVERB_VOLUME + side] as i16));
        let (writes, heard) = (control & control::REVERB != 0, volumes != [0; 2]);
        let capture = |i: usize, memory: &mut Memory| {
            for (n, v) in [cd[0][i], cd[1][i], captured[0][i], captured[1][i]].into_iter().enumerate() {
                memory.write(n * CAPTURED + self.capture, v);
            }
            self.capture = (self.capture + 1) % CAPTURED;
        };
        let echoes = self.reverb.samples(&registers, &places, wet, count, writes, heard, &mut self.memory, capture);
        let from = self.samples.len();
        self.samples.resize(from + 2 * count, 0);
        for side in 0..2 {
            let (register, volume) = (self.regs[reg::MAIN_VOLUME + side], volumes[side]);
            let out = self.samples[from..].as_chunks_mut::<2>().0.iter_mut();
            let samples = out.zip(dry[side].iter().zip(&echoes[side]));
            let mix = |dry: i32, echo: i32, level: i32| clamp(times(clamp(dry + times(echo, volume)), level)) as i16;
            if Volume::sweeps(register) {
                samples.for_each(|(out, (&dry, &echo))| out[side] = mix(dry, echo, self.main[side].step(register)));
            } else {
                let level = self.main[side].step(register);
                samples.for_each(|(out, (&dry, &echo))| out[side] = mix(dry, echo, level));
            }
        }
    }

    fn step_noise(&mut self) {
        let control = self.control();
        let (shift, step) = (control >> 10 & 0xF, 4 + i32::from(control >> 8 & 3));
        self.noise_timer -= step;
        if self.noise_timer < 0 {
            let v = self.noise_level;
            let parity = (v >> 15 ^ v >> 12 ^ v >> 11 ^ v >> 10 ^ 1) & 1;
            self.noise_level = v << 1 | parity;
            for _ in 0..2 {
                if self.noise_timer < 0 {
                    self.noise_timer += 0x2_0000 >> shift;
                }
            }
        }
    }

    /// Reads the register at `offset` bytes from $1F801C00. The SPU has to have run up to `now`.
    pub fn read(&self, offset: u32, now: u64) -> u16 {
        let at = (offset as usize / 2) & 0x1FF;
        match at {
            0..0xC0 => match at % 8 {
                6 => self.voices[at / 8].level() as u16,
                _ => self.regs[at],
            },
            reg::ENDED => self.ended as u16,
            0xCF => (self.ended >> 16) as u16,
            reg::STATUS => {
                let mode = self.applied >> 4 & 3;
                self.applied
                    | u16::from(self.irq_flag) << 6
                    | (mode >> 1) << 7
                    | u16::from(mode == 2) << 8
                    | u16::from(mode == 3) << 9
                    | u16::from(now < self.busy_until) << 10
                    | u16::from(self.capture >= 0x100) << 11
            }
            reg::MAIN_LEVEL | 0xDD => self.main[at - reg::MAIN_LEVEL].level() as u16,
            reg::VOICE_LEVELS..0x130 => {
                let (n, side) = ((at - reg::VOICE_LEVELS) / 2, at % 2);
                self.voices[n].volumes[side].level() as u16
            }
            0x140.. => 0xFFFF,
            _ => self.regs[at],
        }
    }

    /// Writes the register at `offset` bytes from $1F801C00 at `now`, up to which the SPU has to
    /// have run; whether an interrupt is requested.
    pub fn write(&mut self, offset: u32, v: u16, now: u64) -> bool {
        let at = (offset as usize / 2) & 0x1FF;
        self.regs[at] = v;
        match at {
            0..0xC0 if at % 8 == 6 => self.voices[at / 8].set_level(v as i16),
            reg::KEY_ON => self.key_on = self.key_on & !0xFFFF | u32::from(v),
            0xC5 => self.key_on = self.key_on & 0xFFFF | u32::from(v & 0xFF) << 16,
            reg::KEY_OFF => self.key_off = self.key_off & !0xFFFF | u32::from(v),
            0xC7 => self.key_off = self.key_off & 0xFFFF | u32::from(v & 0xFF) << 16,
            reg::REVERB_START => self.reverb.start_at(v),
            reg::IRQ_ADDRESS => self.set_irq_address(),
            reg::TRANSFER_ADDRESS => self.transfer = usize::from(v) * 4,
            reg::DATA => {
                if self.fifo.len() < FIFO {
                    self.fifo.push_back(v);
                }
                self.empty_fifo(now);
            }
            reg::CONTROL => {
                if v & control::ENABLE == 0 {
                    self.voices.iter_mut().for_each(Voice::silence);
                }
                if v & control::IRQ == 0 {
                    self.irq_flag = false;
                }
                self.set_irq_address();
                self.empty_fifo(now);
            }
            _ => {}
        }
        self.take_hit()
    }

    fn set_irq_address(&mut self) {
        let enabled = self.control() & (control::ENABLE | control::IRQ) == control::ENABLE | control::IRQ;
        self.memory.irq_address = if enabled { u32::from(self.regs[reg::IRQ_ADDRESS]) } else { u32::MAX };
    }

    /// Writes what waits to RAM, if that is the transfer mode.
    fn empty_fifo(&mut self, now: u64) {
        if self.control() >> 4 & 3 == 1 && !self.fifo.is_empty() {
            self.busy_until = now + 32 * self.fifo.len() as u64;
            let data: Vec<u16> = self.fifo.drain(..).collect();
            self.transfer_in(&data);
        }
    }

    /// Writes `data` where the transfer goes on, as the register for its kind says: of each group
    /// of 8 halfwords, which one goes to which place.
    fn transfer_in(&mut self, data: &[u16]) {
        let kind = self.regs[reg::TRANSFER_KIND] >> 1 & 7;
        if kind == 2 {
            // Each to its own, as nearly all programs have it.
            self.transfer = self.memory.write_all(self.transfer, data);
            return;
        }
        for (i, &v) in data.iter().enumerate() {
            let group = i & !7;
            let v = match kind {
                3 => data[i & !1],
                4 => data[i & !3],
                5 => data.get(group + 7).copied().unwrap_or(v),
                _ => data[data.len() - 1],
            };
            self.memory.write(self.transfer, i32::from(v));
            self.transfer = (self.transfer + 1) % RAM_SIZE;
        }
    }

    /// Whether DMA is to send words, or to fetch them.
    pub fn wants_dma(&self, to_spu: bool) -> bool {
        self.control() >> 4 & 3 == if to_spu { 2 } else { 3 }
    }

    /// Takes a block of words from DMA; whether an interrupt is requested. The SPU has to have run
    /// up to now.
    pub fn dma_in(&mut self, words: &[u32]) -> bool {
        let data: Vec<u16> = words.iter().flat_map(|&w| [w as u16, (w >> 16) as u16]).collect();
        self.transfer_in(&data);
        self.take_hit()
    }

    /// Fills `words` for DMA; whether an interrupt is requested. The SPU has to have run up to now.
    pub fn dma_out(&mut self, words: &mut [u32]) -> bool {
        for w in words {
            *w = 0;
            for shift in [0, 16] {
                *w |= u32::from(self.memory.read(self.transfer) as u16) << shift;
                self.transfer = (self.transfer + 1) % RAM_SIZE;
            }
        }
        self.take_hit()
    }

    /// What a debugger shows of voice `n`.
    pub fn voice(&self, n: usize) -> VoiceState {
        let r = &self.regs[8 * n..][..8];
        let v = &self.voices[n];
        VoiceState {
            volumes: [r[0], r[1]],
            levels: [v.volumes[0].level(), v.volumes[1].level()],
            pitch: r[2],
            start: u32::from(r[3]) * 8,
            repeat: u32::from(r[7]) * 8,
            address: v.address() as u32 * 2,
            adsr: u32::from(r[4]) | u32::from(r[5]) << 16,
            level: v.level(),
            phase: v.phase_name(),
            ended: self.ended >> n & 1 != 0,
        }
    }
}

/// A voice's registers and where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VoiceState {
    pub volumes: [u16; 2],
    pub levels: [i32; 2],
    pub pitch: u16,
    /// Addresses in bytes of SPU RAM.
    pub start: u32,
    pub repeat: u32,
    pub address: u32,
    pub adsr: u32,
    pub level: i32,
    pub phase: &'static str,
    pub ended: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Rng;

    /// An SPU whose voice 0 plays a loud square wave.
    fn playing() -> Spu {
        let mut spu = Spu::default();
        let mut write = |at: u32, v: u16| assert!(!spu.write(at, v, 0));
        write(0x1AC, 4);
        write(0x1A6, 0x200);
        for v in [0x0300, 0x7777, 0x7777, 0x7777, 0x9999, 0x9999, 0x9999, 0x9999] {
            write(0x1A8, v);
        }
        write(0x1AA, 0xC010);
        for (at, v) in [(0x180, 0x3FFF), (0x182, 0x3FFF), (0, 0x3FFF), (2, 0x1FFF), (4, 0x1000), (6, 0x200)] {
            write(at, v);
        }
        // Attack at once, sustain at the top.
        write(8, 0x000F);
        write(10, 0);
        write(14, 0x200);
        write(0x188, 1);
        spu
    }

    #[test]
    fn a_voice_plays_its_sample_again_and_again() {
        let mut spu = playing();
        assert_eq!(spu.ram()[0x800], 0x0300);
        assert!(!spu.run(768 * 1000));
        assert_eq!(spu.samples.len(), 2000);
        let left: Vec<i16> = spu.samples.iter().step_by(2).copied().collect();
        let (min, max) = (left.iter().min().unwrap(), left.iter().max().unwrap());
        assert!(*max > 0x5000 && *min < -0x5000, "{min} {max}");
        assert_eq!(spu.read(0x19C, 0) & 1, 1, "it got to the end");
        let right = spu.samples[1..].iter().step_by(2).max().unwrap();
        assert!((right * 2).abs_diff(*max) < 8);
        // Released at once.
        let _ = spu.write(0x18C, 1, 0);
        assert!(!spu.run(768 * 1100));
        assert_eq!(spu.read(0xC, 0), 0);
        // It goes on reading, and is heard with a level that is written.
        spu.samples.clear();
        assert!(!spu.run(768 * 1200) && !spu.write(0xC, 0x4000, 0));
        assert!(spu.samples.iter().all(|&v| v == 0));
        assert!(!spu.run(768 * 1300));
        assert!(spu.samples.iter().any(|&v| v > 0x2000));
    }

    #[test]
    fn volumes_go_on_without_a_sample() {
        // One that stays the same, and one that sweeps up, of a voice that never started.
        let (still, sweeping) = (0x1234, 0x8020);
        let mut spu = Spu::default();
        assert!(!spu.write(0x50, still, 0) && !spu.write(0x52, sweeping, 0));
        let mut volume = Volume::default();
        let mut now = 0;
        for samples in [1, 3, 64, 700] {
            now += samples * SAMPLE_CYCLES;
            assert!(!spu.run(now));
            let level = (0..samples).map(|_| volume.step(sweeping)).last();
            assert_eq!([0x214, 0x216].map(|at| spu.read(at, now)), [2 * still, level.unwrap() as u16]);
        }
        assert!(volume.level() > 0x400);
    }

    #[test]
    fn reading_the_address_requests_an_interrupt() {
        let mut spu = playing();
        let _ = spu.write(0x1A4, 0x200, 0);
        let _ = spu.write(0x1AA, 0xC050, 0);
        assert_eq!(spu.next_irq(), Some(768));
        assert!(spu.run(768 * 40) && spu.next_irq().is_none());
        assert!(!spu.run(768 * 80));
        assert_eq!(spu.read(0x1AE, 0) & 0x40, 0x40);
        let _ = spu.write(0x1AA, 0xC010, 0);
        assert_eq!(spu.read(0x1AE, 0) & 0x40, 0);
    }

    /// Writes some registers at random, so that voices play much of the time, some of them parts of
    /// RAM that are written meanwhile.
    fn write_some(mut spus: [&mut Spu; 2], rng: &mut Rng, start: u32) {
        let mut to = |most: u32| rng.next() % most;
        for _ in 0..to(12) {
            let voice = 16 * to(24);
            let few = (to(0x1_0000) & to(0x1_0000)) as u16;
            let any = to(0x1_0000) as u16;
            let near = [to(0x100), start + to(0x100), to(0x1_0000)][to(3) as usize] as u16;
            let (at, v) = match to(20) {
                0 | 1 => (0x188 + 2 * to(2), few),
                2 => (0x18C, few & any),
                3 => (0x190, few & any),
                4 => (0x194, few & any),
                5 => (0x198, any),
                // Mostly on, with the reverb.
                6 => (0x1AA, if to(8) == 0 { 0 } else { 0xC001 | any & 0x3F04 | u16::from(to(4) != 0) << 7 }),
                7 => (0x180 + 2 * to(4), any),
                8 => (0x1B0 + 2 * to(2), any),
                9 | 10 => (voice + 2 * to(2), if to(4) == 0 { any } else { any & 0x7FFF }),
                11 | 12 => (voice + 4, if to(2) == 0 { any } else { any & 0x1FFF }),
                13 | 14 => (voice + 6, near),
                15 | 16 => (voice + 8 + 2 * to(2), any),
                17 if to(4) == 0 => (voice + 12, any),
                18 => (voice + 14, near),
                _ => continue,
            };
            for spu in &mut spus {
                assert!(!spu.write(at, v, 0));
            }
        }
    }

    #[test]
    fn what_comes_after_the_voices_is_as_sample_by_sample() {
        let mut rng = Rng(1);
        let mut spu = Spu::default();
        spu.memory.ram.fill_with(|| rng.next() as u16);
        assert!(!spu.write(0x1A2, 0xF000, 0));
        let (mut swept, mut one_sided) = (0, 0);
        for round in 0..1500 {
            let mut to = |most: u32| rng.next() % most;
            let any = |to: &mut dyn FnMut(u32) -> u32| to(0x1_0000) as u16;
            spu.regs[reg::CONTROL] = control::ENABLE | any(&mut to) & (control::CD | control::CD_REVERB);
            spu.regs[reg::CONTROL] |= if to(8) == 0 { 0 } else { control::UNMUTE };
            spu.regs[reg::CONTROL] |= if to(3) == 0 { 0 } else { control::REVERB };
            for at in (reg::MAIN_VOLUME..reg::MAIN_VOLUME + 4).chain(reg::CD_VOLUME..reg::CD_VOLUME + 2) {
                spu.regs[at] = if to(3) == 0 { 0 } else { any(&mut to) };
            }
            for i in 0..32 {
                let place = !(2..0xA).contains(&i);
                spu.regs[reg::REVERB_REGISTERS + i] = any(&mut to) & if place { 0x7FF } else { 0xFFFF };
            }
            let volumes = [0, 1].map(|side| spu.regs[reg::REVERB_VOLUME + side]);
            one_sided += u32::from((volumes[0] == 0) != (volumes[1] == 0));
            swept += u32::from(Volume::sweeps(spu.regs[reg::MAIN_VOLUME]));
            spu.cd = (0..to(100)).map(|_| [any(&mut to) as i16, any(&mut to) as i16]).collect();
            let count = 1 + to(AT_ONCE as u32) as usize;
            let mut sums = |most: i32| {
                [(); 2].map(|()| std::array::from_fn::<i32, AT_ONCE, _>(|_| to(2 * most as u32) as i32 - most))
            };
            let (dry, wet, captured) = (sums(0x1_8000), sums(0x1_8000), sums(0x8000));

            let mut alone = spu.clone();
            let (control, registers) = (alone.control(), *alone.reverb_registers());
            let is = |bit: u16| control & bit != 0;
            for i in 0..count {
                let cd = alone.cd.pop_front().unwrap_or_default().map(i32::from);
                let mut out = [dry, wet].map(|v| if is(control::UNMUTE) { [v[0][i], v[1][i]] } else { [0; 2] });
                for (side, &v) in cd.iter().enumerate() {
                    let v = times(v, (alone.regs[reg::CD_VOLUME + side] as i16).into());
                    out[0][side] += if is(control::CD) { v } else { 0 };
                    out[1][side] += if is(control::CD) && is(control::CD_REVERB) { v } else { 0 };
                }
                for (n, v) in [cd[0], cd[1], captured[0][i], captured[1][i]].into_iter().enumerate() {
                    alone.memory.write(n * CAPTURED + alone.capture, v);
                }
                alone.capture = (alone.capture + 1) % CAPTURED;
                let places = [0, 1].map(|side| alone.reverb.places(&registers, side));
                let wet = out[1].map(|v| [v]);
                let writes = is(control::REVERB);
                let memory = &mut alone.memory;
                let echo = alone.reverb.samples(&registers, &places, wet, 1, writes, true, memory, |_, _| {});
                for side in 0..2 {
                    let echo = times(echo[side][0], (alone.regs[reg::REVERB_VOLUME + side] as i16).into());
                    let level = alone.main[side].step(alone.regs[reg::MAIN_VOLUME + side]);
                    alone.samples.push(clamp(times(clamp(out[0][side] + echo), level)) as i16);
                }
            }
            spu.finish(count, dry, wet, captured);
            assert!(spu.samples == alone.samples, "round {round}: {count} samples");
            assert!(spu.memory == alone.memory && spu.capture == alone.capture && spu.cd == alone.cd, "round {round}");
            assert_eq!((&spu.reverb, &spu.main), (&alone.reverb, &alone.main), "round {round}");
            spu.samples.truncate(1);
        }
        assert!(swept > 300 && one_sided > 300, "{swept}, {one_sided}");
    }

    #[test]
    fn a_transfer_writes_one_halfword_after_the_other() {
        let mut rng = Rng(5);
        let (mut spu, mut wrapped, mut raised) = (Spu::default(), 0, 0);
        for round in 0..3000 {
            let kind = [2, 2, 2, rng.next() as usize % 8][rng.next() as usize % 4];
            // Often from shortly before the end on, and with an interrupt nearby.
            let start = [0xFFF0 + rng.next() % 0x10, rng.next() % 0x1_0000][rng.next() as usize % 2];
            let irq = (start + rng.next() % 32).wrapping_sub(8) % 0x1_0000;
            for (at, v) in [(0x1AA, 0), (0x1AA, 0xC060), (0x1A4, irq), (0x1A6, start), (0x1AC, 2 * kind as u32)] {
                assert!(!spu.write(at, v as u16, 0));
            }
            let words: Vec<u32> = (0..1 + rng.next() % 40).map(|_| rng.next()).collect();
            let data: Vec<u16> = words.iter().flat_map(|&w| [w as u16, (w >> 16) as u16]).collect();
            let mut expected = spu.memory.ram.to_vec();
            let (mut at, mut hit) = (4 * start as usize, false);
            for (i, &v) in data.iter().enumerate() {
                expected[at] = match kind {
                    2 => v,
                    3 => data[i / 2 * 2],
                    4 => data[i / 4 * 4],
                    5 => *data.get(i / 8 * 8 + 7).unwrap_or(&v),
                    _ => *data.last().unwrap(),
                };
                hit |= at / 4 == irq as usize;
                at += 1;
                if at == RAM_SIZE {
                    at = 0;
                    wrapped += 1;
                }
            }
            assert_eq!((spu.dma_in(&words), spu.transfer), (hit, at), "round {round}, kind {kind}");
            assert!(spu.memory.ram[..] == expected, "round {round}, kind {kind}");
            raised += u32::from(hit);
        }
        assert!(wrapped > 300 && raised > 300, "{wrapped}, {raised}");
    }

    #[test]
    fn samples_made_together_are_those_made_alone() {
        for seed in 1..=if cfg!(debug_assertions) { 12 } else { 50 } {
            let mut rng = Rng(seed);
            let mut together = Spu::default();
            for (at, v) in together.memory.ram.iter_mut().enumerate() {
                let flags = |n: u32| [0, 0, 0, 2, 3, 4, 1, 7][n as usize % 8] << 8;
                let header = |n: u32| (((n % 5) << 4) | (n >> 4 & 0xF) | flags(n >> 8)) as u16;
                *v = if at % 8 == 0 { header(rng.next()) } else { rng.next() as u16 };
            }
            for at in 0x1C0..0x200 {
                together.regs[at / 2] = (rng.next() & if seed % 2 == 0 { 0x7FF } else { 0xFFFF }) as u16;
            }
            let start = if seed % 3 == 0 { rng.next() % 0x1_0000 } else { 0xE000 };
            assert!(!together.write(0x1A2, start as u16, 0));
            let mut alone = together.clone();
            let mut now = 0;
            for _ in 0..150 {
                write_some([&mut together, &mut alone], &mut rng, start);
                if rng.next().is_multiple_of(4) {
                    let cd: Vec<[i16; 2]> =
                        (0..rng.next() % 300).map(|_| [rng.next() as i16, rng.next() as i16]).collect();
                    together.play_cd(cd.iter().copied());
                    alone.play_cd(cd);
                }
                let samples = u64::from(rng.next() % [8, 60, 400][rng.next() as usize % 3]);
                assert!(!together.run(now + samples * SAMPLE_CYCLES));
                for _ in 0..samples {
                    now += SAMPLE_CYCLES;
                    assert!(!alone.run(now));
                }
                assert!(together.samples == alone.samples, "seed {seed}");
                assert!(together.memory == alone.memory && together.regs == alone.regs, "seed {seed}");
                assert_eq!((&together.voices, &together.reverb), (&alone.voices, &alone.reverb));
                assert_eq!((together.ended, together.noise_level), (alone.ended, alone.noise_level));
                together.samples.clear();
                alone.samples.clear();
            }
        }
    }
}
