//! Breakpoints over a CPU's address space, and the ring of the last instructions traced.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::expr::{Expr, ExprEnv, Names};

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

impl BreakKind {
    /// Whether it stops (reads, writes) accesses; `None` for an instruction fetch.
    pub fn accesses(self) -> Option<(bool, bool)> {
        match self {
            BreakKind::Exec => None,
            BreakKind::Read => Some((true, false)),
            BreakKind::Write => Some((false, true)),
            BreakKind::Access => Some((true, true)),
        }
    }
}

/// A breakpoint over the CPU address range `[start, end]`.
#[derive(Debug, Clone, Serialize)]
pub struct Breakpoint {
    pub id: u32,
    pub kind: BreakKind,
    pub start: u32,
    pub end: u32,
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
    fn covers(&self, addr: u32) -> bool {
        self.enabled && (self.start..=self.end).contains(&addr)
    }
}

/// The breakpoints of a CPU.
#[derive(Debug, Default)]
pub struct Breakpoints {
    list: Vec<Breakpoint>,
    next_id: u32,
    /// Don't stop on an exec breakpoint at this PC once (resuming from it).
    pub resume_pc: Option<u32>,
}

impl Breakpoints {
    /// Whether any is enabled.
    pub fn active(&self) -> bool {
        self.list.iter().any(|b| b.enabled)
    }

    /// Add one whose condition, if any, `names` parses; returns its number.
    pub fn add(
        &mut self,
        kind: BreakKind,
        start: u32,
        end: u32,
        condition: Option<&str>,
        names: &Names,
    ) -> Result<u32, String> {
        let condition = condition.filter(|c| !c.trim().is_empty()).map(|c| Expr::parse(c, names)).transpose()?;
        if end < start {
            return Err("end address is before start address".into());
        }
        self.next_id += 1;
        self.list.push(Breakpoint { id: self.next_id, kind, start, end, condition, enabled: true, hits: 0 });
        Ok(self.next_id)
    }

    /// Number the breakpoints added from now on after `id`: a core whose processors each have
    /// a list, so that a number names one breakpoint of them all.
    pub fn number_after(&mut self, id: u32) {
        self.next_id = self.next_id.max(id);
    }

    pub fn remove(&mut self, id: u32) -> bool {
        let before = self.list.len();
        self.list.retain(|b| b.id != id);
        before != self.list.len()
    }

    pub fn set_enabled(&mut self, id: u32, enabled: bool) -> bool {
        self.list.iter_mut().find(|b| b.id == id).map(|b| b.enabled = enabled).is_some()
    }

    pub fn list(&self) -> &[Breakpoint] {
        &self.list
    }

    /// The ranges the enabled read and write breakpoints watch: `(start, end, reads, writes)`.
    pub fn watched(&self) -> impl Iterator<Item = (u32, u32, bool, bool)> + '_ {
        self.list.iter().filter(|b| b.enabled).filter_map(|b| b.kind.accesses().map(|(r, w)| (b.start, b.end, r, w)))
    }

    /// The exec breakpoint at `pc` whose condition holds, counted as hit; none at the PC that
    /// execution resumes from.
    pub fn hit_exec(&mut self, pc: u32, env: &dyn ExprEnv) -> Option<&Breakpoint> {
        if self.resume_pc.take() == Some(pc) {
            return None;
        }
        let b = self.list.iter_mut().find(|b| {
            b.kind == BreakKind::Exec && b.covers(pc) && b.condition.as_ref().is_none_or(|c| c.is_true(env))
        })?;
        b.hits += 1;
        self.resume_pc = Some(pc);
        Some(b)
    }

    /// The read or write breakpoint that an access to `addr` stops, counted as hit.
    pub fn hit_access(&mut self, addr: u32, write: bool, env: &dyn ExprEnv) -> Option<&Breakpoint> {
        let b = self.list.iter_mut().find(|b| {
            let kind_ok = b.kind.accesses().is_some_and(|(r, w)| if write { w } else { r });
            kind_ok && b.covers(addr) && b.condition.as_ref().is_none_or(|c| c.is_true(env))
        })?;
        b.hits += 1;
        Some(b)
    }
}

/// The last instructions executed, as text, while tracing is on.
#[derive(Debug, Default)]
pub struct TraceRing {
    lines: Option<VecDeque<String>>,
    capacity: usize,
}

impl TraceRing {
    /// Keep the last `capacity` instructions (0 stops tracing).
    pub fn set(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.lines = (capacity > 0).then(|| VecDeque::with_capacity(capacity));
    }

    pub fn tracing(&self) -> bool {
        self.lines.is_some()
    }

    pub fn record(&mut self, line: String) {
        if let Some(t) = &mut self.lines {
            if t.len() == self.capacity {
                t.pop_front();
            }
            t.push_back(line);
        }
    }

    /// The last `n` lines, oldest first.
    pub fn last(&self, n: usize) -> Vec<String> {
        self.lines.as_ref().map_or_else(Vec::new, |t| t.iter().skip(t.len().saturating_sub(n)).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: Names = Names { registers: &[("A", 0)], listed: "A", address_mask: 0xFF_FFFF };

    struct Env(i64);
    impl ExprEnv for Env {
        fn reg(&self, _: usize) -> i64 {
            self.0
        }
        fn mem(&self, _: u32) -> u8 {
            0
        }
    }

    #[test]
    fn exec_breakpoints_stop_once_where_execution_resumes() {
        let mut b = Breakpoints::default();
        let id = b.add(BreakKind::Exec, 0x80_8000, 0x80_8000, Some("a == 2"), &NAMES).unwrap();
        assert!(b.hit_exec(0x80_8000, &Env(1)).is_none(), "the condition does not hold");
        assert_eq!(b.hit_exec(0x80_8000, &Env(2)).map(|b| b.id), Some(id));
        assert!(b.hit_exec(0x80_8000, &Env(2)).is_none(), "resuming from it");
        assert!(b.hit_exec(0x80_8000, &Env(2)).is_some());
        assert_eq!(b.list()[0].hits, 2);
    }

    #[test]
    fn access_breakpoints_watch_their_kind() {
        let mut b = Breakpoints::default();
        b.add(BreakKind::Write, 0x7E_0000, 0x7E_00FF, None, &NAMES).unwrap();
        b.add(BreakKind::Exec, 0, 0, None, &NAMES).unwrap();
        assert_eq!(b.watched().collect::<Vec<_>>(), [(0x7E_0000, 0x7E_00FF, false, true)]);
        assert!(b.hit_access(0x7E_0010, false, &Env(0)).is_none());
        assert!(b.hit_access(0x7E_0010, true, &Env(0)).is_some());
        assert!(b.add(BreakKind::Read, 2, 1, None, &NAMES).is_err());
        b.number_after(7);
        assert_eq!(b.add(BreakKind::Read, 1, 2, None, &NAMES), Ok(8));
        b.number_after(3);
        assert_eq!(b.add(BreakKind::Read, 1, 2, None, &NAMES), Ok(9));
    }

    #[test]
    fn the_trace_keeps_the_last_lines() {
        let mut t = TraceRing::default();
        t.record("lost".into());
        t.set(2);
        for line in ["a", "b", "c"] {
            t.record(line.into());
        }
        assert_eq!(t.last(5), ["b", "c"]);
        assert_eq!(t.last(1), ["c"]);
    }
}
