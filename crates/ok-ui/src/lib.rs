//! What the window code of ok-emu and a UI backend (SDL3 today) see of each other.
//!
//! A backend owns the window system: it opens the window, runs the event loop, names keys,
//! mouse buttons and gamepad buttons, and plays audio. What the window shows and what its keys
//! do is the [`App`]'s: the backend calls it for every event and between events. The picture
//! is drawn with Vulkan into a surface that the [`Window`] creates, so a backend needs a
//! window system that has one.
//!
//! A new backend is a crate that implements [`Backend`], [`Window`] and [`AudioOut`]; the
//! executable chooses the backend in `crates/ok-emu/src/main.rs`, and nothing else names one.
//! The loop is the backend's, not the app's, because a toolkit's is: it calls
//! [`App::update`] from its own timer, also while a menu or a dialog of its own is open.

use std::ffi::c_char;
use std::sync::Arc;
use std::time::Instant;

pub use ash::vk;

/// A window to open.
#[derive(Debug, Clone)]
pub struct WindowOptions {
    pub title: String,
    /// Size of its contents, in the units of the window system (not always pixels).
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
}

/// Makes the app once its window exists, e.g. with a renderer for the window's surface.
pub type Start<'a> = Box<dyn FnOnce(&dyn Window) -> anyhow::Result<Box<dyn App>> + 'a>;

/// A window system.
pub trait Backend {
    /// What a user should know about the backend, for the executable's help: where its
    /// gamepad mappings come from, say.
    fn about(&self) -> String;

    /// Open a window and run the app that `start` makes in it, until [`App::update`] returns
    /// [`Flow::Exit`] or fails. The app is dropped before the window closes and the window
    /// system shuts down, so that what it made from them (a Vulkan surface, an audio output,
    /// its own or on a thread it joins) goes first.
    fn run(&self, options: &WindowOptions, start: Start<'_>) -> anyhow::Result<()>;
}

/// The window of a running [`App`], and the devices that come with it.
pub trait Window {
    /// Size of the window's contents in pixels.
    fn size_in_pixels(&self) -> (u32, u32);

    fn set_title(&self, title: &str);

    fn is_fullscreen(&self) -> bool;

    fn set_fullscreen(&self, on: bool);

    /// Show the mouse pointer over the window as a crosshair, to aim with, or as the usual
    /// arrow.
    fn set_crosshair(&self, on: bool);

    /// The text on the clipboard, if any.
    fn clipboard_text(&self) -> Option<String>;

    /// The Vulkan instance extensions that a surface for this window needs, as static C
    /// strings.
    fn vulkan_instance_extensions(&self) -> anyhow::Result<Vec<*const c_char>>;

    /// Create a surface for this window on `instance`, which has those extensions.
    fn create_vulkan_surface(&self, instance: vk::Instance) -> Result<vk::SurfaceKHR, String>;

    /// Open an audio output on the default device, for interleaved samples of `channels`
    /// channels.
    fn open_audio(&self, sample_rate: u32, channels: u32) -> anyhow::Result<Box<dyn AudioOut>>;

    /// What wakes the loop of this window from other threads.
    fn waker(&self) -> Waker;
}

/// Makes the backend's loop call [`App::update`] soon. It may be called from any thread, also
/// after the window closed, when it does nothing; the wakes that come before the loop runs
/// again count as one.
///
/// The loop sleeps while the app has nothing new to show (see [`Flow::Wait`]), so a thread
/// that changes what the app shows wakes it. A backend may read gamepads only when its loop
/// wakes, as they cannot wake it (SDL on Linux reads them so): an app that needs their state
/// at a moment wakes the loop shortly before.
#[derive(Clone)]
pub struct Waker(Arc<dyn Fn() + Send + Sync>);

impl Waker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(wake))
    }

    pub fn wake(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waker")
    }
}

/// An audio output that samples are pushed into. Other threads than the window's may use it.
pub trait AudioOut: Send {
    fn sample_rate(&self) -> u32;

    /// Queue samples for playback (nominal range ±1.0).
    fn push(&self, samples: &[f32]);

    /// Samples of each channel queued but not yet played.
    fn queued(&self) -> usize;

    /// Playback speed relative to the nominal rate, to keep the queue at a length.
    fn set_ratio(&self, ratio: f32);

    /// Drop queued audio.
    fn clear(&self);

    /// Play, or stop playing and let go of the device until asked to play again: an output
    /// that plays silence still wakes the audio thread of the window system, and a sound
    /// server, for every period of the device. A stopped output keeps what is queued and drops
    /// what is pushed. Starting opens the device anew, which may take some milliseconds; when
    /// that fails, the output drops what is pushed until it is stopped and started again.
    /// Asking for what it already does does nothing, so a caller may ask before every push.
    fn set_playing(&mut self, on: bool) -> anyhow::Result<()>;
}

/// What runs in a window.
pub trait App {
    /// An event of the window or of an input device.
    fn event(&mut self, window: &dyn Window, event: Event);

    /// Called after the events that were waiting, each time the loop goes round: draw if
    /// there is something new to show.
    fn update(&mut self, window: &dyn Window) -> anyhow::Result<Flow>;
}

/// What the backend does after [`App::update`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Go on at once: the app drew, which may have waited for the display.
    Continue,
    /// The app has nothing new to show until an event, a [`Waker::wake`] or the instant, if
    /// there is one (when what it shows changes by itself): the backend sleeps until the
    /// first of them.
    Wait(Option<Instant>),
    /// Close the window.
    Exit,
}

/// An event for the [`App`].
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The user asked to close the window or to quit.
    CloseRequested,
    /// The size of the window changed, or its contents must be drawn again.
    Redraw,
    Key(KeyEvent),
    Mouse(MouseEvent),
    Pad(PadEvent),
}

/// Something the mouse did over the window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MouseEvent {
    /// The pointer moved to this place of the window's contents, in pixels as
    /// [`Window::size_in_pixels`] counts them from the top-left corner; or it left them (`None`).
    Moved(Option<(f32, f32)>),
    Button {
        button: MouseButton,
        down: bool,
    },
}

/// A mouse button; a backend sends no event for others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// A key pressed or released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: Key,
    pub down: bool,
    /// The key is held down and repeats.
    pub repeat: bool,
    /// Modifier keys held.
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// A key by its place on the keyboard, named after what a US layout prints on it. A backend
/// sends no event for other keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,
    /// The digits of the number row.
    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    /// The keypad.
    Kp0,
    Kp1,
    Kp2,
    Kp3,
    Kp4,
    Kp5,
    Kp6,
    Kp7,
    Kp8,
    Kp9,
    KpEnter,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Up,
    Down,
    Left,
    Right,
    Return,
    Escape,
    Backspace,
    Tab,
    Space,
    LShift,
    RShift,
    LCtrl,
    RCtrl,
    LAlt,
    RAlt,
    Pause,
}

impl Key {
    /// The digit of a key on the number row or the keypad.
    pub fn digit(self) -> Option<char> {
        let n = match self {
            Key::Digit0 | Key::Kp0 => 0,
            Key::Digit1 | Key::Kp1 => 1,
            Key::Digit2 | Key::Kp2 => 2,
            Key::Digit3 | Key::Kp3 => 3,
            Key::Digit4 | Key::Kp4 => 4,
            Key::Digit5 | Key::Kp5 => 5,
            Key::Digit6 | Key::Kp6 => 6,
            Key::Digit7 | Key::Kp7 => 7,
            Key::Digit8 | Key::Kp8 => 8,
            Key::Digit9 | Key::Kp9 => 9,
            _ => return None,
        };
        char::from_digit(n, 10)
    }
}

/// A connected gamepad. A backend gives every gamepad it connects another number.
pub type PadId = u32;

/// Something a gamepad did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PadEvent {
    /// A gamepad was connected (or was there at the start): its name, and where the mapping of
    /// its buttons comes from, for the log.
    Added {
        pad: PadId,
        name: String,
        mapping: String,
    },
    Removed {
        pad: PadId,
    },
    Button {
        pad: PadId,
        button: PadButton,
        down: bool,
    },
    /// A stick or trigger moved: -32768 (left, up) to 32767 (right, down; triggers from 0).
    Axis {
        pad: PadId,
        axis: PadAxis,
        value: i16,
    },
}

/// A gamepad button by its place: the face buttons by compass point, whatever they are
/// labelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PadButton {
    South,
    East,
    West,
    North,
    Back,
    Guide,
    Start,
    LeftStick,
    RightStick,
    LeftShoulder,
    RightShoulder,
    DpadUp,
    DpadDown,
    DpadLeft,
    DpadRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PadAxis {
    LeftX,
    LeftY,
    RightX,
    RightY,
    LeftTrigger,
    RightTrigger,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_of_the_number_row_and_the_keypad() {
        assert_eq!(Key::Digit7.digit(), Some('7'));
        assert_eq!(Key::Kp0.digit(), Some('0'));
        assert_eq!(Key::Z.digit(), None);
    }
}
