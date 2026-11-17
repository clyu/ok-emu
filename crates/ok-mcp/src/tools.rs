//! What the MCP tools of every core use: parameters that take hex numbers and bytes, and the
//! results and errors of tool calls.

use std::borrow::Cow;
use std::fmt::{Display, Write as _};

use base64::Engine as _;
use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolResult, ContentBlock};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::{Handle, Stopped};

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

/// What a tool call returns, or the error that ends it.
pub type ToolResult = Result<CallToolResult, McpError>;

/// A result whose JSON value, or text if it is a string, the client sees.
pub fn text_result(v: Value) -> CallToolResult {
    let text = match v {
        Value::String(s) => s,
        other => other.to_string(),
    };
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// A result of a PNG image with a caption.
pub fn png_result(png: &[u8], caption: String) -> CallToolResult {
    let data = base64::engine::general_purpose::STANDARD.encode(png);
    CallToolResult::success(vec![ContentBlock::image(data, "image/png"), ContentBlock::text(caption)])
}

/// The error of a call that the emulation thread could not run.
pub fn stopped(_: Stopped) -> McpError {
    McpError::internal_error("the emulation thread has stopped", None)
}

/// Turn any displayable error into a tool error message.
pub trait OrMsg<T> {
    fn msg(self) -> Result<T, String>;
}

impl<T, E: Display> OrMsg<T> for Result<T, E> {
    fn msg(self) -> Result<T, String> {
        self.map_err(|e| e.to_string())
    }
}

/// Run `f` on the emulation thread; `Err` becomes a tool error the client sees.
pub async fn call<S: 'static>(
    handle: &Handle<S>,
    f: impl FnOnce(&mut S) -> Result<Value, String> + Send + 'static,
) -> ToolResult {
    match handle.call(f).await.map_err(stopped)? {
        Ok(v) => Ok(text_result(v)),
        Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
    }
}

/// Like [`call`], with `f` producing a whole tool result (e.g. with an image).
pub async fn call_raw<S: 'static>(
    handle: &Handle<S>,
    f: impl FnOnce(&mut S) -> Result<CallToolResult, String> + Send + 'static,
) -> ToolResult {
    match handle.call(f).await.map_err(stopped)? {
        Ok(r) => Ok(r),
        Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
    }
}

/// The scale of an image a tool draws: 1-4, `default` if none is given.
pub fn scale_arg(scale: Option<u32>, default: u32) -> Result<u32, String> {
    match scale.unwrap_or(default) {
        k @ 1..=4 => Ok(k),
        k => Err(format!("scale must be 1-4, got {k}")),
    }
}

/// Lines of 16 bytes in hex, each after its address in `digits` hex digits.
pub fn hexdump(base: u32, data: &[u8], digits: usize) -> String {
    let mut out = String::new();
    for (i, chunk) in data.chunks(16).enumerate() {
        let bytes: Vec<String> = chunk.iter().map(|b| format!("{b:02X}")).collect();
        let _ = writeln!(out, "{:0digits$X}: {}", base as usize + i * 16, bytes.join(" "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_decimal_integers_or_hex_strings() {
        let n = |v: Value| serde_json::from_value::<Num>(v).map(|n| n.0).ok();
        assert_eq!(n(serde_json::json!(768)), Some(768));
        for s in ["300", "$300", "0x300"] {
            assert_eq!(n(serde_json::json!(s)), Some(0x300), "{s}");
        }
        assert!(n(serde_json::json!("$30G")).is_none());
        assert_eq!(Num(0x1_0000).u16(), Err("$10000 does not fit in 16 bits".to_owned()));
    }

    #[test]
    fn bytes_are_hex_strings_or_arrays() {
        let b = |v: Value| serde_json::from_value::<Bytes>(v).map(|b| b.0).ok();
        assert_eq!(b(serde_json::json!("A9 00,8D")), Some(vec![0xA9, 0x00, 0x8D]));
        assert_eq!(b(serde_json::json!([1, 2])), Some(vec![1, 2]));
        assert!(b(serde_json::json!("A9 0")).is_none());
    }

    #[test]
    fn dumps_put_addresses_in_the_digits_asked_for() {
        assert_eq!(hexdump(0x7E_0010, &[1, 0xFF], 6), "7E0010: 01 FF\n");
        assert_eq!(hexdump(0x300, &[0; 17], 4), format!("0300: {}\n0310: 00\n", ["00"; 16].join(" ")));
    }
}
