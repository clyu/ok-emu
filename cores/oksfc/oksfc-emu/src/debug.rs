//! Breakpoints of the S-CPU and the execution trace of the S-CPU and the SA-1, on
//! ok-debug's.
//!
//! Addresses are 24 bits. Those of the first 8 KiB of WRAM in the system banks are the same
//! bytes as in bank $7E ([`canonical`]): a breakpoint on either stops at accesses through the
//! other, and an exec breakpoint at code run from either.

use ok_debug::{Breakpoints, ExprEnv, Names, TraceRing};
use oksfc_core::Snes;
use oksfc_core::sa1::Sa1Step;
use oksfc_core::watch::{BusWatch, WatchHit, canonical};
use serde::{Deserialize, Serialize};

pub use ok_debug::{BreakKind, Breakpoint};

/// What a breakpoint condition can name: the 65816's registers, where the picture is (V the
/// line, H the master cycle in it) and the master cycles since power-on, in the order of
/// [`SnesEnv::reg`].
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

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakInfo {
    pub breakpoint: u32,
    pub kind: BreakKind,
    /// The next instruction's address (24 bits).
    pub pc: u32,
    /// Address and value of the access that hit a read or write breakpoint; the processor
    /// stopped after the instruction that made it.
    pub addr: Option<u32>,
    pub value: Option<u8>,
    /// Where the picture was: the line, and the master cycle in it (at the access, for one).
    pub v: u16,
    pub h: u64,
}

/// Registers and memory for conditions.
#[derive(Debug)]
pub struct SnesEnv<'a>(pub &'a Snes);

impl ExprEnv for SnesEnv<'_> {
    fn reg(&self, r: usize) -> i64 {
        let (c, b) = (&self.0.cpu, &self.0.bus);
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
            9 => i64::from(c.e),
            10 => i64::from(b.v),
            11 => b.hcycle() as i64,
            _ => b.clock as i64,
        }
    }

    fn mem(&self, addr: u32) -> u8 {
        self.0.bus.peek(addr & 0xFF_FFFF)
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
    trace: TraceRing,
    traced: Traced,
}

impl Debugger {
    /// Whether execution needs the loop that runs an instruction at a time.
    pub fn active(&self) -> bool {
        self.trace.tracing() || self.breakpoints.active()
    }

    pub fn add(&mut self, kind: BreakKind, start: u32, end: u32, condition: Option<&str>) -> Result<u32, String> {
        let (start, end) = (canonical(start), canonical(end));
        if start > end {
            return Err(format!("the range ${start:06X}-${end:06X} is empty"));
        }
        self.breakpoints.add(kind, start, end, condition, &NAMES)
    }

    pub fn remove(&mut self, id: u32) -> bool {
        self.breakpoints.remove(id)
    }

    pub fn set_enabled(&mut self, id: u32, enabled: bool) -> bool {
        self.breakpoints.set_enabled(id, enabled)
    }

    pub fn list(&self) -> &[Breakpoint] {
        self.breakpoints.list()
    }

    /// Forget the PC that execution resumes from, where an exec breakpoint would not stop.
    pub fn forget_resume(&mut self) {
        self.breakpoints.resume_pc = None;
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

    /// An exec breakpoint at the next instruction whose condition holds.
    pub fn check_exec(&mut self, snes: &Snes) -> Option<BreakInfo> {
        let pc = snes.cpu.pc24();
        let b = self.breakpoints.hit_exec(canonical(pc), &SnesEnv(snes))?;
        let (v, h) = (snes.bus.v, snes.bus.hcycle());
        Some(BreakInfo { breakpoint: b.id, kind: b.kind, pc, addr: None, value: None, v, h })
    }

    /// A read or write breakpoint that `hit` matches, with its condition holding.
    pub fn check_access(&mut self, snes: &Snes, hit: WatchHit) -> Option<BreakInfo> {
        let b = self.breakpoints.hit_access(canonical(hit.addr), hit.write, &SnesEnv(snes))?;
        Some(BreakInfo {
            breakpoint: b.id,
            kind: b.kind,
            pc: snes.cpu.pc24(),
            addr: Some(hit.addr),
            value: Some(hit.value),
            v: hit.v,
            h: hit.h,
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
