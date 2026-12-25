//! The Z80, run a machine cycle at a time.
//!
//! [`Cpu::step`] runs an instruction on a [`Bus`], which sees every access in its order and
//! keeps the time: an opcode fetch takes 4 cycles, an access of memory 3 and one of a port 4,
//! besides what the bus adds.
//!
//! The accesses, their order and their cycles are those of the vectors of
//! `tests/single_step_z80.rs`, and so are the flags that Zilog leaves undefined.

pub mod disasm;
mod exec;

pub use disasm::disassemble;

use serde::{Deserialize, Serialize};

/// What a [`Cpu`] is connected to.
pub trait Bus {
    /// Reads an opcode, or the byte after a prefix: 4 cycles.
    fn fetch(&mut self, addr: u16) -> u8;
    /// 3 cycles.
    fn read(&mut self, addr: u16) -> u8;
    /// 3 cycles.
    fn write(&mut self, addr: u16, value: u8);
    /// 4 cycles.
    fn input(&mut self, port: u16) -> u8;
    /// 4 cycles.
    fn output(&mut self, port: u16, value: u8);
    /// `cycles` pass without an access.
    fn idle(&mut self, cycles: u32);
}

/// The numbers of the 8-bit registers in `Cpu::r`: those of opcodes, with F where they have
/// (HL).
pub const B: usize = 0;
pub const C: usize = 1;
pub const D: usize = 2;
pub const E: usize = 3;
pub const H: usize = 4;
pub const L: usize = 5;
pub const F: usize = 6;
pub const A: usize = 7;

/// The processor: its state between instructions.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Cpu {
    pub r: [u8; 8],
    /// The registers that EXX and EX AF,AF' swap in.
    pub alt: [u8; 8],
    pub ix: u16,
    pub iy: u16,
    pub sp: u16,
    pub pc: u16,
    /// The internal register that addresses pass through, which some flags show.
    pub wz: u16,
    pub i: u8,
    pub refresh: u8,
    pub iff1: bool,
    pub iff2: bool,
    pub im: u8,
    /// Stopped by HALT, until an interrupt.
    pub halted: bool,
    /// The last instruction was EI or a prefix, after which no interrupt is taken.
    pub hold: bool,
    /// The last instruction was LD A,I or LD A,R, whose P/V an interrupt spoils.
    pub iff_read: bool,
    /// F if the last instruction set it, and otherwise 0: SCF and CCF show it.
    pub q: u8,
}

impl Cpu {
    /// Takes the reset signal.
    pub fn reset(&mut self) {
        self.pc = 0;
        self.i = 0;
        self.refresh = 0;
        self.im = 0;
        self.iff1 = false;
        self.iff2 = false;
        self.halted = false;
        self.hold = false;
        self.iff_read = false;
        self.q = 0;
    }

    /// The 16-bit register whose high byte is `r[high]`.
    pub fn pair(&self, high: usize) -> u16 {
        u16::from_be_bytes([self.r[high], self.r[high + 1]])
    }

    pub fn set_pair(&mut self, high: usize, v: u16) {
        [self.r[high], self.r[high + 1]] = v.to_be_bytes();
    }

    pub fn af(&self) -> u16 {
        u16::from_be_bytes([self.r[A], self.r[F]])
    }

    pub fn set_af(&mut self, v: u16) {
        [self.r[A], self.r[F]] = v.to_be_bytes();
    }

    /// Whether an interrupt that is requested would be taken before the next instruction.
    pub fn takes_interrupts(&self) -> bool {
        self.iff1 && !self.hold
    }
}
