//! Tool parameters.
//!
//! The structs reject unknown fields: a misspelt optional argument, such as `frames` for
//! step_frame's `count`, would otherwise be dropped and the tool run with its default.

use std::borrow::Cow;

use okfc_emu::{BreakKind, EngineKind, MemSpace, ValueType};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer};

/// A number given as a JSON integer (decimal) or a hex string (`C000`, `$C000`, `0xC000`),
/// for addresses and register values, which are written in hex. Counts and frame and cycle
/// numbers take plain integers, as results give them in decimal. `scripts/ok_emu_mcp.py` relies
/// on it: on its command line, digits given to a `Num` parameter are hex (`address=6000`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Num(pub u64);

/// Parse a hex number with an optional `$` or `0x` prefix.
pub fn parse_hex(s: &str) -> Result<u64, String> {
    let t = s.trim();
    let digits = t.strip_prefix('$').or_else(|| t.strip_prefix("0x")).or_else(|| t.strip_prefix("0X")).unwrap_or(t);
    u64::from_str_radix(&digits.replace('_', ""), 16).map_err(|e| format!("invalid hex number '{s}': {e}"))
}

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            N(u64),
            S(String),
        }
        match Raw::deserialize(d)? {
            Raw::N(n) => Ok(Num(n)),
            Raw::S(s) => parse_hex(&s).map(Num).map_err(serde::de::Error::custom),
        }
    }
}

impl JsonSchema for Num {
    fn schema_name() -> Cow<'static, str> {
        "Number".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": ["integer", "string"],
            "description": "JSON integer (decimal) or hex string such as \"C000\", \"$C000\" or \"0xC000\""
        })
    }
}

impl Num {
    pub fn u16(self) -> Result<u16, String> {
        u16::try_from(self.0).map_err(|_| format!("${:X} does not fit in 16 bits", self.0))
    }

    pub fn u8(self) -> Result<u8, String> {
        u8::try_from(self.0).map_err(|_| format!("${:X} does not fit in 8 bits", self.0))
    }

    pub fn u32(self) -> Result<u32, String> {
        u32::try_from(self.0).map_err(|_| format!("${:X} is too large", self.0))
    }
}

/// Bytes given as a hex string (`"A9 00 8D"` or `"A9008D"`) or an array of integers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            List(Vec<u8>),
            Hex(String),
        }
        match Raw::deserialize(d)? {
            Raw::List(v) => Ok(Bytes(v)),
            Raw::Hex(s) => {
                let digits: String = s.chars().filter(|c| !c.is_whitespace() && *c != ',').collect();
                if !digits.len().is_multiple_of(2) {
                    return Err(serde::de::Error::custom("hex byte string has an odd number of digits"));
                }
                (0..digits.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&digits[i..i + 2], 16))
                    .collect::<Result<Vec<u8>, _>>()
                    .map(Bytes)
                    .map_err(|e| serde::de::Error::custom(format!("invalid hex bytes '{s}': {e}")))
            }
        }
    }
}

impl JsonSchema for Bytes {
    fn schema_name() -> Cow<'static, str> {
        "Bytes".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Hex string such as \"A9 00 8D\" or an array of byte values",
            "anyOf": [
                { "type": "string" },
                { "type": "array", "items": { "type": "integer", "minimum": 0, "maximum": 255 } }
            ]
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadRom {
    /// Path of an iNES / NES 2.0 ROM file.
    pub path: String,
    /// CPU engine for the new ROM (default: keep the current one).
    pub engine: Option<EngineKind>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reset {
    /// Power cycle instead of pressing the reset button.
    #[serde(default)]
    pub hard: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SwipeBarcode {
    /// The card's number: 13 (EAN-13) or 8 (EAN-8) digits, or 12 or 7, to which the check
    /// digit is added.
    pub code: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Count {
    /// How many (default 1).
    pub count: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunUntil {
    /// Stop when the PC reaches this address (before the instruction executes).
    pub pc: Option<Num>,
    /// Stop when the CPU cycle counter reaches this value.
    pub cycle: Option<u64>,
    /// Stop when the PPU frame counter reaches this value.
    pub frame: Option<u64>,
    /// Give up after this many frames (default 600, at most 36000).
    pub max_frames: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCpu {
    pub pc: Option<Num>,
    pub a: Option<Num>,
    pub x: Option<Num>,
    pub y: Option<Num>,
    /// Stack pointer.
    pub s: Option<Num>,
    /// Status register (bit 5 is forced on, bit 4 off).
    pub p: Option<Num>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadMemory {
    /// Address space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    pub address: Num,
    /// Number of bytes (default 256, at most 4096).
    pub length: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteMemory {
    /// Address space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    pub address: Num,
    pub data: Bytes,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Disassemble {
    /// Start address (default: the PC).
    pub address: Option<Num>,
    /// Number of instructions (default 16, at most 256).
    pub count: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchStart {
    /// Address space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    /// Value type (default u8).
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    /// First address (default: CPU RAM $0000-$07FF plus PRG-RAM, or the whole space).
    pub start: Option<Num>,
    /// Last address (inclusive).
    pub end: Option<Num>,
}

/// Comparison applied by `memsearch_filter`.
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilterOp {
    /// Equal to `value`.
    Eq,
    /// Not equal to `value`.
    Ne,
    /// Less than `value`.
    Lt,
    /// Greater than `value`.
    Gt,
    /// Different from the previous snapshot.
    Changed,
    /// Same as the previous snapshot.
    Unchanged,
    /// Greater than the previous snapshot.
    Increased,
    /// Less than the previous snapshot.
    Decreased,
    /// Exactly `value` more than the previous snapshot.
    IncreasedBy,
    /// Exactly `value` less than the previous snapshot.
    DecreasedBy,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchFilter {
    pub op: FilterOp,
    /// Operand for eq/ne/lt/gt/increased_by/decreased_by.
    pub value: Option<i64>,
    /// Candidates to list (default 20).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Limit {
    /// Maximum number of entries (default 100).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WatchAdd {
    pub address: Num,
    /// Address space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    /// Value type (default u8).
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    #[serde(default)]
    pub label: String,
    /// Keep the value at this number (rewritten before every frame).
    pub freeze: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Id {
    pub id: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BreakpointAdd {
    /// exec: instruction fetch; read/write/access: CPU data accesses.
    pub kind: BreakKind,
    /// First address of the range.
    pub address: Num,
    /// Last address of the range (default: `address`).
    pub end: Option<Num>,
    /// Stop only when this holds, e.g. `A == $10 && [$0300] > 5`. Registers A X Y S P PC
    /// CYCLES, memory `[addr]`, operators `== != < <= > >= && || ! & | ^ + -`.
    pub condition: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    /// Number of recent lines to return (default 64).
    pub count: Option<usize>,
    /// Start tracing the last N instructions (0 stops). Tracing runs the interpreter
    /// instruction by instruction, which is slower.
    pub enable: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInput {
    /// Buttons to hold: a, b, select, start, up, down, left, right. Empty releases all.
    pub buttons: Vec<String>,
    /// Release after this many frames (default: hold until the next set_input).
    pub frames: Option<u64>,
    /// Controller 1 or 2 (default 1).
    pub port: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Scale {
    /// Integer upscale factor 1-4 (default 1).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatternTables {
    /// Palette 0-7 to draw with (0-3 background, 4-7 sprites; default 0).
    pub palette: Option<u8>,
    /// Integer upscale factor 1-4 (default 2).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StateFile {
    /// File path (default: the per-ROM slot also used by the F5/F8 hotkeys).
    pub path: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheatAdd {
    /// Game Genie code (`SXIOPO`, `AAEAULPA`), RAM freeze `AAAA:VV` or conditional
    /// freeze `AAAA:CC:VV` (hex).
    pub code: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheatToggle {
    pub id: u32,
    pub enabled: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JitBlock {
    /// Guest address of the block (default: the PC).
    pub address: Option<Num>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_bytes() {
        let n: Num = serde_json::from_str("\"$C000\"").unwrap();
        assert_eq!(n, Num(0xC000));
        let n: Num = serde_json::from_str("\"0x10\"").unwrap();
        assert_eq!(n, Num(16));
        let n: Num = serde_json::from_str("\"ff\"").unwrap();
        assert_eq!(n, Num(255));
        let n: Num = serde_json::from_str("768").unwrap();
        assert_eq!(n, Num(768));
        assert!(serde_json::from_str::<Num>("\"zz\"").is_err());
        let b: Bytes = serde_json::from_str("\"A9 00 8d\"").unwrap();
        assert_eq!(b, Bytes(vec![0xA9, 0x00, 0x8D]));
        let b: Bytes = serde_json::from_str("[1, 2]").unwrap();
        assert_eq!(b, Bytes(vec![1, 2]));
        assert!(serde_json::from_str::<Bytes>("\"ABC\"").is_err());
        // Counters are integers only, as a string would be read as hex ("600" as $600).
        let r: RunUntil = serde_json::from_str(r#"{"frame": 600, "cycle": 30000}"#).unwrap();
        assert_eq!((r.frame, r.cycle), (Some(600), Some(30000)));
        assert!(serde_json::from_str::<RunUntil>(r#"{"frame": "600"}"#).is_err());
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let c: Count = serde_json::from_str(r#"{"count": 3}"#).unwrap();
        assert_eq!(c.count, Some(3));
        let err = serde_json::from_str::<Count>(r#"{"frames": 60}"#).unwrap_err().to_string();
        assert!(err.contains("unknown field `frames`, expected `count`"), "{err}");
        // Renamed fields go by their JSON name.
        assert!(serde_json::from_str::<WatchAdd>(r#"{"address": 16, "type": "u16"}"#).is_ok());
        assert!(serde_json::from_str::<WatchAdd>(r#"{"address": 16, "ty": "u16"}"#).is_err());
    }
}
