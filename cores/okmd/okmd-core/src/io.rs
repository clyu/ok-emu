//! The I/O chip: the version register and the controllers' ports.
//!
//! References: <https://plutiedev.com/io-ports>, <https://plutiedev.com/controllers>

use serde::{Deserialize, Serialize};

/// The buttons of a controller, as bits of its state.
pub mod buttons {
    pub const UP: u16 = 1;
    pub const DOWN: u16 = 2;
    pub const LEFT: u16 = 4;
    pub const RIGHT: u16 = 8;
    pub const B: u16 = 0x10;
    pub const C: u16 = 0x20;
    pub const A: u16 = 0x40;
    pub const START: u16 = 0x80;
    pub const Z: u16 = 0x100;
    pub const Y: u16 = 0x200;
    pub const X: u16 = 0x400;
    pub const MODE: u16 = 0x800;

    /// Every button with its name.
    pub const NAMES: [(&str, u16); 12] = [
        ("up", UP),
        ("down", DOWN),
        ("left", LEFT),
        ("right", RIGHT),
        ("a", A),
        ("b", B),
        ("c", C),
        ("start", START),
        ("x", X),
        ("y", Y),
        ("z", Z),
        ("mode", MODE),
    ];
}

/// What is plugged into a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Pad {
    None,
    ThreeButtons,
    #[default]
    SixButtons,
}

/// 68000 cycles after which a controller of six buttons forgets how often it was asked: about
/// 1.5 ms.
const FORGETS: u64 = 11_500;

/// The TH line, by which a game chooses what a controller answers.
const TH: u8 = 0x40;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Port {
    pad: Pad,
    /// What the game wrote, and which lines it drives.
    data: u8,
    control: u8,
    /// How often TH fell of late, and when it last changed.
    falls: u8,
    changed: u64,
}

impl Port {
    /// The level of the line TH: pulled up when nothing drives it.
    fn th(&self) -> bool {
        self.data & TH != 0 || self.control & TH == 0
    }

    fn update(&mut self, now: u64, change: impl FnOnce(&mut Self)) {
        let before = self.th();
        change(self);
        if before == self.th() {
            return;
        }
        if now - self.changed > FORGETS {
            self.falls = 0;
        }
        self.changed = now;
        if before {
            self.falls = (self.falls + 1).min(5);
        }
    }

    fn read(&self, now: u64, held: u16) -> u8 {
        let high = self.th();
        let six = self.pad == Pad::SixButtons;
        let falls = if !six || now - self.changed > FORGETS { 0 } else { self.falls };
        // Lines are low for buttons that are held.
        let up = !held;
        let directions = up as u8 & 0xF;
        let lines = match (self.pad, high, falls) {
            (Pad::None, ..) => 0x3F,
            (_, true, 3) => (up >> 8) as u8 & 0xF | up as u8 & 0x30,
            (_, true, _) => up as u8 & 0x3F,
            (_, false, 3) => (up >> 2) as u8 & 0x30,
            (_, false, 4) => (up >> 2) as u8 & 0x30 | 0xF,
            (_, false, _) => (up >> 2) as u8 & 0x30 | directions & 3,
        };
        let lines = lines | if high { TH } else { 0 };
        self.data & (self.control | 0x80) | lines & !self.control & 0x7F
    }
}

/// The chip.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Io {
    ports: [Port; 3],
    /// The serial ports' registers, which nothing is connected to: transmit, and control.
    serial: [[u8; 2]; 3],
    /// What the players hold.
    pub held: [u16; 2],
}

impl Io {
    pub fn new(pads: [Pad; 2]) -> Self {
        let mut io = Io { serial: [[0xFF, 0]; 3], ..Io::default() };
        io.ports[2].pad = Pad::None;
        io.set_pads(pads);
        io
    }

    pub fn set_pads(&mut self, pads: [Pad; 2]) {
        for (port, pad) in self.ports.iter_mut().zip(pads) {
            port.pad = pad;
        }
    }

    pub fn pads(&self) -> [Pad; 2] {
        [self.ports[0].pad, self.ports[1].pad]
    }

    /// Starts anew, with the same controllers.
    pub fn reset(&mut self) {
        *self = Io { held: self.held, ..Io::new(self.pads()) };
    }

    /// Reads register `n`, 0-15, at the 68000 cycle `now`; `version` is what the first says.
    pub fn read(&self, n: usize, now: u64, version: u8) -> u8 {
        match n {
            0 => version,
            1..=3 => self.ports[n - 1].read(now, self.held.get(n - 1).copied().unwrap_or(0)),
            4..=6 => self.ports[n - 4].control,
            _ => match (n - 7) % 3 {
                0 => self.serial[(n - 7) / 3][0],
                1 => 0,
                _ => self.serial[(n - 7) / 3][1],
            },
        }
    }

    pub fn write(&mut self, n: usize, now: u64, v: u8) {
        match n {
            1..=3 => self.ports[n - 1].update(now, |port| port.data = v),
            4..=6 => self.ports[n - 4].update(now, |port| port.control = v),
            7.. => match (n - 7) % 3 {
                0 => self.serial[(n - 7) / 3][0] = v,
                2 => self.serial[(n - 7) / 3][1] = v & 0xF8,
                _ => {}
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What port 1 answers as TH goes 1, 0, 1, 0, ... every 20 cycles from `start` on.
    fn poll(io: &mut Io, start: u64, times: u64) -> Vec<u8> {
        (0..times)
            .map(|i| {
                io.write(1, start + 20 * i, if i % 2 == 0 { 0x40 } else { 0 });
                io.read(1, start + 20 * i, 0) & 0x7F
            })
            .collect()
    }

    #[test]
    fn a_controller_of_three_buttons_answers_twice() {
        let mut io = Io::new([Pad::ThreeButtons, Pad::None]);
        io.write(4, 0, 0x40);
        io.held = [buttons::UP | buttons::C | buttons::START | buttons::X, 0];
        assert_eq!(poll(&mut io, 100, 8), [0x5E, 0x12, 0x5E, 0x12, 0x5E, 0x12, 0x5E, 0x12]);
        assert_eq!(io.read(2, 200, 0), 0x7F, "nothing in port 2");
    }

    #[test]
    fn a_controller_of_six_buttons_shows_the_others_the_fourth_time() {
        let mut io = Io::new([Pad::SixButtons; 2]);
        io.write(4, 0, 0x40);
        io.write(1, 0, 0x40);
        io.held = [buttons::UP | buttons::X | buttons::A, 0];
        let start = 100_000;
        assert_eq!(poll(&mut io, start, 9), [0x7E, 0x22, 0x7E, 0x22, 0x7E, 0x20, 0x7B, 0x2F, 0x7E]);
        assert_eq!(poll(&mut io, start + 20_000, 2), [0x7E, 0x22], "from the start again after a while");
    }
}
