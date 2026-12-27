//! The console's part of the window: the keys and gamepad buttons of its controllers, and the key
//! of the drive's lid.

use ok_run::{CoreUi, MovieMode, UiCtx};
use ok_ui::{Key, KeyEvent, PadEvent};
use okps_emu::machine::{DriveEvent, Pads};
use okps_emu::{Emulator, Session};

use crate::input::InputState;

/// The window's PlayStation.
#[derive(Debug, Default)]
pub struct PsUi {
    input: InputState,
}

/// Opens the drive's lid, or closes it over the game's next disc; what to tell the user.
fn turn_lid(s: &mut Session) -> Result<String, String> {
    let ps = &s.machine_ref().map_err(|e| e.to_string())?.ps;
    let (event, done) = if ps.bus.cdrom.is_open() {
        let disc = ps.next_disc().map_or(0, |n| n + 1);
        (DriveEvent::Next, format!("disc {disc} of {} is in the drive", ps.discs().0.len()))
    } else {
        (DriveEvent::Open, "the drive is open: F10 closes it over the next disc".to_owned())
    };
    let replaying = s.movie_status().is_some_and(|m| m.mode == MovieMode::Playing);
    s.post_event(event).map_err(|e| e.to_string())?;
    Ok(if replaying { format!("{done}, replay stopped") } else { done })
}

impl CoreUi<Emulator> for PsUi {
    const PAD_KEYS: &'static str = "arrows, Z/X/A/S for cross/circle/square/triangle, Q/W for L1/R1, 1/2 for L2/R2, \
                                    E/R for L3/R3, Enter for Start, RShift for Select, F9 for Analog";
    const OTHER_KEYS: &'static str = "F10 open the drive/close it over the next disc, ";

    fn key(&mut self, k: &KeyEvent, _fullscreen: bool, ui: &UiCtx<'_, Emulator>) -> bool {
        if k.key == Key::F10 {
            if k.down && !k.repeat {
                let shared = ui.shared.clone();
                ui.job(move |s| match turn_lid(s) {
                    Ok(done) => shared.notify(done),
                    Err(e) => shared.notify(format!("the drive's lid stays as it is: {e}")),
                });
            }
            return true;
        }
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

    fn input(&self, (): &()) -> Pads {
        Pads([self.input.port(0), self.input.port(1)])
    }

    fn overlay(&self) -> bool {
        false
    }

    fn draw(&self, _picture: &mut [u16], _width: u32, _height: u32) {}
}
