//! The console's part of the window: the keys and gamepad buttons of its controllers.

use ok_run::{CoreUi, UiCtx};
use ok_ui::{KeyEvent, PadEvent};
use oksfc_emu::{Emulator, SnesShared};

use crate::input::InputState;

/// The window's SNES.
#[derive(Debug, Default)]
pub struct SnesUi {
    input: InputState,
}

impl CoreUi<Emulator> for SnesUi {
    const PAD_KEYS: &'static str = "arrows, X/Z/S/A for A/B/X/Y, Q/W for L/R, Enter/RShift";
    const OTHER_KEYS: &'static str = "";

    fn key(&mut self, k: &KeyEvent, _fullscreen: bool, _ui: &UiCtx<'_, Emulator>) -> bool {
        !k.ctrl && !k.alt && !k.repeat && self.input.key(k.key, k.down)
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

    fn input(&self, _: &SnesShared) -> [u16; 2] {
        [self.input.port(0), self.input.port(1)]
    }

    fn overlay(&self) -> bool {
        false
    }

    fn draw(&self, _picture: &mut [u16], _width: u32, _height: u32) {}
}
