//! Keyboard and gamepad → DualShock or digital controller.

use std::collections::HashMap;

use ok_api::Input as _;
use ok_ui::{Key, PadAxis, PadButton, PadId};
use okps_core::pad::{PadInput, button};
use okps_emu::machine::Pads;

/// The keyboard's buttons of controller 1. A keyboard has no sticks.
pub fn key_to_button(key: Key) -> Option<u32> {
    Some(match key {
        Key::Up => button::UP,
        Key::Down => button::DOWN,
        Key::Left => button::LEFT,
        Key::Right => button::RIGHT,
        Key::Z => button::CROSS,
        Key::X => button::CIRCLE,
        Key::A => button::SQUARE,
        Key::S => button::TRIANGLE,
        Key::Q => button::L1,
        Key::W => button::R1,
        Key::Digit1 => button::L2,
        Key::Digit2 => button::R2,
        Key::E => button::L3,
        Key::R => button::R3,
        Key::Return => button::START,
        Key::RShift | Key::Backspace => button::SELECT,
        Key::F9 => button::ANALOG,
        _ => return None,
    })
}

/// Gamepad buttons by their place, which is the same on the console's controller.
fn pad_button(b: PadButton) -> u32 {
    match b {
        PadButton::South => button::CROSS,
        PadButton::East => button::CIRCLE,
        PadButton::West => button::SQUARE,
        PadButton::North => button::TRIANGLE,
        PadButton::Back => button::SELECT,
        PadButton::Guide => button::ANALOG,
        PadButton::Start => button::START,
        PadButton::LeftStick => button::L3,
        PadButton::RightStick => button::R3,
        PadButton::LeftShoulder => button::L1,
        PadButton::RightShoulder => button::R1,
        PadButton::DpadUp => button::UP,
        PadButton::DpadDown => button::DOWN,
        PadButton::DpadLeft => button::LEFT,
        PadButton::DpadRight => button::RIGHT,
    }
}

/// How far a gamepad's trigger goes in before L2 or R2 is pressed, which have no way between.
const TRIGGER_THRESHOLD: i16 = 8_000;

/// The two bits of opposite directions, which a controller cannot have together.
const OPPOSITE: [u32; 2] = [button::LEFT | button::RIGHT, button::UP | button::DOWN];

/// What the keyboard and the gamepads hold.
#[derive(Debug, Default)]
pub struct InputState {
    keyboard: u32,
    /// The port that each gamepad drives, and what it holds.
    pads: HashMap<PadId, (usize, PadInput)>,
}

impl InputState {
    /// A key went down or up; whether it is one of the controller's.
    pub fn key(&mut self, key: Key, down: bool) -> bool {
        let Some(b) = key_to_button(key) else { return false };
        set(&mut self.keyboard, b, down);
        true
    }

    /// A gamepad was connected; returns the controller port it drives.
    pub fn pad_added(&mut self, id: PadId) -> usize {
        let used = |port| self.pads.values().any(|(p, _)| *p == port);
        let port = usize::from(used(0) && !used(1));
        self.pads.insert(id, (port, PadInput::default()));
        port
    }

    pub fn pad_removed(&mut self, id: PadId) {
        self.pads.remove(&id);
    }

    pub fn pad_button(&mut self, id: PadId, button: PadButton, down: bool) {
        if let Some((_, held)) = self.pads.get_mut(&id) {
            set(&mut held.buttons, pad_button(button), down);
        }
    }

    pub fn pad_axis(&mut self, id: PadId, axis: PadAxis, value: i16) {
        let Some((_, held)) = self.pads.get_mut(&id) else { return };
        // The places run from 0 (left, up) to 255.
        let place = ((i32::from(value) + 0x8000) >> 8) as u8;
        match axis {
            PadAxis::RightX => held.sticks[0] = place,
            PadAxis::RightY => held.sticks[1] = place,
            PadAxis::LeftX => held.sticks[2] = place,
            PadAxis::LeftY => held.sticks[3] = place,
            PadAxis::LeftTrigger => set(&mut held.buttons, button::L2, value >= TRIGGER_THRESHOLD),
            PadAxis::RightTrigger => set(&mut held.buttons, button::R2, value >= TRIGGER_THRESHOLD),
        }
    }

    /// What is held on `port`, without opposite directions held together.
    pub fn port(&self, port: usize) -> PadInput {
        let keyboard = PadInput { buttons: if port == 0 { self.keyboard } else { 0 }, ..PadInput::default() };
        let pads = self.pads.values().filter(|(p, _)| *p == port);
        let alone = |held| Pads([held, PadInput::default()]);
        let Pads([mut held, _]) = pads.fold(alone(keyboard), |all, &(_, held)| all.merge(alone(held)));
        for pair in OPPOSITE {
            if held.buttons & pair == pair {
                held.buttons &= !pair;
            }
        }
        held
    }
}

fn set(buttons: &mut u32, button: u32, down: bool) {
    if down {
        *buttons |= button;
    } else {
        *buttons &= !button;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_and_pads_combine() {
        let mut s = InputState::default();
        assert!(s.key(Key::Z, true) && s.key(Key::Digit1, true));
        assert_eq!(s.port(0), PadInput { buttons: button::CROSS | button::L2, ..PadInput::default() });
        assert_eq!((s.pad_added(7), s.pad_added(9)), (0, 1));
        s.pad_button(9, PadButton::East, true);
        s.pad_axis(9, PadAxis::RightTrigger, 32_767);
        s.pad_axis(7, PadAxis::LeftX, -32_768);
        s.pad_axis(7, PadAxis::LeftY, 32_767);
        s.pad_axis(7, PadAxis::RightY, 0);
        assert_eq!(s.port(0).sticks, [0x80, 0x80, 0, 0xFF]);
        assert_eq!(s.port(1), PadInput { buttons: button::CIRCLE | button::R2, ..PadInput::default() });
        s.pad_axis(9, PadAxis::RightTrigger, 0);
        assert_eq!(s.port(1).buttons, button::CIRCLE);
        s.key(Key::Right, true);
        s.pad_button(7, PadButton::DpadLeft, true);
        assert_eq!(s.port(0).buttons, button::CROSS | button::L2, "left and right cancel out");
        s.pad_removed(7);
        assert_eq!(s.port(0).sticks, [0x80; 4]);
        assert!(!s.key(Key::F5, true));
    }
}
