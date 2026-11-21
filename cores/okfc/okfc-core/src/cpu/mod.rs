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
    /// The NMI edge detector's output: an edge has been detected and not serviced.
    pub nmi_detected: bool,
    /// The last poll saw the edge detector's output: an NMI will be taken at the next
    /// instruction boundary.
    pub nmi_polled: bool,
    /// Level of the NMI line at the end of the last bus cycle, which the next one is compared
    /// with to find an edge.
    pub nmi_level: bool,
    /// The IRQ level detector's output: the line was asserted with the I flag clear at the end
    /// of the last bus cycle.
    pub irq_asserted: bool,
    /// The last poll saw the level detector's output: an IRQ will be taken at the next
    /// instruction boundary.
    pub irq_polled: bool,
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
            nmi_detected: false,
            nmi_polled: false,
            nmi_level: false,
            irq_asserted: false,
            irq_polled: false,
            jammed: false,
        }
    }

    /// Run the 7-cycle reset sequence: two dummy reads, three suppressed stack pushes
    /// (performed as reads), then the reset vector fetch.
    pub fn reset<B: CpuBus>(&mut self, bus: &mut B) {
        self.jammed = false;
        // The nesdev page does not say what a reset does to an edge already latched. It starts
        // the CPU afresh here: nothing from before it is serviced. The detectors go on running
        // during the sequence, so an edge in it is taken after the handler's first instruction.
        self.nmi_detected = false;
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
        self.forget_polls();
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
        self.nmi_polled || self.irq_polled
    }

    /// The interrupt sequences do not poll (nesdev, "CPU interrupts"): whatever their cycles
    /// sampled waits for a poll in the handler's first instruction.
    #[inline]
    fn forget_polls(&mut self) {
        self.nmi_polled = false;
        self.irq_polled = false;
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

    /// Called at the end of every bus cycle.
    ///
    /// The detectors sample their lines during phi2 and their outputs change in phi1 of the next
    /// cycle, so the poll of this cycle sees what they sampled at the end of the previous one:
    /// "it's really the status of the interrupt lines at the end of the second-to-last cycle
    /// that matters" (nesdev, "CPU interrupts"). The poll therefore comes first. The IRQ line is
    /// read whatever the I flag: testing the flag first to skip it took 3-7% more cycles in the
    /// three games measured.
    #[inline(always)]
    fn end_cycle<B: CpuBus>(&mut self, bus: &B) {
        self.nmi_polled = self.nmi_detected;
        self.irq_polled = self.irq_asserted;
        let nmi = bus.nmi_line();
        self.nmi_detected |= nmi & !self.nmi_level;
        self.nmi_level = nmi;
        self.irq_asserted = bus.irq_line() & (self.p & FLAG_I == 0);
    }
}
