//! Keyboard and gamepad → NES controller mapping.

use std::collections::HashMap;

use ok_ui::{Key, PadAxis, PadButton, PadId};
use okfc_core::input::buttons;

/// Default keyboard layout for controller 1.
pub fn key_to_button(key: Key) -> Option<u8> {
    Some(match key {
        Key::Up => buttons::UP,
        Key::Down => buttons::DOWN,
        Key::Left => buttons::LEFT,
        Key::Right => buttons::RIGHT,
        Key::X => buttons::A,
        Key::Z => buttons::B,
        Key::Return => buttons::START,
        Key::RShift | Key::Backspace => buttons::SELECT,
        _ => return None,
    })
}

/// Gamepad buttons, using physical positions: the right face button is NES A, the bottom
/// one NES B (like the original controller layout).
fn pad_button(b: PadButton) -> Option<u8> {
    Some(match b {
        PadButton::East => buttons::A,
        PadButton::South => buttons::B,
        PadButton::Start => buttons::START,
        PadButton::Back => buttons::SELECT,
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
    buttons: u8,
    stick: u8,
}

/// Aggregated controller state.
#[derive(Debug, Default)]
pub struct InputState {
    keyboard: u8,
    pads: HashMap<PadId, PadState>,
}

impl InputState {
    pub fn key(&mut self, key: Key, down: bool) -> bool {
        match key_to_button(key) {
            Some(b) => {
                if down {
                    self.keyboard |= b;
                } else {
                    self.keyboard &= !b;
                }
                true
            }
            None => false,
        }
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

    /// Buttons held on `port`, with impossible opposite directions removed.
    pub fn port(&self, port: usize) -> u8 {
        let mut b = if port == 0 { self.keyboard } else { 0 };
        for p in self.pads.values().filter(|p| p.port == port) {
            b |= p.buttons | p.stick;
        }
        if b & (buttons::LEFT | buttons::RIGHT) == buttons::LEFT | buttons::RIGHT {
            b &= !(buttons::LEFT | buttons::RIGHT);
        }
        if b & (buttons::UP | buttons::DOWN) == buttons::UP | buttons::DOWN {
            b &= !(buttons::UP | buttons::DOWN);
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
        assert!(s.key(Key::X, true));
        assert_eq!(s.port(0), buttons::A);
        let p0 = s.pad_added(7);
        let p1 = s.pad_added(9);
        assert_eq!((p0, p1), (0, 1));
        s.pad_button(9, PadButton::Start, true);
        s.pad_axis(7, PadAxis::LeftX, -20_000);
        assert_eq!(s.port(0), buttons::A | buttons::LEFT);
        assert_eq!(s.port(1), buttons::START);
        // Left+right cancel out.
        s.key(Key::Right, true);
        assert_eq!(s.port(0), buttons::A);
        s.pad_removed(7);
        s.key(Key::X, false);
        assert_eq!(s.port(0), buttons::RIGHT);
    }
}
