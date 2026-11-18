//! State shared between the dispatcher and generated code.

use std::mem::offset_of;

/// Why compiled code returned to the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitReason {
    /// The block ended: go on at `exit_pc`.
    Next = 0,
    /// The instruction at `exit_pc` is the interpreter's: it reached something but memory, or
    /// needs decimal arithmetic or a page crossing that compiled code does not do. Nothing of
    /// it was done.
    Interpret = 1,
    /// The instruction at `exit_pc` might not end before the next event: the interpreter runs
    /// it.
    Budget = 2,
    /// The block's code in RAM is no longer what it was compiled from: nothing of it ran, and
    /// it goes on at `exit_pc`, its start, in a block compiled anew.
    Modified = 3,
    /// Not of compiled code: the dispatcher skipped iterations of the polling loop at the
    /// block's address ([`crate::frontend::poll_loop`]).
    Skipped = 4,
}

/// Guest state and exit information exchanged with generated code (`r14` points here).
#[derive(Debug, Default, Clone)]
#[repr(C)]
pub struct JitCtx {
    pub a: u32,
    pub x: u32,
    pub y: u32,
    pub s: u32,
    pub d: u32,
    pub db: u32,
    /// The status register; generated code keeps N, V, Z and C in registers and the others
    /// (D, I, M, X) here.
    pub p: u32,
    /// The open bus: the last byte on the data bus.
    pub mdr: u32,
    /// Master cycles since power-on.
    pub clock: u64,
    /// Host address of guest address 0 in the fastmem arena.
    pub fastmem: u64,
    /// The clock as the instruction being run started, for an exit that leaves it undone.
    pub insn_clock: u64,
    /// Compiled code ends before this master cycle (the next event).
    pub deadline: u64,
    /// The 24-bit address to go on at.
    pub exit_pc: u32,
    pub reason: u32,
}

/// Field offsets for the code generator.
pub mod off {
    use super::*;
    pub const A: i32 = offset_of!(JitCtx, a) as i32;
    pub const X: i32 = offset_of!(JitCtx, x) as i32;
    pub const Y: i32 = offset_of!(JitCtx, y) as i32;
    pub const S: i32 = offset_of!(JitCtx, s) as i32;
    pub const D: i32 = offset_of!(JitCtx, d) as i32;
    pub const DB: i32 = offset_of!(JitCtx, db) as i32;
    pub const P: i32 = offset_of!(JitCtx, p) as i32;
    pub const MDR: i32 = offset_of!(JitCtx, mdr) as i32;
    pub const CLOCK: i32 = offset_of!(JitCtx, clock) as i32;
    pub const FASTMEM: i32 = offset_of!(JitCtx, fastmem) as i32;
    pub const INSN_CLOCK: i32 = offset_of!(JitCtx, insn_clock) as i32;
    pub const DEADLINE: i32 = offset_of!(JitCtx, deadline) as i32;
    pub const EXIT_PC: i32 = offset_of!(JitCtx, exit_pc) as i32;
    pub const REASON: i32 = offset_of!(JitCtx, reason) as i32;
}
