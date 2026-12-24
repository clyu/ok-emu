//! The 65816 of the S-CPU (5A22), cycle by cycle: every call of [`Bus`] is one cycle of the
//! processor, which the bus gives the length the S-CPU gives it (6, 8 or 12 master cycles).
//!
//! Only cycles that put a valid address on the bus (VDA or VPA, W65C816S datasheet) are
//! reads or writes; the others are [`Bus::idle`], which the S-CPU makes 6 master cycles long
//! without a memory access. The second cycle of an instruction of one byte and two cycles
//! is one too, but before an interrupt, which has it read the byte after the opcode
//! ([`Bus::peek_interrupt`]). The order of the cycles, their addresses and the wrapping of
//! direct page and stack addresses in emulation mode follow the datasheet's table of
//! instruction operation, as the SingleStepTests 65816 vectors (tests/single_step.rs) show
//! them cycle by cycle.

pub mod disasm;
mod exec;

use serde::{Deserialize, Serialize};

/// Status flags (P).
pub mod flags {
    pub const C: u8 = 0x01;
    pub const Z: u8 = 0x02;
    pub const I: u8 = 0x04;
    pub const D: u8 = 0x08;
    /// Index registers 8 bits wide; in emulation mode, the break flag of a pushed P.
    pub const X: u8 = 0x10;
    /// Accumulator and memory 8 bits wide.
    pub const M: u8 = 0x20;
    pub const V: u8 = 0x40;
    pub const N: u8 = 0x80;
}

/// Interrupt vectors in bank $00.
pub mod vectors {
    pub const COP_NATIVE: u16 = 0xFFE4;
    pub const BRK_NATIVE: u16 = 0xFFE6;
    pub const NMI_NATIVE: u16 = 0xFFEA;
    pub const IRQ_NATIVE: u16 = 0xFFEE;
    pub const COP_EMULATION: u16 = 0xFFF4;
    pub const NMI_EMULATION: u16 = 0xFFFA;
    pub const RESET: u16 = 0xFFFC;
    /// IRQ and BRK in emulation mode.
    pub const IRQ_EMULATION: u16 = 0xFFFE;
}

/// An interrupt request that the bus has for the processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Interrupt {
    Nmi,
    Irq,
}

/// The processor's bus. Each call is one cycle.
pub trait Bus {
    /// Read `addr` (24 bits).
    fn read(&mut self, addr: u32) -> u8;
    /// Write `addr` (24 bits).
    fn write(&mut self, addr: u32, value: u8);
    /// A cycle without a memory access.
    fn idle(&mut self);
    /// Read a byte of an interrupt vector (24 bits, in bank $00), a cycle like [`Bus::read`]:
    /// a chip that knows the processor is fetching a vector may answer other than the memory
    /// there.
    fn vector(&mut self, addr: u32) -> u8 {
        self.read(addr)
    }
    /// The interrupt requested as of the start of the cycle just finished, which the
    /// processor polls at the end of each instruction: an NMI (which this takes, as the
    /// processor takes it), else the IRQ line's level. The processor masks an IRQ itself.
    fn interrupt(&mut self) -> Option<Interrupt>;
    /// The interrupt that the poll at the start of a cycle starting now would find requested,
    /// without taking it: what [`Bus::interrupt`] gives after that cycle, unless the cycle
    /// changes the requests.
    fn peek_interrupt(&self) -> Option<Interrupt>;
}

/// The registers and the state of the processor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cpu {
    /// The accumulator (C); A is its low byte, B its high byte.
    pub a: u16,
    pub x: u16,
    pub y: u16,
    /// The stack pointer; $01xx in emulation mode.
    pub s: u16,
    /// The direct page register.
    pub d: u16,
    /// The data bank register.
    pub db: u8,
    /// The program bank register.
    pub pb: u8,
    pub pc: u16,
    /// N V M X D I Z C. In emulation mode M and X are always 1.
    pub p: u8,
    /// Emulation mode.
    pub e: bool,
    /// STP executed: nothing but a reset goes on.
    pub stopped: bool,
    /// WAI executed: idle until an interrupt is requested.
    pub waiting: bool,
    /// The interrupt polled at the end of the last instruction, to take next.
    pub pending: Option<Interrupt>,
}

impl Default for Cpu {
    fn default() -> Self {
        Self {
            a: 0,
            x: 0,
            y: 0,
            s: 0x01FF,
            d: 0,
            db: 0,
            pb: 0,
            pc: 0,
            p: flags::M | flags::X | flags::I,
            e: true,
            stopped: false,
            waiting: false,
            pending: None,
        }
    }
}

impl Cpu {
    /// The address of the next instruction.
    pub fn pc24(&self) -> u32 {
        u32::from(self.pb) << 16 | u32::from(self.pc)
    }

    /// Whether the processor, having run the instruction at `pc`, has gone on to the one that
    /// follows it, as far as the addresses tell: a jump of no more than the longest instruction's
    /// 4 bytes on goes for that too.
    pub fn went_on_from(&self, pc: u32) -> bool {
        (1..=4).contains(&self.pc24().wrapping_sub(pc))
    }

    pub fn flag(&self, f: u8) -> bool {
        self.p & f != 0
    }

    pub fn set_flag(&mut self, f: u8, on: bool) {
        if on {
            self.p |= f;
        } else {
            self.p &= !f;
        }
    }

    /// The accumulator and memory are 8 bits wide.
    pub fn m8(&self) -> bool {
        self.p & flags::M != 0
    }

    /// The index registers are 8 bits wide.
    pub fn x8(&self) -> bool {
        self.p & flags::X != 0
    }

    /// A line of a trace: `op`, the instruction at the program counter, the registers before
    /// it, and where the picture is (line `v`, master cycle `h` in it).
    ///
    /// `00:8000  A9 12     LDA #$12        A:0000 X:0000 Y:0000 S:01FF D:0000 DB:00 P:nvMXdIzc E V:  0 H:  186`
    pub fn trace_line(&self, op: &disasm::Decoded, v: u16, h: u64) -> String {
        let bytes: Vec<String> = op.bytes[..usize::from(op.len)].iter().map(|b| format!("{b:02X}")).collect();
        let flags: String = "nvmxdizc"
            .chars()
            .enumerate()
            .map(|(i, f)| if self.p & 0x80 >> i != 0 { f.to_ascii_uppercase() } else { f })
            .collect();
        format!(
            "{:02X}:{:04X}  {:<12}{:<16}A:{:04X} X:{:04X} Y:{:04X} S:{:04X} D:{:04X} DB:{:02X} P:{flags} {} V:{v:>3} H:{h:>4}",
            self.pb,
            self.pc,
            bytes.join(" "),
            op.text(self.pc24()),
            self.a,
            self.x,
            self.y,
            self.s,
            self.d,
            self.db,
            if self.e { 'E' } else { 'N' },
        )
    }

    /// Set P, keeping what emulation mode and 8-bit index registers require.
    pub fn set_p(&mut self, p: u8) {
        self.p = p;
        self.fix_modes();
    }

    /// Emulation mode forces M, X and a stack in page 1; X set clears the index registers'
    /// high bytes.
    pub fn fix_modes(&mut self) {
        if self.e {
            self.p |= flags::M | flags::X;
            self.s = 0x0100 | (self.s & 0xFF);
        }
        if self.x8() {
            self.x &= 0xFF;
            self.y &= 0xFF;
        }
    }

    /// The reset sequence: emulation mode, the program counter from the reset vector. What
    /// else the registers hold stays (A, X and Y are not cleared).
    pub fn reset(&mut self, bus: &mut impl Bus) {
        self.e = true;
        self.d = 0;
        self.db = 0;
        self.pb = 0;
        self.s = 0x0100 | (self.s & 0xFF);
        self.p = (self.p | flags::M | flags::X | flags::I) & !flags::D;
        self.fix_modes();
        self.stopped = false;
        self.waiting = false;
        self.pending = None;
        // Two cycles, three of the stack (reads, as no write happens), the vector.
        bus.idle();
        bus.idle();
        for _ in 0..3 {
            bus.read(u32::from(self.s));
            self.s = 0x0100 | (self.s.wrapping_sub(1) & 0xFF);
        }
        let lo = bus.vector(u32::from(vectors::RESET));
        let hi = bus.vector(u32::from(vectors::RESET) + 1);
        self.pc = u16::from_le_bytes([lo, hi]);
    }

    /// Run one instruction, or take the pending interrupt, or idle one cycle while stopped
    /// or waiting.
    pub fn step(&mut self, bus: &mut impl Bus) {
        if self.stopped {
            bus.idle();
            return;
        }
        if self.waiting {
            // An interrupt request ends the wait, even an IRQ while I is set, after which
            // the next instruction runs.
            match bus.interrupt() {
                Some(i) => {
                    self.waiting = false;
                    bus.idle();
                    self.pending = Self::takes(i, self.flag(flags::I));
                }
                None => bus.idle(),
            }
            return;
        }
        let masked = if let Some(i) = self.pending.take() {
            self.interrupt(bus, i);
            self.flag(flags::I)
        } else {
            let op = self.fetch(bus);
            self.execute(bus, op)
        };
        self.pending = bus.interrupt().and_then(|i| Self::takes(i, masked));
    }

    /// The end of an instruction that compiled code ran with its last cycles on `bus`: the
    /// interrupt that they polled is taken next.
    pub fn poll_interrupts(&mut self, bus: &mut impl Bus) {
        self.pending = bus.interrupt().and_then(|i| Self::takes(i, self.flag(flags::I)));
    }

    /// `i` if the processor takes it with I as `masked`: an NMI, or an IRQ with I clear.
    fn takes(i: Interrupt, masked: bool) -> Option<Interrupt> {
        (i == Interrupt::Nmi || !masked).then_some(i)
    }

    /// Enter an interrupt handler.
    fn interrupt(&mut self, bus: &mut impl Bus, i: Interrupt) {
        // The opcode fetch that the interrupt replaces, and a cycle more.
        bus.read(self.pc24());
        bus.idle();
        if !self.e {
            self.push(bus, self.pb);
        }
        self.push(bus, (self.pc >> 8) as u8);
        self.push(bus, self.pc as u8);
        // In emulation mode the pushed P has the break flag clear.
        self.push(bus, if self.e { self.p & !flags::X } else { self.p });
        let vector = match (i, self.e) {
            (Interrupt::Nmi, false) => vectors::NMI_NATIVE,
            (Interrupt::Nmi, true) => vectors::NMI_EMULATION,
            (Interrupt::Irq, false) => vectors::IRQ_NATIVE,
            (Interrupt::Irq, true) => vectors::IRQ_EMULATION,
        };
        self.enter(bus, vector);
    }

    /// Clear D, set I, and jump through `vector` to bank 0.
    fn enter(&mut self, bus: &mut impl Bus, vector: u16) {
        self.p = (self.p | flags::I) & !flags::D;
        self.pb = 0;
        let lo = bus.vector(u32::from(vector));
        let hi = bus.vector(u32::from(vector) + 1);
        self.pc = u16::from_le_bytes([lo, hi]);
    }

    // ------------------------------------------------------------------ bus helpers

    /// The byte at the program counter, which then moves on.
    fn fetch(&mut self, bus: &mut impl Bus) -> u8 {
        let v = bus.read(self.pc24());
        self.pc = self.pc.wrapping_add(1);
        v
    }

    fn fetch16(&mut self, bus: &mut impl Bus) -> u16 {
        let lo = self.fetch(bus);
        u16::from(lo) | u16::from(self.fetch(bus)) << 8
    }

    /// Push a byte; in emulation mode the stack stays in page 1.
    fn push(&mut self, bus: &mut impl Bus, v: u8) {
        bus.write(u32::from(self.s), v);
        self.s = if self.e { 0x0100 | (self.s.wrapping_sub(1) & 0xFF) } else { self.s.wrapping_sub(1) };
    }

    fn pull(&mut self, bus: &mut impl Bus) -> u8 {
        self.s = if self.e { 0x0100 | (self.s.wrapping_add(1) & 0xFF) } else { self.s.wrapping_add(1) };
        bus.read(u32::from(self.s))
    }

    /// Push for the instructions that the 6502 does not have: the stack pointer leaves page 1
    /// in emulation mode until the instruction ends (see [`Cpu::end_new_stack`]).
    fn push_new(&mut self, bus: &mut impl Bus, v: u8) {
        bus.write(u32::from(self.s), v);
        self.s = self.s.wrapping_sub(1);
    }

    fn pull_new(&mut self, bus: &mut impl Bus) -> u8 {
        self.s = self.s.wrapping_add(1);
        bus.read(u32::from(self.s))
    }

    /// After an instruction that used [`Cpu::push_new`] or [`Cpu::pull_new`].
    fn end_new_stack(&mut self) {
        if self.e {
            self.s = 0x0100 | (self.s & 0xFF);
        }
    }

    /// The bank-0 address `offset` bytes into the direct page. In emulation mode with the
    /// low byte of D zero, the address wraps within the page.
    fn direct(&self, offset: u16) -> u32 {
        if self.e && self.d & 0xFF == 0 {
            u32::from(self.d | (offset & 0xFF))
        } else {
            u32::from(self.d.wrapping_add(offset))
        }
    }

    /// The direct page address without the wrap of emulation mode, as the 65816's own
    /// addressing modes ([dp], [dp],Y) and 16-bit accesses use it.
    fn direct_long(&self, offset: u16) -> u32 {
        u32::from(self.d.wrapping_add(offset))
    }

    /// A cycle more when the low byte of D is not zero, after a direct page operand.
    fn direct_penalty(&self, bus: &mut impl Bus) {
        if self.d & 0xFF != 0 {
            bus.idle();
        }
    }

    // ------------------------------------------------------------------ flags of results

    fn nz8(&mut self, v: u8) {
        self.set_flag(flags::Z, v == 0);
        self.set_flag(flags::N, v & 0x80 != 0);
    }

    fn nz16(&mut self, v: u16) {
        self.set_flag(flags::Z, v == 0);
        self.set_flag(flags::N, v & 0x8000 != 0);
    }

    /// N and Z of a value `wide` or 8 bits wide.
    fn nz(&mut self, v: u16, wide: bool) {
        if wide { self.nz16(v) } else { self.nz8(v as u8) }
    }

    /// Set the low byte of A, or all of C.
    fn set_a(&mut self, v: u16) {
        if self.m8() {
            self.a = (self.a & 0xFF00) | (v & 0xFF);
        } else {
            self.a = v;
        }
    }

    fn set_x(&mut self, v: u16) {
        self.x = if self.x8() { v & 0xFF } else { v };
    }

    fn set_y(&mut self, v: u16) {
        self.y = if self.x8() { v & 0xFF } else { v };
    }
}
