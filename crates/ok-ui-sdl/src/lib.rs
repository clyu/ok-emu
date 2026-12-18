//! The SDL3 UI backend of ok-emu: one window with a Vulkan surface, the keyboard, the mouse,
//! gamepads and an audio stream.
//!
//! Gamepads use the mapping from `SDL_GAMECONTROLLERCONFIG` or
//! `SDL_GAMECONTROLLERCONFIG_FILE`, else SDL's built-in one, else the one in
//! `gamecontrollerdb.txt` in ok-emu's configuration directory (see [`gamepad_db`]).

mod gamepad_db;
mod sdl;

use std::path::PathBuf;

use ok_ui::{
    Backend, Event, Flow, Key, KeyEvent, MouseButton, MouseEvent, PadAxis, PadButton, PadEvent, Start, Window as _,
    WindowOptions,
};
use sdl3_sys::events::*;
use sdl3_sys::gamepad::*;
use sdl3_sys::keycode::{SDL_KMOD_ALT, SDL_KMOD_CTRL, SDL_KMOD_SHIFT};
use sdl3_sys::mouse::{SDL_BUTTON_LEFT, SDL_BUTTON_MIDDLE, SDL_BUTTON_RIGHT};
use sdl3_sys::scancode::*;

use crate::gamepad_db::GamepadDb;
use crate::sdl::{Gamepad, Sdl, Window};

/// The SDL3 backend.
#[derive(Debug, Clone)]
pub struct SdlBackend {
    config_dir: PathBuf,
}

impl SdlBackend {
    /// `config_dir` is ok-emu's configuration directory, where the user puts
    /// `gamecontrollerdb.txt`.
    pub fn new(config_dir: PathBuf) -> Self {
        Self { config_dir }
    }
}

impl Backend for SdlBackend {
    fn about(&self) -> String {
        format!(
            "Gamepads use the mapping from SDL_GAMECONTROLLERCONFIG or SDL_GAMECONTROLLERCONFIG_FILE, else SDL's \
             built-in one. Controllers SDL does not know (or only guesses a mapping for) are looked up in {} (from \
             https://github.com/mdqinc/SDL_GameControllerDB). RUST_LOG=info logs the mapping each gamepad uses.",
            self.config_dir.join("gamecontrollerdb.txt").display()
        )
    }

    fn run(&self, options: &WindowOptions, start: Start<'_>) -> anyhow::Result<()> {
        // Dropped in the reverse order: the gamepads and the app before the window, SDL last.
        let sdl = Sdl::init()?;
        tracing::info!(driver = %sdl.video_driver(), "SDL video");
        let window = Window::new(&sdl, &options.title, options.width, options.height)?;
        if options.fullscreen {
            window.set_fullscreen(true);
        }
        let mut app = start(&window)?;
        let mut pads: Vec<Gamepad> = Vec::new();
        let mut gamepad_db = GamepadDb::new(&self.config_dir);
        // The event that ended a wait.
        let mut woken = None;
        loop {
            // The gamepads are read here only (see `Sdl::init`).
            sdl.update_joysticks();
            while let Some(ev) = woken.take().or_else(|| sdl.poll_event()) {
                if sdl.is_wake(&ev) {
                    continue;
                }
                if let Some(event) = translate(&ev, window.pixel_density(), &mut pads, &mut gamepad_db) {
                    app.event(&window, event);
                }
            }
            match app.update(&window)? {
                Flow::Continue => {}
                Flow::Wait(until) => woken = sdl.wait_event(until),
                Flow::Exit => break,
            }
        }
        Ok(())
    }
}

/// The event that an SDL event is for the app, if any, with mouse positions in pixels of the
/// window's `density`. Gamepads are opened and closed here.
fn translate(ev: &SDL_Event, density: f32, pads: &mut Vec<Gamepad>, gamepad_db: &mut GamepadDb) -> Option<Event> {
    // SAFETY: every SDL_Event variant starts with the 32-bit event type.
    let ty = SDL_EventType(unsafe { ev.r#type });
    match ty {
        SDL_EVENT_QUIT | SDL_EVENT_WINDOW_CLOSE_REQUESTED => Some(Event::CloseRequested),
        SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED | SDL_EVENT_WINDOW_RESIZED | SDL_EVENT_WINDOW_EXPOSED => {
            Some(Event::Redraw)
        }
        SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP => {
            // SAFETY: keyboard event types carry a keyboard event.
            let k = unsafe { ev.key };
            Some(Event::Key(KeyEvent {
                key: key(k.scancode)?,
                down: k.down,
                repeat: k.repeat,
                ctrl: k.r#mod & SDL_KMOD_CTRL != 0,
                shift: k.r#mod & SDL_KMOD_SHIFT != 0,
                alt: k.r#mod & SDL_KMOD_ALT != 0,
            }))
        }
        SDL_EVENT_MOUSE_MOTION => {
            // SAFETY: mouse motion events carry a motion event.
            let m = unsafe { ev.motion };
            Some(Event::Mouse(MouseEvent::Moved(Some((m.x * density, m.y * density)))))
        }
        SDL_EVENT_WINDOW_MOUSE_LEAVE => Some(Event::Mouse(MouseEvent::Moved(None))),
        SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP => {
            // SAFETY: mouse button events carry a button event.
            let b = unsafe { ev.button };
            Some(Event::Mouse(MouseEvent::Button { button: mouse_button(b.button)?, down: b.down }))
        }
        SDL_EVENT_JOYSTICK_ADDED => {
            // SAFETY: joystick device events carry a device event.
            let id = unsafe { ev.jdevice.which };
            gamepad_db.check(id);
            None
        }
        SDL_EVENT_GAMEPAD_ADDED => {
            // SAFETY: gamepad device events carry a device event.
            let id = unsafe { ev.gdevice.which };
            gamepad_db.check(id);
            // SDL sends this twice for a hotplugged device whose mapping it guesses.
            if pads.iter().any(|p| p.id == id) {
                return None;
            }
            let pad = Gamepad::open(id)?;
            let added = PadEvent::Added { pad: id, name: pad.name(), mapping: gamepad_db.source(id) };
            pads.push(pad);
            Some(Event::Pad(added))
        }
        SDL_EVENT_GAMEPAD_REMOVED => {
            // SAFETY: as above.
            let id = unsafe { ev.gdevice.which };
            pads.retain(|p| p.id != id);
            Some(Event::Pad(PadEvent::Removed { pad: id }))
        }
        SDL_EVENT_GAMEPAD_BUTTON_DOWN | SDL_EVENT_GAMEPAD_BUTTON_UP => {
            // SAFETY: gamepad button events carry a button event.
            let b = unsafe { ev.gbutton };
            let button = pad_button(SDL_GamepadButton(i32::from(b.button)))?;
            Some(Event::Pad(PadEvent::Button { pad: b.which, button, down: b.down }))
        }
        SDL_EVENT_GAMEPAD_AXIS_MOTION => {
            // SAFETY: gamepad axis events carry an axis event.
            let a = unsafe { ev.gaxis };
            let axis = pad_axis(SDL_GamepadAxis(i32::from(a.axis)))?;
            Some(Event::Pad(PadEvent::Axis { pad: a.which, axis, value: a.value }))
        }
        _ => None,
    }
}

fn key(sc: SDL_Scancode) -> Option<Key> {
    Some(match sc {
        SDL_SCANCODE_A => Key::A,
        SDL_SCANCODE_B => Key::B,
        SDL_SCANCODE_C => Key::C,
        SDL_SCANCODE_D => Key::D,
        SDL_SCANCODE_E => Key::E,
        SDL_SCANCODE_F => Key::F,
        SDL_SCANCODE_G => Key::G,
        SDL_SCANCODE_H => Key::H,
        SDL_SCANCODE_I => Key::I,
        SDL_SCANCODE_J => Key::J,
        SDL_SCANCODE_K => Key::K,
        SDL_SCANCODE_L => Key::L,
        SDL_SCANCODE_M => Key::M,
        SDL_SCANCODE_N => Key::N,
        SDL_SCANCODE_O => Key::O,
        SDL_SCANCODE_P => Key::P,
        SDL_SCANCODE_Q => Key::Q,
        SDL_SCANCODE_R => Key::R,
        SDL_SCANCODE_S => Key::S,
        SDL_SCANCODE_T => Key::T,
        SDL_SCANCODE_U => Key::U,
        SDL_SCANCODE_V => Key::V,
        SDL_SCANCODE_W => Key::W,
        SDL_SCANCODE_X => Key::X,
        SDL_SCANCODE_Y => Key::Y,
        SDL_SCANCODE_Z => Key::Z,
        SDL_SCANCODE_0 => Key::Digit0,
        SDL_SCANCODE_1 => Key::Digit1,
        SDL_SCANCODE_2 => Key::Digit2,
        SDL_SCANCODE_3 => Key::Digit3,
        SDL_SCANCODE_4 => Key::Digit4,
        SDL_SCANCODE_5 => Key::Digit5,
        SDL_SCANCODE_6 => Key::Digit6,
        SDL_SCANCODE_7 => Key::Digit7,
        SDL_SCANCODE_8 => Key::Digit8,
        SDL_SCANCODE_9 => Key::Digit9,
        SDL_SCANCODE_KP_0 => Key::Kp0,
        SDL_SCANCODE_KP_1 => Key::Kp1,
        SDL_SCANCODE_KP_2 => Key::Kp2,
        SDL_SCANCODE_KP_3 => Key::Kp3,
        SDL_SCANCODE_KP_4 => Key::Kp4,
        SDL_SCANCODE_KP_5 => Key::Kp5,
        SDL_SCANCODE_KP_6 => Key::Kp6,
        SDL_SCANCODE_KP_7 => Key::Kp7,
        SDL_SCANCODE_KP_8 => Key::Kp8,
        SDL_SCANCODE_KP_9 => Key::Kp9,
        SDL_SCANCODE_KP_ENTER => Key::KpEnter,
        SDL_SCANCODE_F1 => Key::F1,
        SDL_SCANCODE_F2 => Key::F2,
        SDL_SCANCODE_F3 => Key::F3,
        SDL_SCANCODE_F4 => Key::F4,
        SDL_SCANCODE_F5 => Key::F5,
        SDL_SCANCODE_F6 => Key::F6,
        SDL_SCANCODE_F7 => Key::F7,
        SDL_SCANCODE_F8 => Key::F8,
        SDL_SCANCODE_F9 => Key::F9,
        SDL_SCANCODE_F10 => Key::F10,
        SDL_SCANCODE_F11 => Key::F11,
        SDL_SCANCODE_F12 => Key::F12,
        SDL_SCANCODE_UP => Key::Up,
        SDL_SCANCODE_DOWN => Key::Down,
        SDL_SCANCODE_LEFT => Key::Left,
        SDL_SCANCODE_RIGHT => Key::Right,
        SDL_SCANCODE_RETURN => Key::Return,
        SDL_SCANCODE_ESCAPE => Key::Escape,
        SDL_SCANCODE_BACKSPACE => Key::Backspace,
        SDL_SCANCODE_TAB => Key::Tab,
        SDL_SCANCODE_SPACE => Key::Space,
        SDL_SCANCODE_LSHIFT => Key::LShift,
        SDL_SCANCODE_RSHIFT => Key::RShift,
        SDL_SCANCODE_LCTRL => Key::LCtrl,
        SDL_SCANCODE_RCTRL => Key::RCtrl,
        SDL_SCANCODE_LALT => Key::LAlt,
        SDL_SCANCODE_RALT => Key::RAlt,
        SDL_SCANCODE_PAUSE => Key::Pause,
        _ => return None,
    })
}

fn mouse_button(b: u8) -> Option<MouseButton> {
    Some(match i32::from(b) {
        SDL_BUTTON_LEFT => MouseButton::Left,
        SDL_BUTTON_MIDDLE => MouseButton::Middle,
        SDL_BUTTON_RIGHT => MouseButton::Right,
        _ => return None,
    })
}

fn pad_button(b: SDL_GamepadButton) -> Option<PadButton> {
    Some(match b {
        SDL_GAMEPAD_BUTTON_SOUTH => PadButton::South,
        SDL_GAMEPAD_BUTTON_EAST => PadButton::East,
        SDL_GAMEPAD_BUTTON_WEST => PadButton::West,
        SDL_GAMEPAD_BUTTON_NORTH => PadButton::North,
        SDL_GAMEPAD_BUTTON_BACK => PadButton::Back,
        SDL_GAMEPAD_BUTTON_GUIDE => PadButton::Guide,
        SDL_GAMEPAD_BUTTON_START => PadButton::Start,
        SDL_GAMEPAD_BUTTON_LEFT_STICK => PadButton::LeftStick,
        SDL_GAMEPAD_BUTTON_RIGHT_STICK => PadButton::RightStick,
        SDL_GAMEPAD_BUTTON_LEFT_SHOULDER => PadButton::LeftShoulder,
        SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER => PadButton::RightShoulder,
        SDL_GAMEPAD_BUTTON_DPAD_UP => PadButton::DpadUp,
        SDL_GAMEPAD_BUTTON_DPAD_DOWN => PadButton::DpadDown,
        SDL_GAMEPAD_BUTTON_DPAD_LEFT => PadButton::DpadLeft,
        SDL_GAMEPAD_BUTTON_DPAD_RIGHT => PadButton::DpadRight,
        _ => return None,
    })
}

fn pad_axis(a: SDL_GamepadAxis) -> Option<PadAxis> {
    Some(match a {
        SDL_GAMEPAD_AXIS_LEFTX => PadAxis::LeftX,
        SDL_GAMEPAD_AXIS_LEFTY => PadAxis::LeftY,
        SDL_GAMEPAD_AXIS_RIGHTX => PadAxis::RightX,
        SDL_GAMEPAD_AXIS_RIGHTY => PadAxis::RightY,
        SDL_GAMEPAD_AXIS_LEFT_TRIGGER => PadAxis::LeftTrigger,
        SDL_GAMEPAD_AXIS_RIGHT_TRIGGER => PadAxis::RightTrigger,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_buttons_have_names() {
        assert_eq!(key(SDL_SCANCODE_KP_ENTER), Some(Key::KpEnter));
        assert_eq!(key(SDL_SCANCODE_RSHIFT), Some(Key::RShift));
        assert_eq!(key(SDL_SCANCODE_CAPSLOCK), None);
        assert_eq!(pad_button(SDL_GAMEPAD_BUTTON_EAST), Some(PadButton::East));
        assert_eq!(pad_button(SDL_GAMEPAD_BUTTON_MISC1), None);
        assert_eq!(pad_axis(SDL_GAMEPAD_AXIS_LEFTY), Some(PadAxis::LeftY));
        assert_eq!(mouse_button(SDL_BUTTON_RIGHT as u8), Some(MouseButton::Right));
        assert_eq!(mouse_button(4), None, "the side buttons");
    }
}
