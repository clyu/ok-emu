//! Tool parameters.
//!
//! The structs reject unknown fields: a misspelt optional argument, such as `frames` for
//! step_frame's `count`, would otherwise be dropped and the tool run with its default.

pub use ok_mcp::tools::{Bytes, Num};
use oksfc_emu::{BreakKind, EngineKind, MemSpace, Processor, Traced, ValueType};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadRom {
    /// Path of a SNES ROM image (.sfc, or .smc with a copier header).
    pub path: String,
    /// S-CPU engine for the new ROM (default: keep the current one).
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
pub struct Step {
    /// How many (default 1).
    pub count: Option<u64>,
    /// Whose instructions (default cpu, the S-CPU's): sa1, the SA-1's, on a cartridge with
    /// one; the S-CPU's run as far as they take.
    pub processor: Option<Processor>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunUntil {
    /// Stop when the next instruction is at this 24-bit address.
    pub pc: Option<Num>,
    /// Whose instruction `pc` is (default cpu, the S-CPU's): sa1, the SA-1's, of its space, on
    /// a cartridge with one.
    pub processor: Option<Processor>,
    /// Stop when the frame counter reaches this value.
    pub frame: Option<u64>,
    /// Give up after this many frames (default 600, at most 36000).
    pub max_frames: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetCpu {
    /// Whose (default cpu, the S-CPU's): sa1, the SA-1's, on a cartridge with one.
    pub processor: Option<Processor>,
    /// The next instruction's 24-bit address: sets PB and PC.
    pub pc: Option<Num>,
    pub a: Option<Num>,
    pub x: Option<Num>,
    pub y: Option<Num>,
    /// Stack pointer (in emulation mode, in page 1).
    pub s: Option<Num>,
    /// Direct page register.
    pub d: Option<Num>,
    /// Data bank register.
    pub db: Option<Num>,
    /// Status register (in emulation mode M and X stay set); with X set, X and Y keep only
    /// their low bytes.
    pub p: Option<Num>,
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
    /// Start address, 24 bits (default: the PC).
    pub address: Option<Num>,
    /// Number of instructions (default 16, at most 256).
    pub count: Option<u64>,
    /// Width of the accumulator at the start, 8 or 16 (default: as the M flag says now).
    pub m: Option<u8>,
    /// Width of the index registers at the start, 8 or 16 (default: as the X flag says now).
    pub x: Option<u8>,
    /// The SA-1's code, in its address space, from its PC and with its flags by default
    /// (default false: the S-CPU's).
    #[serde(default)]
    pub sa1: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchStart {
    /// Memory space (default cpu).
    #[serde(default)]
    pub space: MemSpace,
    /// Value type (default u8).
    #[serde(default, rename = "type")]
    pub ty: ValueType,
    /// First address (default: WRAM, $7E0000-$7FFFFF, in the cpu space; all of another).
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
    /// exec: an instruction at the address; read/write/access: the processor's accesses (the
    /// S-CPU's DMA's too, not the SA-1's).
    pub kind: BreakKind,
    /// First address of the range, 24 bits.
    pub address: Num,
    /// Last address of the range (default: `address`).
    pub end: Option<Num>,
    /// Whose (default cpu, the S-CPU's): sa1, of the SA-1's space, on a cartridge with one.
    /// I-RAM at $0000-$07FF and $3000-$37FF of its banks $00-$3F and $80-$BF is one address.
    pub processor: Option<Processor>,
    /// Stop only when this holds, e.g. `A == $10 && [$7E0300] > 5`. The processor's registers
    /// A X Y S D DB PB PC P E, V H CYCLES, memory `[addr]` of its space, operators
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
    /// With enable: whose instructions to trace (default cpu, the S-CPU's). While the SA-1's
    /// are traced, each line starts with the processor's name, cpu or sa1, and the SA-1's V
    /// and H are where the picture was as its instruction started (it runs behind the S-CPU).
    pub processors: Option<Traced>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInput {
    /// Buttons to hold: a, b, x, y, l, r, select, start, up, down, left, right. Empty
    /// releases all.
    pub buttons: Vec<String>,
    /// Release after this many frames (default: hold until the next set_input).
    pub frames: Option<u64>,
    /// Controller 1 or 2 (default 1).
    pub port: Option<u8>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetScope {
    /// Where the gun aims: [x, y], the screenshot's pixel (x 0-255, y 1-239). Omit to aim off
    /// the picture.
    pub aim: Option<[u16; 2]>,
    /// Buttons to hold: fire, cursor, pause; and turbo, the switch set to turbo (held until
    /// changed, as the aim is).
    #[serde(default)]
    pub buttons: Vec<String>,
    /// Release the buttons after this many frames (default: hold until the next set_scope).
    pub frames: Option<u64>,
    /// Take the Super Scope out: port 2 then has what the window puts there, or controller 2.
    #[serde(default)]
    pub unplug: bool,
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
    /// Bits per dot: 2, 4 or 8 (default 4).
    pub bpp: Option<u8>,
    /// VRAM word address of the first tile (default 0).
    pub address: Option<Num>,
    /// Number of tiles, 16 to a row (default 512).
    pub count: Option<u32>,
    /// Palette: 0-7 for the BGs' (of 2- and 4-bit tiles), 8-15 for the sprites' (of 4-bit
    /// tiles); 8-bit tiles take all 256 colours (default 0).
    pub palette: Option<u8>,
    /// Integer upscale factor 1-4 (default 2).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BgLayer {
    /// The BG: 1-4.
    pub bg: u8,
    /// Integer upscale factor 1-4 (default 1).
    pub scale: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JitBlock {
    /// 24-bit address of the block (default: the PC).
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
    /// Pro Action Replay (`7E0DBE05`), Game Genie (`DD62-6DAD`) or raw (`7E0DBE:05`, or
    /// `7E0DBE:03:05` with the value it must hold), in hex.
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
