//! Breakpoints and the execution trace.

use std::collections::VecDeque;

use okfc_core::Nes;
use okfc_core::system::{BusWatch, PpuPosition, WatchHit};
use serde::{Deserialize, Serialize};

use crate::expr::{Expr, ExprEnv, Reg};

/// What a breakpoint reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BreakKind {
    /// Instruction fetch at the address.
    Exec,
    /// CPU read.
    Read,
    /// CPU write.
    Write,
    /// CPU read or write.
    Access,
}

/// A breakpoint over the CPU address range `[start, end]`.
#[derive(Debug, Clone, Serialize)]
pub struct Breakpoint {
    pub id: u32,
    pub kind: BreakKind,
    pub start: u16,
    pub end: u16,
    #[serde(serialize_with = "ser_expr")]
    pub condition: Option<Expr>,
    pub enabled: bool,
    pub hits: u64,
}

fn ser_expr<S: serde::Serializer>(e: &Option<Expr>, s: S) -> Result<S::Ok, S::Error> {
    match e {
        Some(e) => s.serialize_some(&e.to_string()),
        None => s.serialize_none(),
    }
}

impl Breakpoint {
    fn covers(&self, addr: u16) -> bool {
        self.enabled && (self.start..=self.end).contains(&addr)
    }
}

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
    fn reg(&self, r: Reg) -> i64 {
        let c = &self.0.cpu;
        match r {
            Reg::A => i64::from(c.a),
            Reg::X => i64::from(c.x),
            Reg::Y => i64::from(c.y),
            Reg::S => i64::from(c.s),
            Reg::P => i64::from(c.p),
            Reg::Pc => i64::from(c.pc),
            Reg::Cycles => self.0.cycles() as i64,
        }
    }
    fn mem(&self, addr: u16) -> u8 {
        self.0.bus.peek(addr)
    }
}

/// Breakpoints and trace state.
#[derive(Debug, Default)]
pub struct Debugger {
    breakpoints: Vec<Breakpoint>,
    next_id: u32,
    trace: Option<VecDeque<String>>,
    trace_capacity: usize,
    /// Don't stop on an exec breakpoint at this PC once (resuming from it).
    pub resume_pc: Option<u16>,
}

impl Debugger {
    /// Does execution need the instruction-by-instruction debug loop?
    pub fn active(&self) -> bool {
        self.trace.is_some() || self.breakpoints.iter().any(|b| b.enabled)
    }

    pub fn add(&mut self, kind: BreakKind, start: u16, end: u16, condition: Option<&str>) -> Result<u32, String> {
        let condition = condition.filter(|c| !c.trim().is_empty()).map(Expr::parse).transpose()?;
        if end < start {
            return Err("end address is before start address".into());
        }
        self.next_id += 1;
        self.breakpoints.push(Breakpoint { id: self.next_id, kind, start, end, condition, enabled: true, hits: 0 });
        Ok(self.next_id)
    }

    pub fn remove(&mut self, id: u32) -> bool {
        let before = self.breakpoints.len();
        self.breakpoints.retain(|b| b.id != id);
        before != self.breakpoints.len()
    }

    pub fn set_enabled(&mut self, id: u32, enabled: bool) -> bool {
        self.breakpoints.iter_mut().find(|b| b.id == id).map(|b| b.enabled = enabled).is_some()
    }

    pub fn list(&self) -> &[Breakpoint] {
        &self.breakpoints
    }

    /// Bus watchpoints needed by the enabled read/write breakpoints.
    pub fn bus_watch(&self) -> Option<BusWatch> {
        let mut w = BusWatch::default();
        let mut any = false;
        for b in self.breakpoints.iter().filter(|b| b.enabled) {
            let (r, wr) = match b.kind {
                BreakKind::Exec => continue,
                BreakKind::Read => (true, false),
                BreakKind::Write => (false, true),
                BreakKind::Access => (true, true),
            };
            w.add(b.start, b.end, r, wr);
            any = true;
        }
        any.then_some(w)
    }

    /// Exec breakpoint at the current PC whose condition holds.
    pub fn check_exec(&mut self, nes: &Nes) -> Option<BreakInfo> {
        let pc = nes.cpu.pc;
        if self.resume_pc.take() == Some(pc) {
            return None;
        }
        let env = NesEnv(nes);
        let b = self.breakpoints.iter_mut().find(|b| {
            b.kind == BreakKind::Exec && b.covers(pc) && b.condition.as_ref().is_none_or(|c| c.is_true(&env))
        })?;
        b.hits += 1;
        self.resume_pc = Some(pc);
        Some(BreakInfo { breakpoint: b.id, kind: b.kind, pc, addr: None, value: None, ppu: None })
    }

    /// Match a bus watch hit against read/write breakpoints and their conditions.
    pub fn check_access(&mut self, nes: &Nes, hit: WatchHit) -> Option<BreakInfo> {
        let env = NesEnv(nes);
        let b = self.breakpoints.iter_mut().find(|b| {
            let kind_ok = match b.kind {
                BreakKind::Exec => false,
                BreakKind::Read => !hit.write,
                BreakKind::Write => hit.write,
                BreakKind::Access => true,
            };
            kind_ok && b.covers(hit.addr) && b.condition.as_ref().is_none_or(|c| c.is_true(&env))
        })?;
        b.hits += 1;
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
        self.trace_capacity = capacity;
        self.trace = (capacity > 0).then(|| VecDeque::with_capacity(capacity));
    }

    pub fn tracing(&self) -> bool {
        self.trace.is_some()
    }

    pub fn record(&mut self, line: String) {
        if let Some(t) = &mut self.trace {
            if t.len() == self.trace_capacity {
                t.pop_front();
            }
            t.push_back(line);
        }
    }

    /// The last `n` trace lines, oldest first.
    pub fn trace(&self, n: usize) -> Vec<String> {
        self.trace.as_ref().map_or_else(Vec::new, |t| t.iter().skip(t.len().saturating_sub(n)).cloned().collect())
    }
}
