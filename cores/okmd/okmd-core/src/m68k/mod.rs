//! The 68000, run a bus cycle at a time with its two words of prefetch.
//!
//! [`Cpu::step`] runs an instruction on a [`Bus`], which sees every access in the order and at
//! the cycle in which the processor makes it. [`decode`](decode()) says what an opcode does,
//! to it, the disassembler and the JIT.
//!
//! References: the MC68000's user's manual
//! (<https://www.nxp.com/docs/en/reference-manual/MC68000UM.pdf>) for the cycles of instructions
//! and exceptions; for the order of the accesses, the vectors of `tests/single_step_68000.rs`,
//! which says where they contradict the manual.

pub mod alu;
pub mod decode;
pub mod disasm;
mod exec;

pub use decode::{Op, decode};
pub use disasm::disassemble;

use serde::{Deserialize, Serialize};

/// What a [`Cpu`] is connected to. An access takes 4 cycles and what the bus adds to them; the
/// bus keeps the time. The upper byte of an address is not connected.
pub trait Bus {
    /// `cycles` pass without an access.
    fn idle(&mut self, cycles: u32);
    /// Reads a word at an even address.
    fn read16(&mut self, addr: u32) -> u16;
    fn read8(&mut self, addr: u32) -> u8;
    fn write16(&mut self, addr: u32, value: u16);
    /// Writes a byte, which the processor puts on both halves of the data bus.
    fn write8(&mut self, addr: u32, value: u8);
    /// Reads a word of the instructions.
    fn fetch(&mut self, addr: u32) -> u16;
    /// TAS's access, which reads and writes in one bus cycle of 10 cycles: gives the byte
    /// read, and writes it with bit 7 set where the bus allows that.
    fn read_modify_write(&mut self, addr: u32) -> u8;
    /// RESET's signal to the devices, which lasts 124 cycles.
    fn reset_devices(&mut self);
    /// The processor takes the interrupt of `level`: the access that gives the number of its
    /// vector, of 4 cycles or more.
    fn acknowledge(&mut self, level: u8) -> u8;
}

/// Whether the processor runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum State {
    #[default]
    Running,
    /// By STOP, until an interrupt.
    Stopped,
    /// By an address error while it took another, until a reset.
    Halted,
}

/// The upper byte of the status register: trace, supervisor and the interrupt mask.
pub const TRACE: u8 = 0x80;
pub const SUPERVISOR: u8 = 0x20;

/// The registers of the processor. The JIT reaches them in this layout.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct Regs {
    pub d: [u32; 8],
    /// `a[7]` is the stack pointer of the mode that the processor is in,
    pub a: [u32; 8],
    /// and this the one of the other mode.
    pub other_sp: u32,
    /// The address of the opcode in `ir`.
    pub pc: u32,
    /// The opcode of the next instruction, which is the first of the prefetched words,
    pub ir: u16,
    /// and the second, from `pc + 2`.
    pub irc: u16,
    /// X, N, Z, V and C: the lower byte of the status register.
    pub ccr: u8,
    /// The upper byte of the status register.
    pub system: u8,
    pub state: State,
}

impl Regs {
    pub fn sr(&self) -> u16 {
        u16::from(self.system) << 8 | u16::from(self.ccr)
    }

    /// Sets the status register, which may change the stack pointer.
    pub fn set_sr(&mut self, sr: u16) {
        self.set_system((sr >> 8) as u8);
        self.ccr = sr as u8 & 0x1F;
    }

    fn set_system(&mut self, system: u8) {
        let system = system & 0xA7;
        if (system ^ self.system) & SUPERVISOR != 0 {
            std::mem::swap(&mut self.a[7], &mut self.other_sp);
        }
        self.system = system;
    }

    pub fn supervisor(&self) -> bool {
        self.system & SUPERVISOR != 0
    }

    /// The highest level of interrupts that wait.
    pub fn mask(&self) -> u8 {
        self.system & 7
    }

    pub fn usp(&self) -> u32 {
        if self.supervisor() { self.other_sp } else { self.a[7] }
    }

    pub fn ssp(&self) -> u32 {
        if self.supervisor() { self.a[7] } else { self.other_sp }
    }
}

/// The processor. Its registers are all of its state between instructions.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(C)]
pub struct Cpu {
    pub regs: Regs,
}
