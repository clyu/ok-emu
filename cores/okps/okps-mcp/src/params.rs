//! Tool parameters.
//!
//! The structs reject unknown fields: a misspelt optional argument, such as `frames` for
//! step_frame's `count`, would otherwise be dropped and the tool run with its default.

pub use ok_mcp::tools::{Bytes, Num};
use okps_emu::views::Dots;
use okps_emu::{BreakKind, EngineKind, MemSpace, ValueType};
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadRom {
    /// Path of a disc image (.cue, .chd, or a file of sectors), a playlist of a game's discs (.m3u), a
    /// program (.exe) or a dump of the console's BIOS.
    pub path: String,
    /// Engine for the new game (default: keep the current one).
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
    /// Stop when the next instruction is at this address.
    pub pc: Option<Num>,
    /// Stop when the frame counter reaches this value.
    pub frame: Option<u64>,
    /// Give up after this many frames (default 600, at most 36000).
    pub max_frames: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCpu {
    /// The values by the registers' names: pc, hi, lo, sr, cause, epc, or a general one as
    /// get_cpu_state names them (v0, a0, sp).
    pub registers: BTreeMap<String, Num>,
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
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchStart {
    /// Memory space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    /// Value type (default u8). Wider ones have the low byte first, and are looked for at every
    /// address; programs keep them at multiples of their size.
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    /// First address (default: RAM, $80000000-$801FFFFF, and the scratchpad in the cpu space; all of
    /// another).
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
    /// exec: an instruction at the address; read/write/access: the program's accesses to it (not
    /// DMA's, nor the fetch of instructions).
    pub kind: BreakKind,
    /// First address of the range; for RAM and the scratchpad that of any segment.
    pub address: Num,
    /// Last address of the range (default: `address`).
    pub end: Option<Num>,
    /// Stop only when this holds, e.g. `A0 == $10 && [$80010300] > 5`. The registers by name (ZERO
    /// AT V0 V1 A0-A3 T0-T9 S0-S7 K0 K1 GP SP FP RA HI LO PC SR CAUSE EPC), V (line) CYCLES, memory
    /// `[addr]` (a byte), operators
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
    /// What to hold: cross, circle, square, triangle, l1, r1, l2, r2, l3, r3, start, select, up,
    /// down, left, right; analog (the button that switches a DualShock's sticks on and off); a
    /// stick's axis at a place from 0 to 255, 128 in the middle (lx=0, ly, rx, ry). Empty releases
    /// all.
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
pub struct RenderVram {
    /// The first dot: a halfword of the line, 0-1023 (default 0),
    pub x: Option<u32>,
    /// and the line, 0-511 (default 0).
    pub y: Option<u32>,
    /// Dots across, counted as `bits` says (default: up to VRAM's right edge).
    pub width: Option<u32>,
    /// Lines (default: up to the last; 256 for texels).
    pub height: Option<u32>,
    /// Bits of a dot: 15 (default) and 24 are colours, 8 and 4 texels.
    #[serde(default)]
    pub bits: Dots,
    /// Where the palette of texels starts, [x, y] as above (default: shades of grey).
    pub palette: Option<[u32; 2]>,
    /// Integer upscale factor 1-4 (default 1).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MuteVoices {
    /// The SPU's voices to leave out of the sound, 0-23.
    pub voices: Vec<u8>,
}

/// What `drive` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DriveAction {
    /// Open the lid.
    Open,
    /// Close it over a disc.
    Close,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Drive {
    pub action: DriveAction,
    /// With close: the number of the disc in the playlist, from 1 on (default: the one after the
    /// last).
    pub disc: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListFiles {
    /// A directory of the disc, separated by \\ or / (default: the root).
    pub directory: Option<String>,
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
    /// Lines of the GameShark or Action Replay (`80012345 0063`) or raw ones, an address and a value
    /// in hex (`80012345:63` a byte, `80012344:0063` a halfword, `80012344:00000063` a word,
    /// `80012345:03:63` only while it holds the first value), joined by line ends or `+`.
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
