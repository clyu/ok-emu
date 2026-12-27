//! The R3000A: registers, exceptions, and the interpreter ([`exec`]).
//!
//! The state between two instructions has the address of the next one and of the one after it,
//! which a branch changes: the instruction after a branch, in its delay slot, runs first. It also
//! has the value that a load read, which its register gets only after the next instruction.
//!
//! An instruction takes a cycle, and those that its accesses, the fetch among them, wait for. The
//! multiplier and the GTE go on working meanwhile, and only reading their results waits for them.

mod disasm;
pub mod exec;

use serde::{Deserialize, Serialize};

pub use disasm::{Flow, GTE_CONTROL, GTE_DATA, disassemble, flow};

use crate::gte::Gte;

/// The names of the registers, as programs use them.
pub const REGISTER_NAMES: [&str; 32] = [
    "zero", "at", "v0", "v1", "a0", "a1", "a2", "a3", "t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "s0", "s1", "s2",
    "s3", "s4", "s5", "s6", "s7", "t8", "t9", "k0", "k1", "gp", "sp", "fp", "ra",
];

/// Where the processor starts.
pub const RESET_VECTOR: u32 = 0xBFC0_0000;

/// Bits of the status register.
pub mod sr {
    /// Interrupts are taken.
    pub const IEC: u32 = 1;
    /// Loads and stores go to the instruction cache instead of memory.
    pub const ISC: u32 = 1 << 16;
    /// The exception vectors are in ROM.
    pub const BEV: u32 = 1 << 22;
    /// The first of the bits that make a coprocessor usable.
    pub const CU0: u32 = 1 << 28;
    /// The bits that a program can write.
    pub const WRITABLE: u32 = 0xF27F_FF3F;
}

/// The bit of the cause register for the interrupt controller's request.
pub const CAUSE_IRQ: u32 = 1 << 10;
/// Its two bits that a program sets itself.
pub const CAUSE_SOFTWARE: u32 = 3 << 8;

/// Bits of the register that controls hardware breakpoints, DCIC.
pub mod dcic {
    /// What was hit: anything, an instruction, data, read or written.
    pub const HIT: u32 = 1 << 0;
    pub const HIT_CODE: u32 = 1 << 1;
    pub const HIT_DATA: u32 = 1 << 2;
    pub const HIT_READ: u32 = 1 << 3;
    pub const HIT_WRITE: u32 = 1 << 4;
    /// The rest is in effect.
    pub const ENABLE: u32 = 1 << 23;
    pub const CODE: u32 = 1 << 24;
    pub const DATA: u32 = 1 << 25;
    pub const READ: u32 = 1 << 26;
    pub const WRITE: u32 = 1 << 27;
    /// At addresses from 0x8000_0000 on; at those below, the bit after it.
    pub const KERNEL: u32 = 1 << 29;
    /// A hit is an exception.
    pub const TRAP: u32 = 1 << 31;
}

/// Why an exception was taken, as the cause register has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Exception {
    Interrupt = 0x0,
    AddressLoad = 0x4,
    AddressStore = 0x5,
    BusFetch = 0x6,
    BusData = 0x7,
    Syscall = 0x8,
    Break = 0x9,
    Reserved = 0xA,
    Coprocessor = 0xB,
    Overflow = 0xC,
}

/// The system coprocessor's registers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct Cop0 {
    pub sr: u32,
    /// Without [`CAUSE_IRQ`], which is the interrupt controller's.
    pub cause: u32,
    pub epc: u32,
    pub bad_vaddr: u32,
    pub tar: u32,
    /// The registers of hardware breakpoints: BPC, BDA, DCIC, BDAM and BPCM.
    pub debug: [u32; 5],
}

/// [`Cpu::delay`]: the next instruction is in no delay slot,
pub const NO_DELAY: u32 = 0;
/// in that of a branch not taken,
pub const DELAY: u32 = 1;
/// or of one taken.
pub const DELAY_TAKEN: u32 = 2;

/// The processor's state between two instructions. Compiled code works on it in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[repr(C)]
pub struct Cpu {
    pub r: [u32; 32],
    pub hi: u32,
    pub lo: u32,
    /// The address of the next instruction,
    pub pc: u32,
    /// and of the one after it.
    pub next_pc: u32,
    /// [`NO_DELAY`], [`DELAY`] or [`DELAY_TAKEN`].
    pub delay: u32,
    /// The register that gets `load_value` once the next instruction has read its operands; 0 for
    /// none.
    pub load: u32,
    pub load_value: u32,
    /// 1 after a write to the status register: one more instruction comes before an interrupt.
    pub hold: u32,
    pub cop0: Cop0,
    /// The clock at which HI and LO have the result of the last multiplication or division,
    pub product_ready: u64,
    /// and the GTE that of its last command.
    pub gte_ready: u64,
    pub gte: Gte,
}

impl Default for Cpu {
    fn default() -> Self {
        Self {
            r: [0; 32],
            hi: 0,
            lo: 0,
            pc: RESET_VECTOR,
            next_pc: RESET_VECTOR + 4,
            delay: NO_DELAY,
            load: 0,
            load_value: 0,
            hold: 0,
            cop0: Cop0 { sr: sr::BEV, ..Cop0::default() },
            product_ready: 0,
            gte_ready: 0,
            gte: Gte::default(),
        }
    }
}

impl Cpu {
    /// Go on at `pc`, with nothing left of the instruction before.
    pub fn jump(&mut self, pc: u32) {
        self.settle();
        self.pc = pc;
        self.next_pc = pc.wrapping_add(4);
        self.delay = NO_DELAY;
    }

    /// Give the register that waits for a loaded value its value.
    pub fn settle(&mut self) {
        if self.load != 0 {
            self.r[self.load as usize] = self.load_value;
            self.load = 0;
        }
    }

    /// Register `n` as a debugger shows it, a value still on its way included.
    pub fn register(&self, n: usize) -> u32 {
        if n != 0 && self.load as usize == n { self.load_value } else { self.r[n] }
    }

    /// Set register `n` between two instructions.
    pub fn set_register(&mut self, n: usize, v: u32) {
        if self.load as usize == n {
            self.load = 0;
        }
        if n != 0 {
            self.r[n] = v;
        }
    }

    /// Whether an interrupt is taken now, if the interrupt controller requests one (`irq`).
    #[inline(always)]
    pub fn interrupted(&self, irq: bool) -> bool {
        let cause = self.cop0.cause | if irq { CAUSE_IRQ } else { 0 };
        self.cop0.sr & sr::IEC != 0 && self.cop0.sr & cause & 0xFF00 != 0
    }

    /// Take an exception at the instruction `op` at `at`, which has not run, in the delay slot that
    /// `delay` says.
    pub(crate) fn except(&mut self, why: Exception, op: u32, at: u32, delay: u32) {
        self.except_to(0x80, why as u32, op, at, delay);
    }

    fn except_to(&mut self, vector: u32, code: u32, op: u32, at: u32, delay: u32) {
        self.settle();
        let cop0 = &mut self.cop0;
        cop0.cause = cop0.cause & CAUSE_SOFTWARE | code << 2 | (op >> 26 & 3) << 28;
        cop0.epc = at;
        if delay != NO_DELAY {
            cop0.epc = at.wrapping_sub(4);
            cop0.cause |= 1 << 31 | u32::from(delay == DELAY_TAKEN) << 30;
            cop0.tar = self.next_pc;
        }
        cop0.sr = cop0.sr & !0x3F | cop0.sr << 2 & 0x3C;
        let base = if cop0.sr & sr::BEV != 0 { 0xBFC0_0100 } else { 0x8000_0000 };
        self.jump(base + vector);
    }

    /// Whether hardware breakpoints are in effect, which compiled code knows nothing of.
    #[inline(always)]
    pub fn has_breakpoints(&self) -> bool {
        self.cop0.debug[2] & dcic::ENABLE != 0
    }

    /// Looks whether a breakpoint is at the address `addr`: that of the next instruction for `kinds`
    /// of [`dcic::CODE`], otherwise of the data that it goes to. Whether it is to be an exception.
    #[cold]
    fn hits_breakpoint(&mut self, addr: u32, kinds: u32, hits: u32) -> bool {
        let [code, data, control, data_mask, code_mask] = self.cop0.debug;
        let (address, mask) = if kinds & dcic::CODE != 0 { (code, code_mask) } else { (data, data_mask) };
        let mode = dcic::KERNEL << (!addr >> 31);
        if control & (kinds | mode) != kinds | mode || (addr ^ address) & mask != 0 {
            return false;
        }
        self.cop0.debug[2] |= dcic::HIT | hits;
        control & dcic::TRAP != 0
    }

    /// Takes the exception of a hardware breakpoint at the instruction at `at`.
    #[cold]
    fn except_breakpoint(&mut self, at: u32, delay: u32) {
        self.except_to(0x40, Exception::Break as u32, 0, at, delay);
    }

    /// The state without what makes no difference: the last loaded value, which stays behind once its
    /// register has it.
    pub fn canonical(&self) -> Self {
        let load_value = if self.load != 0 { self.load_value } else { 0 };
        Self { load_value, ..self.clone() }
    }

    /// The state as compiled code and the interpreter both leave it: a loaded value that no
    /// instruction can miss is in its register at once in compiled code.
    pub fn settled(&self) -> Self {
        let mut cpu = self.clone();
        cpu.settle();
        cpu.canonical()
    }
}
