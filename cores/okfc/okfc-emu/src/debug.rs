//! Breakpoints and the execution trace of the NES's CPU, on ok-debug's.

use ok_debug::{Breakpoints, ExprEnv, Names, TraceRing};
use okfc_core::Nes;
use okfc_core::system::{BusWatch, PpuPosition, WatchHit};
use serde::Serialize;

pub use ok_debug::{BreakKind, Breakpoint};

/// What a breakpoint condition can name: the 6502's registers and the cycle count, in the
/// order of [`NesEnv::reg`].
pub const NAMES: Names = Names {
    registers: &[("A", 0), ("X", 1), ("Y", 2), ("S", 3), ("SP", 3), ("P", 4), ("PC", 5), ("CYC", 6), ("CYCLES", 6)],
    listed: "A X Y S P PC CYCLES",
    address_mask: 0xFFFF,
};

/// Why execution stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BreakInfo {
    pub breakpoint: u32,
    pub kind: BreakKind,
    pub pc: u16,
    /// Address and value of the access that triggered a read/write breakpoint.
    pub addr: Option<u16>,
    pub value: Option<u8>,
    /// Where the PPU was at that access. The CPU stops after the instruction that made it.
    pub ppu: Option<PpuPosition>,
}

/// Registers and memory for condition evaluation.
#[derive(Debug)]
pub struct NesEnv<'a>(pub &'a Nes);

impl ExprEnv for NesEnv<'_> {
    fn reg(&self, r: usize) -> i64 {
        let c = &self.0.cpu;
        match r {
            0 => i64::from(c.a),
            1 => i64::from(c.x),
            2 => i64::from(c.y),
            3 => i64::from(c.s),
            4 => i64::from(c.p),
            5 => i64::from(c.pc),
            _ => self.0.cycles() as i64,
        }
    }
    fn mem(&self, addr: u32) -> u8 {
        self.0.bus.peek(addr as u16)
    }
}

/// Breakpoints and trace state.
#[derive(Debug, Default)]
pub struct Debugger {
    breakpoints: Breakpoints,
    trace: TraceRing,
}

impl Debugger {
    /// Does execution need the instruction-by-instruction debug loop?
    pub fn active(&self) -> bool {
        self.trace.tracing() || self.breakpoints.active()
    }

    pub fn add(&mut self, kind: BreakKind, start: u16, end: u16, condition: Option<&str>) -> Result<u32, String> {
        self.breakpoints.add(kind, u32::from(start), u32::from(end), condition, &NAMES)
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

    /// Bus watchpoints needed by the enabled read/write breakpoints.
    pub fn bus_watch(&self) -> Option<BusWatch> {
        let mut w = BusWatch::default();
        let mut any = false;
        for (start, end, r, wr) in self.breakpoints.watched() {
            w.add(start as u16, end as u16, r, wr);
            any = true;
        }
        any.then_some(w)
    }

    /// Exec breakpoint at the current PC whose condition holds.
    pub fn check_exec(&mut self, nes: &Nes) -> Option<BreakInfo> {
        let pc = nes.cpu.pc;
        let b = self.breakpoints.hit_exec(u32::from(pc), &NesEnv(nes))?;
        Some(BreakInfo { breakpoint: b.id, kind: b.kind, pc, addr: None, value: None, ppu: None })
    }

    /// Match a bus watch hit against read/write breakpoints and their conditions.
    pub fn check_access(&mut self, nes: &Nes, hit: WatchHit) -> Option<BreakInfo> {
        let b = self.breakpoints.hit_access(u32::from(hit.addr), hit.write, &NesEnv(nes))?;
        Some(BreakInfo {
            breakpoint: b.id,
            kind: b.kind,
            pc: nes.cpu.pc,
            addr: Some(hit.addr),
            value: Some(hit.value),
            ppu: Some(hit.ppu),
        })
    }

    /// Enable tracing of the last `capacity` instructions (0 disables).
    pub fn set_trace(&mut self, capacity: usize) {
        self.trace.set(capacity);
    }

    pub fn tracing(&self) -> bool {
        self.trace.tracing()
    }

    pub fn record(&mut self, line: String) {
        self.trace.record(line);
    }

    /// The last `n` trace lines, oldest first.
    pub fn trace(&self, n: usize) -> Vec<String> {
        self.trace.last(n)
    }
}
