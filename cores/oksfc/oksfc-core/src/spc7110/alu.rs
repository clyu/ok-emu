//! The SPC7110's multiply/divide unit, at $4820-$482F (fullsnes, "SNES Cart SPC7110
//! Multiply/Divide Unit").
//!
//! Results are ready as soon as an operation starts, so $482F never reads busy: the games leave
//! one or two `NOP`s between the start and the read, and the check programs poll bit 7.

use serde::{Deserialize, Serialize};

/// $482E bit 0: the operands are two's complement.
const SIGNED: u8 = 0x01;

/// The unit's registers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Alu {
    /// $4820-$4823: the dividend, whose low half is the multiplicand.
    dividend: u32,
    /// $4824-$4825.
    multiplier: u16,
    /// $4826-$4827.
    divisor: u16,
    /// $4828-$482B: the product or quotient.
    result: u32,
    /// $482C-$482D.
    remainder: u16,
    /// $482E. Fullsnes wonders whether a write also clears the other registers. Every use in
    /// the three games writes all the operands afterwards, so nothing shows it, and it does not.
    control: u8,
}

/// The byte of `value` that register `reg` shows, `first` being the register of its low byte.
fn byte_of(value: u32, reg: u16, first: u16) -> u8 {
    (value >> (8 * (reg - first))) as u8
}

/// `value` with the byte that register `reg` holds replaced.
fn with_byte(value: u32, reg: u16, first: u16, byte: u8) -> u32 {
    let shift = 8 * u32::from(reg - first);
    value & !(0xFF << shift) | u32::from(byte) << shift
}

impl Alu {
    pub(super) fn read(&self, reg: u16) -> u8 {
        match reg {
            0x4820..=0x4823 => byte_of(self.dividend, reg, 0x4820),
            0x4824..=0x4825 => byte_of(self.multiplier.into(), reg, 0x4824),
            0x4826..=0x4827 => byte_of(self.divisor.into(), reg, 0x4826),
            0x4828..=0x482B => byte_of(self.result, reg, 0x4828),
            0x482C..=0x482D => byte_of(self.remainder.into(), reg, 0x482C),
            0x482E => self.control,
            _ => 0,
        }
    }

    pub(super) fn write(&mut self, reg: u16, value: u8) {
        match reg {
            0x4820..=0x4823 => self.dividend = with_byte(self.dividend, reg, 0x4820, value),
            0x4824..=0x4825 => {
                self.multiplier = with_byte(self.multiplier.into(), reg, 0x4824, value) as u16;
                if reg == 0x4825 {
                    self.multiply();
                }
            }
            0x4826..=0x4827 => {
                self.divisor = with_byte(self.divisor.into(), reg, 0x4826, value) as u16;
                if reg == 0x4827 {
                    self.divide();
                }
            }
            0x482E => self.control = value & SIGNED,
            _ => {}
        }
    }

    fn signed(&self) -> bool {
        self.control & SIGNED != 0
    }

    fn multiply(&mut self) {
        let (a, b) = (self.dividend as u16, self.multiplier);
        self.result = if self.signed() {
            (i32::from(a as i16) * i32::from(b as i16)) as u32
        } else {
            u32::from(a) * u32::from(b)
        };
    }

    /// Fullsnes reports that a zero divisor gives a zero quotient and the dividend's low half
    /// as the remainder. Signed division truncates towards zero, as the software division that
    /// Tengai Makyou Zero keeps beside its calls of this unit does ($C0:2A69: it divides the
    /// magnitudes and negates the quotient if the signs differ). That routine is the only
    /// evidence: rounding down instead changes nothing in the check programs or the movies.
    fn divide(&mut self) {
        if self.divisor == 0 {
            self.result = 0;
            self.remainder = self.dividend as u16;
        } else if self.signed() {
            let (a, b) = (self.dividend as i32, i32::from(self.divisor as i16));
            self.result = a.wrapping_div(b) as u32;
            self.remainder = a.wrapping_rem(b) as u16;
        } else {
            let (a, b) = (self.dividend, u32::from(self.divisor));
            self.result = a / b;
            self.remainder = (a % b) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(alu: &mut Alu, first: u16, bytes: &[u8]) {
        for (reg, &byte) in (first..).zip(bytes) {
            alu.write(reg, byte);
        }
    }

    fn result(alu: &Alu) -> u32 {
        u32::from_le_bytes([0, 1, 2, 3].map(|i| alu.read(0x4828 + i)))
    }

    fn remainder(alu: &Alu) -> u16 {
        u16::from_le_bytes([0, 1].map(|i| alu.read(0x482C + i)))
    }

    /// The cases of the three games' check programs (SPL4 $C5:469A, $C5:46FB).
    #[test]
    fn unsigned_cases_of_the_check_programs() {
        let mut alu = Alu::default();
        for (a, b, product) in
            [(0xFFFFu16, 0xFFFFu16, 0xFFFE_0001u32), (0xAA00, 0x5050, 0x3555_2000), (0x0A0A, 0x0055, 0x0003_5552)]
        {
            load(&mut alu, 0x4820, &a.to_le_bytes());
            load(&mut alu, 0x4824, &b.to_le_bytes());
            assert_eq!(result(&alu), product);
        }
        for (a, b, quotient, rest) in [
            (0xFFFF_FFFFu32, 0xFFFEu16, 0x0001_0002u32, 3u16),
            (0xFFFF_FFFF, 1, 0xFFFF_FFFF, 0),
            (0x0000_FFFE, 0xFFFF, 0, 0xFFFE),
        ] {
            load(&mut alu, 0x4820, &a.to_le_bytes());
            load(&mut alu, 0x4826, &b.to_le_bytes());
            assert_eq!((result(&alu), remainder(&alu)), (quotient, rest));
        }
    }

    #[test]
    fn signed_operands_and_a_zero_divisor() {
        let mut alu = Alu::default();
        alu.write(0x482E, 1);
        load(&mut alu, 0x4820, &(-3i16).to_le_bytes());
        load(&mut alu, 0x4824, &7i16.to_le_bytes());
        assert_eq!(result(&alu) as i32, -21);
        load(&mut alu, 0x4820, &(-23i32).to_le_bytes());
        load(&mut alu, 0x4826, &5i16.to_le_bytes());
        assert_eq!((result(&alu) as i32, remainder(&alu) as i16), (-4, -3));
        load(&mut alu, 0x4820, &i32::MIN.to_le_bytes());
        load(&mut alu, 0x4826, &(-1i16).to_le_bytes());
        assert_eq!(result(&alu) as i32, i32::MIN);
        load(&mut alu, 0x4820, &0x1234_5678u32.to_le_bytes());
        load(&mut alu, 0x4826, &[0, 0]);
        assert_eq!((result(&alu), remainder(&alu)), (0, 0x5678));
    }
}
