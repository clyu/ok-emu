//! The S-SMP: the SPC700 with its 64 KiB of RAM (shared with the S-DSP, [`crate::dsp`]), its
//! three timers, the four ports to the S-CPU and the IPL ROM it starts from.
//!
//! Much of the time, the S-SMP waits in a polling loop for a timer to count or for the S-CPU
//! to write a port. An iteration of such a loop that reads the timers' counters as 0 and other
//! bytes that keep their values, and leaves those it writes as they were, changes nothing but
//! the time: the next does the same, until a counter it reads counts or a byte it reads
//! changes. [`Apu::run_until`] records such an iteration and goes past those that follow at
//! once, the timers counting and the S-DSP making its samples as they would have ([`Poll`]).
//!
//! References: fullsnes ("SNES APU Main CPU Communication Port", "SNES APU SPC700 I/O
//! Ports"), the SNESdev wiki ("S-SMP").

use serde::{Deserialize, Serialize};

use crate::dsp::Dsp;
use crate::savestate::bytes;
use crate::smp::{Regs, SmpBus, Spc700};

/// The 64-byte boot ROM at $FFC0-$FFFF: it clears the zero page, signals $BBAA on ports 0
/// and 1, and takes blocks of data from the S-CPU through the ports until told to jump.
pub const IPL_ROM: [u8; 64] = [
    0xCD, 0xEF, 0xBD, 0xE8, 0x00, 0xC6, 0x1D, 0xD0, 0xFC, 0x8F, 0xAA, 0xF4, 0x8F, 0xBB, 0xF5, 0x78, //
    0xCC, 0xF4, 0xD0, 0xFB, 0x2F, 0x19, 0xEB, 0xF4, 0xD0, 0xFC, 0x7E, 0xF4, 0xD0, 0x0B, 0xE4, 0xF5, //
    0xCB, 0xF4, 0xD7, 0x00, 0xFC, 0xD0, 0xF3, 0xAB, 0x01, 0x10, 0xEF, 0x7E, 0xF4, 0x10, 0xEB, 0xBA, //
    0xF6, 0xDA, 0x00, 0xBA, 0xF4, 0xC4, 0xF4, 0xDD, 0x5D, 0xD0, 0xDB, 0x1F, 0x00, 0x00, 0xC0, 0xFF, //
];

/// S-SMP cycles of a stage of timers 0 and 1 (8 kHz) and of timer 2 (64 kHz).
pub const SLOW_TIMER: u64 = 128;
pub const FAST_TIMER: u64 = 16;
/// S-SMP cycles of a sample of the S-DSP.
pub const SAMPLE_CYCLES: u64 = 32;
/// The cycles of a stage of each timer.
const STAGES: [u64; 3] = [SLOW_TIMER, SLOW_TIMER, FAST_TIMER];
// Only cycles that are multiples of FAST_TIMER do anything but count ([`SmpMemory::stage`]).
const _: () = assert!(SLOW_TIMER.is_multiple_of(FAST_TIMER) && SAMPLE_CYCLES.is_multiple_of(FAST_TIMER));

/// One of the three timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Timer {
    pub enabled: bool,
    /// $FA-$FC: stages per count, 0 for 256.
    pub target: u8,
    /// The stages since the last count.
    pub stage: u8,
    /// $FD-$FF: the counts since it was last read, 4 bits.
    pub counter: u8,
}

impl Timer {
    fn tick(&mut self) {
        if !self.enabled {
            return;
        }
        self.stage = self.stage.wrapping_add(1);
        if self.stage == self.target {
            self.stage = 0;
            self.counter = (self.counter + 1) & 0x0F;
        }
    }

    /// The cycle at which the counter counts next, from cycle `cycles` with a stage every
    /// `stage` cycles; `u64::MAX` while the timer is off.
    fn next_count(&self, cycles: u64, stage: u64) -> u64 {
        if !self.enabled {
            return u64::MAX;
        }
        // The stage wraps at 256 on its way to the target.
        let stages = match self.target.wrapping_sub(self.stage) {
            0 => 256,
            n => u64::from(n),
        };
        (cycles / stage + stages) * stage
    }
}

/// What has RAM as the S-DSP sees it at its reads while the S-SMP's accesses are let pass
/// ([`SmpMemory::pass_seen`]), for RAM that changes in them between `lo` and `hi`: `show`,
/// given the cycle, at each of its samples, and at each of its reads for its voices' BRR
/// ([`Dsp::brr_due`]) in the sample periods in which they read between those bytes.
struct Seen<'a> {
    show: &'a mut dyn FnMut(&mut [u8; 0x1_0000], u64),
    lo: u16,
    hi: u16,
}

/// Everything of the S-SMP but its processor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmpMemory {
    #[serde(with = "bytes")]
    pub ram: Box<[u8; 0x1_0000]>,
    /// $F0 TEST and $F1 CONTROL as last written.
    pub test: u8,
    pub control: u8,
    /// $F2: the S-DSP register that $F3 reaches.
    pub dsp_addr: u8,
    /// The S-DSP, whose registers $F2-$F3 reach.
    pub dsp: Dsp,
    /// What the S-CPU wrote to ports 0-3 ($2140-$2143), which the S-SMP reads at $F4-$F7.
    pub from_cpu: [u8; 4],
    /// What the S-SMP wrote to $F4-$F7, which the S-CPU reads at $2140-$2143.
    pub to_cpu: [u8; 4],
    /// $F8-$F9.
    pub aux: [u8; 2],
    pub timers: [Timer; 3],
    /// S-SMP cycles since power-on.
    pub cycles: u64,
    /// Samples sent out, two (left, right) each, since they were last taken
    /// ([`crate::dsp::Dsp::sample`]): output, which states do not keep.
    #[serde(skip)]
    pub samples: Vec<i16>,
}

impl SmpMemory {
    fn new() -> Self {
        Self {
            ram: Box::new([0; 0x1_0000]),
            test: 0x0A,
            control: 0xB0,
            dsp_addr: 0,
            dsp: Dsp::new(),
            from_cpu: [0; 4],
            to_cpu: [0; 4],
            aux: [0; 2],
            timers: [Timer::default(); 3],
            cycles: 0,
            samples: Vec::new(),
        }
    }

    /// The IPL ROM shows at $FFC0-$FFFF ($F1 bit 7).
    fn ipl(&self) -> bool {
        self.control & 0x80 != 0
    }

    /// One cycle passes: the timers count, the S-DSP makes its samples.
    #[inline(always)]
    fn cycle(&mut self) {
        self.cycles += 1;
        if self.cycles.is_multiple_of(FAST_TIMER) {
            self.stage();
        }
    }

    /// What the cycle that has just passed, a multiple of [`FAST_TIMER`], does: a stage of
    /// timer 2, one of timers 0 and 1 every [`SLOW_TIMER`], the S-DSP's samples every
    /// [`SAMPLE_CYCLES`].
    #[inline(never)]
    fn stage(&mut self) {
        self.timers[2].tick();
        if self.cycles.is_multiple_of(SLOW_TIMER) {
            self.timers[0].tick();
            self.timers[1].tick();
        }
        if self.cycles.is_multiple_of(SAMPLE_CYCLES) {
            let sample = self.dsp.sample(&mut self.ram);
            self.samples.extend_from_slice(&sample);
        }
    }

    /// `n` cycles pass without an access, each as [`SmpMemory::cycle`] has it pass.
    fn pass(&mut self, n: u64) {
        let end = self.cycles + n;
        loop {
            let next = (self.cycles / FAST_TIMER + 1) * FAST_TIMER;
            if next > end {
                break;
            }
            self.cycles = next;
            self.stage();
        }
        self.cycles = end;
    }

    /// As [`Self::pass`], with RAM that changes in the cycles as `seen` has it ([`Seen`]).
    fn pass_seen(&mut self, n: u64, seen: Seen) {
        let end = self.cycles + n;
        // Whether the reads of the sample period come between the bytes that change.
        let mut stops = self.dsp.brr_reads_within(seen.lo, seen.hi);
        if stops {
            // The reads due since the last write, of RAM as it has been since.
            self.read_brr_due();
        }
        loop {
            let next = (self.cycles / FAST_TIMER + 1) * FAST_TIMER;
            if stops {
                let sample = (self.cycles / SAMPLE_CYCLES + 1) * SAMPLE_CYCLES;
                while self.dsp.brr_due() > 0 && sample - self.dsp.brr_due() <= next.min(end) {
                    let due = self.dsp.brr_due();
                    (seen.show)(&mut self.ram, sample - due);
                    self.dsp.read_brr_due(due, &mut self.ram);
                }
            }
            if next > end {
                break;
            }
            self.cycles = next;
            if next.is_multiple_of(SAMPLE_CYCLES) {
                (seen.show)(&mut self.ram, next);
                self.stage();
                stops = self.dsp.brr_reads_within(seen.lo, seen.hi);
            } else {
                self.stage();
            }
        }
        self.cycles = end;
    }

    /// The S-DSP's BRR reads of RAM up to this cycle ([`Dsp::read_brr_due`]). Made, they leave
    /// the S-DSP as it is after any run up to the cycle, past the iterations of polling loops or
    /// not, which make them at other writes.
    #[inline(always)]
    pub fn read_brr_due(&mut self) {
        let cycles = SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES;
        if cycles <= self.dsp.brr_due() {
            self.dsp.read_brr_due(cycles, &mut self.ram);
        }
    }

    /// The S-SMP is to write `value` at `addr`, a byte that the S-DSP reads
    /// ([`Dsp::brr_watched`]): the write comes after the BRR reads due by then, and the reads of
    /// the sample directory are as their cycles have them ([`Dsp::write_directory`]).
    #[inline(never)]
    fn write_watched(&mut self, addr: u16, value: u8) {
        self.read_brr_due();
        let cycles = SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES;
        self.dsp.write_directory(addr, value, cycles, &self.ram);
    }

    /// The S-SMP accesses `addr` among the 16 bytes that hold the echo entry that the S-DSP
    /// writes next ([`Dsp::echo_block`]): an access to the entry in the cycles of its write
    /// comes after the write.
    fn access_echo_block(&mut self, addr: u16) {
        if addr.wrapping_sub(self.dsp.echo_entry()) < 4 {
            let ahead = SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES;
            self.dsp.write_echo_due(ahead, &mut self.ram);
        }
    }

    /// A write of `value` at `addr` among the 16 bytes that hold the echo entry that the S-DSP
    /// writes next, as [`SmpBus::write`] makes the others: one to the entry in the cycles of the
    /// echo write comes after the write, and one before the S-DSP's read of the entry for its
    /// FIR filter has the filter made again ([`Dsp::wrote_echo_entry`]).
    #[inline(never)]
    fn write_echo_block(&mut self, addr: u16, value: u8) {
        self.access_echo_block(addr);
        if self.dsp.brr_watched(addr) {
            self.write_watched(addr, value);
        }
        self.ram[usize::from(addr)] = value;
        if addr & 0xFFF0 == 0x00F0 {
            self.write_io(addr, value);
        }
        let cycles = SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES;
        self.dsp.wrote_echo_entry(addr, cycles, &self.ram);
    }

    /// The IPL ROM, not RAM, is read at `addr`, or a register.
    fn shadowed(&self, addr: u16) -> bool {
        (0xF0..=0xFF).contains(&addr) || addr >= 0xFFC0 && self.ipl()
    }

    /// Writing `v` at `addr` would change nothing.
    fn keeps(&self, addr: u16, v: u8) -> bool {
        self.ram[usize::from(addr)] == v
            && match addr {
                // TEST, CONTROL and the S-DSP's registers act on writes.
                0xF0 | 0xF1 | 0xF3 => false,
                0xF2 => self.dsp_addr == v,
                0xF4..=0xF7 => self.to_cpu[usize::from(addr - 0xF4)] == v,
                0xF8 | 0xF9 => self.aux[usize::from(addr - 0xF8)] == v,
                0xFA..=0xFC => self.timers[usize::from(addr - 0xFA)].target == v,
                _ => true,
            }
    }

    /// The byte at `addr` as the processor would read it, without effects.
    pub fn peek(&self, addr: u16) -> u8 {
        match addr {
            0x00F0..=0x00FF => match addr {
                0xF2 => self.dsp_addr,
                0xF3 => self.dsp.read(self.dsp_addr, SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES),
                0xF4..=0xF7 => self.from_cpu[usize::from(addr - 0xF4)],
                0xF8 | 0xF9 => self.aux[usize::from(addr - 0xF8)],
                0xFD..=0xFF => self.timers[usize::from(addr - 0xFD)].counter,
                // TEST, CONTROL and the timer targets read as 0.
                _ => 0,
            },
            0xFFC0.. if self.ipl() => IPL_ROM[usize::from(addr - 0xFFC0)],
            _ => self.ram[usize::from(addr)],
        }
    }

    /// A read of a register or of the IPL ROM's addresses, which shows RAM while it is hidden,
    /// or of the 16 bytes that hold the next echo entry.
    #[inline(never)]
    fn read_shadowed(&mut self, addr: u16) -> u8 {
        if addr & 0xFFF0 == self.dsp.echo_block {
            self.access_echo_block(addr);
        }
        if addr == 0xF3 {
            let cycles = SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES;
            self.dsp.read_before_sample(self.dsp_addr, cycles, &mut self.ram);
        }
        let v = self.peek(addr);
        if let 0xFD..=0xFF = addr {
            // Reading a counter clears it.
            self.timers[usize::from(addr - 0xFD)].counter = 0;
        }
        v
    }

    #[inline(never)]
    fn write_io(&mut self, addr: u16, v: u8) {
        match addr {
            0xF0 => self.test = v,
            0xF1 => {
                for (i, t) in self.timers.iter_mut().enumerate() {
                    let on = v & 1 << i != 0;
                    if on && !t.enabled {
                        t.stage = 0;
                        t.counter = 0;
                    }
                    t.enabled = on;
                }
                if v & 0x10 != 0 {
                    self.from_cpu[0] = 0;
                    self.from_cpu[1] = 0;
                }
                if v & 0x20 != 0 {
                    self.from_cpu[2] = 0;
                    self.from_cpu[3] = 0;
                }
                self.control = v;
            }
            0xF2 => self.dsp_addr = v,
            // An access in the cycle of a sample comes after it ([`SmpMemory::cycle`]), a whole
            // sample before the next.
            0xF3 => {
                let cycles = SAMPLE_CYCLES - self.cycles % SAMPLE_CYCLES;
                self.dsp.write_before_sample(self.dsp_addr, v, cycles, &mut self.ram);
            }
            0xF4..=0xF7 => self.to_cpu[usize::from(addr - 0xF4)] = v,
            0xF8 | 0xF9 => self.aux[usize::from(addr - 0xF8)] = v,
            0xFA..=0xFC => self.timers[usize::from(addr - 0xFA)].target = v,
            _ => {}
        }
    }
}

/// A read tests first for RAM, which nearly all accesses are, and leaves the registers and
/// the IPL ROM to a function of its own, as a write leaves its registers: with the match of
/// [`SmpMemory::peek`] in each read, games took 0.5-1.1% more instructions and up to 1.1%
/// more cycles.
impl SmpBus for SmpMemory {
    #[inline]
    fn read(&mut self, addr: u16) -> u8 {
        self.cycle();
        let block = addr & 0xFFF0;
        if block != 0x00F0 && block != self.dsp.echo_block && addr < 0xFFC0 {
            return self.ram[usize::from(addr)];
        }
        self.read_shadowed(addr)
    }

    #[inline]
    fn write(&mut self, addr: u16, value: u8) {
        self.cycle();
        let block = addr & 0xFFF0;
        if block == self.dsp.echo_block {
            self.write_echo_block(addr, value);
            return;
        }
        if self.dsp.brr_watched(addr) {
            self.write_watched(addr, value);
        }
        // Writes reach RAM under the registers and the IPL ROM too.
        self.ram[usize::from(addr)] = value;
        if block == 0x00F0 {
            self.write_io(addr, value);
        }
    }

    #[inline]
    fn idle(&mut self) {
        self.cycle();
    }
}

/// The S-SMP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Apu {
    pub smp: Spc700,
    pub mem: SmpMemory,
    /// The polling loops that the S-SMP ran last: two S-SMPs are alike whatever it holds.
    #[serde(skip)]
    poll: Poll,
}

impl Default for Apu {
    fn default() -> Self {
        Self::new()
    }
}

impl Apu {
    /// Powered on: running the IPL ROM.
    pub fn new() -> Self {
        let mut apu = Self { smp: Spc700::default(), mem: SmpMemory::new(), poll: Poll::default() };
        apu.reset();
        apu
    }

    /// The reset of the S-SMP, which the console's reset button makes too: the IPL ROM shows
    /// and runs again; RAM keeps what it holds.
    pub fn reset(&mut self) {
        self.poll = Poll::default();
        let m = &mut self.mem;
        m.control = 0xB0;
        m.test = 0x0A;
        m.from_cpu = [0; 4];
        m.to_cpu = [0; 4];
        // The S-DSP's soft reset, muted, without echo writes.
        m.dsp.write(0x6C, 0xE0);
        for t in &mut m.timers {
            t.enabled = false;
        }
        let mut peek = Peek(m);
        self.smp.reset(&mut peek);
    }

    /// Run the S-SMP until it has run `cycles` cycles since power-on, going past the
    /// iterations of its polling loops ([`Poll`]).
    pub fn run_until(&mut self, cycles: u64) {
        self.run_past(cycles, cycles);
    }

    /// Run the S-SMP as [`Apu::run_until`] does, then on to the end of the instruction in
    /// progress, but not past cycle `limit`, nor into an access of it to the ports or a write
    /// of CONTROL, which may clear them: it stops before that one. The S-CPU, which reads and
    /// writes the ports at cycle `cycles`, sees nothing of the rest.
    ///
    /// Run up to `cycles` alone, an instruction that the S-CPU's access fell inside was cut
    /// there and run again from its start by the next run, and as often as the S-CPU polled a
    /// port while the instruction lasted: games took 0.8% more cycles in play on average,
    /// and up to 3.3%, for 0.7% more instructions.
    pub fn run_past(&mut self, cycles: u64, limit: u64) {
        while cycles > self.mem.cycles {
            if self.poll.rec.is_some() {
                self.poll.record_step::<false>(&mut self.smp, &mut self.mem, cycles);
            } else {
                let left = cycles - self.mem.cycles;
                let slack = limit.saturating_sub(cycles);
                self.smp.run_past(&mut Run::<false> { mem: &mut self.mem, poll: &mut self.poll }, left, slack);
            }
        }
    }

    /// Run the S-SMP as [`Apu::run_until`] does, ahead of the S-CPU while the S-CPU only reads
    /// the ports, but stopping before a write of them, inside its instruction: the cycles it
    /// has run since power-on, up to `cycles`. Up to there, the S-CPU reads the ports as they
    /// are now. Its reads of the ports and writes of CONTROL, which may clear them, do what
    /// they would have in step with the S-CPU, as long as the S-CPU writes the ports only
    /// past where it stops: the caller's to make sure.
    pub fn run_ahead(&mut self, cycles: u64) -> u64 {
        while cycles > self.mem.cycles {
            if self.poll.rec.is_some() {
                self.poll.record_step::<true>(&mut self.smp, &mut self.mem, cycles);
            } else {
                let left = cycles - self.mem.cycles;
                self.smp.run_for(&mut Run::<true> { mem: &mut self.mem, poll: &mut self.poll }, left, u64::MAX, 0);
            }
            // Stopped inside an instruction before the cycles end: before its write of a port.
            if self.smp.partial.is_some() && cycles > self.mem.cycles {
                break;
            }
        }
        self.mem.cycles
    }

    /// The S-CPU reads port `port` ($2140-$2143).
    pub fn cpu_read(&self, port: usize) -> u8 {
        self.mem.to_cpu[port & 3]
    }

    /// The S-CPU writes port `port`.
    pub fn cpu_write(&mut self, port: usize, v: u8) {
        self.mem.from_cpu[port & 3] = v;
    }
}

/// Instructions of an iteration of a polling loop, at most.
const POLL_INSNS: usize = 64;
/// Polling loops kept, at most: the S-SMP may wait in several in turn.
const POLL_LOOPS: usize = 4;
/// Jumps back to let go by after a recording that made no polling loop. Recording takes some
/// time, and makes a loop only where the S-SMP waits.
const POLL_RETRY: u8 = 128;

/// The polling loops that the S-SMP ran last, by which it goes past the iterations that would
/// do what the one recorded did, and the iteration it records.
///
/// An iteration is recorded from a jump back (a loop's head) to the next return to the same
/// program counter: the bytes it reads and writes, with their values, and when it reads each
/// timer's counter. If it came back to the registers it started from, read each byte with one
/// value, the counters as 0 and no register of the S-DSP (which change as it plays), wrote the
/// I/O registers only with the values they held, and left each byte of RAM with the value it
/// held, it is a [`Loop`]: from those registers, while the bytes it reads and writes hold those
/// values and the counters it reads 0, an iteration does the same. The S-CPU writes the ports
/// only between runs, the S-DSP writes RAM only in its echo buffer, and what it reads of RAM
/// is as each iteration has it at the read.
///
/// At the head of a loop kept with other registers, an iteration is recorded at once: the loop
/// may wait on with other values. One that makes no loop there forgets it.
#[derive(Debug, Clone, Default)]
struct Poll {
    /// The latest first, each with a head of its own.
    marks: Vec<Loop>,
    rec: Option<Recording>,
    /// The loops kept no more and those of recordings that made none, whose vectors the next
    /// recordings fill: games record 2 to 7 iterations a frame. A new one is made only with
    /// none here, so that there are never more than [`POLL_LOOPS`] and one in all.
    spare: Vec<Loop>,
    /// Jumps back to let go by before recording.
    retry: u8,
}

impl PartialEq for Poll {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Poll {}

/// A polling loop.
#[derive(Debug, Clone, Default)]
struct Loop {
    /// The registers at its head, where each iteration starts and ends.
    head: Regs,
    /// Where its instructions start, in order of address once it is made.
    steps: Vec<u16>,
    /// The cycles of an iteration.
    period: u64,
    /// The bytes it reads before it writes them, but the counters, with their values.
    reads: Vec<(u16, u8)>,
    /// The bytes it writes, with the values they hold at its head and again at its end.
    writes: Vec<(u16, u8)>,
    /// Its writes of bytes of RAM that hold other values in between, by cycles from its start
    /// to their ends, with the value that each byte holds at its head.
    interim: Vec<Interim>,
    /// Of each timer whose counter it reads, the cycles from the start of an iteration to the
    /// end of the last read.
    counters: [Option<u64>; 3],
}

impl Loop {
    /// A loop that starts from `head`, with nothing recorded yet.
    fn restart(&mut self, head: Regs) {
        self.head = head;
        self.steps.clear();
        self.period = 0;
        self.reads.clear();
        self.writes.clear();
        self.interim.clear();
        self.counters = [None; 3];
    }

    /// Go past the iterations from its head, where the processor is, up to the first that
    /// would read a counter that has counted or end after `left` cycles: the cycles passed; or
    /// `None` if a byte it reads or writes no longer holds its value.
    fn go_past(&self, mem: &mut SmpMemory, left: u64) -> Option<u64> {
        let start = mem.cycles;
        let mut n = left / self.period;
        for (i, at) in self.counters.iter().enumerate() {
            if let Some(at) = *at {
                // One that has counted since it was last read reads so at once.
                let t = &mem.timers[i];
                let count = if t.counter != 0 { start } else { t.next_count(start, STAGES[i]) };
                // The iterations whose last read of it ends before it counts.
                n = n.min(count.saturating_sub(start + at).div_ceil(self.period));
            }
        }
        if n == 0 {
            return Some(0);
        }
        if !self.holds(mem) {
            return None;
        }
        if self.reads.iter().chain(&self.writes).any(|&(addr, _)| mem.dsp.echo_may_write(addr)) {
            return Some(0);
        }
        // The S-DSP's reads of the sample directory see the bytes that change at their writes
        // ([`Dsp::write_directory`]).
        if self.interim.iter().any(|w| mem.dsp.directory_watched(w.addr)) {
            return Some(0);
        }
        if self.interim.is_empty() {
            mem.pass(n * self.period);
        } else {
            let lo = self.interim.iter().map(|w| w.addr).min().unwrap_or(0);
            let hi = self.interim.iter().map(|w| w.addr).max().unwrap_or(0);
            let show = &mut |ram: &mut [u8; 0x1_0000], cycle| self.show(ram, (cycle - start - 1) % self.period + 1);
            mem.pass_seen(n * self.period, Seen { show, lo, hi });
            self.show(&mut mem.ram, 0);
        }
        Some(n * self.period)
    }

    /// Have RAM as an iteration has it `at` cycles from its start (0 as it starts), the
    /// writes that end then not yet done.
    fn show(&self, ram: &mut [u8; 0x1_0000], at: u64) {
        for w in &self.interim {
            ram[usize::from(w.addr)] = w.before;
        }
        for w in self.interim.iter().take_while(|w| w.at < at) {
            ram[usize::from(w.addr)] = w.value;
        }
    }

    /// The bytes it reads hold the values it read, and those it writes the values it writes.
    fn holds(&self, mem: &SmpMemory) -> bool {
        self.reads.iter().all(|&(addr, v)| mem.peek(addr) == v)
            && self.writes.iter().all(|&(addr, v)| mem.keeps(addr, v))
    }
}

/// A write of a byte within an iteration of a polling loop, `at` cycles from its start to the
/// write's end, of `value` where the byte held `before` at the iteration's head.
#[derive(Debug, Clone, Copy)]
struct Interim {
    at: u64,
    addr: u16,
    value: u8,
    before: u8,
}

/// An iteration being recorded from cycle `start`: the loop it makes so far, with all its
/// writes in `interim`; where the processor and the cycle were after the last step (anything
/// else running the processor ends the recording); `pure` while it has done nothing else.
#[derive(Debug, Clone)]
struct Recording {
    start: u64,
    l: Loop,
    smp: Spc700,
    cycles: u64,
    pure: bool,
}

impl Recording {
    /// Whether the iteration makes a polling loop, which `l` then is, ended at cycle `end` with
    /// the processor at `r`, back at its head's program counter: if the registers and the bytes
    /// written are back as they were at the head, and it read each byte with one value.
    fn finish(&mut self, r: &Regs, end: u64) -> bool {
        let l = &mut self.l;
        l.period = end - self.start;
        l.steps.sort_unstable();
        l.steps.dedup();
        l.reads.sort_unstable();
        l.reads.dedup();
        if *r != l.head || l.reads.windows(2).any(|w| w[0].0 == w[1].0) {
            return false;
        }
        // Each byte written holds at the end what it held at the head; only the writes of
        // those that hold other values in between show.
        let last = |addr| l.interim.iter().rev().find(|w| w.addr == addr).map(|w| w.value);
        if !l.writes.iter().all(|&(addr, v)| last(addr) == Some(v)) {
            return false;
        }
        for &(addr, _) in &l.writes {
            if l.interim.iter().all(|w| w.addr != addr || w.value == w.before) {
                l.interim.retain(|w| w.addr != addr);
            }
        }
        l.writes.sort_unstable();
        true
    }
}

impl Poll {
    /// The processor at `r` has jumped back ([`SmpBus::looped`]): at the head of a polling
    /// loop, go past its iterations; else record an iteration from here (`None`, which ends the
    /// run), unless the processor is within an iteration of a polling loop, or one was recorded
    /// from a loop not long ago.
    #[cold]
    #[inline(never)]
    fn looped(&mut self, r: &Regs, mem: &mut SmpMemory, left: u64) -> Option<u64> {
        if let Some(l) = self.marks.iter().find(|l| l.head.pc == r.pc) {
            if l.head == *r
                && let Some(passed) = l.go_past(mem, left)
            {
                return Some(passed);
            }
            // Other registers, or memory has changed: the loop may wait on with other values.
        } else if self.marks.iter().any(|l| l.steps.binary_search(&r.pc).is_ok()) {
            return Some(0);
        } else if self.retry > 0 {
            self.retry -= 1;
            return Some(0);
        }
        let mut l = self.spare.pop().unwrap_or_default();
        l.restart(*r);
        let smp = Spc700 { r: *r, partial: None };
        self.rec = Some(Recording { start: mem.cycles, l, smp, cycles: mem.cycles, pure: true });
        None
    }

    /// Run an instruction (the rest of one that a run ended inside), up to cycle `end` at
    /// most, or with `AHEAD`, up to its write of a port ([`Apu::run_ahead`]), recording it; at
    /// the end of an iteration that makes a polling loop, keep it and go past the iterations
    /// that follow.
    fn record_step<const AHEAD: bool>(&mut self, smp: &mut Spc700, mem: &mut SmpMemory, end: u64) {
        let Some(rec) = self.rec.as_mut() else { return };
        if *smp != rec.smp || mem.cycles != rec.cycles {
            self.drop_recording();
            return;
        }
        if smp.partial.is_none() {
            rec.l.steps.push(smp.r.pc);
        }
        let left = end - mem.cycles;
        smp.run_for(&mut Probe::<AHEAD> { mem: &mut *mem, rec: &mut *rec }, left, 1, 0);
        (rec.smp, rec.cycles) = (smp.clone(), mem.cycles);
        if smp.partial.is_some() {
            // The run ends inside the instruction, which the next goes on with.
            return;
        }
        if !rec.pure || smp.r.stopped || rec.l.steps.len() == POLL_INSNS {
            self.drop_recording();
            return;
        }
        if smp.r.pc != rec.l.head.pc {
            return;
        }
        if !rec.finish(&smp.r, mem.cycles) {
            self.drop_recording();
            return;
        }
        let Some(rec) = self.rec.take() else { return };
        self.unmark(rec.l.head.pc);
        self.marks.insert(0, rec.l);
        if self.marks.len() > POLL_LOOPS {
            self.spare.extend(self.marks.pop());
        }
        let _ = self.looped(&smp.r, mem, end - mem.cycles);
    }

    /// End the recording, which has made no polling loop: forget the one kept with its head, if
    /// one is, and let [`POLL_RETRY`] jumps back go by before the next.
    fn drop_recording(&mut self) {
        if let Some(rec) = self.rec.take() {
            self.unmark(rec.l.head.pc);
            self.spare.push(rec.l);
            self.retry = POLL_RETRY;
        }
    }

    /// Keep the loop from `head` no more, if one is kept.
    fn unmark(&mut self, head: u16) {
        if let Some(i) = self.marks.iter().position(|l| l.head.pc == head) {
            self.spare.push(self.marks.remove(i));
        }
    }
}

/// The S-SMP's bus as [`Apu::run_until`] runs it, going past the iterations of the polling
/// loops ([`Poll`]), or with `AHEAD`, as [`Apu::run_ahead`] does, up to a write of a port.
struct Run<'a, const AHEAD: bool> {
    mem: &'a mut SmpMemory,
    poll: &'a mut Poll,
}

impl<const AHEAD: bool> SmpBus for Run<'_, AHEAD> {
    const AHEAD: bool = AHEAD;

    #[inline(always)]
    fn read(&mut self, addr: u16) -> u8 {
        self.mem.read(addr)
    }

    #[inline(always)]
    fn write(&mut self, addr: u16, value: u8) {
        self.mem.write(addr, value);
    }

    #[inline(always)]
    fn idle(&mut self) {
        self.mem.idle();
    }

    fn looped(&mut self, r: &Regs, left: u64) -> Option<u64> {
        self.poll.looped(r, self.mem, left)
    }

    #[inline(always)]
    fn shared(&self, addr: u16, write: bool) -> bool {
        if AHEAD { ahead_stop(addr, write) } else { matches!(addr, 0xF4..=0xF7) || write && addr == 0xF1 }
    }
}

/// Where a run ahead of the S-CPU stops ([`Apu::run_ahead`]): at a write of a port.
#[inline(always)]
fn ahead_stop(addr: u16, write: bool) -> bool {
    write && matches!(addr, 0xF4..=0xF7)
}

/// The S-SMP's bus while an iteration is recorded ([`Poll`]), with `AHEAD` up to a write of a
/// port ([`Apu::run_ahead`]).
struct Probe<'a, const AHEAD: bool> {
    mem: &'a mut SmpMemory,
    rec: &'a mut Recording,
}

impl<const AHEAD: bool> SmpBus for Probe<'_, AHEAD> {
    const AHEAD: bool = AHEAD;

    /// Only a run ahead asks: one that records runs no further than its cycles.
    fn shared(&self, addr: u16, write: bool) -> bool {
        ahead_stop(addr, write)
    }

    fn read(&mut self, addr: u16) -> u8 {
        let v = self.mem.read(addr);
        let rec = &mut *self.rec;
        match addr {
            // The S-DSP's registers change as it plays.
            0xF3 => rec.pure = false,
            // A counter read as 0 stays so until it counts.
            0xFD..=0xFF if v == 0 => rec.l.counters[usize::from(addr - 0xFD)] = Some(self.mem.cycles - rec.start),
            0xFD..=0xFF => rec.pure = false,
            // A byte of RAM that it has written reads as it wrote it.
            _ if !self.mem.shadowed(addr) && rec.l.writes.iter().any(|&(a, _)| a == addr) => {}
            _ => rec.l.reads.push((addr, v)),
        }
        v
    }

    fn write(&mut self, addr: u16, value: u8) {
        let rec = &mut *self.rec;
        // The registers only take the values they hold.
        if (0xF0..=0xFF).contains(&addr) && !self.mem.keeps(addr, value) {
            rec.pure = false;
        }
        let before = match rec.l.writes.iter().find(|&&(a, _)| a == addr) {
            Some(&(_, v)) => v,
            None => {
                let v = self.mem.ram[usize::from(addr)];
                rec.l.writes.push((addr, v));
                v
            }
        };
        self.mem.write(addr, value);
        rec.l.interim.push(Interim { at: self.mem.cycles - rec.start, addr, value, before });
    }

    fn idle(&mut self) {
        self.mem.idle();
    }
}

/// Reads of the reset vector, which take no cycle.
struct Peek<'a>(&'a mut SmpMemory);

impl SmpBus for Peek<'_> {
    fn read(&mut self, addr: u16) -> u8 {
        self.0.peek(addr)
    }

    fn write(&mut self, _: u16, _: u8) {}

    fn idle(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::ECHO_LEAD;

    #[test]
    fn the_ipl_rom_signals_that_it_is_ready() {
        let mut apu = Apu::new();
        assert_eq!(apu.smp.r.pc, 0xFFC0);
        // It clears $00-$EF first, which takes a few thousand cycles.
        apu.run_until(10_000);
        assert_eq!([apu.cpu_read(0), apu.cpu_read(1)], [0xAA, 0xBB]);
    }

    #[test]
    fn timers_count_their_stages() {
        let mut m = SmpMemory::new();
        m.write(0xFC, 4);
        m.write(0xF1, 0x04);
        // Timer 2: a stage every 16 cycles, a count every 4 stages.
        let start = m.cycles;
        while m.cycles < start + 16 * 4 * 3 + 16 {
            m.idle();
        }
        assert_eq!(m.read(0xFF), 3);
        assert_eq!(m.read(0xFF), 0, "reading clears it");
    }

    #[test]
    fn an_s_smp_stopped_inside_an_instruction_is_as_however_it_ran_there() {
        // The IPL ROM's wait for port 0, a CMP of four reads and a BNE of two.
        for end in 10_000..10_040 {
            let mut at_once = Apu::new();
            at_once.run_until(end);
            let mut in_two = Apu::new();
            in_two.run_until(end - 1);
            in_two.run_until(end);
            assert_eq!(at_once.smp, in_two.smp, "to cycle {end}");
        }
    }

    #[test]
    fn a_timer_counts_where_its_next_count_falls() {
        for (target, stage) in [(0, 0), (0, 200), (1, 0), (16, 3), (16, 16), (16, 40), (255, 254)] {
            for start in [0, 5, 127, 128, 1000] {
                let mut m = SmpMemory::new();
                m.timers[0] = Timer { enabled: true, target, stage, counter: 0 };
                m.cycles = start;
                let count = m.timers[0].next_count(start, SLOW_TIMER);
                while m.timers[0].counter == 0 {
                    m.idle();
                }
                assert_eq!(m.cycles, count, "target {target}, stage {stage}, from {start}");
            }
        }
    }

    #[test]
    fn the_s_cpu_meets_an_s_smp_run_past_its_accesses_as_one_run_up_to_them() {
        // MOV A, $F4; MOV $F5, A; INC $00; BRA $0200: port 0 to port 1, with a count in RAM.
        let echo = [0xE4, 0xF4, 0xC4, 0xF5, 0xAB, 0x00, 0x2F, 0xF8];
        // MOV A, $F4; CMP A, $00; BEQ $0200; MOV $00, A; MOV $F5, A; BRA $0200: a polling loop
        // for a new value of port 0, which goes to port 1.
        let wait = [0xE4, 0xF4, 0x64, 0x00, 0xF0, 0xFA, 0xC4, 0x00, 0xC4, 0xF5, 0x2F, 0xF4];
        let ports = |a: &Apu| [0, 1, 2, 3].map(|p| a.cpu_read(p));
        for program in [&echo[..], &wait] {
            let mut past = apu(program, &[]);
            let mut exact = past.clone();
            let mut at = past.mem.cycles;
            let mut seed = 1u32;
            for access in 0..4000 {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                at += 1 + u64::from(seed >> 16) % 24;
                let slack = if seed & 0x100 != 0 { u64::MAX } else { u64::from(seed >> 9 & 15) };
                past.run_past(at, at.saturating_add(slack));
                exact.run_until(at);
                assert_eq!(ports(&past), ports(&exact), "access {access} at cycle {at}");
                if seed & 0x200 != 0 {
                    let v = (seed >> 24) as u8;
                    past.cpu_write(0, v);
                    exact.cpu_write(0, v);
                }
                if access % 16 == 15 {
                    at = past.mem.cycles.max(at) + 1;
                    past.run_until(at);
                    exact.run_until(at);
                    past.mem.read_brr_due();
                    exact.mem.read_brr_due();
                    assert!(past.smp == exact.smp && past.mem == exact.mem, "access {access}, to cycle {at}");
                }
            }
        }
    }

    /// An S-SMP at $0200 in `program`, with `ram` (address, bytes) besides.
    fn apu(program: &[u8], ram: &[(u16, &[u8])]) -> Apu {
        let mut apu = Apu::new();
        for &(addr, bytes) in [(0x0200, program)].iter().chain(ram) {
            let addr = usize::from(addr);
            apu.mem.ram[addr..addr + bytes.len()].copy_from_slice(bytes);
        }
        apu.smp.r.pc = 0x0200;
        apu
    }

    /// Run `a`, going past the iterations of its polling loops, and a copy of it one
    /// instruction at a time, in runs of pseudo-random lengths of up to `longest` cycles, the
    /// S-CPU writing `ports` to port 0 between runs, one after another: they stay alike.
    fn run_alike(a: &mut Apu, runs: usize, longest: u64, ports: &[u8]) {
        let mut b = a.clone();
        let mut seed = 1u32;
        for run in 0..runs {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let end = a.mem.cycles + 1 + u64::from(seed >> 16) % longest;
            a.run_until(end);
            let left = end - b.mem.cycles;
            b.smp.run(&mut b.mem, left);
            a.mem.read_brr_due();
            b.mem.read_brr_due();
            assert!(a.smp == b.smp && a.mem == b.mem, "run {run}, to cycle {end}: {:?}, {:?}", a.smp, b.smp);
            if run % 16 == 15 {
                let port = ports[run / 16 % ports.len()];
                a.cpu_write(0, port);
                b.cpu_write(0, port);
            }
        }
    }

    #[test]
    fn a_polling_loop_goes_by_as_its_iterations_would() {
        #[rustfmt::skip]
        let program = [
            // Timer 0 every 16 stages, timer 2 (which counts on unread) every 5, both on.
            0x8F, 0x10, 0xFA, 0x8F, 0x05, 0xFC, 0x8F, 0x05, 0xF1,
            // Voice 0 plays the BRR block at $01E7 over and over, as loud as it goes.
            0x8F, 0x5D, 0xF2, 0x8F, 0x03, 0xF3, // DIR $0300
            0x8F, 0x00, 0xF2, 0x8F, 0x7F, 0xF3, // VOLL
            0x8F, 0x01, 0xF2, 0x8F, 0x7F, 0xF3, // VOLR
            0x8F, 0x03, 0xF2, 0x8F, 0x10, 0xF3, // PITCHH
            0x8F, 0x05, 0xF2, 0x8F, 0x00, 0xF3, // ADSR1: GAIN
            0x8F, 0x07, 0xF2, 0x8F, 0x7F, 0xF3, // GAIN
            0x8F, 0x0C, 0xF2, 0x8F, 0x7F, 0xF3, // MVOLL
            0x8F, 0x1C, 0xF2, 0x8F, 0x7F, 0xF3, // MVOLR
            0x8F, 0x6C, 0xF2, 0x8F, 0x20, 0xF3, // FLG: no echo writes
            0x8F, 0x4C, 0xF2, 0x8F, 0x01, 0xF3, // KON
            // $0245: wait for timer 0 or port 0; each iteration's calls write their returns
            // over one another where the voice reads its samples.
            0xE8, 0x00,       // MOV A,#0
            0x2E, 0xFD, 0x1E, // CBNE $FD,$0268
            0x2E, 0xF4, 0x1F, // CBNE $F4,$026C
            0x3F, 0x60, 0x02, // CALL $0260
            0x3F, 0x64, 0x02, // CALL $0264
            0x2F, 0xF0,       // BRA $0245
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            // $0260: the ports say what the loop has counted and taken.
            0xFA, 0x20, 0xF5, // MOV $F5,$20
            0x6F,             // RET
            0xFA, 0x21, 0xF6, // MOV $F6,$21
            0x6F,             // RET
            // $0268: timer 0 has counted.
            0xAB, 0x20,       // INC $20
            0x2F, 0xD9,       // BRA $0245
            // $026C: the S-CPU has written port 0, which is answered on port 3.
            0xE4, 0xF4,       // MOV A,$F4
            0xC4, 0x21,       // MOV $21,A
            0xC4, 0xF7,       // MOV $F7,A
            0x2F, 0xD1,       // BRA $0245
        ];
        // A block of BRR, shift 12, that loops; the stack ends it.
        let mut a = apu(&program, &[(0x0300, &[0xE7, 0x01, 0xE7, 0x01]), (0x01E7, &[0xC3])]);
        run_alike(&mut a, 600, 4000, &[0, 0, 0x35, 0x35, 0, 0x9A, 0]);
        let l = a.poll.marks.first().expect("a polling loop");
        assert!(!l.interim.is_empty(), "its iterations write their returns: {l:?}");
        assert!(a.mem.samples.iter().any(|&s| s != 0), "the voice plays");
    }

    #[test]
    fn the_s_smp_finds_the_halves_of_an_echo_entry_written_in_their_cycles_before_the_sample() {
        let mut m = SmpMemory::new();
        // Echo writes on, to the entry at $0000.
        m.dsp.write(0x6C, 0x00);
        while !m.cycles.is_multiple_of(SAMPLE_CYCLES) {
            m.idle();
        }
        m.dsp.echo_out = [Some(0x1234), Some(0x5678)];
        let sample = m.cycles + SAMPLE_CYCLES;
        while m.cycles < sample - ECHO_LEAD - 2 {
            m.idle();
        }
        // Reads in the cycles 8 and 7 before the sample, then the right half still to write.
        assert_eq!([m.read(0x0000), m.read(0x0000), m.ram[2]], [0, 0x34, 0]);
        // A read in the 6th.
        assert_eq!(m.read(0x0002), 0x78);
        assert_eq!(m.ram[..4], [0x34, 0x12, 0x78, 0x56]);
    }

    #[test]
    fn the_s_dsp_filters_what_the_s_smp_writes_to_the_echo_entry_before_it_reads_the_entry() {
        let mut m = SmpMemory::new();
        // Echo of one entry at $0000, fed back from the newest input to the FIR filter.
        for (reg, value) in [(0x0D, 0x7F), (0x7F, 0x7F), (0x6C, 0x00)] {
            m.dsp.write(reg, value);
        }
        // A sample, which the filter of the period after belongs to.
        while m.cycles < SAMPLE_CYCLES {
            m.idle();
        }
        // The left half's high byte, 15 cycles before the sample, then the right half's, 13
        // cycles before it.
        for (addr, cycles, fed) in [(0x0001, 15, true), (0x0003, 13, false)] {
            let sample = m.cycles + SAMPLE_CYCLES;
            while m.cycles < sample - cycles - 1 {
                m.idle();
            }
            m.write(addr, 0x40);
            let c = usize::from(addr / 2);
            assert_eq!(m.dsp.echo_out[c].is_some_and(|out| out != 0), fed, "{addr:04X}");
            while m.cycles < sample {
                m.idle();
            }
        }
    }

    #[test]
    fn a_loop_that_leaves_a_byte_changed_goes_on_as_it_would() {
        #[rustfmt::skip]
        let program = [
            0x8F, 0x10, 0xFA, 0x8F, 0x01, 0xF1, // timer 0 every 16 stages
            // $0206: count the iterations until timer 0 counts, then take two back, which
            // leaves the byte as an iteration that came before found it.
            0xAB, 0x30,       // INC $30
            0xE8, 0x00,       // MOV A,#0
            0x2E, 0xFD, 0x02, // CBNE $FD,$020F
            0x2F, 0xF7,       // BRA $0206
            0x8B, 0x30,       // DEC $30
            0x8B, 0x30,       // DEC $30
            0xE8, 0x00,       // MOV A,#0
            0x2F, 0xEF,       // BRA $0206
        ];
        run_alike(&mut apu(&program, &[]), 100, 4000, &[0]);
    }

    #[test]
    fn polling_loops_in_turn_go_by_in_the_vectors_of_those_before_them() {
        #[rustfmt::skip]
        let program = [
            0x8F, 0x10, 0xFA, 0x8F, 0x01, 0xF1, // timer 0 every 16 stages
            // $0206: more loops than are kept, each until timer 0 counts, of several lengths.
            0xE4, 0xFD,                         // MOV A,$FD
            0xF0, 0xFC,                         // BEQ $0206
            0xE4, 0x10, 0xE4, 0x11, 0xE4, 0xFD, // MOV A,$10; MOV A,$11; MOV A,$FD
            0xF0, 0xF8,                         // BEQ $020A
            0xD8, 0x12, 0xE4, 0xFD,             // MOV $12,X; MOV A,$FD
            0xF0, 0xFA,                         // BEQ $0212
            0xAB, 0x13, 0x8B, 0x13, 0xE4, 0xFD, // INC $13; DEC $13; MOV A,$FD
            0xF0, 0xF8,                         // BEQ $0218
            0xE4, 0xF4, 0xE4, 0xFD,             // MOV A,$F4; MOV A,$FD
            0xF0, 0xFA,                         // BEQ $0220
            0xE4, 0x14, 0xE4, 0xFD,             // MOV A,$14; MOV A,$FD
            0xF0, 0xFA,                         // BEQ $0226
            // $022C: one that reads a register of the S-DSP makes no polling loop.
            0xE4, 0xF3, 0xE4, 0xFD,             // MOV A,$F3; MOV A,$FD
            0xF0, 0xFA,                         // BEQ $022C
            0x2F, 0xD2,                         // BRA $0206
        ];
        let mut a = apu(&program, &[]);
        let mut most = 0;
        for port in 0..100 {
            run_alike(&mut a, 16, 4000, &[port]);
            let Poll { marks, rec, spare, .. } = &a.poll;
            most = most.max(marks.len());
            assert!(marks.len() + usize::from(rec.is_some()) + spare.len() <= POLL_LOOPS + 1, "{:?}", a.poll);
        }
        assert_eq!(most, POLL_LOOPS);
    }

    #[test]
    fn a_polling_loop_that_reads_the_echo_buffer_goes_on_as_it_changes() {
        #[rustfmt::skip]
        let program = [
            // Echo of one entry at $8000, fed back from the newest input to the FIR filter.
            0x8F, 0x6D, 0xF2, 0x8F, 0x80, 0xF3, // ESA
            0x8F, 0x7D, 0xF2, 0x8F, 0x00, 0xF3, // EDL
            0x8F, 0x0D, 0xF2, 0x8F, 0x7F, 0xF3, // EFB
            0x8F, 0x7F, 0xF2, 0x8F, 0x7F, 0xF3, // FIR7
            0x8F, 0x6C, 0xF2, 0x8F, 0x00, 0xF3, // FLG: echo writes
            // $021E: count the changes of a byte of the buffer.
            0xE5, 0x01, 0x80, // MOV A,!$8001
            0x64, 0x10,       // CMP A,$10
            0xF0, 0xF9,       // BEQ $021E
            0xC4, 0x10,       // MOV $10,A
            0xAB, 0x11,       // INC $11
            0x2F, 0xF3,       // BRA $021E
        ];
        let mut a = apu(&program, &[(0x8000, &[0x00, 0x40, 0x00, 0x40]), (0x0010, &[0x40])]);
        run_alike(&mut a, 100, 1000, &[0]);
        assert!(a.mem.ram[0x11] > 32, "the byte changes as the echo decays: {}", a.mem.ram[0x11]);
    }

    #[test]
    fn a_polling_loop_that_writes_the_sample_directory_goes_on_as_it_would() {
        #[rustfmt::skip]
        let program = [
            0x8F, 0x5D, 0xF2, 0x8F, 0x03, 0xF3, // DIR: $0300
            0x8F, 0x03, 0xF2, 0x8F, 0x10, 0xF3, // PITCHH of voice 0
            0x8F, 0x07, 0xF2, 0x8F, 0x7F, 0xF3, // GAIN of voice 0
            0x8F, 0x4C, 0xF2, 0x8F, 0x01, 0xF3, // KON: voice 0
            0x8F, 0x10, 0xFA, 0x8F, 0x01, 0xF1, // timer 0 every 16 stages
            // $021E: move the loop address of sample 0 for a while, until timer 0 counts.
            0xE8, 0x20,       // MOV A,#$20
            0xC5, 0x03, 0x03, // MOV !$0303,A
            0xE8, 0x10,       // MOV A,#$10
            0xC5, 0x03, 0x03, // MOV !$0303,A
            0xE8, 0x00,       // MOV A,#0
            0x2E, 0xFD, 0x02, // CBNE $FD,$022F
            0x2F, 0xEF,       // BRA $021E
            0x2F, 0xED,       // BRA $021E
        ];
        // Sample 0 at $1000 loops to $1000, or to $2000 while the loop moves it there.
        let mut a = apu(
            &program,
            &[(0x0300, &[0x00, 0x10, 0x00, 0x10]), (0x1000, &[0xC3, 0x11, 0x11]), (0x2000, &[0xC3, 0x77, 0x77])],
        );
        run_alike(&mut a, 300, 1000, &[0]);
    }
}
