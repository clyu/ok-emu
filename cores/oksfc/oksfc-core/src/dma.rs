//! The S-CPU's eight DMA channels: general DMA, which stops the processor until its bytes
//! have moved between the A-bus and the B-bus, and HDMA, which moves a few bytes in each
//! line's horizontal blanking from a table.
//!
//! References: fullsnes ("SNES DMA Transfers", "SNES DMA and HDMA Timings"), the SNESdev
//! wiki ("DMA registers", "HDMA").

use serde::{Deserialize, Serialize};

/// The B-bus address of WRAM's port, $2180.
pub const WRAM_PORT: u8 = 0x80;

/// Where the S-CPU has the B-bus's registers in bank $00, as a watch names those that DMA
/// accesses.
pub const B_BUS: u32 = 0x00_2100;

/// One channel's registers ($43x0-$43xF) and HDMA state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// $43x0: direction (bit 7: B-bus to A-bus), HDMA indirect (bit 6), A-bus step (bits 3-4),
    /// transfer pattern (bits 0-2).
    pub params: u8,
    /// $43x1: the B-bus address, $2100 plus this.
    pub b_addr: u8,
    /// $43x2-$43x4: the A-bus address and bank; for HDMA, the table's start.
    pub a_addr: u16,
    pub a_bank: u8,
    /// $43x5-$43x6: DMA's byte count; HDMA's indirect address.
    pub count: u16,
    /// $43x7: HDMA's indirect bank.
    pub indirect_bank: u8,
    /// $43x8-$43x9: HDMA's current table address.
    pub table: u16,
    /// $43xA: HDMA's line counter (bit 7: a transfer on every line).
    pub line_counter: u8,
    /// $43xB and $43xF: a byte of storage.
    pub unused: u8,
    /// HDMA: transfer on this line; the table has ended for this frame.
    pub do_transfer: bool,
    pub hdma_done: bool,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            params: 0xFF,
            b_addr: 0xFF,
            a_addr: 0xFFFF,
            a_bank: 0xFF,
            count: 0xFFFF,
            indirect_bank: 0xFF,
            table: 0xFFFF,
            line_counter: 0xFF,
            unused: 0xFF,
            do_transfer: false,
            hdma_done: true,
        }
    }
}

impl Channel {
    pub fn b_to_a(&self) -> bool {
        self.params & 0x80 != 0
    }

    pub fn indirect(&self) -> bool {
        self.params & 0x40 != 0
    }

    /// Whether its HDMA writes registers of the B-bus alone, and none that reaches further:
    /// WRAM's port, or SETINI, which may move vblank.
    pub fn quiet(&self) -> bool {
        !self.b_to_a() && !self.pattern().iter().any(|&o| matches!(self.b_addr.wrapping_add(o), 0x33 | 0x80..=0x83))
    }

    /// The bytes of one transfer unit, and the B-bus offset of each.
    pub fn pattern(&self) -> &'static [u8] {
        match self.params & 7 {
            0 => &[0],
            1 => &[0, 1],
            2 | 6 => &[0, 0],
            3 | 7 => &[0, 0, 1, 1],
            4 => &[0, 1, 2, 3],
            _ => &[0, 1, 0, 1],
        }
    }

    /// Move the A-bus address of general DMA by its step: up, down or not.
    pub fn step_a(&mut self) {
        match self.params >> 3 & 3 {
            0 => self.a_addr = self.a_addr.wrapping_add(1),
            2 => self.a_addr = self.a_addr.wrapping_sub(1),
            _ => {}
        }
    }

    /// Read register $43xN.
    pub fn read(&self, n: u8) -> u8 {
        match n & 0xF {
            0 => self.params,
            1 => self.b_addr,
            2 => self.a_addr as u8,
            3 => (self.a_addr >> 8) as u8,
            4 => self.a_bank,
            5 => self.count as u8,
            6 => (self.count >> 8) as u8,
            7 => self.indirect_bank,
            8 => self.table as u8,
            9 => (self.table >> 8) as u8,
            0xA => self.line_counter,
            _ => self.unused,
        }
    }

    /// Write register $43xN.
    pub fn write(&mut self, n: u8, v: u8) {
        let lo = |w: u16| (w & 0xFF00) | u16::from(v);
        let hi = |w: u16| (w & 0x00FF) | u16::from(v) << 8;
        match n & 0xF {
            0 => self.params = v,
            1 => self.b_addr = v,
            2 => self.a_addr = lo(self.a_addr),
            3 => self.a_addr = hi(self.a_addr),
            4 => self.a_bank = v,
            5 => self.count = lo(self.count),
            6 => self.count = hi(self.count),
            7 => self.indirect_bank = v,
            8 => self.table = lo(self.table),
            9 => self.table = hi(self.table),
            0xA => self.line_counter = v,
            _ => self.unused = v,
        }
    }
}

/// Whether DMA can reach `addr` of the A-bus: not the B-bus nor the S-CPU's registers
/// ($2100-$21FF, $4000-$43FF of the system banks), where it sees open bus.
pub fn a_bus_reachable(addr: u32) -> bool {
    let bank = addr >> 16;
    let a = addr & 0xFFFF;
    !(bank & 0x40 == 0 && ((0x2100..0x2200).contains(&a) || (0x4000..0x4400).contains(&a)))
}

/// Whether the A-bus at `addr` reaches WRAM, or its first 8 KiB in the system banks: its port on
/// the B-bus does not answer meanwhile ([`WRAM_PORT`]).
pub fn a_bus_reaches_wram(addr: u32) -> bool {
    addr & 0xFE_0000 == 0x7E_0000 || addr & 0x40_E000 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_read_back() {
        let mut c = Channel::default();
        for (n, v) in (0..16u8).zip(1u8..) {
            c.write(n, v);
        }
        for (n, v) in (0..11u8).zip(1u8..) {
            assert_eq!(c.read(n), v, "$43x{n:X}");
        }
        assert_eq!(c.read(0xB), 16, "$43xB and $43xF are the same byte");
        assert_eq!(c.read(0xF), 16);
    }

    #[test]
    fn patterns_name_their_b_bus_registers() {
        let c = |p| Channel { params: p, ..Channel::default() };
        assert_eq!(c(0).pattern(), [0]);
        assert_eq!(c(1).pattern(), [0, 1]);
        assert_eq!(c(3).pattern(), [0, 0, 1, 1]);
        assert_eq!(c(4).pattern(), [0, 1, 2, 3]);
        assert_eq!(c(5).pattern(), [0, 1, 0, 1]);
        assert!(!a_bus_reachable(0x00_2118) && !a_bus_reachable(0x80_4300) && a_bus_reachable(0x7E_2118));
    }
}
