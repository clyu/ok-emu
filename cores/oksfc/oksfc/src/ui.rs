//! The console's part of the window: the keys and gamepad buttons of its controllers, and the
//! mouse as the Super Scope.

use std::sync::atomic::Ordering;

use ok_run::{CoreUi, UiCtx};
use ok_ui::{Key, KeyEvent, MouseButton, MouseEvent, PadEvent};
use oksfc_core::scope::{ScopeInput, buttons};
use oksfc_emu::{Emulator, SnesInput, SnesShared};

use crate::input::InputState;

/// The window's SNES.
#[derive(Debug, Default)]
pub struct SnesUi {
    input: InputState,
    scope: MouseScope,
}

/// The Super Scope as the mouse and the keyboard work it.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct MouseScope {
    /// The dot and the line the pointer is on, if it is on the picture.
    aim: Option<(u8, u8)>,
    /// Fire, Cursor and Pause held on the mouse's buttons.
    mouse: u8,
    /// Pause held on the keyboard.
    space: bool,
    /// The switch set to turbo.
    turbo: bool,
}

impl MouseScope {
    /// The pointer moved to `at`, a point of the picture as [`CoreUi::mouse`] gives it.
    fn moved(&mut self, at: Option<(f32, f32)>) {
        self.aim = at.and_then(|(x, y)| {
            let (x, y) = (x.floor(), y.floor());
            // Line 0 is never drawn; lines past 239 are the bottom of a frame of interlace.
            ((0.0..256.0).contains(&x) && (1.0..240.0).contains(&y)).then_some((x as u8, y as u8))
        });
    }

    fn button(&mut self, button: MouseButton, down: bool) {
        let b = match button {
            MouseButton::Left => buttons::FIRE,
            MouseButton::Right => buttons::CURSOR,
            MouseButton::Middle => buttons::PAUSE,
        };
        if down {
            self.mouse |= b;
        } else {
            self.mouse &= !b;
        }
    }

    fn input(&self) -> ScopeInput {
        let pause = if self.space { buttons::PAUSE } else { 0 };
        let turbo = if self.turbo { buttons::TURBO } else { 0 };
        ScopeInput { aim: self.aim, buttons: self.mouse | pause | turbo }
    }
}

/// What F9 says, as it plugs the Super Scope in or out.
const SCOPE_IN: &str = "Super Scope in port 2: the mouse aims, left fire, right cursor, middle or Space pause, T turbo";
const SCOPE_OUT: &str = "controller 2 in port 2";

impl CoreUi<Emulator> for SnesUi {
    const PAD_KEYS: &'static str = "arrows, X/Z/S/A for A/B/X/Y, Q/W for L/R, Enter/RShift";
    const OTHER_KEYS: &'static str = "F9 Super Scope in port 2 or not (by itself for games played with it alone; mouse \
                                      aims, left fire, right cursor, middle or Space pause, T turbo), ";

    fn key(&mut self, k: &KeyEvent, _fullscreen: bool, ui: &UiCtx<'_, Emulator>) -> bool {
        if !k.ctrl && !k.alt && !k.repeat && self.input.key(k.key, k.down) {
            return true;
        }
        let scope = &ui.shared.core.scope;
        match k.key {
            Key::F9 if k.down && !k.repeat => {
                let plugged = !scope.fetch_xor(true, Ordering::Relaxed);
                ui.shared.notify(if plugged { SCOPE_IN } else { SCOPE_OUT });
            }
            Key::T if scope.load(Ordering::Relaxed) && !k.ctrl && !k.alt => {
                if k.down && !k.repeat {
                    self.scope.turbo = !self.scope.turbo;
                    ui.shared.notify(if self.scope.turbo { "Super Scope: turbo" } else { "Super Scope: normal" });
                }
            }
            Key::Space if scope.load(Ordering::Relaxed) && !k.ctrl && !k.alt => self.scope.space = k.down,
            _ => return false,
        }
        true
    }

    fn pad(&mut self, event: &PadEvent) {
        match *event {
            PadEvent::Added { pad, ref name, ref mapping } => {
                let port = self.input.pad_added(pad);
                tracing::info!("gamepad \"{name}\" → controller {} (mapping: {mapping})", port + 1);
            }
            PadEvent::Removed { pad } => self.input.pad_removed(pad),
            PadEvent::Button { pad, button, down } => self.input.pad_button(pad, button, down),
            PadEvent::Axis { pad, axis, value } => self.input.pad_axis(pad, axis, value),
        }
    }

    fn mouse(&mut self, event: &MouseEvent, _ui: &UiCtx<'_, Emulator>) {
        match *event {
            MouseEvent::Moved(at) => self.scope.moved(at),
            MouseEvent::Button { button, down } => self.scope.button(button, down),
        }
    }

    fn crosshair(&self, shared: &SnesShared) -> bool {
        shared.scope.load(Ordering::Relaxed)
    }

    fn input(&self, shared: &SnesShared) -> SnesInput {
        if shared.scope.load(Ordering::Relaxed) {
            SnesInput { pads: [self.input.port(0), 0], scope: Some(self.scope.input()) }
        } else {
            SnesInput::pads([self.input.port(0), self.input.port(1)])
        }
    }

    fn overlay(&self) -> bool {
        false
    }

    fn draw(&self, _picture: &mut [u16], _width: u32, _height: u32) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mouse_aims_at_dots_of_the_picture_s_lines() {
        let mut scope = MouseScope::default();
        scope.moved(Some((10.7, 50.2)));
        assert_eq!(scope.aim, Some((10, 50)));
        scope.moved(Some((255.9, 239.5)));
        assert_eq!(scope.aim, Some((255, 239)));
        scope.moved(Some((100.0, 0.5)));
        assert_eq!(scope.aim, None, "line 0 is never drawn");
        scope.moved(None);
        assert_eq!(scope.aim, None);
    }

    #[test]
    fn mouse_buttons_and_keys_hold_the_gun_s_buttons() {
        let mut scope = MouseScope::default();
        scope.button(MouseButton::Left, true);
        scope.button(MouseButton::Right, true);
        scope.button(MouseButton::Right, false);
        scope.space = true;
        scope.turbo = true;
        assert_eq!(scope.input().buttons, buttons::FIRE | buttons::PAUSE | buttons::TURBO);
        scope.button(MouseButton::Left, false);
        scope.space = false;
        scope.button(MouseButton::Middle, true);
        assert_eq!(scope.input().buttons, buttons::PAUSE | buttons::TURBO);
    }
}
