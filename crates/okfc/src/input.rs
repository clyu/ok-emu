//! Keyboard and gamepad → NES controller mapping.

use std::collections::HashMap;

use okfc_core::input::buttons;
use sdl3_sys::gamepad::*;
use sdl3_sys::joystick::SDL_JoystickID;
use sdl3_sys::scancode::*;

/// Default keyboard layout for controller 1.
pub fn key_to_button(sc: SDL_Scancode) -> Option<u8> {
    Some(match sc {
        SDL_SCANCODE_UP => buttons::UP,
        SDL_SCANCODE_DOWN => buttons::DOWN,
        SDL_SCANCODE_LEFT => buttons::LEFT,
        SDL_SCANCODE_RIGHT => buttons::RIGHT,
        SDL_SCANCODE_X => buttons::A,
        SDL_SCANCODE_Z => buttons::B,
        SDL_SCANCODE_RETURN => buttons::START,
        SDL_SCANCODE_RSHIFT | SDL_SCANCODE_BACKSPACE => buttons::SELECT,
        _ => return None,
    })
}

/// Gamepad buttons, using physical positions: the right face button is NES A, the bottom
/// one NES B (like the original controller layout).
fn pad_button(b: SDL_GamepadButton) -> Option<u8> {
    Some(match b {
        SDL_GAMEPAD_BUTTON_EAST => buttons::A,
        SDL_GAMEPAD_BUTTON_SOUTH => buttons::B,
        SDL_GAMEPAD_BUTTON_START => buttons::START,
        SDL_GAMEPAD_BUTTON_BACK => buttons::SELECT,
        SDL_GAMEPAD_BUTTON_DPAD_UP => buttons::UP,
        SDL_GAMEPAD_BUTTON_DPAD_DOWN => buttons::DOWN,
        SDL_GAMEPAD_BUTTON_DPAD_LEFT => buttons::LEFT,
        SDL_GAMEPAD_BUTTON_DPAD_RIGHT => buttons::RIGHT,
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
    pads: HashMap<SDL_JoystickID, PadState>,
}

impl InputState {
    pub fn key(&mut self, sc: SDL_Scancode, down: bool) -> bool {
        match key_to_button(sc) {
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
    pub fn pad_added(&mut self, id: SDL_JoystickID) -> usize {
        let used: Vec<usize> = self.pads.values().map(|p| p.port).collect();
        let port = if used.contains(&0) && !used.contains(&1) { 1 } else { 0 };
        self.pads.insert(id, PadState { port, ..PadState::default() });
        port
    }

    pub fn pad_removed(&mut self, id: SDL_JoystickID) {
        self.pads.remove(&id);
    }

    pub fn pad_button(&mut self, id: SDL_JoystickID, button: SDL_GamepadButton, down: bool) {
        if let (Some(p), Some(b)) = (self.pads.get_mut(&id), pad_button(button)) {
            if down {
                p.buttons |= b;
            } else {
                p.buttons &= !b;
            }
        }
    }

    pub fn pad_axis(&mut self, id: SDL_JoystickID, axis: SDL_GamepadAxis, value: i16) {
        let Some(p) = self.pads.get_mut(&id) else { return };
        let (neg, pos) = match axis {
            SDL_GAMEPAD_AXIS_LEFTX => (buttons::LEFT, buttons::RIGHT),
            SDL_GAMEPAD_AXIS_LEFTY => (buttons::UP, buttons::DOWN),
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
        assert!(s.key(SDL_SCANCODE_X, true));
        assert_eq!(s.port(0), buttons::A);
        let p0 = s.pad_added(7);
        let p1 = s.pad_added(9);
        assert_eq!((p0, p1), (0, 1));
        s.pad_button(9, SDL_GAMEPAD_BUTTON_START, true);
        s.pad_axis(7, SDL_GAMEPAD_AXIS_LEFTX, -20_000);
        assert_eq!(s.port(0), buttons::A | buttons::LEFT);
        assert_eq!(s.port(1), buttons::START);
        // Left+right cancel out.
        s.key(SDL_SCANCODE_RIGHT, true);
        assert_eq!(s.port(0), buttons::A);
        s.pad_removed(7);
        s.key(SDL_SCANCODE_X, false);
        assert_eq!(s.port(0), buttons::RIGHT);
    }
}
