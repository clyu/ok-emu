//! The console's part of the window: the keys and gamepad buttons of its controllers, and the
//! box that F9 opens to type a barcode card for the Datach.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use ok_run::{Command, CoreUi, MovieMode, Shared, UiCtx};
use ok_ui::{Key, KeyEvent, PadEvent};
use okfc_emu::{Emulator, NesShared, Session, SessionExt};

use crate::barcode_box::{BarcodeBox, BoxKey};
use crate::input::InputState;

/// The window's NES.
#[derive(Debug, Default)]
pub struct NesUi {
    input: InputState,
    barcode: BarcodeBox,
}

/// Swipe the barcode card `code` past the Datach's reader when the next frame starts, and say
/// so in the window title.
pub fn swipe(shared: Arc<Shared<Emulator>>, code: String) -> Command<Emulator> {
    Command::Job(Box::new(move |s: &mut Session| {
        let replaying = s.movie_status().is_some_and(|m| m.mode == MovieMode::Playing);
        match s.swipe_barcode(&code) {
            Ok(code) if replaying => shared.notify(format!("barcode card {code} swiped, replay stopped")),
            Ok(code) => shared.notify(format!("barcode card {code} swiped")),
            Err(e) => shared.notify(format!("cannot swipe {code}: {e}")),
        }
    }))
}

impl CoreUi<Emulator> for NesUi {
    const PAD_KEYS: &'static str = "arrows/Z/X/Enter/RShift";
    const OTHER_KEYS: &'static str = "F9 type a barcode card (Datach), ";

    fn key(&mut self, k: &KeyEvent, fullscreen: bool, ui: &UiCtx<'_, Emulator>) -> bool {
        // The open barcode box takes the presses of all other keys; releases still reach the
        // pad, for keys held since before it opened.
        if self.barcode.is_open() && k.down && !fullscreen {
            match self.barcode.key(k.key, k.ctrl, k.repeat, || ui.window.clipboard_text()) {
                BoxKey::Open => {}
                BoxKey::Swipe(code) => {
                    ui.send(swipe(ui.shared.clone(), code));
                    ui.send(Command::Hold(false));
                }
                BoxKey::Cancel => ui.send(Command::Hold(false)),
            }
            ui.redraw();
            return true;
        }
        // A repeat only restates a press, and that of a key whose press the box took (Enter,
        // which swipes) must not reach the pad.
        if !k.ctrl && !k.alt && !k.repeat && self.input.key(k.key, k.down) {
            return true;
        }
        if k.key == Key::F9 && k.down && !k.repeat {
            if ui.shared.core.barcode_reader.load(Ordering::Relaxed) {
                self.barcode.open();
                ui.send(Command::Hold(true));
                ui.redraw();
            } else {
                ui.shared.notify("no barcode reader: F9 is for Datach games (mapper 157)");
            }
            return true;
        }
        false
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

    fn input(&self, _: &NesShared) -> [u8; 2] {
        [self.input.port(0), self.input.port(1)]
    }

    fn overlay(&self) -> bool {
        self.barcode.is_open()
    }

    fn draw(&self, picture: &mut [u16], _width: u32, _height: u32) {
        self.barcode.draw(picture);
    }
}
