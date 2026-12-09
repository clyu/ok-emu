//! The S-CPU's own registers ($4016-$4017, $4200-$421F, but DMA's): interrupts and their
//! timer, the multiplier and divider, the controller ports.
//!
//! References: fullsnes ("SNES I/O Map", "SNES Maths Multiply/Divide", "SNES Controllers"),
//! the SNESdev wiki ("MMIO registers", "Multiplication", "Division").

use serde::{Deserialize, Serialize};

/// Buttons of a standard controller, in the order it shifts them out (B first) and as the
/// auto-read registers hold them ($4219 the high byte, $4218 the low).
pub mod buttons {
    pub const B: u16 = 0x8000;
    pub const Y: u16 = 0x4000;
    pub const SELECT: u16 = 0x2000;
    pub const START: u16 = 0x1000;
    pub const UP: u16 = 0x0800;
    pub const DOWN: u16 = 0x0400;
    pub const LEFT: u16 = 0x0200;
    pub const RIGHT: u16 = 0x0100;
    pub const A: u16 = 0x0080;
    pub const X: u16 = 0x0040;
    pub const L: u16 = 0x0020;
    pub const R: u16 = 0x0010;
}

/// The 5A22's version, in the low bits of $4210.
pub const CPU_VERSION: u8 = 2;

/// Master cycles that the automatic read of the controllers takes.
pub const AUTO_JOYPAD_CYCLES: u64 = 4224;
/// Master cycle of the first vblank line at which it starts.
pub const AUTO_JOYPAD_AT: u64 = 256;
/// Master cycles from the counters matching HTIME/VTIME to $4211's flag reading set, if the
/// timer is still enabled then: disabling it in the cycle that ends there keeps it off.
pub const IRQ_DELAY: u64 = 10;
/// Master cycles from then to the flag latching, which has the IRQ line go active: a cycle
/// that starts before polls no IRQ. A read of $4211 meanwhile reads the flag set and leaves
/// it to latch, and disabling the timer, which clears the flag, no longer keeps it off.
pub const IRQ_LINE_DELAY: u64 = 4;
/// Master cycles into the first vblank line at which the NMI flag is set.
pub const NMI_AT: u64 = 2;
/// Master cycles from the setting of the NMI flag as vblank starts, or from the enabling of
/// NMI while the flag is set, to the NMI line going active if NMI is enabled then: a cycle
/// that starts before polls no NMI. A read of $4210 meanwhile reads the flag set and leaves
/// it so.
pub const NMI_DELAY: u64 = 4;
/// CPU cycles of a multiplication's steps, one per bit of WRMPYA.
const MUL_STEPS: u8 = 8;
/// CPU cycles of a division's steps, one per bit of the quotient.
const DIV_STEPS: u8 = 16;
/// CPU cycles after the write that starts a multiplication or a division in which the
/// multiplier and divider are busy: its steps, and the one after them in which a write still
/// starts nothing.
pub const MUL_BUSY: u32 = MUL_STEPS as u32 + 1;
pub const DIV_BUSY: u32 = DIV_STEPS as u32 + 1;

/// The registers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuIo {
    /// $4200: NMI enable (bit 7), H and V timer IRQs (bits 4-5), automatic controller read
    /// (bit 0).
    pub nmitimen: u8,
    /// $4201: the programmable I/O port.
    pub wrio: u8,
    pub wrmpya: u8,
    /// $4203 as last loaded: a write during an operation's steps does not load it.
    pub wrmpyb: u8,
    /// $4204-$4205.
    pub wrdiva: u16,
    /// $4206 as last loaded, like `wrmpyb`.
    pub wrdivb: u8,
    /// $4207-$4208, $4209-$420A: 9 bits each.
    pub htime: u16,
    pub vtime: u16,
    /// $4214-$4215.
    pub rddiv: u16,
    /// $4216-$4217.
    pub rdmpy: u16,
    /// CPU cycles until the multiplier and divider are free: the steps left, plus the one
    /// cycle after the last step in which a write still starts nothing. 0 when idle.
    alu_left: u8,
    /// The operation under way is a division.
    alu_divide: bool,
    /// $4210 bit 7: vblank has started since the last read.
    pub nmi_flag: bool,
    /// An NMI to take: the flag and the enable both became set.
    pub nmi_pending: bool,
    /// $4211 bit 7 as latched, which is also the IRQ line; reads see it set from a little
    /// before ([`IRQ_LINE_DELAY`]).
    pub irq_flag: bool,
    /// $4218-$421F: the four controllers as the automatic read left them.
    pub joy: [u16; 4],
    /// The automatic read is going on ($4212 bit 0).
    pub joy_busy: bool,
    /// $4016 bit 0 as last written: the controllers latch their buttons while it is set.
    pub strobe: bool,
    /// The bits of the two ports that $4016 and $4017 shift out next.
    pub shift: [u16; 2],
}

impl CpuIo {
    /// The registers after a reset: interrupts off, the I/O port all ones.
    pub fn reset(&mut self) {
        self.nmitimen = 0;
        self.wrio = 0xFF;
        self.nmi_flag = false;
        self.nmi_pending = false;
        self.irq_flag = false;
        self.joy_busy = false;
    }

    pub fn nmi_enabled(&self) -> bool {
        self.nmitimen & 0x80 != 0
    }

    /// The timer IRQ's mode: 0 off, 1 at HTIME on every line, 2 at the start of line VTIME,
    /// 3 at HTIME of line VTIME.
    pub fn irq_mode(&self) -> u8 {
        (self.nmitimen >> 4) & 3
    }

    pub fn auto_joypad(&self) -> bool {
        self.nmitimen & 1 != 0
    }

    /// Master cycles into a line at which the counters match HTIME: (HTIME + 1) dots of 4.
    pub fn htime_cycles(&self) -> u64 {
        (u64::from(self.htime) + 1) * 4
    }

    /// Whether a multiplication or division is under way. While it is, the CPU runs one cycle
    /// at a time and calls `alu_cycle` for each.
    #[inline(always)]
    pub fn alu_busy(&self) -> bool {
        self.alu_left != 0
    }

    /// One CPU cycle of the multiplier and the divider. The CPU calls this on every cycle.
    #[inline(always)]
    pub fn alu_cycle(&mut self) {
        if self.alu_left != 0 {
            self.alu_step();
        }
    }

    /// A cycle of the operation under way.
    ///
    /// A multiplication goes through RDDIV, loaded with WRMPYB:WRMPYA, from its low bit: each
    /// step adds WRMPYB shifted to that bit's place to RDMPY and shifts RDDIV right, which
    /// leaves WRMPYB in RDDIV (fullsnes) and the product complete once WRMPYA's highest set
    /// bit is done (SNESdev wiki, "Multiplication").
    ///
    /// A division subtracts the divisor shifted by 15 down to 0 from RDMPY wherever it fits,
    /// and shifts each outcome into RDDIV from the right. A divisor of 0 always fits, which
    /// gives the quotient $FFFF and leaves the dividend as the remainder. That RDDIV shifts,
    /// rather than being cleared and set bit by bit, follows from a write to $4206 leaving it
    /// alone even on an operation's last cycle (Mul Div Test on a console).
    #[cold]
    #[inline(never)]
    fn alu_step(&mut self) {
        self.alu_left -= 1;
        if self.alu_left == 0 {
            return;
        }
        if self.alu_divide {
            let divisor = u32::from(self.wrdivb) << (self.alu_left - 1);
            let fits = u32::from(self.rdmpy) >= divisor;
            if fits {
                self.rdmpy -= divisor as u16;
            }
            self.rddiv = self.rddiv << 1 | u16::from(fits);
        } else {
            if self.rddiv & 1 != 0 {
                // Wraps only if a write to $4206 put a dividend in RDMPY during the steps.
                let addend = u16::from(self.wrmpyb) << (MUL_STEPS - self.alu_left);
                self.rdmpy = self.rdmpy.wrapping_add(addend);
            }
            self.rddiv >>= 1;
        }
    }

    /// $4203 is written. Consoles running Mul Div Test and wrmpyb-in-flight show three cases:
    /// - during the steps, RDMPY is cleared and nothing else changes: the operation goes on
    ///   with its operands and adds only its remaining bits;
    /// - right after the last step, the operand is loaded (RDDIV = WRMPYB:WRMPYA, RDMPY = 0)
    ///   but no operation starts;
    /// - from the cycle after that, the same load starts a multiplication.
    pub fn start_multiply(&mut self, b: u8) {
        self.rdmpy = 0;
        if self.alu_left > 1 {
            return;
        }
        self.wrmpyb = b;
        self.rddiv = u16::from(b) << 8 | u16::from(self.wrmpya);
        if self.alu_left == 0 {
            self.alu_left = MUL_BUSY as u8;
            self.alu_divide = false;
        }
    }

    /// $4206 is written. As for $4203 (Mul Div Test on a console), with the dividend put back
    /// in RDMPY in all three cases and RDDIV left alone: during the steps, the division goes
    /// on with its divisor from the restored dividend, keeping the quotient bits it has.
    pub fn start_divide(&mut self, b: u8) {
        self.rdmpy = self.wrdiva;
        if self.alu_left > 1 {
            return;
        }
        self.wrdivb = b;
        if self.alu_left == 0 {
            self.alu_left = DIV_BUSY as u8;
            self.alu_divide = true;
        }
    }

    /// The controllers latch their buttons, `pads`, for $4016 and $4017 to shift out.
    pub fn latch(&mut self, pads: [u16; 2]) {
        self.shift = pads;
    }

    /// The next bit of port `port` ($4016 or $4017): a controller shifts out its 16 bits,
    /// then ones.
    pub fn shift_out(&mut self, port: usize, pads: [u16; 2]) -> u8 {
        if self.strobe {
            return u8::from(pads[port] & 0x8000 != 0);
        }
        let bit = u8::from(self.shift[port] & 0x8000 != 0);
        self.shift[port] = self.shift[port] << 1 | 1;
        bit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(io: &mut CpuIo, cycles: usize) {
        for _ in 0..cycles {
            io.alu_cycle();
        }
    }

    #[test]
    fn multiplying_takes_eight_cycles() {
        let mut io = CpuIo { wrmpya: 200, ..CpuIo::default() };
        io.start_multiply(123);
        run(&mut io, 3);
        assert_ne!(io.rdmpy, 200 * 123, "not done yet");
        run(&mut io, 5);
        assert_eq!(io.rdmpy, 200 * 123);
        assert_eq!(io.rddiv, 123, "WRMPYA shifted out, WRMPYB left");
    }

    #[test]
    fn dividing_takes_sixteen_cycles() {
        let mut io = CpuIo { wrdiva: 50_000, ..CpuIo::default() };
        io.start_divide(7);
        run(&mut io, 16);
        assert_eq!((io.rddiv, io.rdmpy), (50_000 / 7, 50_000 % 7));
        let mut io = CpuIo { wrdiva: 1234, ..CpuIo::default() };
        io.start_divide(0);
        run(&mut io, 16);
        assert_eq!((io.rddiv, io.rdmpy), (0xFFFF, 1234), "by zero");
    }

    #[test]
    fn a_write_on_the_last_cycle_loads_but_starts_nothing() {
        let mut io = CpuIo { wrmpya: 0x77, ..CpuIo::default() };
        io.start_multiply(0x70);
        run(&mut io, 8);
        io.start_multiply(0x80);
        assert_eq!((io.rddiv, io.rdmpy), (0x8077, 0));
        run(&mut io, 16);
        assert_eq!((io.rddiv, io.rdmpy), (0x8077, 0), "nothing ran");

        let mut io = CpuIo { wrdiva: 0x7622, ..CpuIo::default() };
        io.start_divide(0xD9);
        run(&mut io, 16);
        let quotient = io.rddiv;
        io.start_divide(0xFF);
        run(&mut io, 16);
        assert_eq!((io.rddiv, io.rdmpy), (quotient, 0x7622), "nothing ran");
    }

    #[test]
    fn a_write_after_the_last_cycle_starts_again() {
        let mut io = CpuIo { wrmpya: 0xFF, ..CpuIo::default() };
        io.start_multiply(0xFF);
        run(&mut io, 9);
        io.start_multiply(0x80);
        run(&mut io, 8);
        assert_eq!(io.rdmpy, 0xFF * 0x80);
    }

    #[test]
    fn controllers_shift_out_their_buttons_then_ones() {
        let mut io = CpuIo::default();
        let pads = [buttons::B | buttons::R, 0];
        io.latch(pads);
        let bits: Vec<u8> = (0..17).map(|_| io.shift_out(0, pads)).collect();
        assert_eq!(bits, [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1]);
    }
}
