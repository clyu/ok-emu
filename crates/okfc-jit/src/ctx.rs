//! State shared between the dispatcher and generated code.

use std::mem::offset_of;

/// Why compiled code returned to the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitReason {
    /// Not enough cycles before the next scheduled event; interpret instead.
    Budget = 0,
    /// The instruction at `exit_pc` must be executed by the interpreter.
    Interpret = 1,
    /// Static exit `exit_id` to `exit_pc` is not linked yet (or its target page changed).
    Link = 2,
    /// Indirect jump to `exit_pc` missed the fast lookup table.
    Lookup = 3,
    /// A self-checking block found its code modified.
    SelfModified = 4,
    /// The read of $2002 at `exit_pc` must be executed by the interpreter: no read is known to
    /// change nothing, or this one may see other flags (see [`JitCtx::status_until`]).
    Status = 5,
}

impl ExitReason {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => ExitReason::Budget,
            1 => ExitReason::Interpret,
            2 => ExitReason::Link,
            3 => ExitReason::Lookup,
            4 => ExitReason::SelfModified,
            _ => ExitReason::Status,
        }
    }
}

/// Guest state and exit information exchanged with generated code (`r14` points here).
#[derive(Debug, Default, Clone)]
#[repr(C)]
pub struct JitCtx {
    pub a: u32,
    pub x: u32,
    pub y: u32,
    pub s: u32,
    /// Status register; generated code only reads its I and D bits and rebuilds the rest.
    pub p: u32,
    pub _pad: u32,
    /// CPU cycle counter (completed cycles).
    pub cycles: u64,
    /// Compiled code must finish strictly before this cycle (next scheduled event).
    pub deadline: u64,
    /// Host address of guest address 0 in the fastmem arena.
    pub fastmem: u64,
    pub exit_pc: u32,
    /// Instructions completed by the exiting block.
    pub exit_insns: u32,
    /// Link slot of a [`ExitReason::Link`] exit.
    pub exit_id: u32,
    pub reason: u32,
    /// Value of the last CPU bus cycle (the open-bus value seen by the next fetch).
    pub open_bus: u32,
    /// What reads of $2002 before [`JitCtx::status_until`] return.
    pub status_value: u32,
    /// Reads of $2002 in a CPU cycle before this one return [`JitCtx::status_value`] and
    /// change nothing (0: no read is known to); later ones are left to the interpreter.
    pub status_until: u64,
}

/// Field offsets for the code generator.
pub mod off {
    use super::*;
    pub const A: i32 = offset_of!(JitCtx, a) as i32;
    pub const X: i32 = offset_of!(JitCtx, x) as i32;
    pub const Y: i32 = offset_of!(JitCtx, y) as i32;
    pub const S: i32 = offset_of!(JitCtx, s) as i32;
    pub const P: i32 = offset_of!(JitCtx, p) as i32;
    pub const CYCLES: i32 = offset_of!(JitCtx, cycles) as i32;
    pub const DEADLINE: i32 = offset_of!(JitCtx, deadline) as i32;
    pub const FASTMEM: i32 = offset_of!(JitCtx, fastmem) as i32;
    pub const EXIT_PC: i32 = offset_of!(JitCtx, exit_pc) as i32;
    pub const EXIT_INSNS: i32 = offset_of!(JitCtx, exit_insns) as i32;
    pub const EXIT_ID: i32 = offset_of!(JitCtx, exit_id) as i32;
    pub const REASON: i32 = offset_of!(JitCtx, reason) as i32;
    pub const OPEN_BUS: i32 = offset_of!(JitCtx, open_bus) as i32;
    pub const STATUS_UNTIL: i32 = offset_of!(JitCtx, status_until) as i32;
    pub const STATUS_VALUE: i32 = offset_of!(JitCtx, status_value) as i32;
}
