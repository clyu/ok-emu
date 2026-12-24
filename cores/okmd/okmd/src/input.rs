//! Keyboard and gamepad → Mega Drive controller.

use std::collections::HashMap;

use ok_ui::{Key, PadAxis, PadButton, PadId};
use okmd_core::io::buttons;

/// The keyboard's buttons of controller 1: A, B and C on Z, X and C, with X, Y and Z above them on
/// A, S and D.
pub fn key_to_button(key: Key) -> Option<u16> {
    Some(match key {
        Key::Up => buttons::UP,
        Key::Down => buttons::DOWN,
        Key::Left => buttons::LEFT,
        Key::Right => buttons::RIGHT,
        Key::Z => buttons::A,
        Key::X => buttons::B,
        Key::C => buttons::C,
        Key::A => buttons::X,
        Key::S => buttons::Y,
        Key::D => buttons::Z,
        Key::Return => buttons::START,
        Key::RShift | Key::Backspace => buttons::MODE,
        _ => return None,
    })
}

/// Gamepad buttons by their place: A, B and C from left to right in the lower row, X, Y and Z in
/// the upper, with a gamepad's top button and shoulders for it.
fn pad_button(b: PadButton) -> Option<u16> {
    Some(match b {
        PadButton::West => buttons::A,
        PadButton::South => buttons::B,
        PadButton::East => buttons::C,
        PadButton::LeftShoulder => buttons::X,
        PadButton::North => buttons::Y,
        PadButton::RightShoulder => buttons::Z,
        PadButton::Start => buttons::START,
        PadButton::Back => buttons::MODE,
        PadButton::DpadUp => buttons::UP,
        PadButton::DpadDown => buttons::DOWN,
        PadButton::DpadLeft => buttons::LEFT,
        PadButton::DpadRight => buttons::RIGHT,
        _ => return None,
    })
}

const STICK_THRESHOLD: i16 = 16_000;

#[derive(Debug, Default, Clone, Copy)]
struct PadState {
    port: usize,
    buttons: u16,
    stick: u16,
}

/// What the keyboard and the gamepads hold.
#[derive(Debug, Default)]
pub struct InputState {
    keyboard: u16,
    pads: HashMap<PadId, PadState>,
}

impl InputState {
    /// A key went down or up; whether it is one of the controller's.
    pub fn key(&mut self, key: Key, down: bool) -> bool {
        let Some(b) = key_to_button(key) else { return false };
        if down {
            self.keyboard |= b;
        } else {
            self.keyboard &= !b;
        }
        true
    }

    /// A gamepad was connected; returns the controller port it drives.
    pub fn pad_added(&mut self, id: PadId) -> usize {
        let used: Vec<usize> = self.pads.values().map(|p| p.port).collect();
        let port = if used.contains(&0) && !used.contains(&1) { 1 } else { 0 };
        self.pads.insert(id, PadState { port, ..PadState::default() });
        port
    }

    pub fn pad_removed(&mut self, id: PadId) {
        self.pads.remove(&id);
    }

    pub fn pad_button(&mut self, id: PadId, button: PadButton, down: bool) {
        if let (Some(p), Some(b)) = (self.pads.get_mut(&id), pad_button(button)) {
            if down {
                p.buttons |= b;
            } else {
                p.buttons &= !b;
            }
        }
    }

    pub fn pad_axis(&mut self, id: PadId, axis: PadAxis, value: i16) {
        let Some(p) = self.pads.get_mut(&id) else { return };
        let (neg, pos) = match axis {
            PadAxis::LeftX => (buttons::LEFT, buttons::RIGHT),
            PadAxis::LeftY => (buttons::UP, buttons::DOWN),
            _ => return,
        };
        p.stick &= !(neg | pos);
        if value <= -STICK_THRESHOLD {
            p.stick |= neg;
        } else if value >= STICK_THRESHOLD {
            p.stick |= pos;
        }
    }

    /// Buttons held on `port`, without opposite directions held together (the controller's
    /// pad cannot).
    pub fn port(&self, port: usize) -> u16 {
        let mut b = if port == 0 { self.keyboard } else { 0 };
        for p in self.pads.values().filter(|p| p.port == port) {
            b |= p.buttons | p.stick;
        }
        for pair in [buttons::LEFT | buttons::RIGHT, buttons::UP | buttons::DOWN] {
            if b & pair == pair {
                b &= !pair;
            }
        }
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_and_pads_combine() {
        let mut s = InputState::default();
        assert!(s.key(Key::Z, true) && s.key(Key::D, true));
        assert_eq!(s.port(0), buttons::A | buttons::Z);
        let p0 = s.pad_added(7);
        let p1 = s.pad_added(9);
        assert_eq!((p0, p1), (0, 1));
        s.pad_button(9, PadButton::East, true);
        s.pad_axis(7, PadAxis::LeftX, -20_000);
        assert_eq!(s.port(0), buttons::A | buttons::Z | buttons::LEFT);
        assert_eq!(s.port(1), buttons::C);
        s.key(Key::Right, true);
        assert_eq!(s.port(0), buttons::A | buttons::Z, "left and right cancel out");
        assert!(!s.key(Key::F9, true));
    }
}
