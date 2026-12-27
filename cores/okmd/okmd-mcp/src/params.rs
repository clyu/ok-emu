//! Tool parameters.
//!
//! The structs reject unknown fields: a misspelt optional argument, such as `frames` for
//! step_frame's `count`, would otherwise be dropped and the tool run with its default.

pub use ok_mcp::tools::{Bytes, Num};
use okmd_emu::views::Plane;
use okmd_emu::{BreakKind, EngineKind, MemSpace, ValueType};
use schemars::JsonSchema;
use serde::Deserialize;

/// A processor of the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Processor {
    #[default]
    M68000,
    Z80,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadRom {
    /// Path of a Mega Drive ROM image (.md, .gen, .bin, or .smd of a copier).
    pub path: String,
    /// Engine of the 68000 and the Z80 for the new ROM (default: keep the current one).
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
pub struct Count {
    /// How many (default 1).
    pub count: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunUntil {
    /// Stop when the 68000's next instruction is at this address.
    pub pc: Option<Num>,
    /// Stop when the frame counter reaches this value.
    pub frame: Option<u64>,
    /// Give up after this many frames (default 600, at most 36000).
    pub max_frames: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCpu {
    /// The next instruction's address.
    pub pc: Option<Num>,
    pub sr: Option<Num>,
    pub d0: Option<Num>,
    pub d1: Option<Num>,
    pub d2: Option<Num>,
    pub d3: Option<Num>,
    pub d4: Option<Num>,
    pub d5: Option<Num>,
    pub d6: Option<Num>,
    pub d7: Option<Num>,
    pub a0: Option<Num>,
    pub a1: Option<Num>,
    pub a2: Option<Num>,
    pub a3: Option<Num>,
    pub a4: Option<Num>,
    pub a5: Option<Num>,
    pub a6: Option<Num>,
    /// The stack pointer of the mode that SR (as given, if it is) says.
    pub a7: Option<Num>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadMemory {
    /// Memory space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    pub address: Num,
    /// Number of bytes (default 256, at most 4096).
    pub length: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteMemory {
    /// Memory space (default cpu).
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
    /// Whose code (default m68000); z80: of its 16-bit space.
    #[serde(default)]
    pub processor: Processor,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchStart {
    /// Memory space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    /// Value type (default u8). Wider ones have the high byte first (in z80_ram the low one), and
    /// are looked for at every address.
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    /// First address (default: work RAM, $FF0000-$FFFFFF, in the cpu space; all of another).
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
    /// Memory space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    /// Value type (default u8).
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    #[serde(default)]
    pub label: String,
    /// Keep the value at this number (written before every frame).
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
    /// exec: an instruction of the 68000 at the address; read/write/access: accesses to it by the
    /// 68000, or by the Z80 through its window (not DMA's).
    pub kind: BreakKind,
    /// First address of the range, 24 bits.
    pub address: Num,
    /// Last address of the range (default: `address`).
    pub end: Option<Num>,
    /// Stop only when this holds, e.g. `D0 == $10 && [$FF0300] > 5`. The registers D0-D7 A0-A7 SP
    /// USP SSP PC SR, V (line) CYCLES, memory `[addr]` (a byte), operators
    /// `== != < <= > >= && || ! & | ^ + -`.
    pub condition: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    /// Number of recent lines to return (default 64).
    pub count: Option<usize>,
    /// Start tracing the last N instructions (0 stops). Tracing runs the interpreter an
    /// instruction at a time, which is slower.
    pub enable: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInput {
    /// Buttons to hold: a, b, c, x, y, z, start, mode, up, down, left, right. Empty releases all.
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
pub struct Tiles {
    /// VRAM byte address of the first tile (default 0).
    pub address: Option<Num>,
    /// Number of tiles, 16 to a row (default 512).
    pub count: Option<u32>,
    /// Palette 0-3 (default 0).
    pub palette: Option<u8>,
    /// Integer upscale factor 1-4 (default 2).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenderPlane {
    pub plane: Plane,
    /// Integer upscale factor 1-4 (default 1).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Silence {
    /// Layers of the picture to leave out: a, b, window, sprites (default: as before).
    pub layers: Option<Vec<String>>,
    /// Channels of the sound to leave out: fm1-fm6, dac, psg1-psg3, noise (default: as before).
    pub channels: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JitBlock {
    /// Address of the block (default: the PC).
    pub address: Option<Num>,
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
    /// Pro Action Replay (`FFFE120009`; for RAM a value below $0100 is a byte), Game Genie
    /// (`SCRA-BJX0`) or raw (`FFFE12:09` a byte, `FFFE12:0009` a word, or `FFFE12:03:09` with the
    /// value it must hold), in hex.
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
