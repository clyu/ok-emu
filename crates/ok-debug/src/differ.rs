//! What two consoles' states differ in, named by the path to each field: for a tool that runs
//! consoles side by side.

use std::fmt;

use serde::Serialize;
use serde_json::Value;

/// Differences listed; the rest are only counted.
const SHOWN: usize = 16;

/// The differences between two states, or other things that a core adds. It reads as a line for
/// each, indented, and one that counts those that are not listed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Differences {
    lines: Vec<String>,
    count: usize,
}

impl Differences {
    /// The fields in which `b` differs from `a`, as `path: a vs b`. Indexes into long arrays, such
    /// as RAM, are hex.
    pub fn between(a: &impl Serialize, b: &impl Serialize) -> serde_json::Result<Self> {
        let mut found = Self::default();
        found.compare(String::new(), &serde_json::to_value(a)?, &serde_json::to_value(b)?);
        Ok(found)
    }

    /// Adds one that is no field, which is always listed.
    pub fn push(&mut self, line: String) {
        self.lines.push(line);
        self.count += 1;
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn compare(&mut self, path: String, a: &Value, b: &Value) {
        match (a, b) {
            (Value::Object(x), Value::Object(y)) if x.keys().eq(y.keys()) => {
                for ((key, x), y) in x.iter().zip(y.values()) {
                    let path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
                    self.compare(path, x, y);
                }
            }
            (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
                let hex = x.len() > 256;
                for (i, (x, y)) in x.iter().zip(y).enumerate() {
                    let path = if hex { format!("{path}[${i:04X}]") } else { format!("{path}[{i}]") };
                    self.compare(path, x, y);
                }
            }
            _ if a == b => {}
            _ => {
                if self.lines.len() < SHOWN {
                    self.lines.push(format!("{path}: {} vs {}", show(a), show(b)));
                }
                self.count += 1;
            }
        }
    }
}

impl fmt::Display for Differences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, line) in self.lines.iter().enumerate() {
            write!(f, "{}  {line}", if i == 0 { "" } else { "\n" })?;
        }
        if self.count > self.lines.len() {
            write!(f, "\n  and {} more", self.count - self.lines.len())?;
        }
        Ok(())
    }
}

/// A leaf value: numbers also in hex, anything else as (shortened) JSON.
fn show(v: &Value) -> String {
    match v.as_u64() {
        Some(n) if n >= 10 => format!("{n} (${n:X})"),
        _ => {
            let s = v.to_string();
            if s.chars().count() > 80 { format!("{}...", s.chars().take(80).collect::<String>()) } else { s }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Differences are named by their path (fields in alphabetical order, as serde_json keeps
    /// them), with hex indexes into long arrays such as RAM, and counted beyond those shown.
    #[test]
    fn differences_are_named_by_path() {
        let ram = |changes: &[(usize, u8)]| {
            let mut ram = vec![0u8; 0x800];
            for &(i, v) in changes {
                ram[i] = v;
            }
            ram
        };
        let a = serde_json::json!({ "cpu": { "a": 1, "x": 2 }, "ram": ram(&[]), "oam": [0, 0] });
        let b = serde_json::json!({ "cpu": { "a": 1, "x": 3 }, "ram": ram(&[(0x42, 0x80)]), "oam": [0, 7] });
        let mut found = Differences::between(&a, &b).unwrap();
        assert_eq!(found.to_string(), "  cpu.x: 2 vs 3\n  oam[1]: 0 vs 7\n  ram[$0042]: 0 vs 128 ($80)");
        found.push("pixels".into());
        assert!(found.to_string().ends_with("($80)\n  pixels"));
        let many = ram(&(0..40).map(|i| (i, 1)).collect::<Vec<_>>());
        let found = Differences::between(&ram(&[]), &many).unwrap();
        assert!(found.to_string().ends_with("  [$000F]: 0 vs 1\n  and 24 more"), "{found}");
        assert!(Differences::between(&a, &a).unwrap().is_empty());
    }
}
