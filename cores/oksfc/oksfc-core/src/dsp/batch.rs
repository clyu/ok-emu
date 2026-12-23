//! The S-DSP's samples, several at once ([`Dsp::samples`]).
//!
//! [`Dsp::sample`] makes a sample for each voice in turn, and keeps what the S-SMP's accesses
//! that come after it may take: what the voices have read, where their steps started, what they
//! mixed. But the S-DSP falls behind the S-SMP ([`crate::apu`]), and most often several samples
//! are due when it catches up, with nothing between them that looks at any but the last. A batch
//! runs each voice through all of them before the next voice, by its registers as they stand and
//! with its envelope for as many at a time as leave it as it is, and keeps for the last alone.
//! Games took up to 10% fewer cycles in play, and 5% on the mean.

use super::*;

/// The samples of a batch, at most.
const BATCH: usize = 16;

/// The samples from which a batch takes less time than [`Dsp::sample`] for each.
const LEAST: usize = 2;

/// The samples for which [`Dsp::reach_apart_from`] looks ahead, at most.
const AHEAD: usize = 1024;

/// A voice's decoded samples in a batch: those of its ring in order, then those that it decodes.
type Decoded = [i16; RING + GROUP * BATCH];

/// What samples to come may read and write of RAM ([`Dsp::reach_apart_from`]): pieces of
/// `len` bytes from `from` on, for each voice of the blocks from the one its decoder is on, of
/// those from its loop address, and of its entry of the sample directory, then the entries of the
/// echo buffer.
#[derive(Debug)]
pub struct Reach {
    from: [u16; 32],
    len: [u16; 32],
    /// Whether the echo may write what the voices may read.
    echo_meets_voices: bool,
}

impl Reach {
    const LOOPS: usize = 8;
    const ENTRIES: usize = 16;
    const ECHO: usize = 24;

    fn holds(&self, addr: u16) -> bool {
        let mut any = false;
        for i in 0..32 {
            any |= addr.wrapping_sub(self.from[i]) < self.len[i];
        }
        any
    }

    /// Whether it has bytes of the first two pages.
    fn low(&self) -> bool {
        let mut any = false;
        for i in 0..32 {
            // All of a piece from $0200 on, up to $FFFF at most, or some of it below.
            any |= self.len[i] != 0 && self.from[i].wrapping_sub(0x200) > 0xFE00 - self.len[i];
        }
        any
    }

    fn meet(&self) -> bool {
        let mut any = false;
        for echo in Self::ECHO..Self::ECHO + 3 {
            for i in 0..Self::ECHO {
                let (from, len) = (self.from[echo], self.len[echo]);
                any |= from.wrapping_sub(self.from[i]) < self.len[i]
                    || self.len[i] != 0 && self.from[i].wrapping_sub(from) < len;
            }
        }
        any
    }
}

/// Where a voice is before the step of each sample: its position ([`Dsp::position`]), with
/// nothing taken off for the groups that the samples fetch.
enum Positions {
    /// The first sample's, and the step of each.
    Steady(i32, i32),
    /// Each sample's, as pitch modulation has them.
    Modulated([i32; BATCH]),
}

/// A voice's way through the samples of a batch.
struct Walk {
    positions: Positions,
    /// The groups that the samples fetch, and that those before the last do.
    groups: i32,
    before_last: i32,
    /// Where the voice is after the last sample, as `positions` has it, and the factor of the
    /// pitch in that sample's step ([`StepStart`]).
    end: i32,
    factor: i32,
}

impl Walk {
    #[inline(always)]
    fn position(&self, sample: usize) -> i32 {
        match &self.positions {
            Positions::Steady(first, step) => first + sample as i32 * step,
            Positions::Modulated(positions) => positions[sample],
        }
    }
}

/// The voices' sums in each sample of a batch, of each channel, for the main output and for the
/// echo.
struct Mixes {
    dry: [[i32; BATCH]; 2],
    wet: [[i32; BATCH]; 2],
}

/// The shared counter `samples` after it was `counter`, a batch at most.
#[inline(always)]
fn counter_after(counter: u16, samples: usize) -> u16 {
    let after = counter.wrapping_sub(samples as u16);
    if after > counter { after.wrapping_add(RATE_COUNTER_TOP + 1) } else { after }
}

/// The samples from the one with this value of the shared counter to the first on which a step of
/// `rate` falls: 0 where [`rate_fires`]. It is the remainder of the counter plus the rate's
/// offset by its period, from the fraction of their quotient in 2^32nds: the product with the
/// period's inverse, whose error stays below one part in 2^16.
#[inline(always)]
fn samples_to_step(counter: u16, rate: u8) -> usize {
    let rate = usize::from(rate) & 31;
    if rate == 0 {
        return usize::MAX;
    }
    let fraction = u32::from(counter + RATE_TESTS[rate].offset).wrapping_mul(RATE_INVERSES[rate]);
    ((u64::from(fraction) * u64::from(RATE_PERIODS[rate])) >> 32) as usize
}

/// The inverse of each rate's period in 2^32nds, rounded up. That of a period of 1 wraps to 0,
/// as does every remainder by it.
const RATE_INVERSES: [u32; 32] = {
    let mut inverses = [0; 32];
    let mut rate = 1;
    while rate < 32 {
        inverses[rate] = (u32::MAX / RATE_PERIODS[rate] as u32).wrapping_add(1);
        rate += 1;
    }
    inverses
};

/// The interpolation at a position of [`Positions`].
#[inline(always)]
fn interpolate_at(decoded: &Decoded, position: i32) -> i32 {
    let oldest = (position >> 12) as usize;
    let window = &decoded[oldest..oldest + 4];
    interpolate(&std::array::from_fn(|i| window[i]), (position & 0xFFF) as u16)
}

/// Adds to each of the first `samples` sums, or a few more, a voice's output at `volume`.
#[inline(always)]
fn add_voice(sums: &mut [i32; BATCH], outs: &[i32; BATCH], volume: i32, samples: usize) {
    for (sums, outs) in sums.as_chunks_mut::<8>().0.iter_mut().zip(outs.as_chunks::<8>().0).take(samples.div_ceil(8)) {
        for (sum, out) in sums.iter_mut().zip(outs) {
            *sum = clamp16(*sum + ((out * volume) >> 6));
        }
    }
}

/// Writes one channel's half of an entry of the echo buffer.
#[inline(always)]
fn write_half(ram: &mut [u8; 0x1_0000], addr: u16, value: i32) {
    let [low, high] = (value as i16).to_le_bytes();
    ram[usize::from(addr)] = low;
    ram[usize::from(addr.wrapping_add(1))] = high;
}

impl Dsp {
    /// Makes `n` samples as [`Self::sample`] makes each, while nothing else touches RAM, and adds
    /// what they send out to `out`. `reach` is what they may read and write, where it is known.
    pub fn samples(&mut self, mut n: usize, reach: Option<&Reach>, ram: &mut [u8; 0x1_0000], out: &mut Vec<i16>) {
        while n > 0 {
            let samples = n.min(BATCH);
            // The voices of a batch read RAM before its echo writes any. What all the samples may
            // write may meet what they may read where that of a batch does not.
            let echo_meets_voices =
                || reach.is_none_or(|r| r.echo_meets_voices) && self.reach(samples, ram).echo_meets_voices;
            if samples >= LEAST && self.settled() && !echo_meets_voices() {
                self.batch(samples, ram, out);
                n -= samples;
            } else {
                let sample = self.sample(ram);
                out.extend_from_slice(&sample);
                n -= 1;
            }
        }
    }

    /// What the next `n` samples may read and write of RAM, unless a byte at one of `addrs` is
    /// among it, or unless it is not known: they then come out the same whatever stands there.
    pub fn reach_apart_from(
        &self,
        n: usize,
        addrs: impl Iterator<Item = u16> + Clone,
        ram: &[u8; 0x1_0000],
    ) -> Option<Reach> {
        // A voice to key on moves to another sample, and one that has read its loop address may
        // have read another than stands there.
        let keys = self.kon_latch != 0 || self.brr.keyed != 0 || matches!(self.key_poll, KeyPoll::Made(_));
        if n > AHEAD || keys || self.dir.kept != [0; 2] {
            return None;
        }
        // Around a write of DIR or SRCN, a voice may read from another entry than the registers'.
        let dir = !self.dir_latch.settled(self.regs[DIR]);
        let srcn = || self.dir_watch.iter().any(|entries| *entries != [entries[0]; 6]);
        if dir || self.reads.written != [0; 2] && srcn() {
            return None;
        }
        let reach = self.reach(n, ram);
        // Most often the S-SMP has written its variables and its stack alone.
        let low = addrs.clone().fold(0, u16::max) < 0x200;
        if low && !reach.low() {
            return Some(reach);
        }
        let mut any = false;
        for addr in addrs {
            any |= reach.holds(addr);
        }
        (!any).then_some(reach)
    }

    /// What the next `n` samples may read and write of RAM, [`AHEAD`] at most, if they key no
    /// voice on.
    #[inline(always)]
    fn reach(&self, n: usize, ram: &[u8; 0x1_0000]) -> Reach {
        let mut reach = Reach { from: [0; 32], len: [0; 32], echo_meets_voices: false };
        let written = self.reads.written[0] | self.reads.written[1];
        for (i, v) in self.voices.iter().enumerate() {
            let regs = &self.regs[i << 4..][..8];
            let entry = Self::directory_addr(self.regs[DIR], regs[SRCN]);
            (reach.from[Reach::ENTRIES + i], reach.len[Reach::ENTRIES + i]) = (entry, 4);
            let pitch = usize::from(u16::from_le_bytes([regs[PITCHL], regs[PITCHH]]) & 0x3FFF);
            // Its pitch may be another in some of them, and a key-on's empty samples have no
            // position.
            let varies = (written | self.regs[PMON]) >> i & 1 != 0 || self.period.held != 0 || v.key_on_delay != 0;
            let end = if varies { 0 } else { self.position(i) as usize + n * pitch };
            // A silent voice that fetches nothing reads its block's header to no effect.
            if v.silent() && end < 0x4000 && self.brr.fetches >> i & 1 == 0 && !varies {
                continue;
            }
            // Each sample fetches a group at most, and one may wait for them.
            let groups = 1 + if varies { n } else { end >> 14 };
            let read = &self.brr.voices[i];
            let len = 9 * ((usize::from(read.group) + groups) / 4 + 1) as u16;
            (reach.from[i], reach.len[i]) = (read.addr, len);
            let start = self.directory_entry(self.regs[DIR], regs[SRCN], 2, ram);
            (reach.from[Reach::LOOPS + i], reach.len[Reach::LOOPS + i]) = (start, len);
        }
        // The entry that the last sample made, those after it, in ESA's page from the next on,
        // and those from the start of the buffer.
        let index = self.echo_index.wrapping_mul(4);
        let page = u16::from(self.regs[ESA]) << 8;
        let entries = [self.echo_entry(), page.wrapping_add(index), page];
        reach.from[Reach::ECHO..][..3].copy_from_slice(&entries);
        reach.len[Reach::ECHO..][..3].fill((n as u16 + 1) * 4);
        reach.echo_meets_voices = self.regs[FLG] & 0x20 == 0 && reach.meet();
        reach
    }

    /// Whether the samples to come read the registers as they stand and all start alike, with no
    /// voice to key on or off, so that a batch may make them.
    #[inline(always)]
    fn settled(&self) -> bool {
        let mut voices = true;
        for (n, v) in self.voices.iter().enumerate() {
            voices &= v.key_on_delay == 0;
            voices &= self.regs[KOFF] >> n & 1 == 0 || v.env_mode == EnvMode::Release;
            voices &= self.regs[FLG] & 0x80 == 0 || v.silent();
        }
        voices
            && self.kon_latch == 0
            && matches!(self.key_poll, KeyPoll::Skip | KeyPoll::Due)
            && self.reads.written == [0; 2]
            && self.reads.flg.is_none()
            && self.volumes.held == 0
            && self.period.held == 0
            && self.readouts.kept == [None; 2]
            && self.endx.ahead == 0
            && self.dir.kept == [0; 2]
            && self.dir_latch.settled(self.regs[DIR])
            && self.brr.made == 0
    }

    /// Makes `m` samples, 2 to [`BATCH`], from where they are [`Self::settled`] and the echo writes
    /// nothing that the voices read. It leaves all as [`Self::sample`] would after the last.
    #[inline(never)]
    fn batch(&mut self, m: usize, ram: &mut [u8; 0x1_0000], out: &mut Vec<i16>) {
        self.write_echo(2, ram);
        let ends = self.brr_ends(ram);
        self.finish_brr(ends, ram);
        // The echo's write has made the reads where a silent voice's are, to no effect.
        (self.brr.made, self.brr.read) = (0, [[0; 3]; 8]);
        self.steps = Steps::default();
        self.endx.unseen = 0;

        let counter = self.rate_counter;
        let mut noise = [self.noise; BATCH];
        if self.regs[FLG] & 0x1F != 0 {
            for noise in &mut noise[..m] {
                self.noise = self.noise_for_sample();
                self.rate_counter = counter_after(self.rate_counter, 1);
                *noise = self.noise;
            }
        }
        self.rate_counter = counter_after(counter, m);
        // The polls find nothing.
        if m % 2 == 1 {
            self.key_poll = if self.key_poll == KeyPoll::Due { KeyPoll::Skip } else { KeyPoll::Due };
        }

        let mut mixes = Mixes { dry: [[0; BATCH]; 2], wet: [[0; BATCH]; 2] };
        let mut outs = [0; BATCH];
        let mut last_outs = [0; 8];
        for (n, last_out) in last_outs.iter_mut().enumerate() {
            if !self.batch_voice(n, m, counter, &noise, &mut outs, ram) {
                continue;
            }
            *last_out = outs[m - 1] as i16;
            for c in 0..2 {
                let volume = i32::from(self.regs[n << 4 | (VOLL + c)] as i8);
                add_voice(&mut mixes.dry[c], &outs, volume, m);
                if self.regs[EON] >> n & 1 != 0 {
                    add_voice(&mut mixes.wet[c], &outs, volume, m);
                }
            }
        }

        let muted = self.regs[FLG] & 0x40 != 0;
        let unless_muted = |reg: usize| if muted { [0; 2] } else { [self.regs[reg], self.regs[reg | 0x10]] };
        self.echo_reads = EchoReads { evol: unless_muted(EVOLL), ..EchoReads::default() };
        self.main.master = unless_muted(MVOLL);
        // Under an EDL of 0, the samples read the entry that those before them wrote. Any other
        // buffer has 512 entries or more, and on another page those of a batch are apart too.
        let writes = self.regs[FLG] & 0x20 == 0;
        let filtered = if writes && self.regs[EDL] & 0x0F == 0 {
            self.echo_in_turn(m, &mixes, ram, out)
        } else {
            self.echo_at_once(m, &mixes, writes, ram, out)
        };
        self.main.echo = [0, 1].map(|c| scale(filtered[c], self.echo_reads.evol[c]) as i16);
        let feedback = filtered.map(|filtered| scale(filtered, self.regs[EFB]));
        self.volumes.mix = Some(Mix { outs: last_outs, volumes: None, eon: self.regs[EON], feedback });
    }

    /// The way of voice `n` through the `m` samples, with `before` the outputs of the voice before
    /// it, for pitch modulation.
    #[inline(always)]
    fn walk(&self, n: usize, m: usize, pitch: i32, before: &[i32; BATCH]) -> Walk {
        let first = self.position(n);
        if n == 0 || self.regs[PMON] >> n & 1 == 0 {
            let last = first + (m as i32 - 1) * pitch;
            return Walk {
                positions: Positions::Steady(first, pitch),
                groups: last >> 14,
                before_last: (last - pitch) >> 14,
                end: last + pitch,
                factor: 0x400,
            };
        }
        // As [`Self::run_voice`] and [`Self::step_position`] have each sample's.
        let mut positions = [0; BATCH];
        let (mut at, mut groups, mut before_last, mut factor) = (first, 0, 0, 0);
        for (position, out) in positions.iter_mut().zip(before).take(m) {
            *position = at;
            before_last = groups;
            groups += i32::from(at - (groups << 14) >= 0x4000);
            factor = (out >> 4) + 0x400;
            at = (at + ((pitch * factor) >> 10)).min((groups << 14) + 0x7FFF);
        }
        Walk { positions: Positions::Modulated(positions), groups, before_last, end: at, factor }
    }

    /// Runs voice `n` for the `m` samples, the first with the shared counter one after `counter`,
    /// and puts its outputs in `outs`, which holds those of the voice before it: `false` if it is
    /// silent.
    #[inline(always)]
    fn batch_voice(
        &mut self,
        n: usize,
        m: usize,
        counter: u16,
        noise: &[i32; BATCH],
        outs: &mut [i32; BATCH],
        ram: &[u8; 0x1_0000],
    ) -> bool {
        let base = n << 4;
        let regs: [u8; 8] = std::array::from_fn(|reg| self.regs[base | reg]);
        let pitch = i32::from(u16::from_le_bytes([regs[PITCHL], regs[PITCHH]]) & 0x3FFF);
        let walk = self.walk(n, m, pitch, outs);
        if n >= 3 {
            let start = &mut self.steps.start[n];
            start.position = (walk.position(m - 1) - (walk.groups << 14)) as u16;
            start.factor = walk.factor;
            self.steps.position |= 1 << n;
        }
        let v = &mut self.voices[n];
        let end = walk.end - (walk.groups << 14);
        v.fraction = (end & 0xFFF) as u16;
        v.spare = 8 - (end >> 12) as u8;

        if v.silent() {
            v.env_computed = -8;
            if walk.groups > 0 {
                self.batch_decode(n, &walk, None, ram);
            }
            // For the pitch modulation of the next voice.
            if n < 7 && self.regs[PMON] >> (n + 1) & 1 != 0 {
                outs.fill(0);
            }
            self.readouts.before[n] = [0; 2];
            (self.regs[base | ENVX], self.regs[base | OUTX]) = (0, 0);
            return false;
        }
        let mut decoded: Decoded = [0; RING + GROUP * BATCH];
        for (g, group) in decoded.as_chunks_mut::<GROUP>().0.iter_mut().take(RING / GROUP).enumerate() {
            let from = usize::from(v.decoded_end) + g * GROUP;
            let from = if from >= RING { from - RING } else { from };
            group.copy_from_slice(&v.decoded[from..][..GROUP]);
        }
        // The samples whose steps it makes before the end of a block without loop silences it:
        // up to the first with its decoder on that block when it starts, which voices 0 and 1
        // silence as they step, and voices 2 to 7 before the sample after ([`Self::finish_brr`]).
        let ended = ram[usize::from(self.brr.voices[n].addr)] & 3 == 1;
        let steps = match self.batch_decode(n, &walk, Some(&mut decoded), ram) {
            _ if ended => 1,
            Some(group) => 2 + (0..m).take_while(|&s| walk.position(s) >> 14 < group).count(),
            None => usize::MAX,
        };

        let v = &mut self.voices[n];
        let noisy = self.regs[NON] >> n & 1 != 0;
        // The envelope of the last two samples.
        let mut last_envs = [0; 2];
        let mut s = 0;
        while s < steps.min(m) {
            let left = steps.min(m) - s;
            let (env_mode, env, env_computed) = (v.env_mode, v.env, v.env_computed);
            let (rate, next) = v.next_envelope(&regs);
            let to_step = samples_to_step(counter_after(counter, s + 1), rate);
            let bent = v.bent(&regs);
            v.step_envelope(&regs, next, to_step == 0);
            // A step that leaves the envelope and its mode as they are comes again in each
            // sample: up to the next that the rate lets through, or if this is one, in all.
            let mut same = 1;
            if !bent && env == v.env && env_mode == v.env_mode {
                same = if to_step == 0 { left } else { to_step.min(left) };
            }
            let run = s..s + same;
            match &walk.positions {
                _ if noisy => {
                    for s in run {
                        outs[s] = (sign15(noise[s]) * env) >> 11;
                    }
                }
                Positions::Steady(first, step) => {
                    let mut position = first + s as i32 * step;
                    for out in &mut outs[run] {
                        *out = (interpolate_at(&decoded, position) * env) >> 11;
                        position += step;
                    }
                }
                Positions::Modulated(positions) => {
                    for s in run {
                        outs[s] = (interpolate_at(&decoded, positions[s]) * env) >> 11;
                    }
                }
            }
            s += same;
            last_envs = [if same > 1 { env } else { last_envs[1] }, env];
            // Where the last sample's step has started, as [`Self::save_envelope`] keeps it.
            if s == m && n >= 3 && !(env == 0 && env_mode == EnvMode::Release) {
                let start = &mut self.steps.start[n];
                (start.env_mode, start.env) = (env_mode, env);
                start.env_computed = if same > 1 { v.env_computed } else { env_computed };
                self.steps.envelope |= 1 << n;
            }
        }
        if s < m {
            last_envs = [if s == m - 1 { last_envs[1] } else { 0 }, 0];
            outs[s..m].fill(0);
        }
        if s < m || steps == m && n < 2 {
            v.silence();
            v.set_env(-8);
        }
        let readouts = |s: usize| [(last_envs[s + 2 - m] >> 4) as u8, (outs[s] >> 7) as u8];
        self.readouts.before[n] = readouts(m - 2);
        [self.regs[base | ENVX], self.regs[base | OUTX]] = readouts(m - 1);
        true
    }

    /// The decoder of voice `n` goes its `walk`, as [`Self::fetch_brr`] and [`Self::decode_brr`]
    /// have it, and adds the samples to `decoded`, if given: the first group that is the last of
    /// a block before one that ends without loop, counted from 1 on.
    #[inline(always)]
    fn batch_decode(
        &mut self,
        n: usize,
        walk: &Walk,
        mut decoded: Option<&mut Decoded>,
        ram: &[u8; 0x1_0000],
    ) -> Option<i32> {
        let BrrReads { mut addr, mut group } = self.brr.voices[n];
        // The last sample's group of voices 2 to 7 waits for the sample after ([`BrrPeriod`]).
        let waits = n >= 2 && walk.groups > walk.before_last;
        let mut ends = None;
        for k in 1..=walk.groups - i32::from(waits) {
            let data = usize::from(addr.wrapping_add(1 + u16::from(group) * 2));
            let header = ram[usize::from(addr)];
            let v = &mut self.voices[n];
            let start = usize::from(v.decoded_end);
            v.decode_group(header, u16::from_be_bytes([ram[data], ram[(data + 1) & 0xFFFF]]));
            if let Some(decoded) = &mut decoded {
                let end = RING + k as usize * GROUP;
                decoded[end - GROUP..end].copy_from_slice(&v.decoded[start..][..GROUP]);
            }
            if group == 3 {
                let end = (header & 1) << n;
                if n == 1 && k > walk.before_last {
                    self.endx.unseen = end & !self.regs[ENDX];
                }
                self.regs[ENDX] |= end;
                addr = if header & 1 != 0 {
                    self.directory_entry(self.regs[DIR], self.regs[n << 4 | SRCN], 2, ram)
                } else {
                    addr.wrapping_add(9)
                };
                if ends.is_none() && ram[usize::from(addr)] & 3 == 1 {
                    ends = Some(k);
                }
            }
            group = (group + 1) & 3;
        }
        let v = &mut self.voices[n];
        (v.brr_addr, v.brr_group) = (addr, group);
        self.set_brr_reads(n);
        if waits {
            self.voices[n].brr_group = (group + 1) & 3;
            self.brr.fetches |= 1 << n;
        }
        ends
    }

    /// The echo and the main output of the `m` samples, one after another, with the echo's
    /// writes on: the last filters' outputs.
    #[inline(never)]
    fn echo_in_turn(&mut self, m: usize, mixes: &Mixes, ram: &mut [u8; 0x1_0000], out: &mut Vec<i16>) -> [i32; 2] {
        let (master, evol, efb) = (self.main.master, self.echo_reads.evol, self.regs[EFB]);
        let mut filtered = [0; 2];
        for s in 0..m {
            // The entry of the sample before, but for the first sample's, which is written.
            if s > 0 {
                self.next_echo_entry();
            }
            let entry = self.echo_entry();
            out.extend_from_slice(&self.main.output);
            for c in 0..2 {
                self.read_echo(c, self.fir_pos, entry, ram);
                filtered[c] = self.filter_by(c, self.fir_pos, |t| self.regs[t << 4 | FIR]);
                let echo = clamp16(mixes.wet[c][s] + scale(filtered[c], efb)) & !1;
                if s < m - 1 {
                    write_half(ram, entry.wrapping_add(c as u16 * 2), echo);
                }
                self.echo_out[c] = Some(echo as i16);
                let main = scale(mixes.dry[c][s], master[c]) + scale(filtered[c], evol[c]);
                self.main.output[c] = clamp16(main) as i16;
            }
            self.fir_pos = (self.fir_pos + 1) & 7;
        }
        filtered
    }

    /// As [`Self::echo_in_turn`], for samples that read none of the entries that they write if
    /// the echo `writes`: all that they read comes first.
    #[inline(always)]
    fn echo_at_once(
        &mut self,
        m: usize,
        mixes: &Mixes,
        writes: bool,
        ram: &mut [u8; 0x1_0000],
        out: &mut Vec<i16>,
    ) -> [i32; 2] {
        // The filters' last seven inputs before the samples', then theirs.
        let mut inputs = [[0; 7 + BATCH]; 2];
        let first = usize::from(self.fir_pos);
        for (inputs, fir) in inputs.iter_mut().zip(&self.fir) {
            for (t, input) in inputs[..7].iter_mut().enumerate() {
                *input = i32::from(fir[(first + 1 + t) & 7]);
            }
        }
        let mut entries = [0; BATCH];
        for (s, entry) in entries[..m].iter_mut().enumerate() {
            if s > 0 {
                self.next_echo_entry();
            }
            *entry = self.echo_entry();
            for (c, inputs) in inputs.iter_mut().enumerate() {
                let at = (first + s) & 7;
                self.read_echo(c, at as u8, *entry, ram);
                inputs[7 + s] = i32::from(self.fir[c][at]);
            }
        }
        self.fir_pos = ((first + m) & 7) as u8;

        let (master, evol, efb) = (self.main.master, self.echo_reads.evol, self.regs[EFB]);
        let mut mains = [[0; BATCH]; 2];
        let mut echoes = [[0; BATCH]; 2];
        let mut last = [0; 2];
        for c in 0..2 {
            // As [`Self::filter_by`], eight samples at a time.
            let taps: [i32; 8] = std::array::from_fn(|t| i32::from(self.regs[t << 4 | FIR] as i8));
            for from in (0..m).step_by(8) {
                let mut sums = [0; 8];
                for (t, tap) in taps[..7].iter().enumerate() {
                    for (sum, input) in sums.iter_mut().zip(&inputs[c][from + t..][..8]) {
                        *sum += (input * tap) >> 6;
                    }
                }
                let mut filtered = [0; 8];
                let newest = &inputs[c][from + 7..][..8];
                let (dry, wet) = (&mixes.dry[c][from..][..8], &mixes.wet[c][from..][..8]);
                let (mains, echoes) = (&mut mains[c][from..][..8], &mut echoes[c][from..][..8]);
                for s in 0..8 {
                    let newest = i32::from(((newest[s] * taps[7]) >> 6) as i16);
                    filtered[s] = clamp16(i32::from(sums[s] as i16) + newest) & !1;
                    echoes[s] = clamp16(wet[s] + scale(filtered[s], efb)) & !1;
                    mains[s] = clamp16(scale(dry[s], master[c]) + scale(filtered[s], evol[c]));
                }
                last[c] = filtered[(m - 1) % 8];
            }
        }
        // Each sample sends out the main output of the one before, and writes its echo.
        let mut sent = [self.main.output; BATCH];
        for s in 0..m - 1 {
            sent[s + 1] = [mains[0][s] as i16, mains[1][s] as i16];
            if writes {
                write_half(ram, entries[s], echoes[0][s]);
                write_half(ram, entries[s].wrapping_add(2), echoes[1][s]);
            }
        }
        out.extend_from_slice(sent[..m].as_flattened());
        self.main.output = mains.map(|mains| mains[m - 1] as i16);
        self.echo_out = echoes.map(|echoes| Some(echoes[m - 1] as i16));
        last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pseudo-random bytes, by their state.
    #[derive(Clone)]
    struct Random(u32);

    impl Random {
        fn byte(&mut self) -> u8 {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (self.0 >> 16) as u8
        }
    }

    /// A chip and RAM with pseudo-random registers and blocks of BRR: those of its sample
    /// directory at $0200 are at $1000 to $1FFF, half of them with the end flag, some without
    /// loop. The echo is on in three of four, and in half of those just before the blocks.
    fn chip(seed: u32, random: &mut Random) -> (Dsp, Box<[u8; 0x1_0000]>) {
        let mut ram = Box::new([0u8; 0x1_0000]);
        ram.fill_with(|| random.byte());
        for entry in ram[0x200..0x600].as_chunks_mut::<2>().0 {
            entry[1] = 0x10 | random.byte() & 0x0F;
        }
        let mut d = Dsp::new();
        for reg in 0..0x80 {
            d.write(reg, random.byte());
        }
        for (reg, value) in [
            (DIR, 0x02),
            (FLG, if seed.is_multiple_of(4) { 0x20 } else { 0 } | random.byte() & 0x1F),
            (ESA, if seed % 8 < 4 { 0x0F } else { 0x80 }),
            // A buffer of an entry in some.
            (EDL, random.byte() % 3),
            (KON, 0xFF),
            (KOFF, 0),
        ] {
            d.write(reg as u8, value);
        }
        (d, ram)
    }

    /// The lines in which two chips differ.
    fn differences(d: &Dsp, other: &Dsp) -> String {
        let (d, other) = (format!("{d:#?}"), format!("{other:#?}"));
        let lines = d.lines().zip(other.lines()).enumerate().filter(|(_, (a, b))| a != b);
        lines.map(|(i, (a, b))| format!("\n{i}: {} / {}", a.trim(), b.trim())).collect()
    }

    /// A voice from `random`, most often one whose decoder is on the last group of a block.
    fn voice(d: &Dsp, random: &mut Random) -> usize {
        let first = usize::from(random.byte());
        (first..first + 6).map(|n| n & 7).find(|&n| d.brr.voices[n].group == 3).unwrap_or(first & 7)
    }

    /// The S-SMP writes a pseudo-random register or byte of RAM `cycles` cycles before the next
    /// sample, most often one that `voice` reads or the echo, that leaves the chip to play on:
    /// most voices as they are keyed on, and not in soft reset for long.
    fn write(d: &mut Dsp, voice: usize, cycles: u64, ram: &mut [u8; 0x1_0000], random: &mut Random) {
        let (kind, value) = (random.byte(), random.byte());
        if kind % 4 == 0 {
            // As it does where the chip may read, as the least it does elsewhere.
            let addr = near(d, voice, ram, random);
            d.read_brr_due(cycles, ram);
            // The directory's entries go on to point at the blocks.
            let entry = (0x200..0x600).contains(&addr);
            let value = if entry && addr % 2 == 1 { 0x10 | value & 0x0F } else { value };
            d.write_directory(addr, value, cycles, ram);
            ram[usize::from(addr)] = value;
            return;
        }
        let reg = match kind >> 3 {
            _ if d.regs[FLG] & 0x80 != 0 && kind % 2 == 0 => FLG,
            0..7 => KON,
            7..11 => DIR,
            11..14 => ESA,
            14..18 => voice << 4 | SRCN,
            18..20 => voice << 4 | PITCHH,
            20..25 => [KOFF, EDL, FLG, PMON, ENDX][usize::from(random.byte() % 5)],
            _ => usize::from(random.byte() & 0x7F),
        };
        let value = match reg {
            KON => value & [0xFF, 0x00][usize::from(random.byte() & 1)],
            DIR => 0x02 | value & 1,
            ESA => [0x0F, 0x80][usize::from(value & 1)],
            EDL => value % 3,
            FLG => value & if d.regs[FLG] & 0x80 == 0 && value % 4 == 0 { 0xFF } else { 0x3F },
            KOFF => value & random.byte() & random.byte(),
            // Slow ones too.
            _ if reg & 0x8F == PITCHH => value & [0x3F, 0x07, 0x00][usize::from(random.byte() % 3)],
            _ => value,
        };
        d.write_before_sample(reg as u8, value, cycles, ram);
    }

    /// An address by one that `voice` or the echo reads or writes soon, or may, in seven of eight.
    fn near(d: &Dsp, voice: usize, ram: &[u8; 0x1_0000], random: &mut Random) -> u16 {
        let word = |at: u16| u16::from_le_bytes([ram[usize::from(at)], ram[usize::from(at) + 1]]);
        let entry = Dsp::directory_addr(d.regs[DIR], d.regs[voice << 4 | SRCN]);
        let echo = u16::from(d.regs[ESA]) << 8;
        let which = usize::from(random.byte());
        let at = match random.byte() % 8 {
            0 => d.brr.voices[voice].addr.wrapping_add([0, 9, 18][which % 3]),
            1 => word(entry + [0, 2][which % 2]),
            2 => entry + 2,
            3 => d.dir_watch[voice][which % 6],
            4 => [d.echo_entry(), echo, echo + d.echo_index.wrapping_mul(4)][which % 3],
            5 => d.voices[voice].brr_addr,
            6 if d.dir.kept[0] >> voice & 1 != 0 => d.dir.now[voice],
            6 if d.dir.kept[1] >> voice & 1 != 0 => d.dir.before[voice],
            6 => entry + 2,
            _ => u16::from_le_bytes([random.byte(), random.byte()]),
        };
        let within = [2, 9, 9, 64][usize::from(random.byte() % 4)];
        at.wrapping_add(u16::from(random.byte() % within))
    }

    #[test]
    fn samples_at_once_are_as_one_by_one() {
        // The samples made, those in batches, and what the batches had to them.
        let (mut made, mut batched) = (0, 0);
        let (mut modulated, mut noisy, mut ended, mut short) = (0, 0, 0, 0);
        for seed in 1..=600 {
            let mut random = Random(seed);
            let (mut at_once, mut ram) = chip(seed, &mut random);
            let (mut one_by_one, mut other_ram) = (at_once.clone(), ram.clone());
            for run in 0..40 {
                // Now and then the S-SMP writes.
                if run % 4 == 3 {
                    let (voice, cycles) = (voice(&at_once, &mut random), 1 + u64::from(random.byte() & 31));
                    let mut again = random.clone();
                    write(&mut at_once, voice, cycles, &mut ram, &mut random);
                    write(&mut one_by_one, voice, cycles, &mut other_ram, &mut again);
                }
                let n = 1 + usize::from(random.byte() % 40);
                let sounding = |d: &Dsp| (0..8).filter(|&v| !d.voices[v].silent()).fold(0u8, |s, v| s | 1 << v);
                let before = sounding(&at_once);
                let batch = n > 1 && at_once.settled() && !at_once.reach(n.min(BATCH), &ram).echo_meets_voices;
                if batch {
                    batched += n.min(BATCH);
                    modulated += usize::from(before & at_once.regs[PMON] & 0xFE != 0);
                    noisy += usize::from(before & at_once.regs[NON] != 0);
                    short += usize::from(at_once.regs[FLG] & 0x20 == 0 && at_once.echo_entries < 16);
                }
                made += n;
                let (mut out, mut other_out) = (Vec::new(), Vec::new());
                at_once.samples(n, None, &mut ram, &mut out);
                ended += usize::from(batch && before & !sounding(&at_once) != 0);
                for _ in 0..n {
                    other_out.extend(one_by_one.sample(&mut other_ram));
                }
                let message = format!("seed {seed}, run {run} of {n} samples");
                assert!(out == other_out, "{message}: the main output");
                assert!(at_once == one_by_one, "{message}:{}", differences(&at_once, &one_by_one));
                assert!(ram == other_ram, "{message}: RAM");
                assert!(at_once.brr_watch.0 == one_by_one.brr_watch.0, "{message}: the watched bytes");
            }
        }
        assert!(batched * 5 > made * 2, "{batched} of {made} samples in batches");
        let kinds = [modulated, noisy, ended, short];
        assert!(kinds.iter().all(|&n| n > 100), "modulated, noisy, ended, short: {kinds:?}");
    }

    #[test]
    fn samples_come_out_the_same_whatever_stands_apart_from_their_reach() {
        let (mut apart, mut met) = (0, 0);
        for seed in 1..=4000 {
            let mut random = Random(seed);
            let (mut d, mut ram) = chip(seed, &mut random);
            // Half of them near the end of an echo buffer of 512 entries.
            let before = if seed % 2 == 0 { 490 } else { 0 } + usize::from(random.byte() % 30);
            d.samples(before, None, &mut ram, &mut Vec::new());
            for run in 0..12 {
                // Most often with writes in the sample period under way, or just before.
                let voice = voice(&d, &mut random);
                let mut cycles = 32;
                for _ in 0..random.byte() % 4 {
                    cycles = 1 + u64::from(random.byte()) % cycles;
                    write(&mut d, voice, cycles, &mut ram, &mut random);
                    if random.byte().is_multiple_of(4) {
                        d.sample(&mut ram);
                        cycles = 32;
                    }
                }
                let many = seed % 400 == 0 && run == 0;
                let n = if many { 0x4000 } else { 1 + usize::from(random.byte() % [3, 40][run % 2]) };
                let elsewhere = u16::from_le_bytes([random.byte(), random.byte()]);
                let addrs = [near(&d, voice, &ram, &mut random), elsewhere];
                let (mut other, mut other_ram) = (d.clone(), ram.clone());
                for addr in addrs {
                    other_ram[usize::from(addr)] ^= random.byte() | 1;
                }
                let stands = addrs.map(|addr| other_ram[usize::from(addr)]);
                let reach = d.reach_apart_from(n, addrs.into_iter(), &other_ram);
                let (mut out, mut other_out) = (Vec::new(), Vec::new());
                d.samples(n, None, &mut ram, &mut out);
                other.samples(n, reach.as_ref(), &mut other_ram, &mut other_out);
                if reach.is_none() {
                    met += 1;
                    continue;
                }
                apart += 1;
                let message = format!("seed {seed}, {n} samples apart from {addrs:04X?}");
                assert!(out == other_out && d == other, "{message}:{}", differences(&d, &other));
                assert_eq!(addrs.map(|addr| other_ram[usize::from(addr)]), stands, "{message}: written");
                for addr in addrs {
                    other_ram[usize::from(addr)] = ram[usize::from(addr)];
                }
                assert!(ram == other_ram, "{message}: RAM");
            }
        }
        assert!(apart > 500 && met > 500, "{apart} apart, {met} not");
    }

    #[test]
    fn samples_that_key_a_voice_on_have_no_reach() {
        let (mut d, mut ram) = (Dsp::new(), Box::new([0; 0x1_0000]));
        // Its block is not where it is on yet.
        d.write(SRCN as u8, 1);
        ram[4..6].copy_from_slice(&[0x00, 0x10]);
        let reach = |d: &Dsp, ram: &[u8; 0x1_0000]| d.reach_apart_from(8, [0x1000].into_iter(), ram).is_some();
        assert!(reach(&d, &ram), "no voice is keyed on");
        while d.key_poll != KeyPoll::Due {
            d.sample(&mut ram);
        }
        d.write_before_sample(KON as u8, 1, 32, &mut ram);
        assert!(!reach(&d, &ram), "the next sample's poll finds the key-on");
        // After the poll the S-SMP takes the key-on back, which does not undo it.
        d.write_before_sample(KON as u8, 0, 1, &mut ram);
        assert!(!reach(&d, &ram), "the poll has found the key-on");
        d.sample(&mut ram);
        assert!(!reach(&d, &ram), "the voice has not moved to its block");
        d.sample(&mut ram);
        assert!(!reach(&d, &ram), "it plays the block");
        assert_eq!(d.brr.voices[0].addr, 0x1000);
    }

    #[test]
    fn the_samples_to_a_step_of_a_rate_end_where_it_fires() {
        for rate in 0..32 {
            // The counter counts down, and wraps to its top after 0.
            let mut before = samples_to_step(0, rate);
            for counter in (0..=RATE_COUNTER_TOP).rev() {
                let samples = samples_to_step(counter, rate);
                assert_eq!(samples == 0, rate_fires(counter, rate), "rate {rate} at {counter}");
                assert!(rate == 0 || before == 0 || samples == before - 1, "rate {rate} at {counter}");
                before = samples;
            }
        }
    }
}
