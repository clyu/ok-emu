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
    /// The loop at `exit_pc`, which waits for an interrupt ([`BlockIr::waits`]), has no time for
    /// another iteration before the next scheduled event, after `exit_id` of them were skipped,
    /// which take `skipped` cycles.
    ///
    /// [`BlockIr::waits`]: crate::frontend::BlockIr::waits
    Waited = 5,
}

impl ExitReason {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => ExitReason::Budget,
            1 => ExitReason::Interpret,
            2 => ExitReason::Link,
            3 => ExitReason::Lookup,
            4 => ExitReason::SelfModified,
            _ => ExitReason::Waited,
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
    /// Link slot of a [`ExitReason::Link`] exit, or iterations skipped by a [`ExitReason::Waited`] one.
    pub exit_id: u32,
    pub reason: u32,
    /// Value of the last CPU bus cycle (the open-bus value seen by the next fetch).
    pub open_bus: u32,
    /// What reads of $2002 before [`JitCtx::status_until`] return.
    pub status_value: u32,
    /// Reads of $2002 in a CPU cycle before this one return [`JitCtx::status_value`] and
    /// change nothing (0: no read is known to); later ones are done by the bus.
    pub status_until: u64,
    /// The console (`*mut Nes`) while compiled code runs, for the accesses that it calls for.
    pub nes: u64,
    /// The last such access left something to see to before the next instruction: an interrupt,
    /// or the frame's end. The deadline is then 0, which ends compiled code at the next block.
    pub stop: u32,
    /// The instruction whose read of $2002 the bus did last, if nothing else has reached the
    /// console since, or [`NO_PC`].
    pub status_pc: u32,
    /// Cycles of the iterations skipped by a [`ExitReason::Waited`] exit.
    pub skipped: u32,
    /// Iterations of loops that fill VRAM ([`Fill`](crate::frontend::Fill)) that were done at once
    /// since the dispatcher last looked, and the cycles they took, if the build keeps counters.
    pub filled: u32,
    pub filled_cycles: u32,
}

/// No guest address ([`JitCtx::status_pc`]).
pub const NO_PC: u32 = u32::MAX;

/// Field offsets for the code generator, each a displacement of a byte.
pub mod off {
    use super::*;

    const fn near(offset: usize) -> i8 {
        assert!(offset <= i8::MAX as usize, "a field that compiled code uses, out of a byte's reach");
        offset as i8
    }

    pub const A: i8 = near(offset_of!(JitCtx, a));
    pub const X: i8 = near(offset_of!(JitCtx, x));
    pub const Y: i8 = near(offset_of!(JitCtx, y));
    pub const S: i8 = near(offset_of!(JitCtx, s));
    pub const P: i8 = near(offset_of!(JitCtx, p));
    pub const CYCLES: i8 = near(offset_of!(JitCtx, cycles));
    pub const DEADLINE: i8 = near(offset_of!(JitCtx, deadline));
    pub const FASTMEM: i8 = near(offset_of!(JitCtx, fastmem));
    pub const EXIT_PC: i8 = near(offset_of!(JitCtx, exit_pc));
    pub const EXIT_INSNS: i8 = near(offset_of!(JitCtx, exit_insns));
    pub const EXIT_ID: i8 = near(offset_of!(JitCtx, exit_id));
    pub const REASON: i8 = near(offset_of!(JitCtx, reason));
    pub const OPEN_BUS: i8 = near(offset_of!(JitCtx, open_bus));
    pub const STATUS_UNTIL: i8 = near(offset_of!(JitCtx, status_until));
    pub const STATUS_VALUE: i8 = near(offset_of!(JitCtx, status_value));
    pub const SKIPPED: i8 = near(offset_of!(JitCtx, skipped));
}
