//! Cheat-Engine-style value search, and watched values, over the memory spaces of a core.

use serde::{Deserialize, Serialize};

/// One memory space of a machine, as a search or a watch reads it.
pub trait Memory {
    /// Bytes in the space; addresses run from 0 to one less.
    fn size(&self) -> usize;
    /// Side-effect-free read of the byte at `addr`.
    fn peek(&self, addr: usize) -> u8;
    /// Whether the processor of the space keeps the high byte of a value at the lower address.
    fn big_endian(&self) -> bool {
        false
    }
}

/// How a searched/watched value is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ValueType {
    #[default]
    U8,
    I8,
    /// 16 bits, in the byte order of the memory space's processor.
    U16,
    I16,
    /// 32 bits, in the byte order of the memory space's processor.
    U32,
    I32,
    /// Two decimal digits in one byte ($42 = 42).
    Bcd,
}

impl ValueType {
    pub fn width(self) -> usize {
        match self {
            ValueType::U8 | ValueType::I8 | ValueType::Bcd => 1,
            ValueType::U16 | ValueType::I16 => 2,
            ValueType::U32 | ValueType::I32 => 4,
        }
    }

    /// The value at `addr`; bytes of a wider one past the end wrap to the start of the space.
    pub fn read(self, mem: &dyn Memory, addr: usize) -> i64 {
        let b0 = mem.peek(addr);
        let byte = |i: usize| u32::from(mem.peek((addr + i) % mem.size().max(1)));
        let wide = |n: usize| {
            (1..n).fold(u32::from(b0), |v, i| if mem.big_endian() { v << 8 | byte(i) } else { v | byte(i) << (8 * i) })
        };
        match self {
            ValueType::U8 => i64::from(b0),
            ValueType::I8 => i64::from(b0 as i8),
            ValueType::U16 => i64::from(wide(2)),
            ValueType::I16 => i64::from(wide(2) as i16),
            ValueType::U32 => i64::from(wide(4)),
            ValueType::I32 => i64::from(wide(4) as i32),
            ValueType::Bcd => i64::from((b0 >> 4) * 10 + (b0 & 0x0F)),
        }
    }

    /// The bytes that hold `value` in `mem`, from the lowest address on.
    pub fn encode(self, mem: &dyn Memory, value: i64) -> Vec<u8> {
        let mut bytes = match self {
            ValueType::Bcd => {
                let v = value.clamp(0, 99) as u8;
                vec![((v / 10) << 4) | (v % 10)]
            }
            _ => value.to_le_bytes()[..self.width()].to_vec(),
        };
        if mem.big_endian() {
            bytes.reverse();
        }
        bytes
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
        assert_eq!(ValueType::Bcd.encode(&Bytes(Vec::new()), 42), vec![0x42]);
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

    #[test]
    fn wide_values_take_the_byte_order_of_the_space() {
        struct BigEndian(Vec<u8>);
        impl Memory for BigEndian {
            fn size(&self) -> usize {
                self.0.len()
            }
            fn peek(&self, addr: usize) -> u8 {
                self.0[addr]
            }
            fn big_endian(&self) -> bool {
                true
            }
        }
        let bytes = vec![0xFF, 0x02, 0x03, 0x04, 0x05];
        let (little, big) = (Bytes(bytes.clone()), BigEndian(bytes));
        for (ty, le, be) in [
            (ValueType::U16, 0x02FF, 0xFF02),
            (ValueType::I16, 0x02FF, -0xFE),
            (ValueType::U32, 0x0403_02FF, 0xFF02_0304),
            (ValueType::I32, 0x0403_02FF, 0xFF02_0304 - (1 << 32)),
        ] {
            for (mem, value) in [(&little as &dyn Memory, le), (&big, be)] {
                assert_eq!(ty.read(mem, 0), value, "{ty:?}");
                assert_eq!(ty.encode(mem, value), little.0[..ty.width()], "{ty:?}");
            }
        }
        assert_eq!(ValueType::U32.read(&big, 3), 0x0405_FF02, "across the end");
        assert_eq!(MemSearch::start((), &big, ValueType::U32, &[(0, 4)]).count(), 2);
    }
}
