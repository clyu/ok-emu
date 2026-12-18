//! The Super Scope: Nintendo's light gun, whose receiver goes into controller port 2.
//!
//! The gun sends its buttons to the receiver by infrared, and the receiver shifts them out as a
//! controller does its own ([`SuperScope::strobe`]). As the gun's sensor sees the beam pass
//! where it aims, the receiver pulls the port's I/O line low, which latches the PPU's counters
//! if the S-CPU's $4201 holds the line high (bit 7): at dot X + 40 of line Y for the picture's
//! dot X of line Y, the line counted as the V counter counts it ([`H_OFFSET`]).
//!
//! References: fullsnes ("SNES Controllers SuperScope (Lightgun)" for the bits and when they are
//! set, "SNES PPU Timers and Status" for where the counters latch) and the SNESdev wiki ("Super
//! Scope"), which tells that after the gun's command the receiver latches only after the beam
//! has passed the sensor 6 times, some 5 frames. Taken here:
//! - The receiver latches as the beam next passes where the gun aims after a report of Fire or
//!   Cursor: in the next frame for one at vblank's controller read. That is sooner than the
//!   hardware does but in the same order, the report before the latch, which a game has to
//!   wait for in either case.
//! - Offscreen is set as Fire or Cursor is reported when the gun aims off the picture, and
//!   cleared when it aims at it; fullsnes has it tell whether the receiver latched since the
//!   strobe before, which comes to the same for a gun held on or off the picture.
//! - Every dot of the picture is bright enough for the sensor (a real one misses red and dark
//!   colours); a line that the PPU does not draw (line 0, vblank's) has nothing to see.
//! - Noise, a garbled infrared signal, never happens.

use serde::{Deserialize, Serialize};

/// The buttons and the switch of the gun, in [`ScopeInput::buttons`].
pub mod buttons {
    pub const FIRE: u8 = 0x01;
    pub const CURSOR: u8 = 0x02;
    /// The power switch set to turbo, not a button.
    pub const TURBO: u8 = 0x04;
    pub const PAUSE: u8 = 0x08;
}

/// The bits that the receiver shifts out, Fire first, in a word as [`crate::io::buttons`] has a
/// controller's. The low byte is its ID, all ones.
pub mod bits {
    pub const FIRE: u16 = 0x8000;
    pub const CURSOR: u16 = 0x4000;
    pub const TURBO: u16 = 0x2000;
    pub const PAUSE: u16 = 0x1000;
    pub const OFFSCREEN: u16 = 0x0200;
    pub const NOISE: u16 = 0x0100;
    pub const ID: u16 = 0x00FF;
}

/// Dots between the one at which the gun aims and the one at which the counters latch.
pub const H_OFFSET: u16 = 40;

/// The titles of the games played with the Super Scope alone, in English and Japanese, in
/// letters and digits only, which their headers' start with.
const GAMES: [&str; 9] = [
    "BATTLECLASH",
    "BAZOOKABLITZKRIEG",
    "SPACEBAZOOKA",
    "METALCOMBAT",
    "SUPERSCOPE6",
    "NINTENDOSCOPE6",
    "XZONE",
    "YOSHISSAFARI",
    "YOSHINOROADHUNTING",
];

/// Whether the game of header title `title` is played with the Super Scope alone, which a
/// player then plugs into port 2 rather than a controller.
pub fn is_scope_game(title: &str) -> bool {
    let name: String = title.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect();
    GAMES.iter().any(|game| name.starts_with(game))
}

/// What the user does with the gun, as a frame sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopeInput {
    /// Where it aims: the dot (0-255) and the line (1-239, as the V counter counts them) of the
    /// picture; `None` off the picture.
    pub aim: Option<(u8, u8)>,
    /// The buttons held and the switch ([`buttons`]).
    pub buttons: u8,
}

/// A latch of the counters to come: its master cycle, and the line and the master cycle in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Latch {
    pub at: u64,
    pub v: u16,
    pub h: u64,
}

/// The gun and its receiver.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuperScope {
    pub input: ScopeInput,
    /// The Turbo bit as last reported: it follows the switch only as Fire is reported.
    turbo: bool,
    /// The Offscreen bit as last reported: only a report of Fire or Cursor changes it.
    offscreen: bool,
    /// Fire and Pause were held at the last strobe: in normal mode a press reports Fire once,
    /// in either mode Pause.
    fire_held: bool,
    pause_held: bool,
    /// Fire or Cursor was reported, and the receiver latches the counters as the beam next
    /// passes where the gun aims ([`SuperScope::line_starts`]).
    armed: bool,
    /// That latch, once the line where the gun aims has started.
    pub pending: Option<Latch>,
}

impl SuperScope {
    /// A gun plugged in just now, with nothing reported yet.
    pub fn new(input: ScopeInput) -> Self {
        Self { input, ..Self::default() }
    }

    /// The controller port's latch signal falls (a write of $4016, the automatic read): the
    /// bits that the receiver shifts out next, as the gun's buttons now set them.
    ///
    /// Cursor is set while its button is held; Fire, in turbo mode while its button is held, in
    /// normal mode once for each press; Pause once for each press made with neither Fire nor
    /// Cursor held. Turbo takes the switch's setting as Fire is reported, and keeps it until it
    /// is reported again (fullsnes).
    pub fn strobe(&mut self) -> u16 {
        let held = |b: u8| self.input.buttons & b != 0;
        let (fire_held, cursor, switch, pause_held) =
            (held(buttons::FIRE), held(buttons::CURSOR), held(buttons::TURBO), held(buttons::PAUSE));
        let fire = fire_held && (switch || !self.fire_held);
        let pause = pause_held && !self.pause_held && !fire_held && !cursor;
        if fire {
            self.turbo = switch;
        }
        if fire || cursor {
            self.offscreen = self.input.aim.is_none();
            self.armed = !self.offscreen;
        }
        (self.fire_held, self.pause_held) = (fire_held, pause_held);
        let bit = |on: bool, b: u16| if on { b } else { 0 };
        bits::ID
            | bit(fire, bits::FIRE)
            | bit(cursor, bits::CURSOR)
            | bit(self.turbo, bits::TURBO)
            | bit(pause, bits::PAUSE)
            | bit(self.offscreen, bits::OFFSCREEN)
    }

    /// What [`SuperScope::strobe`] would give now, changing nothing: the bits while the latch
    /// signal is high.
    pub fn peek(&self) -> u16 {
        self.clone().strobe()
    }

    /// Line `v` starts at master cycle `start`, a line of the picture if `picture`: where the
    /// gun aims in it, the beam passes, and an armed receiver latches there, or with nothing
    /// drawn misses it. A gun that aims off the picture by then leaves the report unanswered.
    pub fn line_starts(&mut self, v: u16, start: u64, picture: bool) {
        if !self.armed {
            return;
        }
        match self.input.aim {
            None => self.armed = false,
            Some((x, y)) if u16::from(y) == v => {
                self.armed = false;
                if picture {
                    let h = u64::from(u16::from(x) + H_OFFSET) * 4;
                    self.pending = Some(Latch { at: start + h, v, h });
                }
            }
            Some(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_for_the_scope_are_known_by_their_titles() {
        assert!(is_scope_game("METAL COMBAT"));
        assert!(is_scope_game("Yoshi's Safari"));
        assert!(is_scope_game("X-ZONE"));
        assert!(!is_scope_game("SUPER MARIOWORLD"));
        assert!(!is_scope_game(""));
    }

    fn scope(aim: Option<(u8, u8)>, buttons: u8) -> SuperScope {
        SuperScope::new(ScopeInput { aim, buttons })
    }

    /// The bits of the next strobes, with `buttons` held for each.
    fn strobes(s: &mut SuperScope, presses: &[u8]) -> Vec<u16> {
        presses
            .iter()
            .map(|&b| {
                s.input.buttons = b;
                s.strobe() & !bits::ID
            })
            .collect()
    }

    use bits::{CURSOR, FIRE, OFFSCREEN, PAUSE, TURBO};
    use buttons::{CURSOR as C, FIRE as F, PAUSE as P, TURBO as T};

    #[test]
    fn its_id_follows_the_buttons() {
        assert_eq!(scope(Some((0, 1)), 0).strobe(), 0x00FF);
        assert_eq!(scope(Some((0, 1)), F).peek(), 0x80FF);
    }

    #[test]
    fn fire_reports_each_press_once_in_normal_mode_and_while_held_in_turbo() {
        let mut s = scope(Some((10, 20)), 0);
        assert_eq!(strobes(&mut s, &[F, F, 0, F]), [FIRE, 0, 0, FIRE]);
        // Turbo shows once Fire is reported, and stays until it is reported again.
        assert_eq!(strobes(&mut s, &[T, F | T, F | T, T, 0, F]), [0, FIRE | TURBO, FIRE | TURBO, TURBO, TURBO, FIRE]);
        // Turbo switched on while Fire is held: Fire, and the gun shoots on.
        assert_eq!(strobes(&mut s, &[F, F | T, F | T]), [0, FIRE | TURBO, FIRE | TURBO]);
        // And off: no Fire, Turbo stays until the next.
        assert_eq!(strobes(&mut s, &[F, 0, F]), [TURBO, TURBO, FIRE]);
    }

    #[test]
    fn cursor_reports_while_held_and_pause_each_press_alone() {
        let mut s = scope(Some((10, 20)), 0);
        assert_eq!(strobes(&mut s, &[C, C, 0]), [CURSOR, CURSOR, 0]);
        assert_eq!(strobes(&mut s, &[P, P, 0, P]), [PAUSE, 0, 0, PAUSE]);
        assert_eq!(strobes(&mut s, &[0, P | C, P, 0, P | F]), [0, CURSOR, 0, 0, FIRE]);
    }

    #[test]
    fn offscreen_changes_with_fire_and_cursor() {
        let mut s = scope(None, 0);
        assert_eq!(strobes(&mut s, &[0, C]), [0, CURSOR | OFFSCREEN]);
        s.input.aim = Some((1, 2));
        assert_eq!(strobes(&mut s, &[0, P]), [OFFSCREEN, PAUSE | OFFSCREEN], "not without them");
        assert_eq!(strobes(&mut s, &[F, 0]), [FIRE, 0]);
    }

    #[test]
    fn a_report_arms_the_latch_at_the_line_where_it_aims() {
        let mut s = scope(Some((100, 50)), F);
        s.line_starts(50, 0, true);
        assert_eq!(s.pending, None, "nothing reported yet");
        s.strobe();
        s.line_starts(49, 1000, true);
        assert_eq!(s.pending, None);
        s.line_starts(50, 2000, true);
        assert_eq!(s.pending, Some(Latch { at: 2000 + 140 * 4, v: 50, h: 140 * 4 }));
        s.pending = None;
        s.line_starts(50, 9000, true);
        assert_eq!(s.pending, None, "once for each report");
        // Held: Fire is reported once in normal mode, Cursor at each strobe.
        s.strobe();
        s.line_starts(50, 9000, true);
        assert_eq!(s.pending, None);
        s.input.buttons = C;
        s.strobe();
        s.line_starts(50, 9000, true);
        assert!(s.pending.is_some());
    }

    #[test]
    fn a_gun_off_the_picture_latches_nothing() {
        let mut s = scope(None, C);
        s.strobe();
        s.input.aim = Some((0, 1));
        s.line_starts(1, 0, true);
        assert_eq!(s.pending, None, "not armed off the picture");
        s.strobe();
        s.input.aim = None;
        s.line_starts(0, 0, true);
        s.input.aim = Some((0, 1));
        s.line_starts(1, 0, true);
        assert_eq!(s.pending, None, "the report goes unanswered once it aims off");
        s.strobe();
        s.line_starts(1, 0, false);
        assert_eq!(s.pending, None, "a line not drawn");
        s.line_starts(1, 0, true);
        assert_eq!(s.pending, None, "missed");
    }
}
