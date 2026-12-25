//! What the dispatcher and generated code share.

use std::mem::offset_of;

/// Why compiled code returned to the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitReason {
    /// The block ended: go on at `pc`.
    Next = 0,
    /// The instruction at `pc` is the interpreter's: it is one that is not compiled, or it reached
    /// something but memory, or an odd address, or goes to code not found among the targets.
    /// Nothing of it was done.
    Interpret = 1,
    /// The next event is due, or might be before the last instruction of the block at `pc`.
    Budget = 2,
    /// The code of the block at `pc` in RAM is no longer what it was compiled from.
    Modified = 3,
    /// Not of compiled code: the dispatcher skipped iterations of the polling loop at the address
    /// that was entered ([`crate::frontend::poll_loop`]).
    Skipped = 4,
}

/// The state that generated code works on (`r14` points here).
#[derive(Debug, Default, Clone)]
#[repr(C)]
pub struct JitCtx {
    pub d: [u32; 8],
    pub a: [u32; 8],
    /// The flag X, 0 or 1.
    pub x: u32,
    /// N, Z, V and C as LAHF and SETO AL leave the host's.
    pub flags: u32,
    /// The cycles left before the next event.
    pub left: i32,
    /// Where to go on.
    pub pc: u32,
    pub reason: u32,
    /// An address, for the code of an access that faulted.
    pub scratch: u32,
    /// The status register's upper byte, in its place: only the interpreter changes it.
    pub system: u32,
    /// The host address of guest address 0 in the fastmem arena.
    pub fastmem: u64,
    /// That of the attributes of its pages.
    pub attrs: u64,
    /// The blocks that jumps through a register or from the stack go to ([`Targets`]).
    pub targets: u64,
}

/// Log2 of the slots of [`Targets`].
pub const TARGET_BITS: u32 = 12;

/// Blocks by their addresses, one for each slot: where RTS, or a jump through a register, finds
/// the code that it leads to. The dispatcher has each block in there that it comes to.
#[derive(Debug)]
pub struct Targets(Box<[Target; 1 << TARGET_BITS]>);

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct Target {
    pc: u32,
    entry: u64,
}

/// An empty slot: no jump to the odd address that it has looks there.
fn empty(slot: usize) -> Target {
    Target { pc: if slot == 0 { 3 } else { 1 }, entry: 0 }
}

/// Log2 of the size of [`Target`].
pub const TARGET_SHIFT: u32 = 4;
const _: () = assert!(size_of::<Target>() == 1 << TARGET_SHIFT);

impl Default for Targets {
    fn default() -> Self {
        Self(Box::new(std::array::from_fn(empty)))
    }
}

impl Targets {
    pub fn as_ptr(&self) -> *const Target {
        self.0.as_ptr()
    }

    fn slot(pc: u32) -> usize {
        ((pc >> 1 ^ pc >> (TARGET_BITS + 1)) & ((1 << TARGET_BITS) - 1)) as usize
    }

    #[inline]
    pub fn get(&self, pc: u32) -> Option<usize> {
        let slot = self.0[Self::slot(pc)];
        (slot.pc == pc).then_some(slot.entry as usize)
    }

    pub fn put(&mut self, pc: u32, entry: usize) {
        self.0[Self::slot(pc)] = Target { pc, entry: entry as u64 };
    }

    /// The block at `pc` is dropped.
    pub fn take(&mut self, pc: u32) {
        let slot = Self::slot(pc);
        if self.0[slot].pc == pc {
            self.0[slot] = empty(slot);
        }
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Offsets of fields for the code generator.
pub mod off {
    use super::*;
    pub const D: i32 = offset_of!(JitCtx, d) as i32;
    pub const A: i32 = offset_of!(JitCtx, a) as i32;
    pub const X: i32 = offset_of!(JitCtx, x) as i32;
    pub const FLAGS: i32 = offset_of!(JitCtx, flags) as i32;
    pub const LEFT: i32 = offset_of!(JitCtx, left) as i32;
    pub const PC: i32 = offset_of!(JitCtx, pc) as i32;
    pub const REASON: i32 = offset_of!(JitCtx, reason) as i32;
    pub const SCRATCH: i32 = offset_of!(JitCtx, scratch) as i32;
    pub const SYSTEM: i32 = offset_of!(JitCtx, system) as i32;
    pub const FASTMEM: i32 = offset_of!(JitCtx, fastmem) as i32;
    pub const ATTRS: i32 = offset_of!(JitCtx, attrs) as i32;
    pub const TARGETS: i32 = offset_of!(JitCtx, targets) as i32;
    pub const TARGET_PC: i32 = offset_of!(Target, pc) as i32;
    pub const TARGET_ENTRY: i32 = offset_of!(Target, entry) as i32;
}
