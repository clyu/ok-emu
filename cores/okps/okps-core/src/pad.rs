//! Controllers: the digital pad, and the one with two sticks and two motors (DualShock).

use serde::{Deserialize, Serialize};

/// Bits of [`PadInput::buttons`], in the order in which the console gets them.
pub mod button {
    pub const SELECT: u32 = 1 << 0;
    pub const L3: u32 = 1 << 1;
    pub const R3: u32 = 1 << 2;
    pub const START: u32 = 1 << 3;
    pub const UP: u32 = 1 << 4;
    pub const RIGHT: u32 = 1 << 5;
    pub const DOWN: u32 = 1 << 6;
    pub const LEFT: u32 = 1 << 7;
    pub const L2: u32 = 1 << 8;
    pub const R2: u32 = 1 << 9;
    pub const L1: u32 = 1 << 10;
    pub const R1: u32 = 1 << 11;
    pub const TRIANGLE: u32 = 1 << 12;
    pub const CIRCLE: u32 = 1 << 13;
    pub const CROSS: u32 = 1 << 14;
    pub const SQUARE: u32 = 1 << 15;
    /// The button that switches the sticks on and off, which only the pad sees.
    pub const ANALOG: u32 = 1 << 16;

    /// The buttons' names, in lower case.
    pub const NAMES: [(&str, u32); 17] = [
        ("select", SELECT),
        ("l3", L3),
        ("r3", R3),
        ("start", START),
        ("up", UP),
        ("right", RIGHT),
        ("down", DOWN),
        ("left", LEFT),
        ("l2", L2),
        ("r2", R2),
        ("l1", L1),
        ("r1", R1),
        ("triangle", TRIANGLE),
        ("circle", CIRCLE),
        ("cross", CROSS),
        ("square", SQUARE),
        ("analog", ANALOG),
    ];
}

/// What is held on a controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PadInput {
    pub buttons: u32,
    /// The right stick's x and y and the left one's, $80 in the middle.
    pub sticks: [u8; 4],
}

impl Default for PadInput {
    fn default() -> Self {
        Self { buttons: 0, sticks: [0x80; 4] }
    }
}

/// What is plugged into a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum PadKind {
    None,
    Digital,
    #[default]
    DualShock,
}

/// Cycles from a byte to the controller's acknowledgement of it.
const ACK: u32 = 420;

/// A controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pad {
    pub kind: PadKind,
    pub input: PadInput,
    /// The sticks are on.
    pub analog: bool,
    /// The program keeps the player from switching them.
    locked: bool,
    configuring: bool,
    /// What the bytes of the read command control: 0 the small motor, 1 the large one.
    motor_map: [u8; 6],
    /// The large motor's speed, and whether the small one runs.
    pub motors: (u8, bool),
    /// The command under way and how much of it has come.
    command: u8,
    step: u8,
    parameter: u8,
}

impl Pad {
    pub fn new(kind: PadKind) -> Self {
        Self {
            kind,
            input: PadInput::default(),
            analog: false,
            locked: false,
            configuring: false,
            motor_map: [0xFF; 6],
            motors: (0, false),
            command: 0,
            step: 0,
            parameter: 0,
        }
    }

    /// Changes what is held.
    pub fn hold(&mut self, input: PadInput) {
        let pressed = input.buttons & !self.input.buttons;
        self.input = input;
        if pressed & button::ANALOG != 0 && self.kind == PadKind::DualShock && !self.locked {
            self.analog = !self.analog;
            self.motor_map = [0xFF; 6];
            self.motors = (0, false);
        }
    }

    pub fn deselect(&mut self) {
        self.step = 0;
        self.command = 0;
    }

    /// Takes a byte that comes after the controller's address: the one that it sends meanwhile,
    /// and the cycles until it acknowledges it, unless it wants no more.
    pub fn exchange(&mut self, v: u8) -> (u8, Option<u32>) {
        let step = self.step;
        self.step += 1;
        let analog = self.analog || self.configuring;
        match step {
            0 => {
                self.command = v;
                let known = match v {
                    0x42 => true,
                    0x43 => self.kind == PadKind::DualShock,
                    0x40..=0x4F => self.configuring,
                    _ => false,
                };
                let id = match (self.configuring, analog) {
                    (true, _) => 0xF3,
                    (_, true) => 0x73,
                    _ => 0x41,
                };
                (id, known.then_some(ACK))
            }
            1 => (0x5A, Some(ACK)),
            _ => {
                let at = usize::from(step) - 2;
                let last = if analog { 5 } else { 1 };
                let reply = self.reply(at, v);
                if at == last {
                    self.finish();
                }
                (reply, (at < last).then_some(ACK))
            }
        }
    }

    /// The byte `at` after the ID, while `v` comes.
    fn reply(&mut self, at: usize, v: u8) -> u8 {
        if at == 0 {
            self.parameter = v;
        }
        match self.command {
            0x42 => {
                self.control_motors(at, v);
                self.state(at)
            }
            0x43 if !self.configuring => self.state(at),
            0x44 => {
                if at == 1 {
                    match self.parameter {
                        0 | 1 => self.analog = self.parameter == 1,
                        _ => {}
                    }
                    self.locked = v & 3 == 3;
                }
                0
            }
            0x45 => [1, 2, u8::from(self.analog), 2, 1, 0][at],
            0x46 => match self.parameter {
                0 => [0, 0, 1, 2, 0, 0x0A][at],
                1 => [0, 0, 1, 1, 1, 0x14][at],
                _ => 0,
            },
            0x47 => [0, 0, 2, 0, 1, 0][at],
            0x48 => [0, 0, 0, 0, u8::from(self.parameter <= 1), 0][at],
            0x4C => match (at, self.parameter) {
                (3, 0) => 4,
                (3, 1) => 7,
                _ => 0,
            },
            0x4D => std::mem::replace(&mut self.motor_map[at], v),
            _ => 0,
        }
    }

    /// The buttons and sticks: 0 for what is held.
    fn state(&self, at: usize) -> u8 {
        let mut held = self.input.buttons as u16;
        if !self.analog && !self.configuring {
            held &= !(button::L3 | button::R3) as u16;
        }
        match at {
            0 | 1 => !held.to_le_bytes()[at],
            _ => self.input.sticks[at - 2],
        }
    }

    fn control_motors(&mut self, at: usize, v: u8) {
        if self.kind != PadKind::DualShock {
            return;
        }
        if self.motor_map == [0xFF; 6] {
            // The way of the first pads with a motor.
            if at == 1 {
                self.motors = (0, self.parameter & 0xC0 == 0x40 && v & 1 != 0);
            }
            return;
        }
        match self.motor_map[at] {
            0 => self.motors.1 = v & 1 != 0,
            1 => self.motors.0 = v,
            _ => {}
        }
    }

    fn finish(&mut self) {
        if self.command == 0x43 {
            self.configuring = self.parameter == 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(pad: &mut Pad, bytes: &[u8]) -> Vec<u8> {
        pad.deselect();
        let mut out = Vec::new();
        for &b in bytes {
            let (reply, ack) = pad.exchange(b);
            out.push(reply);
            if ack.is_none() {
                break;
            }
        }
        out
    }

    #[test]
    fn the_sticks_are_switched_on_by_commands() {
        let mut pad = Pad::new(PadKind::DualShock);
        let sticks = [1, 2, 3, 4];
        pad.hold(PadInput { buttons: button::CROSS | button::L3 | button::UP, sticks });
        assert_eq!(send(&mut pad, &[0x42, 0, 0, 0, 0]), [0x41, 0x5A, 0xEF, 0xBF]);
        send(&mut pad, &[0x43, 0, 1, 0]);
        assert_eq!(send(&mut pad, &[0x44, 0, 1, 3, 0, 0, 0, 0]), [0xF3, 0x5A, 0, 0, 0, 0, 0, 0]);
        assert_eq!(send(&mut pad, &[0x4D, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF])[2..], [0xFF; 6]);
        send(&mut pad, &[0x43, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(send(&mut pad, &[0x42, 0, 1, 200, 0, 0, 0, 0]), [0x73, 0x5A, 0xED, 0xBF, 1, 2, 3, 4]);
        assert_eq!(pad.motors, (200, true));
        pad.hold(PadInput { buttons: button::ANALOG, sticks });
        assert!(pad.analog, "the program locked it");
    }

    #[test]
    fn a_digital_pad_has_one_command() {
        let mut pad = Pad::new(PadKind::Digital);
        assert_eq!(send(&mut pad, &[0x43, 0, 1, 0]).len(), 1);
        assert_eq!(send(&mut pad, &[0x42, 0, 0, 0]), [0x41, 0x5A, 0xFF, 0xFF]);
    }
}
