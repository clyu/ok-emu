//! Breakpoints and the execution trace of the processor, on ok-debug's.
//!
//! RAM and the scratchpad are the same bytes in each segment of the address space, and RAM repeats
//! ([`canonical`]): a breakpoint on any address of a byte stops at accesses through the others.

use ok_debug::{Breakpoints, ExprEnv, Names, TraceRing};
use okps_core::system::PlayStation;
use okps_core::watch::{BusWatch, WatchHit, canonical};
use serde::Serialize;

pub use ok_debug::{BreakKind, Breakpoint};

/// What a breakpoint condition can name: the processor's registers, the line of the picture (V)
/// and the cycles since power-on, in the order of [`Env::reg`].
pub const NAMES: Names = Names {
    registers: &[
        ("ZERO", 0),
        ("AT", 1),
        ("V0", 2),
        ("V1", 3),
        ("A0", 4),
        ("A1", 5),
        ("A2", 6),
        ("A3", 7),
        ("T0", 8),
        ("T1", 9),
        ("T2", 10),
        ("T3", 11),
        ("T4", 12),
        ("T5", 13),
        ("T6", 14),
        ("T7", 15),
        ("S0", 16),
        ("S1", 17),
        ("S2", 18),
        ("S3", 19),
        ("S4", 20),
        ("S5", 21),
        ("S6", 22),
        ("S7", 23),
        ("T8", 24),
        ("T9", 25),
        ("K0", 26),
        ("K1", 27),
        ("GP", 28),
        ("SP", 29),
        ("FP", 30),
        ("RA", 31),
        ("HI", 32),
        ("LO", 33),
        ("PC", 34),
        ("SR", 35),
        ("CAUSE", 36),
        ("EPC", 37),
        ("V", 38),
        ("CYC", 39),
        ("CYCLES", 39),
    ],
    listed: "ZERO AT V0-V1 A0-A3 T0-T9 S0-S7 K0-K1 GP SP FP RA HI LO PC SR CAUSE EPC V CYCLES",
    address_mask: 0xFFFF_FFFF,
};

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakInfo {
    pub breakpoint: u32,
    pub kind: BreakKind,
    /// The next instruction's address.
    pub pc: u32,
    /// Address and value of the access that hit a read or write breakpoint; the processor stopped
    /// after the instruction that made it.
    pub addr: Option<u32>,
    pub value: Option<u32>,
    /// The line of the picture (at the access, for one).
    pub line: u32,
}

/// Registers and memory for conditions.
#[derive(Debug)]
pub struct Env<'a>(pub &'a PlayStation);

impl ExprEnv for Env<'_> {
    fn reg(&self, r: usize) -> i64 {
        let (cpu, bus) = (&self.0.cpu, &self.0.bus);
        match r {
            0..=31 => cpu.register(r).into(),
            32 => cpu.hi.into(),
            33 => cpu.lo.into(),
            34 => cpu.pc.into(),
            35 => cpu.cop0.sr.into(),
            36 => cpu.cop0.cause.into(),
            37 => cpu.cop0.epc.into(),
            38 => bus.gpu.video.line.into(),
            _ => bus.clock as i64,
        }
    }

    fn mem(&self, addr: u32) -> u8 {
        self.0.bus.peek(addr).unwrap_or(0)
    }
}

/// Breakpoints and trace state.
#[derive(Debug, Default)]
pub struct Debugger {
    breakpoints: Breakpoints,
    trace: TraceRing,
}

impl Debugger {
    /// Whether execution needs the loop that runs an instruction at a time.
    pub fn active(&self) -> bool {
        self.trace.tracing() || self.breakpoints.active()
    }

    pub fn add(&mut self, kind: BreakKind, start: u32, end: u32, condition: Option<&str>) -> Result<u32, String> {
        let (first, last) = (canonical(start), canonical(end));
        if first > last {
            return Err(format!("the range ${start:08X}-${end:08X} is empty"));
        }
        self.breakpoints.add(kind, first, last, condition, &NAMES)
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

    /// Forgets the address that execution resumes from, where an exec breakpoint would not stop.
    pub fn forget_resume(&mut self) {
        self.breakpoints.resume_pc = None;
    }

    /// What the bus is to watch for the enabled read and write breakpoints.
    pub fn bus_watch(&self) -> Option<BusWatch> {
        let mut watch = BusWatch::default();
        let mut any = false;
        for (start, end, read, write) in self.breakpoints.watched() {
            watch.add(start, end, read, write);
            any = true;
        }
        any.then_some(watch)
    }

    /// An exec breakpoint at the next instruction whose condition holds.
    pub fn check_exec(&mut self, console: &PlayStation) -> Option<BreakInfo> {
        let pc = console.cpu.pc;
        let b = self.breakpoints.hit_exec(canonical(pc), &Env(console))?;
        Some(BreakInfo {
            breakpoint: b.id,
            kind: b.kind,
            pc,
            addr: None,
            value: None,
            line: console.bus.gpu.video.line,
        })
    }

    /// A read or write breakpoint that one of the accesses matches, with its condition holding.
    pub fn check_accesses(&mut self, console: &PlayStation, hits: &[WatchHit]) -> Option<BreakInfo> {
        hits.iter().find_map(|hit| {
            (0..u32::from(hit.bytes)).find_map(|i| {
                let b = self.breakpoints.hit_access(canonical(hit.addr) + i, hit.write, &Env(console))?;
                Some(BreakInfo {
                    breakpoint: b.id,
                    kind: b.kind,
                    pc: console.cpu.pc,
                    addr: Some(hit.addr),
                    value: Some(hit.value),
                    line: hit.line.into(),
                })
            })
        })
    }

    /// Traces the last `capacity` instructions (0: none).
    pub fn set_trace(&mut self, capacity: usize) {
        self.trace.set(capacity);
    }

    pub fn tracing(&self) -> bool {
        self.trace.tracing()
    }

    /// Records the next instruction.
    pub fn record(&mut self, console: &PlayStation) {
        if self.trace.tracing() {
            self.trace.record(console.trace_line());
        }
    }

    /// The last `n` lines of the trace, oldest first.
    pub fn trace(&self, n: usize) -> Vec<String> {
        self.trace.last(n)
    }
}
