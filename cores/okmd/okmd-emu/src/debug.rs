//! Breakpoints and the execution trace of the 68000, on ok-debug's.
//!
//! Addresses are 24 bits. Those of work RAM's repetitions are the same bytes as in its last,
//! at $FF0000 ([`canonical`]): a breakpoint on any stops at accesses through the others.

use ok_debug::{Breakpoints, ExprEnv, Names, TraceRing};
use okmd_core::system::MegaDrive;
use okmd_core::watch::{BusWatch, WatchHit, canonical};
use serde::Serialize;

pub use ok_debug::{BreakKind, Breakpoint};

/// What a breakpoint condition can name: the 68000's registers, the line of the picture (V) and
/// the 68000's cycles since power-on, in the order of [`Env::reg`].
pub const NAMES: Names = Names {
    registers: &[
        ("D0", 0),
        ("D1", 1),
        ("D2", 2),
        ("D3", 3),
        ("D4", 4),
        ("D5", 5),
        ("D6", 6),
        ("D7", 7),
        ("A0", 8),
        ("A1", 9),
        ("A2", 10),
        ("A3", 11),
        ("A4", 12),
        ("A5", 13),
        ("A6", 14),
        ("A7", 15),
        ("SP", 15),
        ("USP", 16),
        ("SSP", 17),
        ("PC", 18),
        ("SR", 19),
        ("V", 20),
        ("CYC", 21),
        ("CYCLES", 21),
    ],
    listed: "D0-D7 A0-A7 SP USP SSP PC SR V CYCLES",
    address_mask: 0xFF_FFFF,
};

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakInfo {
    pub breakpoint: u32,
    pub kind: BreakKind,
    /// The next instruction's address.
    pub pc: u32,
    /// Address and value (a byte or a word) of the access that hit a read or write breakpoint; the
    /// 68000 stopped after the instruction that made it.
    pub addr: Option<u32>,
    pub value: Option<u16>,
    /// The line of the picture (at the access, for one).
    pub line: u16,
}

/// Registers and memory for conditions.
#[derive(Debug)]
pub struct Env<'a>(pub &'a MegaDrive);

impl ExprEnv for Env<'_> {
    fn reg(&self, r: usize) -> i64 {
        let regs = &self.0.cpu.regs;
        match r {
            0..=7 => i64::from(regs.d[r]),
            8..=15 => i64::from(regs.a[r - 8]),
            16 => i64::from(regs.usp()),
            17 => i64::from(regs.ssp()),
            18 => i64::from(regs.pc & 0xFF_FFFF),
            19 => i64::from(regs.sr()),
            20 => i64::from(self.0.bus.vdp.line),
            _ => self.0.bus.clock as i64,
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
            return Err(format!("the range ${start:06X}-${end:06X} is empty"));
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

    /// Forget the address that execution resumes from, where an exec breakpoint would not stop.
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
    pub fn check_exec(&mut self, console: &MegaDrive) -> Option<BreakInfo> {
        let pc = console.cpu.regs.pc & 0xFF_FFFF;
        let b = self.breakpoints.hit_exec(canonical(pc), &Env(console))?;
        Some(BreakInfo { breakpoint: b.id, kind: b.kind, pc, addr: None, value: None, line: console.bus.vdp.line })
    }

    /// A read or write breakpoint that one of the accesses matches, with its condition holding.
    pub fn check_accesses(&mut self, console: &MegaDrive, hits: &[WatchHit]) -> Option<BreakInfo> {
        hits.iter().find_map(|hit| {
            (0..u32::from(hit.bytes)).find_map(|i| {
                let b = self.breakpoints.hit_access(canonical(hit.addr + i), hit.write, &Env(console))?;
                Some(BreakInfo {
                    breakpoint: b.id,
                    kind: b.kind,
                    pc: console.cpu.regs.pc & 0xFF_FFFF,
                    addr: Some(hit.addr),
                    value: Some(hit.value),
                    line: hit.line,
                })
            })
        })
    }

    /// Trace the last `capacity` instructions (0: none).
    pub fn set_trace(&mut self, capacity: usize) {
        self.trace.set(capacity);
    }

    pub fn tracing(&self) -> bool {
        self.trace.tracing()
    }

    /// Record the next instruction.
    pub fn record(&mut self, console: &MegaDrive) {
        if self.trace.tracing() {
            self.trace.record(console.trace_line());
        }
    }

    /// The last `n` lines of the trace, oldest first.
    pub fn trace(&self, n: usize) -> Vec<String> {
        self.trace.last(n)
    }
}
