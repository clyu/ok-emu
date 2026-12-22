//! The SPC700 of the S-SMP, cycle by cycle: every call of [`SmpBus`] is one cycle, a read,
//! a write, or a cycle without an access.
//!
//! The S-CPU runs ahead of the S-SMP and has it catch up to the moment of each access to the
//! ports between them, which may fall inside an instruction. So [`Spc700::run`] stops
//! between any two cycles: the instruction is cut short, its registers go back to where it
//! started, and the reads it made are kept; the next run executes it again from the start,
//! taking those reads (and skipping its cycles done) without the bus, and goes on from there.
//! An instruction depends on nothing but its registers and what it reads, so it does the
//! same as if it had not stopped. One that the run has room for runs without this
//! bookkeeping.
//!
//! At an access to the ports, the S-SMP may go on to the end of its instruction instead
//! ([`Spc700::run_past`]), as long as no access of it past the S-CPU's moment is one the S-CPU
//! may see or be seen by ([`SmpBus::shared`]); it stops before such an access. The S-CPU then
//! sees nothing of the rest, which runs once rather than cut and run again. A bus that runs it
//! further ahead of the S-CPU has it stop before such an access wherever it comes
//! ([`SmpBus::AHEAD`]).
//!
//! The order and addresses of each instruction's cycles, its dummy reads among them, follow
//! the SingleStepTests SPC700 vectors (tests/single_step_spc700.rs).
//!
//! After each jump back, the bus may have the processor go past cycles at once
//! ([`SmpBus::looped`]): those of iterations of a loop that would only take time.

mod exec;

use serde::{Deserialize, Serialize};

/// Status flags (PSW).
pub mod flags {
    pub const C: u8 = 0x01;
    pub const Z: u8 = 0x02;
    pub const I: u8 = 0x04;
    pub const H: u8 = 0x08;
    pub const B: u8 = 0x10;
    /// Direct page at $0100.
    pub const P: u8 = 0x20;
    pub const V: u8 = 0x40;
    pub const N: u8 = 0x80;
}

/// The processor's bus. Each call of `read`, `write` and `idle` is one cycle: the run's cycle
/// `at`, from 1. A bus that only looks at it where it matters leaves the other cycles nothing to
/// count: in the code of an instruction it is a constant past the instruction's start.
pub trait SmpBus {
    fn read(&mut self, at: u64, addr: u16) -> u8;
    fn write(&mut self, at: u64, addr: u16, value: u8);
    /// A cycle without an access.
    fn idle(&mut self, at: u64);

    /// An instruction has jumped back in cycle `at`, to the head of a loop perhaps, and left the
    /// registers at `r`, with `left` cycles of the run to go: the cycles that the bus has had
    /// pass at once (as many iterations of the loop would have, which change nothing but the
    /// time), at most `left`, the registers staying as they are; or `None` to have the run end
    /// here.
    fn looped(&mut self, r: &Regs, at: u64, left: u64) -> Option<u64> {
        let _ = (r, at, left);
        Some(0)
    }

    /// Whether an access to `addr` (a write if `write`) may show to what runs beside the
    /// processor, or see what it does: a run that may go past its end ([`Spc700::run_past`])
    /// stops before such an access past it. All of them, unless the bus says otherwise.
    fn shared(&self, addr: u16, write: bool) -> bool {
        let _ = (addr, write);
        true
    }

    /// The run goes ahead of what runs beside the processor: it stops before a shared access
    /// wherever it comes, inside the instruction, not only past its cycles. Each instruction
    /// then runs through the [`Gate`].
    const AHEAD: bool = false;
}

/// The cycles of an instruction, one after another, each a call: the [`Whole`] or the [`Gate`].
trait Cycles {
    fn read(&mut self, addr: u16) -> u8;
    fn write(&mut self, addr: u16, value: u8);
    /// A cycle without an access.
    fn idle(&mut self);
}

/// The registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Regs {
    pub a: u8,
    pub x: u8,
    pub y: u8,
    pub sp: u8,
    pub psw: u8,
    pub pc: u16,
    /// SLEEP or STOP executed: the processor only waits from then on.
    pub stopped: bool,
}

/// Reads an instruction makes, at most.
const MAX_READS: usize = 8;

/// Cycles an instruction takes, at most: DIV's.
const MAX_CYCLES: u64 = 12;

/// An instruction stopped part of the way: its registers at the start, how many of its cycles
/// are done, and the values of its reads among them (0 past them, whatever ran before).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Partial {
    pub start: Regs,
    pub cycles: u8,
    pub reads: [u8; MAX_READS],
}

/// The processor.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Spc700 {
    pub r: Regs,
    /// The instruction that a run stopped inside.
    pub partial: Option<Partial>,
}

/// The bus as an instruction sees it while [`Spc700::run`] runs it, when it is one that a run
/// stopped inside or the run may end inside: cycles it has done before are replayed, cycles
/// past the run's end do nothing.
struct Gate<'a, B: SmpBus> {
    bus: &'a mut B,
    /// The run's cycles so far.
    at: u64,
    /// Cycles the run may still take.
    left: u64,
    /// Cycles it may take past those, for accesses that are not shared ([`SmpBus::shared`]).
    slack: u64,
    /// Cycles of this instruction that an earlier run did, and the values of its reads.
    replay: u8,
    replay_reads: [u8; MAX_READS],
    /// This instruction's cycles and reads so far.
    cycle: u8,
    reads: [u8; MAX_READS],
    read_count: usize,
    /// The first of its cycles that the run's end cut.
    cut_at: Option<u8>,
}

impl<B: SmpBus> Gate<'_, B> {
    /// Whether this cycle is done for real; replayed and cut ones are not. Past the run's
    /// cycles, `shared` tells whether the cycle's access is shared.
    fn real(&mut self, shared: impl FnOnce(&B) -> bool) -> bool {
        let i = self.cycle;
        self.cycle = self.cycle.saturating_add(1);
        if i < self.replay || self.cut_at.is_some() {
            return false;
        }
        if self.left > 0 {
            if B::AHEAD && shared(self.bus) {
                self.cut_at = Some(i);
                return false;
            }
            self.left -= 1;
            self.at += 1;
            return true;
        }
        if self.slack > 0 && !shared(self.bus) {
            self.slack -= 1;
            self.at += 1;
            return true;
        }
        self.cut_at = Some(i);
        false
    }
}

impl<B: SmpBus> Cycles for Gate<'_, B> {
    fn read(&mut self, addr: u16) -> u8 {
        let replayed = self.cycle < self.replay;
        let n = self.read_count;
        let v = if self.real(|b| b.shared(addr, false)) {
            self.bus.read(self.at, addr)
        } else if replayed {
            self.replay_reads[n]
        } else {
            0
        };
        if n < MAX_READS {
            self.reads[n] = v;
            self.read_count += 1;
        }
        v
    }

    fn write(&mut self, addr: u16, value: u8) {
        if self.real(|b| b.shared(addr, true)) {
            self.bus.write(self.at, addr, value);
        }
    }

    fn idle(&mut self) {
        if self.real(|_| false) {
            self.bus.idle(self.at);
        }
    }
}

/// The bus as an instruction sees it while [`Spc700::run`] runs it whole: from its start,
/// with room for all its cycles, as nearly all instructions run. Each cycle goes to the bus,
/// counted, without the [`Gate`]'s tests, which took 1.8% of Star Fox's cycles and 2.6% of
/// its instructions.
struct Whole<'a, B: SmpBus> {
    bus: &'a mut B,
    /// The run's cycles so far.
    at: u64,
}

impl<B: SmpBus> Cycles for Whole<'_, B> {
    #[inline(always)]
    fn read(&mut self, addr: u16) -> u8 {
        self.at += 1;
        self.bus.read(self.at, addr)
    }

    #[inline(always)]
    fn write(&mut self, addr: u16, value: u8) {
        self.at += 1;
        self.bus.write(self.at, addr, value);
    }

    #[inline(always)]
    fn idle(&mut self) {
        self.at += 1;
        self.bus.idle(self.at);
    }
}

impl Spc700 {
    /// Power-on or reset: the program counter from the reset vector.
    pub fn reset(&mut self, bus: &mut impl SmpBus) {
        self.partial = None;
        self.r = Regs { a: 0, x: 0, y: 0, sp: 0xEF, psw: flags::Z, pc: 0, stopped: false };
        let lo = bus.read(1, 0xFFFE);
        let hi = bus.read(2, 0xFFFF);
        self.r.pc = u16::from_le_bytes([lo, hi]);
    }

    /// Run for `cycles` cycles, stopping inside an instruction if they end there.
    pub fn run(&mut self, bus: &mut impl SmpBus, cycles: u64) {
        self.run_for(bus, cycles, u64::MAX, 0);
    }

    /// Run for `cycles` cycles, then on to the end of the instruction they end inside, by
    /// `slack` cycles at most, unless an access of it past them is shared ([`SmpBus::shared`]):
    /// it stops before that access instead, inside the instruction. Returns the cycles run.
    pub fn run_past(&mut self, bus: &mut impl SmpBus, cycles: u64, slack: u64) -> u64 {
        self.run_for(bus, cycles, u64::MAX, slack)
    }

    /// Run one whole instruction (the rest of a stopped one), or a pair of waiting cycles
    /// while stopped.
    pub fn step(&mut self, bus: &mut impl SmpBus) {
        self.run_for(bus, u64::MAX, 1, 0);
    }

    /// Run until `cycles` cycles or `instructions` instructions have run, or the bus ends the
    /// run after a jump back ([`SmpBus::looped`]), or for a bus that runs ahead, before a
    /// shared access ([`SmpBus::AHEAD`]); past `cycles`, on as [`Spc700::run_past`] does with
    /// `slack`. Returns the cycles run.
    pub fn run_for<B: SmpBus>(&mut self, bus: &mut B, cycles: u64, instructions: u64, slack: u64) -> u64 {
        let mut gate = Gate {
            bus,
            at: 0,
            left: cycles,
            slack,
            replay: 0,
            replay_reads: [0; MAX_READS],
            cycle: 0,
            reads: [0; MAX_READS],
            read_count: 0,
            cut_at: None,
        };
        let mut done = 0;
        while gate.left > 0 && done < instructions {
            // Only the program counter is kept of an instruction run whole. A copy of all the
            // registers, which the instruction before has just written a byte at a time, was
            // read as wider words, which waited for those writes: a fifth of the time of
            // `Apu::run_until`, where this loop runs, went to that read, and games took
            // 0.5-1.2% more cycles.
            let mut start_pc = self.r.pc;
            if self.partial.is_none() && gate.left >= MAX_CYCLES && !B::AHEAD {
                let mut whole = Whole { bus: &mut *gate.bus, at: gate.at };
                self.instruction(&mut whole);
                gate.left -= whole.at - gate.at;
                gate.at = whole.at;
            } else {
                let start = match self.partial.take() {
                    Some(p) => {
                        self.r = p.start;
                        gate.replay = p.cycles;
                        gate.replay_reads = p.reads;
                        p.start
                    }
                    None => {
                        gate.replay = 0;
                        self.r
                    }
                };
                start_pc = start.pc;
                gate.cycle = 0;
                gate.read_count = 0;
                self.instruction(&mut gate);
                if let Some(cycles) = gate.cut_at {
                    // The reads past this instruction's hold those of the ones before.
                    let mut reads = [0; MAX_READS];
                    reads[..gate.read_count].copy_from_slice(&gate.reads[..gate.read_count]);
                    self.partial = Some(Partial { start, cycles, reads });
                    self.r = start;
                    return gate.at;
                }
            }
            done += 1;
            if self.r.pc < start_pc {
                match gate.bus.looped(&self.r, gate.at, gate.left) {
                    Some(passed) => {
                        gate.left -= passed;
                        gate.at += passed;
                    }
                    None => break,
                }
            }
        }
        gate.at
    }

    /// One instruction, or a pair of waiting cycles while stopped. It and
    /// [`Spc700::execute`] are inlined into the loop of [`Spc700::run_for`], once for the
    /// instructions run whole and once for those run through the [`Gate`].
    #[inline(always)]
    fn instruction(&mut self, bus: &mut impl Cycles) {
        if self.r.stopped {
            bus.read(self.r.pc);
            bus.idle();
            return;
        }
        let op = self.fetch(bus);
        self.execute(bus, op);
    }
}
