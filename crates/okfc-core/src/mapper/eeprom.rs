//! Serial EEPROM that boards keep save games in: the 256-byte 24C02 on an I²C bus.
//!
//! The game drives the bus through a board register, bit-banging the clock (SCL) and its side
//! of the data line (SDA), and reads the EEPROM's side of SDA back through another one.
//!
//! * START is SDA falling while SCL is high, STOP is SDA rising while SCL is high. Otherwise
//!   the sender changes SDA only while SCL is low, and the receiver samples it as SCL rises.
//! * Every byte takes nine clocks: eight bits, MSB first, then an acknowledge (ACK) from the
//!   receiver, which pulls SDA low during the ninth clock.
//! * After START comes the device byte, `1010000R`: the type code 1010, then the chip's
//!   address pins A2-A1-A0, which the boards tie low. With R = 0 (write) an address byte
//!   follows, then data bytes; each is stored at the address, which then increments. A
//!   repeated START after the address byte begins a read from there (a "random read").
//! * With R = 1 (read) the EEPROM sends the byte at the address and increments it, and
//!   carries on with the next byte as long as the game acknowledges; without an ACK the read
//!   ends.
//!
//! The EEPROM changes its output as SCL falls, like the chip, so games read it while SCL is
//! high. Two simplifications only differ for transfers that games do not make: real chips
//! wrap the address inside an 8- or 16-byte page while writing and program the page at STOP,
//! while here every byte is stored as it arrives and the address simply increments.

use serde::{Deserialize, Serialize};

/// Bytes in a 24C02.
pub const EEPROM_24C02_SIZE: usize = 256;

/// What the EEPROM is doing on the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Waiting for START (after STOP, a read without ACK, or a byte for another device).
    Idle,
    /// Receiving the device byte.
    Device,
    /// Receiving the address byte of a write.
    Address,
    /// Receiving data bytes to store.
    Write,
    /// Sending data bytes.
    Read,
}

/// A 24C02 and its bus state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Eeprom24C02 {
    memory: Vec<u8>,
    pub phase: Phase,
    /// SCL rises since the current byte began (8 data bits, then the ACK clock).
    clocks: u8,
    /// Bits received so far, or the byte being sent.
    shift: u8,
    /// Address of the next byte to store or send.
    pub address: u8,
    /// The device byte asked for a read.
    read: bool,
    /// The game acknowledged the byte just sent.
    acked: bool,
    /// The lines as the game last drove them.
    scl: bool,
    sda: bool,
    /// The EEPROM's side of SDA: false while it pulls the line low.
    out: bool,
}

impl Default for Eeprom24C02 {
    fn default() -> Self {
        Self::new()
    }
}

impl Eeprom24C02 {
    /// An erased EEPROM (every byte $FF), idle on the bus.
    pub fn new() -> Self {
        let mut e = Self {
            memory: vec![0xFF; EEPROM_24C02_SIZE],
            phase: Phase::Idle,
            clocks: 0,
            shift: 0,
            address: 0,
            read: false,
            acked: false,
            scl: false,
            sda: false,
            out: true,
        };
        e.power_on();
        e
    }

    /// Bus state at power-on; the memory keeps its contents (that is what it is for).
    pub fn power_on(&mut self) {
        self.phase = Phase::Idle;
        self.clocks = 0;
        self.shift = 0;
        self.address = 0;
        self.read = false;
        self.acked = false;
        self.scl = false;
        self.sda = false;
        self.out = true;
    }

    pub fn memory(&self) -> &[u8] {
        &self.memory
    }

    pub fn memory_mut(&mut self) -> &mut [u8] {
        &mut self.memory
    }

    /// The EEPROM's side of SDA: false while it pulls the line low (ACK or a 0 bit).
    pub fn sda_out(&self) -> bool {
        self.out
    }

    /// The game drives SCL and SDA to these levels.
    pub fn drive(&mut self, scl: bool, sda: bool) {
        let (was_scl, was_sda) = (self.scl, self.sda);
        self.scl = scl;
        self.sda = sda;
        if was_scl && scl && was_sda != sda {
            if sda {
                self.stop();
            } else {
                self.start();
            }
        } else if !was_scl && scl {
            self.rise(sda);
        } else if was_scl && !scl {
            self.fall();
        }
    }

    fn start(&mut self) {
        self.phase = Phase::Device;
        self.clocks = 0;
        self.shift = 0;
        self.out = true;
    }

    fn stop(&mut self) {
        self.phase = Phase::Idle;
        self.clocks = 0;
        self.out = true;
    }

    /// SCL rises: the receiver samples SDA.
    fn rise(&mut self, sda: bool) {
        match self.phase {
            Phase::Idle => return,
            Phase::Device | Phase::Address | Phase::Write if self.clocks < 8 => {
                self.shift = self.shift << 1 | u8::from(sda);
            }
            Phase::Read if self.clocks == 8 => self.acked = !sda,
            _ => {}
        }
        self.clocks = (self.clocks + 1).min(9);
    }

    /// SCL falls: the sender puts the next bit on SDA.
    fn fall(&mut self) {
        match (self.phase, self.clocks) {
            (Phase::Idle, _) => {}
            // A byte was received: acknowledge it, or let go of a device byte that is not ours.
            (Phase::Device, 8) => {
                if self.shift & 0xFE == 0xA0 {
                    self.read = self.shift & 1 != 0;
                    self.out = false;
                } else {
                    self.stop();
                }
            }
            (Phase::Address, 8) => {
                self.address = self.shift;
                self.out = false;
            }
            (Phase::Write, 8) => {
                self.memory[usize::from(self.address)] = self.shift;
                self.address = self.address.wrapping_add(1);
                self.out = false;
            }
            // The acknowledge clock ends: release SDA, or start sending.
            (Phase::Device, 9) if self.read => self.send_next(),
            (Phase::Device, 9) => self.next_byte(Phase::Address),
            (Phase::Address | Phase::Write, 9) => self.next_byte(Phase::Write),
            // Sending: the next bit, then SDA released for the game's ACK.
            (Phase::Read, 1..=7) => self.out = self.shift & (0x80 >> self.clocks) != 0,
            (Phase::Read, 8) => self.out = true,
            (Phase::Read, 9) if self.acked => self.send_next(),
            (Phase::Read, 9) => self.stop(),
            _ => {}
        }
    }

    fn next_byte(&mut self, phase: Phase) {
        self.phase = phase;
        self.clocks = 0;
        self.shift = 0;
        self.out = true;
    }

    /// Load the byte at the address and put its MSB on SDA.
    fn send_next(&mut self) {
        self.phase = Phase::Read;
        self.clocks = 0;
        self.shift = self.memory[usize::from(self.address)];
        self.address = self.address.wrapping_add(1);
        self.acked = false;
        self.out = self.shift & 0x80 != 0;
    }

    /// Check a restored state.
    pub fn is_consistent(&self) -> bool {
        self.memory.len() == EEPROM_24C02_SIZE && self.clocks <= 9
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive the bus like a game: SDA changes only while SCL is low, except for START/STOP.
    struct Master<'a>(&'a mut Eeprom24C02);

    impl Master<'_> {
        fn start(&mut self) {
            self.0.drive(false, true);
            self.0.drive(true, true);
            self.0.drive(true, false);
            self.0.drive(false, false);
        }

        fn stop(&mut self) {
            self.0.drive(false, false);
            self.0.drive(true, false);
            self.0.drive(true, true);
        }

        /// One clock with SDA at `bit`; returns the EEPROM's SDA while SCL is high.
        fn clock(&mut self, bit: bool) -> bool {
            self.0.drive(false, bit);
            self.0.drive(true, bit);
            let seen = self.0.sda_out();
            self.0.drive(false, bit);
            seen
        }

        /// Send a byte; returns whether the EEPROM acknowledged it.
        fn send(&mut self, byte: u8) -> bool {
            for i in (0..8).rev() {
                self.clock(byte >> i & 1 != 0);
            }
            !self.clock(true)
        }

        /// Receive a byte, then acknowledge it or not.
        fn receive(&mut self, ack: bool) -> u8 {
            let byte = (0..8).fold(0, |b, _| b << 1 | u8::from(self.clock(true)));
            self.clock(!ack);
            byte
        }
    }

    #[test]
    fn write_then_random_and_sequential_reads() {
        let mut e = Eeprom24C02::new();
        let mut m = Master(&mut e);
        m.start();
        assert!(m.send(0xA0));
        assert!(m.send(0x10));
        for b in [0x12, 0x34, 0x56] {
            assert!(m.send(b));
        }
        m.stop();
        assert_eq!(&e.memory()[0x10..0x14], &[0x12, 0x34, 0x56, 0xFF]);

        let mut m = Master(&mut e);
        m.start();
        assert!(m.send(0xA0));
        assert!(m.send(0x11));
        m.start();
        assert!(m.send(0xA1));
        assert_eq!(m.receive(true), 0x34);
        assert_eq!(m.receive(false), 0x56);
        m.stop();
        // A current-address read continues after the last byte read.
        m.start();
        assert!(m.send(0xA1));
        assert_eq!(m.receive(false), 0xFF);
        m.stop();
    }

    #[test]
    fn other_devices_and_reads_without_ack_release_the_bus() {
        let mut e = Eeprom24C02::new();
        let mut m = Master(&mut e);
        m.start();
        assert!(!m.send(0xB0), "not a 24C02 device byte");
        assert!(!m.send(0x00), "ignored until the next START");
        m.start();
        assert!(m.send(0xA1));
        m.receive(false);
        // After the missing ACK the EEPROM does not drive SDA anymore.
        assert_eq!(m.receive(true), 0xFF);
        assert_eq!(m.0.phase, Phase::Idle);
    }

    #[test]
    fn only_device_address_zero_responds() {
        let mut e = Eeprom24C02::new();
        let mut m = Master(&mut e);
        // A2-A0 select another chip on the bus: no ACK, and the write is not stored.
        for device in [0xA2, 0xA4, 0xA8, 0xAE, 0xA3, 0xAF] {
            m.start();
            assert!(!m.send(device), "device byte {device:02X}");
            assert!(!m.send(0x10), "{device:02X}: ignored until the next START");
            assert!(!m.send(0x55));
            m.stop();
        }
        assert!(e.memory().iter().all(|&b| b == 0xFF));
        let mut m = Master(&mut e);
        m.start();
        assert!(m.send(0xA0) && m.send(0x10) && m.send(0x55));
        m.stop();
        m.start();
        assert!(m.send(0xA0) && m.send(0x10));
        m.start();
        assert!(m.send(0xA1));
        assert_eq!(m.receive(false), 0x55);
        m.stop();
    }

    #[test]
    fn stop_in_the_middle_of_a_byte_discards_it() {
        let mut e = Eeprom24C02::new();
        let mut m = Master(&mut e);
        m.start();
        m.send(0xA0);
        m.send(0x00);
        for _ in 0..4 {
            m.clock(false);
        }
        m.stop();
        assert_eq!(e.memory()[0], 0xFF);
        assert_eq!(e.phase, Phase::Idle);
    }
}
