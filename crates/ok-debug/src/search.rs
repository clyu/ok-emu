//! Cheat-Engine-style value search, and watched values, over the memory spaces of a core.

use serde::{Deserialize, Serialize};

/// One memory space of a machine, as a search or a watch reads it.
pub trait Memory {
    /// Bytes in the space; addresses run from 0 to one less.
    fn size(&self) -> usize;
    /// Side-effect-free read of the byte at `addr`.
    fn peek(&self, addr: usize) -> u8;
}

/// How a searched/watched value is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    #[default]
    U8,
    I8,
    /// Little-endian 16-bit.
    U16,
    I16,
    /// Two decimal digits in one byte ($42 = 42).
    Bcd,
}

impl ValueType {
    pub fn width(self) -> usize {
        match self {
            ValueType::U16 | ValueType::I16 => 2,
            _ => 1,
        }
    }

    /// The value at `addr`; the second byte of a 16-bit one wraps to the start of the space.
    pub fn read(self, mem: &dyn Memory, addr: usize) -> i64 {
        let b0 = mem.peek(addr);
        match self {
            ValueType::U8 => i64::from(b0),
            ValueType::I8 => i64::from(b0 as i8),
            ValueType::U16 | ValueType::I16 => {
                let w = u16::from_le_bytes([b0, mem.peek((addr + 1) % mem.size().max(1))]);
                if self == ValueType::I16 { i64::from(w as i16) } else { i64::from(w) }
            }
            ValueType::Bcd => i64::from((b0 >> 4) * 10 + (b0 & 0x0F)),
        }
    }

    pub fn encode(self, value: i64) -> Vec<u8> {
        match self {
            ValueType::U8 | ValueType::I8 => vec![value as u8],
            ValueType::U16 | ValueType::I16 => (value as u16).to_le_bytes().to_vec(),
            ValueType::Bcd => {
                let v = value.clamp(0, 99) as u8;
                vec![((v / 10) << 4) | (v % 10)]
            }
        }
    }
}

/// Search filters, comparing each candidate's current value with a constant or with its
/// value at the previous step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "value", rename_all = "snake_case")]
pub enum Filter {
    Eq(i64),
    Ne(i64),
    Lt(i64),
    Gt(i64),
    Changed,
    Unchanged,
    Increased,
    Decreased,
    IncreasedBy(i64),
    DecreasedBy(i64),
}

impl Filter {
    fn keep(self, now: i64, before: i64) -> bool {
        match self {
            Filter::Eq(v) => now == v,
            Filter::Ne(v) => now != v,
            Filter::Lt(v) => now < v,
            Filter::Gt(v) => now > v,
            Filter::Changed => now != before,
            Filter::Unchanged => now == before,
            Filter::Increased => now > before,
            Filter::Decreased => now < before,
            Filter::IncreasedBy(d) => now - before == d,
            Filter::DecreasedBy(d) => before - now == d,
        }
    }
}

/// One search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub addr: u32,
    pub value: i64,
    pub previous: i64,
}

/// An in-progress value search over ranges of one of the core's memory spaces, `S`.
#[derive(Debug, Clone, Serialize)]
pub struct MemSearch<S> {
    pub space: S,
    pub ty: ValueType,
    #[serde(skip)]
    candidates: Vec<(u32, i64)>,
}

impl<S: Copy> MemSearch<S> {
    /// Start a search over the inclusive address ranges `ranges` of `space`, which `mem`
    /// reads.
    pub fn start(space: S, mem: &dyn Memory, ty: ValueType, ranges: &[(u32, u32)]) -> Self {
        let candidates = ranges
            .iter()
            .flat_map(|&(a, b)| a..=b.saturating_sub(ty.width() as u32 - 1))
            .map(|a| (a, ty.read(mem, a as usize)))
            .collect();
        Self { space, ty, candidates }
    }

    /// Keep the candidates matching `filter`; their current values become the new baseline.
    pub fn filter(&mut self, mem: &dyn Memory, filter: Filter) {
        let ty = self.ty;
        self.candidates.retain_mut(|(addr, before)| {
            let now = ty.read(mem, *addr as usize);
            let keep = filter.keep(now, *before);
            *before = now;
            keep
        });
    }

    pub fn count(&self) -> usize {
        self.candidates.len()
    }

    /// Up to `limit` candidates with their current and baseline values.
    pub fn results(&self, mem: &dyn Memory, limit: usize) -> Vec<Candidate> {
        self.candidates
            .iter()
            .take(limit)
            .map(|&(addr, previous)| Candidate { addr, value: self.ty.read(mem, addr as usize), previous })
            .collect()
    }
}

/// A watched value in one of the core's memory spaces, `S`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch<S> {
    pub id: u32,
    pub label: String,
    pub space: S,
    pub addr: u32,
    pub ty: ValueType,
    /// Keep the value at this number (re-written every frame).
    pub freeze: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        assert!(Filter::IncreasedBy(2).keep(7, 5));
        assert!(!Filter::Unchanged.keep(1, 2));
        assert!(Filter::Lt(3).keep(2, 9));
    }

    #[test]
    fn bcd_round_trip() {
        assert_eq!(ValueType::Bcd.encode(42), vec![0x42]);
    }

    struct Bytes(Vec<u8>);

    impl Memory for Bytes {
        fn size(&self) -> usize {
            self.0.len()
        }
        fn peek(&self, addr: usize) -> u8 {
            self.0[addr]
        }
    }

    #[test]
    fn a_search_narrows_down_and_reads_across_the_end() {
        let mut mem = Bytes(vec![1, 2, 3, 2]);
        let mut s = MemSearch::start((), &mem, ValueType::U8, &[(0, 3)]);
        s.filter(&mem, Filter::Eq(2));
        assert_eq!(s.count(), 2);
        mem.0[3] = 5;
        s.filter(&mem, Filter::IncreasedBy(3));
        assert_eq!(s.results(&mem, 9), [Candidate { addr: 3, value: 5, previous: 5 }]);
        // The second byte of a 16-bit value at the last address is the first of the space.
        assert_eq!(ValueType::U16.read(&mem, 3), 0x0105);
        // 16-bit candidates stop where a whole value fits.
        assert_eq!(MemSearch::start((), &mem, ValueType::I16, &[(0, 3)]).count(), 3);
    }
}
