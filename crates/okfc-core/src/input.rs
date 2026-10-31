//! Standard controllers on $4016/$4017.

use serde::{Deserialize, Serialize};

/// Button bits, in the order the shift register reports them.
pub mod buttons {
    pub const A: u8 = 0x01;
    pub const B: u8 = 0x02;
    pub const SELECT: u8 = 0x04;
    pub const START: u8 = 0x08;
    pub const UP: u8 = 0x10;
    pub const DOWN: u8 = 0x20;
    pub const LEFT: u8 = 0x40;
    pub const RIGHT: u8 = 0x80;
}

/// Two standard controllers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controllers {
    /// Currently held buttons for each port (set by the frontend).
    pub state: [u8; 2],
    shift: [u8; 2],
    strobe: bool,
}

impl Controllers {
    /// $4016 write.
    pub fn write(&mut self, value: u8) {
        self.strobe = value & 1 != 0;
        if self.strobe {
            self.shift = self.state;
        }
    }

    /// $4016/$4017 read of `port` (0 or 1): returns the serial data bit.
    pub fn read(&mut self, port: usize) -> u8 {
        if self.strobe {
            self.shift[port] = self.state[port];
        }
        let bit = self.shift[port] & 1;
        // After 8 reads an official controller returns 1s.
        self.shift[port] = (self.shift[port] >> 1) | 0x80;
        bit
    }

    /// Side-effect-free read.
    pub fn peek(&self, port: usize) -> u8 {
        if self.strobe { self.state[port] & 1 } else { self.shift[port] & 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_readout() {
        let mut c = Controllers::default();
        c.state[0] = buttons::A | buttons::START | buttons::RIGHT;
        c.write(1);
        c.write(0);
        let bits: Vec<u8> = (0..10).map(|_| c.read(0)).collect();
        assert_eq!(bits, [1, 0, 0, 1, 0, 0, 0, 1, 1, 1]);
    }
}
