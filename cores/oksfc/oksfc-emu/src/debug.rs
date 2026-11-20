//! Breakpoints and the execution trace of the S-CPU and of the SA-1, on ok-debug's.
//!
//! Addresses are 24 bits, of the processor's space. Those of the first 8 KiB of WRAM in the
//! S-CPU's system banks are the same bytes as in bank $7E ([`canonical`]), and those of I-RAM
//! in the SA-1's the same as at $00:3000-$37FF ([`sa1::canonical`]): a breakpoint on either
//! stops at accesses through the other, and an exec breakpoint at code run from either.

use ok_debug::{Breakpoints, ExprEnv, Names, TraceRing};
use oksfc_core::Snes;
use oksfc_core::cpu::Cpu;
use oksfc_core::sa1::{self, Sa1Hit, Sa1Step, Sa1Watch};
use oksfc_core::watch::{BusWatch, WatchHit, canonical};
use serde::{Deserialize, Serialize};

pub use ok_debug::{BreakKind, Breakpoint};

/// What a breakpoint condition can name: the 65816's registers, where the picture is (V the
/// line, H the master cycle in it) and the master cycles since power-on, in the order of
/// [`SnesEnv::reg`]; for the SA-1, its own, and where the picture was as it started the
/// instruction or made the access ([`Sa1Env`]).
pub const NAMES: Names = Names {
    registers: &[
        ("A", 0),
        ("C", 0),
        ("X", 1),
        ("Y", 2),
        ("S", 3),
        ("SP", 3),
        ("D", 4),
        ("DB", 5),
        ("DBR", 5),
        ("PB", 6),
        ("PBR", 6),
        ("PC", 7),
        ("P", 8),
        ("E", 9),
        ("V", 10),
        ("H", 11),
        ("CYC", 12),
        ("CYCLES", 12),
    ],
    listed: "A X Y S D DB PB PC P E V H CYCLES",
    address_mask: 0xFF_FFFF,
};

/// A processor that breakpoints are on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Processor {
    /// The S-CPU.
    #[default]
    Cpu,
    /// The SA-1, on a cartridge with one.
    Sa1,
}

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakInfo {
    pub breakpoint: u32,
    pub kind: BreakKind,
    /// The processor whose breakpoint it is.
    pub processor: Processor,
    /// Its next instruction's address (24 bits).
    pub pc: u32,
    /// Address and value of the access that hit a read or write breakpoint; the processor
    /// stopped after the instruction that made it.
    pub addr: Option<u32>,
    pub value: Option<u8>,
    /// Where the picture was: the line, and the master cycle in it (at the access, for one).
    pub v: u16,
    pub h: u64,
    /// The SA-1 met the breakpoint as an instruction of the S-CPU had it catch up, which
    /// needed it to run on to the instruction's end: `pc` and the picture are where it met it.
    pub ran_on: bool,
}

/// A 65816's register that [`NAMES`] numbers `r` (up to E).
fn register(c: &Cpu, r: usize) -> i64 {
    match r {
        0 => i64::from(c.a),
        1 => i64::from(c.x),
        2 => i64::from(c.y),
        3 => i64::from(c.s),
        4 => i64::from(c.d),
        5 => i64::from(c.db),
        6 => i64::from(c.pb),
        7 => i64::from(c.pc),
        8 => i64::from(c.p),
        _ => i64::from(c.e),
    }
}

/// Registers and memory for conditions.
#[derive(Debug)]
pub struct SnesEnv<'a>(pub &'a Snes);

impl ExprEnv for SnesEnv<'_> {
    fn reg(&self, r: usize) -> i64 {
        let b = &self.0.bus;
        match r {
            10 => i64::from(b.v),
            11 => b.hcycle() as i64,
            12 => b.clock as i64,
            _ => register(&self.0.cpu, r),
        }
    }

    fn mem(&self, addr: u32) -> u8 {
        self.0.bus.peek(addr & 0xFF_FFFF)
    }
}

/// The SA-1's registers as it met `hit`, where the picture was and the master cycles since
/// power-on then, and its memory now, for the conditions of its breakpoints.
#[derive(Debug)]
pub struct Sa1Env<'a>(pub &'a Snes, pub &'a Sa1Hit);

impl ExprEnv for Sa1Env<'_> {
    fn reg(&self, r: usize) -> i64 {
        let hit = self.1;
        match r {
            10 => i64::from(hit.v),
            11 => hit.h as i64,
            12 => hit.clock as i64,
            _ => register(&hit.cpu, r),
        }
    }

    fn mem(&self, addr: u32) -> u8 {
        self.0.bus.sa1_space_peek(addr & 0xFF_FFFF).unwrap_or(0)
    }
}

/// The processors whose instructions a trace records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Traced {
    /// The S-CPU.
    #[default]
    Cpu,
    /// The SA-1, on a cartridge with one.
    Sa1,
    /// Both, in the order in which their instructions started.
    Both,
}

impl Traced {
    pub fn cpu(self) -> bool {
        self != Traced::Sa1
    }

    pub fn sa1(self) -> bool {
        self != Traced::Cpu
    }
}

/// Breakpoints and trace state.
#[derive(Debug, Default)]
pub struct Debugger {
    breakpoints: Breakpoints,
    /// The SA-1's, numbered with the S-CPU's.
    sa1_breakpoints: Breakpoints,
    trace: TraceRing,
    traced: Traced,
}

impl Debugger {
    /// Whether execution needs the loop that runs an instruction at a time.
    pub fn active(&self) -> bool {
        self.trace.tracing() || self.breakpoints.active() || self.sa1_breakpoints.active()
    }

    pub fn add(
        &mut self,
        processor: Processor,
        kind: BreakKind,
        start: u32,
        end: u32,
        condition: Option<&str>,
    ) -> Result<u32, String> {
        let (list, others, canonical): (_, _, fn(u32) -> u32) = match processor {
            Processor::Cpu => (&mut self.breakpoints, &mut self.sa1_breakpoints, canonical),
            Processor::Sa1 => (&mut self.sa1_breakpoints, &mut self.breakpoints, sa1::canonical),
        };
        let (start, end) = (canonical(start), canonical(end));
        if start > end {
            return Err(format!("the range ${start:06X}-${end:06X} is empty"));
        }
        let id = list.add(kind, start, end, condition, &NAMES)?;
        others.number_after(id);
        Ok(id)
    }

    pub fn remove(&mut self, id: u32) -> bool {
        self.breakpoints.remove(id) || self.sa1_breakpoints.remove(id)
    }

    pub fn set_enabled(&mut self, id: u32, enabled: bool) -> bool {
        self.breakpoints.set_enabled(id, enabled) || self.sa1_breakpoints.set_enabled(id, enabled)
    }

    /// The breakpoints of both processors, by number.
    pub fn list(&self) -> Vec<(Processor, &Breakpoint)> {
        let cpu = self.breakpoints.list().iter().map(|b| (Processor::Cpu, b));
        let mut all: Vec<_> = cpu.chain(self.sa1_breakpoints.list().iter().map(|b| (Processor::Sa1, b))).collect();
        all.sort_by_key(|(_, b)| b.id);
        all
    }

    /// Forget the PC that `processor` resumes from, where an exec breakpoint would not stop.
    /// The S-CPU's is forgotten at its next instruction anyway; the SA-1's only at its next
    /// breakpoint, as only those are checked.
    pub fn forget_resume(&mut self, processor: Processor) {
        match processor {
            Processor::Cpu => self.breakpoints.resume_pc = None,
            Processor::Sa1 => self.sa1_breakpoints.resume_pc = None,
        }
    }

    /// What the bus is to watch for the enabled read and write breakpoints.
    pub fn bus_watch(&self) -> Option<BusWatch> {
        let mut w = BusWatch::default();
        let mut any = false;
        for (start, end, read, write) in self.breakpoints.watched() {
            w.add(start, end, read, write);
            any = true;
        }
        any.then_some(w)
    }

    /// What the SA-1 is to watch for its enabled breakpoints.
    pub fn sa1_watch(&self) -> Option<Sa1Watch> {
        let mut w = Sa1Watch::default();
        let mut any = false;
        for b in self.sa1_breakpoints.list().iter().filter(|b| b.enabled) {
            match b.kind.accesses() {
                None => w.add_exec(b.start, b.end),
                Some((read, write)) => w.add_access(b.start, b.end, read, write),
            }
            any = true;
        }
        any.then_some(w)
    }

    /// An exec breakpoint at the next instruction whose condition holds.
    pub fn check_exec(&mut self, snes: &Snes) -> Option<BreakInfo> {
        let pc = snes.cpu.pc24();
        let b = self.breakpoints.hit_exec(canonical(pc), &SnesEnv(snes))?;
        let (v, h) = (snes.bus.v, snes.bus.hcycle());
        Some(BreakInfo {
            breakpoint: b.id,
            kind: b.kind,
            processor: Processor::Cpu,
            pc,
            addr: None,
            value: None,
            v,
            h,
            ran_on: false,
        })
    }

    /// A read or write breakpoint that `hit` matches, with its condition holding.
    pub fn check_access(&mut self, snes: &Snes, hit: WatchHit) -> Option<BreakInfo> {
        let b = self.breakpoints.hit_access(canonical(hit.addr), hit.write, &SnesEnv(snes))?;
        Some(BreakInfo {
            breakpoint: b.id,
            kind: b.kind,
            processor: Processor::Cpu,
            pc: snes.cpu.pc24(),
            addr: Some(hit.addr),
            value: Some(hit.value),
            v: hit.v,
            h: hit.h,
            ran_on: false,
        })
    }

    /// The SA-1's breakpoint that `hit` is, with its condition holding; `ran_on`: the SA-1
    /// went on past it, as an instruction of the S-CPU needed ([`BreakInfo::ran_on`]).
    pub fn check_sa1(&mut self, snes: &Snes, hit: &Sa1Hit, ran_on: bool) -> Option<BreakInfo> {
        let env = Sa1Env(snes, hit);
        let b = match hit.access {
            None => self.sa1_breakpoints.hit_exec(sa1::canonical(hit.cpu.pc24()), &env)?,
            Some(a) => self.sa1_breakpoints.hit_access(sa1::canonical(a.addr), a.write, &env)?,
        };
        let (breakpoint, kind) = (b.id, b.kind);
        if ran_on {
            // Not where execution resumes from.
            self.sa1_breakpoints.resume_pc = None;
        }
        Some(BreakInfo {
            breakpoint,
            kind,
            processor: Processor::Sa1,
            pc: hit.cpu.pc24(),
            addr: hit.access.map(|a| a.addr),
            value: hit.access.map(|a| a.value),
            v: hit.v,
            h: hit.h,
            ran_on,
        })
    }

    /// Trace the last `capacity` instructions of `traced` (0: none); the console is to note
    /// the SA-1's ([`crate::Emulator::set_trace`]).
    pub(crate) fn set_trace(&mut self, capacity: usize, traced: Traced) {
        self.trace.set(capacity);
        self.traced = traced;
    }

    pub fn tracing(&self) -> bool {
        self.trace.tracing()
    }

    /// The processors traced, if any.
    pub fn traced(&self) -> Option<Traced> {
        self.tracing().then_some(self.traced)
    }

    /// Record the S-CPU's next instruction.
    pub fn record(&mut self, snes: &Snes) {
        let line = snes.trace_line();
        self.trace.record(if self.traced.sa1() { format!("cpu {line}") } else { line });
    }

    /// Record instructions that the SA-1 ran.
    pub fn record_sa1(&mut self, steps: impl Iterator<Item = Sa1Step>) {
        for s in steps {
            self.trace.record(format!("sa1 {}", s.cpu.trace_line(&s.op, s.v, s.h)));
        }
    }

    /// The last `n` lines of the trace, oldest first.
    pub fn trace(&self, n: usize) -> Vec<String> {
        self.trace.last(n)
    }
}
