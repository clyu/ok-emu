//! What the dispatcher and generated code share.

use std::mem::offset_of;

/// Why compiled code returned to the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitReason {
    /// The block ended: go on at `pc`.
    Next = 0,
    /// The instruction at `pc` is the interpreter's: it is one that is not compiled, or it reached
    /// something but memory where its code does not have the bus do that
    /// ([`crate::frontend::DeviceAccess`]), or an odd address, or goes to code not found among the
    /// targets. Nothing of it was done.
    Interpret = 1,
    /// The next event might be before the last instruction of the block that `pc` is in. Or it is due,
    /// where the code does not have the bus run it: once the frame's picture is done.
    Budget = 2,
    /// The code of the block at `pc` in RAM is no longer what it was compiled from.
    Modified = 3,
    /// What comes before the instruction at `pc` is not compiled code's: an interrupt, which an event
    /// brought or which the status register no longer holds back, or the end of the frame's picture,
    /// which an event was. Or the instruction itself is not, as it is in RAM, where the Z80 wrote
    /// something during an event ([`JitCtx::prefetched`]).
    Event = 4,
    /// Not of compiled code: the dispatcher skipped iterations of the polling loop at the address
    /// that was entered ([`crate::frontend::poll_loop`]), or ran the loop there that fills VRAM
    /// ([`crate::frontend::fill_loop`]).
    Skipped = 5,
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
    /// The status register that RTE has read, until the code knows that it is not the interpreter's.
    pub scratch: u32,
    /// The status register's upper byte, in its place. Compiled code only changes the mask in it.
    pub system: u32,
    /// The level of the interrupt that is requested, in the place of the mask, which holds it back.
    pub irq: u32,
    /// The host address of guest address 0 in the fastmem arena.
    pub fastmem: u64,
    /// That of the attributes of its pages.
    pub attrs: u64,
    /// The blocks that jumps through a register or from the stack go to ([`Targets`]).
    pub targets: u64,
    /// How a device is reached, as [`HOW_WRITE`] and the others say,
    pub how: u32,
    /// and for a read the address of the word that the processor has fetched last before.
    pub fetched: u32,
    /// The bus, for an access of a device and for events.
    pub bus: u64,
    /// The clock at which no cycles are left: how the code tells what time it is.
    pub end: u64,
    /// The accesses of devices that compiled code had the bus do.
    pub devices: u64,
    /// The frame that runs, as the VDP counts them.
    pub frame: u64,
    /// The times that compiled code had the bus run the events that were due.
    pub events: u64,
    /// The two words that the processor has fetched at `pc`, where the memory there may hold others by
    /// now.
    pub prefetched: Option<[u16; 2]>,
}

/// [`JitCtx::how`]: the cycles from the block's entry to the access,
pub const HOW_BEFORE: u32 = 0xFFFF;
/// the bytes of the operand from this bit on,
pub const HOW_BYTES: u32 = 16;
/// and whether it is written,
pub const HOW_WRITE: u32 = 1 << 24;
/// and the code is in RAM.
pub const HOW_IN_RAM: u32 = 1 << 25;

/// The mask of interrupts in the status register.
pub const MASK: u32 = 0x700;

/// The bit set in what the access of a device gives if the interpreter is to do it.
pub const DECLINED: u32 = 32;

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

/// Offsets of fields for the code generator, each a displacement of a byte.
pub mod off {
    use super::*;

    const fn near(offset: usize) -> i8 {
        assert!(offset <= i8::MAX as usize, "a field that compiled code uses, out of a byte's reach");
        offset as i8
    }

    pub const D: i8 = near(offset_of!(JitCtx, d));
    pub const A: i8 = near(offset_of!(JitCtx, a));
    pub const X: i8 = near(offset_of!(JitCtx, x));
    pub const FLAGS: i8 = near(offset_of!(JitCtx, flags));
    pub const LEFT: i8 = near(offset_of!(JitCtx, left));
    pub const PC: i8 = near(offset_of!(JitCtx, pc));
    pub const REASON: i8 = near(offset_of!(JitCtx, reason));
    pub const SCRATCH: i8 = near(offset_of!(JitCtx, scratch));
    pub const SYSTEM: i8 = near(offset_of!(JitCtx, system));
    pub const IRQ: i8 = near(offset_of!(JitCtx, irq));
    pub const FASTMEM: i8 = near(offset_of!(JitCtx, fastmem));
    pub const ATTRS: i8 = near(offset_of!(JitCtx, attrs));
    pub const TARGETS: i8 = near(offset_of!(JitCtx, targets));
    pub const HOW: i8 = near(offset_of!(JitCtx, how));
    pub const FETCHED: i8 = near(offset_of!(JitCtx, fetched));
    pub const TARGET_PC: i8 = near(offset_of!(Target, pc));
    pub const TARGET_ENTRY: i8 = near(offset_of!(Target, entry));
}
