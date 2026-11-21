//! The SPC7110's direct read port into the data ROM, at $4810-$481A (fullsnes, "SNES Cart
//! SPC7110 Direct Data ROM Access").
//!
//! The mode byte at $4818 says how the next address forms and what a read moves. The factory
//! check programs test each combination (SPL4's test table at $C5:4951-$C5:4CF7):
//!
//! - bit 0 selects the step of a $4810 read: 1, or the register at $4816.
//! - bit 1 adds the offset to the base for a $4810 read.
//! - bit 2 sign-extends the step, bit 3 the offset, when they are added to the 24-bit base.
//! - bit 4 applies the step to the 16-bit offset rather than to the base.
//! - bits 5-6 add the offset to the base: 1 its low byte and 2 all of it once both halves of
//!   the offset have been written, in either order, and 3 after a read of $481A.
//!
//! Fullsnes reports that a new mode waits for both halves of the offset. Only the additions do:
//! Momotarou Dentetsu Happy's sample streaming at $C0:B11B writes mode 0 and the base, writes no
//! offset, and reads on from the base, keeping its own count of it. Holding the mode back makes
//! those reads follow the offset of the mode before, and changes the music of that game's movie.

use serde::{Deserialize, Serialize};

use super::data_rom_byte;

const ADDRESS_MASK: u32 = 0xFF_FFFF;

const USE_STEP: u8 = 0x01;
const ADD_OFFSET: u8 = 0x02;
const SIGNED_STEP: u8 = 0x04;
const SIGNED_OFFSET: u8 = 0x08;
const STEP_THE_OFFSET: u8 = 0x10;

/// Bits 5-6 of the mode.
const fn action(mode: u8) -> u8 {
    mode >> 5 & 3
}

/// The port's registers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DataPort {
    /// $4811-$4813.
    base: u32,
    /// $4814-$4815.
    offset: u16,
    /// $4816-$4817.
    step: u16,
    /// $4818.
    mode: u8,
    /// Which halves of the offset were written since they were last taken together: bit 0 for
    /// $4814 and bit 1 for $4815.
    halves: u8,
    /// Whether any of the port's registers has been written. Until then $4810 and $481A read
    /// 0 and move nothing, which is what the check programs' power-on test (SPL4 $C5:43E4)
    /// compares, although the data ROM's first byte there is 1. Fullsnes names a non-zero write
    /// to $4813 as what wakes the port, but SPL4's test at $C5:4808 writes only zeros to it and
    /// its neighbours and then expects the ROM's bytes.
    in_use: bool,
}

impl DataPort {
    pub(super) fn read(&mut self, reg: u16, rom: &[u8]) -> u8 {
        match reg {
            0x4810 => self.read_stepping(rom),
            0x4811..=0x4813 => (self.base >> (8 * (reg - 0x4811))) as u8,
            0x4814 => self.offset as u8,
            0x4815 => (self.offset >> 8) as u8,
            0x4816 => self.step as u8,
            0x4817 => (self.step >> 8) as u8,
            0x4818 => self.mode,
            0x481A => self.read_at_offset(rom),
            _ => 0,
        }
    }

    pub(super) fn write(&mut self, reg: u16, value: u8) {
        self.in_use = true;
        match reg {
            0x4811..=0x4813 => {
                let shift = 8 * u32::from(reg - 0x4811);
                self.base = self.base & !(0xFF << shift) | u32::from(value) << shift;
            }
            0x4814 | 0x4815 => {
                let high = reg == 0x4815;
                self.offset = if high {
                    self.offset & 0x00FF | u16::from(value) << 8
                } else {
                    self.offset & 0xFF00 | u16::from(value)
                };
                self.halves |= 1 << u8::from(high);
                if self.halves == 3 {
                    self.halves = 0;
                    self.offset_written();
                }
            }
            0x4816 => self.step = self.step & 0xFF00 | u16::from(value),
            0x4817 => self.step = self.step & 0x00FF | u16::from(value) << 8,
            0x4818 => self.mode = value,
            _ => {}
        }
    }

    /// The offset as a 24-bit addend.
    fn wide_offset(&self) -> u32 {
        if self.mode & SIGNED_OFFSET != 0 { i32::from(self.offset as i16) as u32 } else { u32::from(self.offset) }
    }

    fn add_to_base(&mut self, amount: u32) {
        self.base = self.base.wrapping_add(amount) & ADDRESS_MASK;
    }

    /// Both halves of the offset are in: modes 1 and 2 add it to the base now.
    fn offset_written(&mut self) {
        match action(self.mode) {
            1 => {
                let low = self.offset as u8;
                let amount = if self.mode & SIGNED_OFFSET != 0 { i32::from(low as i8) as u32 } else { u32::from(low) };
                self.add_to_base(amount);
            }
            2 => self.add_to_base(self.wide_offset()),
            _ => {}
        }
    }

    /// $4810: the byte at the base, or at base + offset, after which the step moves one of them.
    fn read_stepping(&mut self, rom: &[u8]) -> u8 {
        if !self.in_use {
            return 0;
        }
        let at = if self.mode & ADD_OFFSET != 0 { self.base.wrapping_add(self.wide_offset()) } else { self.base };
        let value = data_rom_byte(rom, at & ADDRESS_MASK);
        let step = if self.mode & USE_STEP != 0 { self.step } else { 1 };
        if self.mode & STEP_THE_OFFSET != 0 {
            self.offset = self.offset.wrapping_add(step);
        } else if self.mode & SIGNED_STEP != 0 {
            self.add_to_base(i32::from(step as i16) as u32);
        } else {
            self.add_to_base(step.into());
        }
        value
    }

    /// $481A: the byte at base + offset, and in mode 3 the base moves there.
    fn read_at_offset(&mut self, rom: &[u8]) -> u8 {
        if !self.in_use {
            return 0;
        }
        let value = data_rom_byte(rom, self.base.wrapping_add(self.wide_offset()) & ADDRESS_MASK);
        if action(self.mode) == 3 {
            self.add_to_base(self.wide_offset());
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spc7110::PROGRAM_SIZE;

    /// An image whose data ROM holds, at each address, the low byte of that address.
    fn image() -> Vec<u8> {
        let mut rom = vec![0; PROGRAM_SIZE];
        rom.extend((0..0x10_0000u32).map(|a| a as u8));
        rom
    }

    fn setup(port: &mut DataPort, mode: u8, base: u32, offset: u16, step: u16) {
        for (reg, value) in [(0x4818, 0), (0x4814, 0), (0x4815, 0)] {
            port.write(reg, value);
        }
        port.write(0x4818, mode);
        for (i, byte) in base.to_le_bytes()[..3].iter().enumerate() {
            port.write(0x4811 + i as u16, *byte);
        }
        port.write(0x4816, step as u8);
        port.write(0x4817, (step >> 8) as u8);
        port.write(0x4814, offset as u8);
        port.write(0x4815, (offset >> 8) as u8);
    }

    fn state(port: &DataPort) -> (u32, u16) {
        (port.base, port.offset)
    }

    #[test]
    fn it_reads_nothing_until_a_register_is_written() {
        let rom = image();
        let mut port = DataPort::default();
        assert_eq!((port.read(0x4810, &rom), port.read(0x481A, &rom)), (0, 0));
        assert_eq!(state(&port), (0, 0));
        setup(&mut port, 0, 0x12, 0, 0);
        assert_eq!(port.read(0x4810, &rom), 0x12);
        assert_eq!(port.read(0x4810, &rom), 0x13);
    }

    /// The cases of SPL4's check program, $C5:4951-$C5:4CF7: the mode, the offset and step, and
    /// the base and offset after a read of `reg`.
    #[test]
    fn the_modes_of_the_check_program() {
        const BASE: u32 = 0x09_0000;
        let rom = image();
        #[rustfmt::skip]
        let cases: [(u8, u16, u16, u16, u32, u16); 19] = [
            (0x62, 0x2000, 8, 0x481A, BASE + 0x2000, 0x2000),
            (0x02, 0x2000, 8, 0x481A, BASE, 0x2000),
            (0x6A, 0xFFFF, 8, 0x481A, BASE - 1, 0xFFFF),
            (0x0A, 0xFFFF, 8, 0x481A, BASE, 0xFFFF),
            (0x01, 0x2000, 8, 0x4810, BASE + 8, 0x2000),
            (0x05, 0x2000, 0xFFFF, 0x4810, BASE - 1, 0x2000),
            (0x01, 0x2000, 0, 0x4810, BASE, 0x2000),
            (0x00, 0x2000, 8, 0x4810, BASE + 1, 0x2000),
            (0x15, 0x2000, 8, 0x4810, BASE, 0x2008),
            (0x15, 0x2000, 0xFFFF, 0x4810, BASE, 0x1FFF),
            (0x10, 0x2000, 8, 0x4810, BASE, 0x2001),
            (0x1D, 0xFFFF, 8, 0x4810, BASE, 0x0007),
            (0x1D, 0xFFFF, 0xFFFF, 0x4810, BASE, 0xFFFE),
            (0x18, 0xFFFF, 8, 0x4810, BASE, 0x0000),
            (0x22, 0x2000, 8, 0x4811, BASE, 0x2000),
            (0x42, 0x2000, 8, 0x4811, BASE + 0x2000, 0x2000),
            (0x2A, 0xFFFF, 8, 0x4811, BASE - 1, 0xFFFF),
            (0x4A, 0xFFFF, 8, 0x4811, BASE - 1, 0xFFFF),
            (0x4A, 0x2000, 8, 0x4811, BASE + 0x2000, 0x2000),
        ];
        for (mode, offset, step, reg, base_after, offset_after) in cases {
            let mut port = DataPort::default();
            setup(&mut port, mode, BASE, offset, step);
            port.read(reg, &rom);
            assert_eq!(state(&port), (base_after, offset_after), "mode {mode:#04X}");
        }
    }

    #[test]
    fn the_offset_is_added_once_whichever_half_comes_last() {
        for order in [[0x4814, 0x4815], [0x4815, 0x4814]] {
            let mut port = DataPort::default();
            port.write(0x4818, 0x2A);
            port.write(0x4813, 0x09);
            for reg in order {
                port.write(reg, 0xFF);
            }
            assert_eq!(port.base, 0x08_FFFF);
        }
    }

    #[test]
    fn a_read_with_the_offset_on_takes_its_byte_there() {
        let rom = image();
        let mut port = DataPort::default();
        setup(&mut port, 0x12, 0x100, 5, 0);
        assert_eq!(port.read(0x4810, &rom), 0x05);
        assert_eq!(port.read(0x4810, &rom), 0x06);
        assert_eq!(port.read(0x481A, &rom), 0x07);
        assert_eq!(state(&port), (0x100, 7));
    }

    #[test]
    fn a_new_mode_counts_at_once_without_rewriting_the_offset() {
        // Momotarou's stream routine at $C0:B11B writes the mode and the base, and reads.
        let rom = image();
        let mut port = DataPort::default();
        setup(&mut port, 0x12, 0x100, 5, 0);
        port.write(0x4818, 0);
        assert_eq!(port.read(0x4810, &rom), 0x00);
        assert_eq!(state(&port), (0x101, 5));
    }
}
