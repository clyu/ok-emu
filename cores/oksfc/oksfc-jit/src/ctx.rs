//! State shared between the dispatcher and generated code.

use std::mem::offset_of;

use crate::frontend::BlockKey;

/// Why compiled code returned to the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitReason {
    /// The block ended: go on at `exit_pc`.
    Next = 0,
    /// The instruction at `exit_pc` is the interpreter's: it reached something but memory by an
    /// access that compiled code does not do there, or needs decimal arithmetic or a page
    /// crossing that it does not do. Nothing of it was done.
    Interpret = 1,
    /// The instruction at `exit_pc` might not end before the next event, which it may not run
    /// through ([`oksfc_core::bus::SysBus::pass_events`]), or comes after one that leaves
    /// something to be done before it ([`JitCtx::stop`]): the interpreter runs it. Or it is the
    /// SA-1's, which has run as far as it was to.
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
    /// The next event: the S-CPU's compiled code runs an instruction that may reach this master
    /// cycle only if it may run through the events ([`oksfc_core::bus::SysBus::pass_events`]).
    /// The SA-1's runs those that start before it ([`oksfc_core::sa1::Sa1Engine::run`]).
    pub deadline: u64,
    /// The 24-bit address to go on at.
    pub exit_pc: u32,
    pub reason: u32,
    /// The SA-1's: the 24-bit address of the head of its polling loop, and the host address of the
    /// jumps back that its finder of polling loops lets go by before it looks into a loop
    /// ([`oksfc_core::sa1::Sa1Run::head`], [`oksfc_core::sa1::Sa1Run::retries`]).
    pub head: u32,
    pub retries: u64,
    /// The blocks that compiled code goes on in after an instruction whose jump leads to an
    /// address that it reads ([`Targets`]), and the key ([`BlockKey::packed`]) that it last did not
    /// find among them.
    pub targets: u64,
    pub wanted: u32,
    /// The SA-1's: the chip (`*mut Sa1Run`) while compiled code runs.
    pub sa1: u64,
    /// The S-CPU's: the bus (`*mut SysBus`) while compiled code runs, the master cycle before
    /// which it may run through the events, 0 where the bus has not found it
    /// ([`oksfc_core::bus::SysBus::pass_until`]), and the times it ran through events
    /// ([`oksfc_core::bus::SysBus::pass_events`]).
    pub bus: u64,
    pub clear: u64,
    pub passed: u64,
    /// The S-CPU's: the cycle of its block, counted from the block's start, up to which the
    /// multiplier and divider have run while compiled code runs, once a write of the block may
    /// have started them (`alu_access` in [`crate::x64`]).
    pub alu_at: u32,
    /// The S-CPU's instruction that compiled code runs through the HDMA of a line, whose cycles
    /// then pass on the bus ([`oksfc_core::bus::SysBus::pass_hdma`]): those that it may take
    /// (`Cycles` in [`crate::x64`]), 0 for none, and the master cycle that it starts at.
    pub through: u64,
    pub through_at: u64,
    /// The S-CPU's: the master cycle at which the bus last was where compiled code is, as that
    /// started or at the end of its last instruction that reached something but memory
    /// (`io_access` in [`crate::x64`]). An event due there is one that it scheduled, for the
    /// processor's next cycle.
    pub synced: u64,
    /// The S-CPU's: the last instruction left something that compiled code does not do or see
    /// before the next, which is not to run: a request of an interrupt, DMA that waits, code
    /// mapped otherwise or fetched at another speed, the frame's end.
    pub stop: u32,
}

/// An entry of the SA-1's pages as generated code reads them (`r15` points at the first):
/// for the page of [`oksfc_core::sa1::PAGE_SIZE`] bytes, the host address that the guest
/// address 0 would have if the whole space were laid out as the page is, for reads and for
/// writes, 0 where compiled code does not reach it; and the master cycles of an access.
#[derive(Debug, Default, Clone, Copy)]
#[repr(C)]
pub struct Sa1Page {
    pub read: u64,
    pub write: u64,
    pub cycles: u64,
    _pad: u64,
}

impl Sa1Page {
    /// Of a page at guest address `addr` of memory at `host`, read-only or not, whose
    /// accesses take `cycles`.
    pub fn memory(addr: u32, host: usize, writable: bool, cycles: u64) -> Self {
        let base = (host as u64).wrapping_sub(addr.into());
        Self { read: base, write: if writable { base } else { 0 }, cycles, _pad: 0 }
    }

    /// Of a page that compiled code does not reach.
    pub fn other(cycles: u64) -> Self {
        Self { cycles, ..Self::default() }
    }
}

/// Log2 of the size of [`Sa1Page`].
pub const SA1_PAGE_SHIFT: u32 = 5;
const _: () = assert!(size_of::<Sa1Page>() == 1 << SA1_PAGE_SHIFT);

/// Log2 of the slots of [`Targets`].
pub const TARGET_BITS: u32 = 10;

/// Blocks by their keys ([`BlockKey::packed`]), one for each slot: where a return, or a jump
/// through a pointer, finds the code of the block that it leads to. The dispatcher puts there
/// the block that it runs after such an exit did not find it, or for the SA-1, whose runs find
/// the block that they start in there too, any that it runs, and takes out those that it drops.
#[derive(Debug)]
pub struct Targets(Box<[Target; 1 << TARGET_BITS]>);

/// A slot of [`Targets`]: a block's key, 0 in an empty slot, and its entry.
#[derive(Debug, Default, Clone, Copy)]
#[repr(C)]
pub struct Target {
    key: u32,
    entry: u64,
}

/// Log2 of the size of [`Target`].
pub const TARGET_SHIFT: u32 = 4;
const _: () = assert!(size_of::<Target>() == 1 << TARGET_SHIFT);

/// What a key is multiplied by to get its slot, the top bits of the product: consecutive
/// addresses go to slots far apart.
pub const TARGET_HASH: u32 = 0x9E37_79B1;

impl Default for Targets {
    fn default() -> Self {
        Self(Box::new([Target::default(); 1 << TARGET_BITS]))
    }
}

impl Targets {
    pub fn as_ptr(&self) -> *const Target {
        self.0.as_ptr()
    }

    fn slot(&mut self, key: u32) -> &mut Target {
        &mut self.0[(key.wrapping_mul(TARGET_HASH) >> (32 - TARGET_BITS)) as usize]
    }

    /// The entry of the block of `key`, if it is there.
    pub fn get(&mut self, key: BlockKey) -> Option<usize> {
        let key = key.packed();
        let slot = *self.slot(key);
        (slot.key == key).then_some(slot.entry as usize)
    }

    /// The block of `key` is at `entry`.
    pub fn put(&mut self, key: BlockKey, entry: usize) {
        let key = key.packed();
        *self.slot(key) = Target { key, entry: entry as u64 };
    }

    /// The block of `key` is dropped.
    pub fn take(&mut self, key: BlockKey) {
        let key = key.packed();
        let slot = self.slot(key);
        if slot.key == key {
            *slot = Target::default();
        }
    }

    pub fn clear(&mut self) {
        self.0.fill(Target::default());
    }
}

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
    pub const D: i8 = near(offset_of!(JitCtx, d));
    pub const DB: i8 = near(offset_of!(JitCtx, db));
    pub const P: i8 = near(offset_of!(JitCtx, p));
    pub const MDR: i8 = near(offset_of!(JitCtx, mdr));
    pub const CLOCK: i8 = near(offset_of!(JitCtx, clock));
    pub const FASTMEM: i8 = near(offset_of!(JitCtx, fastmem));
    pub const INSN_CLOCK: i8 = near(offset_of!(JitCtx, insn_clock));
    pub const DEADLINE: i8 = near(offset_of!(JitCtx, deadline));
    pub const EXIT_PC: i8 = near(offset_of!(JitCtx, exit_pc));
    pub const REASON: i8 = near(offset_of!(JitCtx, reason));
    pub const HEAD: i8 = near(offset_of!(JitCtx, head));
    pub const RETRIES: i8 = near(offset_of!(JitCtx, retries));
    pub const CLEAR: i8 = near(offset_of!(JitCtx, clear));
    pub const TARGETS: i8 = near(offset_of!(JitCtx, targets));
    pub const WANTED: i8 = near(offset_of!(JitCtx, wanted));
    pub const TARGET_KEY: i8 = near(offset_of!(Target, key));
    pub const TARGET_ENTRY: i8 = near(offset_of!(Target, entry));
    pub const PAGE_READ: i8 = near(offset_of!(Sa1Page, read));
    pub const PAGE_WRITE: i8 = near(offset_of!(Sa1Page, write));
    pub const PAGE_CYCLES: i8 = near(offset_of!(Sa1Page, cycles));
}
