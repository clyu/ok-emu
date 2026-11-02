//! Ricoh 2A03 CPU core (6502 without decimal mode).
//!
//! The interpreter is cycle-exact at the bus level: every CPU cycle performs exactly one bus
//! access (including dummy reads/writes), so a bus implementation can derive time from the
//! number of accesses. Interrupt lines are sampled at the end of every cycle, which reproduces
//! the "poll on the second-to-last cycle" behaviour of the real chip.

pub mod disasm;
mod interp;
pub mod opcodes;

use serde::{Deserialize, Serialize};

/// Carry flag.
pub const FLAG_C: u8 = 0x01;
/// Zero flag.
pub const FLAG_Z: u8 = 0x02;
/// Interrupt disable flag.
pub const FLAG_I: u8 = 0x04;
/// Decimal flag (stored but ignored by the 2A03 ALU).
pub const FLAG_D: u8 = 0x08;
/// Break flag (only exists on the stack copy of P).
pub const FLAG_B: u8 = 0x10;
/// Unused flag (always reads as 1).
pub const FLAG_U: u8 = 0x20;
/// Overflow flag.
pub const FLAG_V: u8 = 0x40;
/// Negative flag.
pub const FLAG_N: u8 = 0x80;

/// NMI vector address.
pub const VECTOR_NMI: u16 = 0xFFFA;
/// Reset vector address.
pub const VECTOR_RESET: u16 = 0xFFFC;
/// IRQ/BRK vector address.
pub const VECTOR_IRQ: u16 = 0xFFFE;

/// The CPU's view of the system bus.
///
/// Each `read`/`write` call is exactly one CPU cycle.
pub trait CpuBus {
    /// Perform a bus read cycle.
    fn read(&mut self, addr: u16) -> u8;
    /// Perform a bus write cycle.
    fn write(&mut self, addr: u16, value: u8);
    /// Side-effect-free read used by debuggers and tracers.
    fn peek(&self, addr: u16) -> u8;
    /// Read cycle of an interrupt vector byte, in an interrupt sequence or BRK. Boards that
    /// watch for the NMI vector fetch (MMC5) hear it here.
    fn read_vector(&mut self, addr: u16) -> u8 {
        self.read(addr)
    }
    /// Level of the NMI input (true = asserted). Sampled at the end of every cycle.
    fn nmi_line(&self) -> bool {
        false
    }
    /// Level of the IRQ input (true = asserted). Sampled at the end of every cycle.
    fn irq_line(&self) -> bool {
        false
    }
}

/// Architectural registers plus the interrupt-pipeline latches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(C)]
pub struct Cpu {
    pub pc: u16,
    pub a: u8,
    pub x: u8,
    pub y: u8,
    pub s: u8,
    /// Status register. Bit 5 (U) is always set and bit 4 (B) is always clear here.
    pub p: u8,
    /// An NMI edge was detected and has not been serviced yet.
    pub nmi_pending: bool,
    /// `nmi_pending` as of the end of the previous cycle.
    pub prev_nmi_pending: bool,
    /// NMI line level at the end of the previous cycle (for edge detection).
    pub prev_nmi_line: bool,
    /// IRQ line asserted and not masked at the end of the last cycle.
    pub irq_ready: bool,
    /// `irq_ready` as of the end of the previous cycle.
    pub prev_irq_ready: bool,
    /// The CPU executed a JAM opcode and is halted until reset.
    pub jammed: bool,
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    /// Power-on register state (before the reset sequence runs).
    pub const fn new() -> Self {
        Self {
            pc: 0,
            a: 0,
            x: 0,
            y: 0,
            s: 0,
            p: FLAG_U | FLAG_I,
            nmi_pending: false,
            prev_nmi_pending: false,
            prev_nmi_line: false,
            irq_ready: false,
            prev_irq_ready: false,
            jammed: false,
        }
    }

    /// Run the 7-cycle reset sequence: two dummy reads, three suppressed stack pushes
    /// (performed as reads), then the reset vector fetch.
    pub fn reset<B: CpuBus>(&mut self, bus: &mut B) {
        self.jammed = false;
        self.nmi_pending = false;
        self.prev_nmi_pending = false;
        self.irq_ready = false;
        self.prev_irq_ready = false;
        self.read(bus, self.pc);
        self.read(bus, self.pc);
        for _ in 0..3 {
            self.read(bus, 0x0100 | u16::from(self.s));
            self.s = self.s.wrapping_sub(1);
        }
        self.p |= FLAG_I;
        let lo = self.read(bus, VECTOR_RESET);
        let hi = self.read(bus, VECTOR_RESET + 1);
        self.pc = u16::from_le_bytes([lo, hi]);
    }

    /// Status register as pushed by PHP/BRK (B set) or by hardware interrupts (B clear).
    #[inline]
    pub const fn p_for_push(&self, brk: bool) -> u8 {
        if brk { self.p | FLAG_B | FLAG_U } else { (self.p & !FLAG_B) | FLAG_U }
    }

    /// Load P from a value pulled off the stack (B dropped, U forced).
    #[inline]
    pub fn set_p_from_stack(&mut self, v: u8) {
        self.p = (v & !FLAG_B) | FLAG_U;
    }

    #[inline]
    pub const fn flag(&self, f: u8) -> bool {
        self.p & f != 0
    }

    #[inline]
    pub fn set_flag(&mut self, f: u8, on: bool) {
        if on {
            self.p |= f;
        } else {
            self.p &= !f;
        }
    }

    /// Will an interrupt be taken at the next instruction boundary?
    #[inline]
    pub const fn interrupt_pending(&self) -> bool {
        self.prev_nmi_pending || self.prev_irq_ready
    }

    /// One bus read cycle followed by interrupt sampling.
    #[inline(always)]
    pub(crate) fn read<B: CpuBus>(&mut self, bus: &mut B, addr: u16) -> u8 {
        let v = bus.read(addr);
        self.end_cycle(bus);
        v
    }

    /// [`Cpu::read`] of an interrupt vector byte ([`CpuBus::read_vector`]).
    #[inline(always)]
    pub(crate) fn read_vector<B: CpuBus>(&mut self, bus: &mut B, addr: u16) -> u8 {
        let v = bus.read_vector(addr);
        self.end_cycle(bus);
        v
    }

    /// One bus write cycle followed by interrupt sampling.
    #[inline(always)]
    pub(crate) fn write<B: CpuBus>(&mut self, bus: &mut B, addr: u16, value: u8) {
        bus.write(addr, value);
        self.end_cycle(bus);
    }

    /// Sample the interrupt inputs at the end of a cycle.
    ///
    /// NMI is edge-triggered: a rising edge of the (active-high) line sets `nmi_pending`.
    /// IRQ is level-triggered and masked by the I flag. The `prev_*` copies implement the
    /// one-cycle delay that makes the CPU act on the state from the second-to-last cycle.
    #[inline(always)]
    fn end_cycle<B: CpuBus>(&mut self, bus: &B) {
        self.prev_nmi_pending = self.nmi_pending;
        let nmi = bus.nmi_line();
        if nmi && !self.prev_nmi_line {
            self.nmi_pending = true;
        }
        self.prev_nmi_line = nmi;
        self.prev_irq_ready = self.irq_ready;
        self.irq_ready = bus.irq_line() && self.p & FLAG_I == 0;
    }
}
