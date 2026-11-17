//! The box that F9 opens over the picture of a Datach game (mapper 157) to type the number of
//! a barcode card, which Enter then swipes past the reader.

use ok_ui::Key;
use okfc_core::mapper::barcode;
use okfc_core::ppu::{HEIGHT, WIDTH};

use crate::osd::{self, CHAR_H, CHAR_W};

/// Digits of the longest number, EAN-13's.
const MAX_DIGITS: usize = 13;

const TITLE: &str = "BARCODE CARD";
const LENGTHS: &str = "7, 8, 12 OR 13 DIGITS";
const HELP: [&str; 2] = ["ENTER: SWIPE  ESC: CANCEL", "UP: LAST CARD  CTRL+V: PASTE"];

/// What a key press did to the open box.
#[derive(Debug, PartialEq, Eq)]
pub enum BoxKey {
    /// The box stays open (the key may have changed it).
    Open,
    /// Enter: the box closed; swipe this card (with its check digit).
    Swipe(String),
    /// Escape: the box closed.
    Cancel,
}

#[derive(Debug, Default)]
pub struct BarcodeBox {
    open: bool,
    digits: String,
    /// Enter was pressed with a number of digits no card has; the next edit clears it.
    bad_length: bool,
    /// The last card swiped, which Up brings back.
    last: Option<String>,
}

impl BarcodeBox {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Open the box, empty.
    pub fn open(&mut self) {
        self.open = true;
        self.digits.clear();
        self.bad_length = false;
    }

    /// Handle a key press (`repeat`: held down) while the box is open. `clipboard` gives the
    /// clipboard's text for Ctrl+V.
    pub fn key(&mut self, key: Key, ctrl: bool, repeat: bool, clipboard: impl FnOnce() -> Option<String>) -> BoxKey {
        if let Some(d) = key.digit() {
            self.type_digits(&d.to_string());
            return BoxKey::Open;
        }
        match key {
            Key::Backspace => {
                self.digits.pop();
                self.bad_length = false;
            }
            // Keys that act once: a key held since before the box opened only repeats.
            _ if repeat => {}
            Key::Return | Key::KpEnter => match barcode::complete(&self.digits) {
                Ok(code) => {
                    self.open = false;
                    self.last = Some(code.clone());
                    return BoxKey::Swipe(code);
                }
                Err(_) => self.bad_length = true,
            },
            Key::Escape => {
                self.open = false;
                return BoxKey::Cancel;
            }
            Key::Up => {
                if let Some(last) = &self.last {
                    self.digits.clone_from(last);
                    self.bad_length = false;
                }
            }
            Key::V if ctrl => {
                if let Some(text) = clipboard() {
                    self.type_digits(&text);
                }
            }
            _ => {}
        }
        BoxKey::Open
    }

    /// Append the digits of `text`, up to the longest number; other characters (such as the
    /// spaces in a number as printed) are left out.
    fn type_digits(&mut self, text: &str) {
        let room = MAX_DIGITS - self.digits.len();
        self.digits.extend(text.chars().filter(char::is_ascii_digit).take(room));
        self.bad_length = false;
    }

    /// Draw the box in the middle of `frame`.
    pub fn draw(&self, frame: &mut [u16]) {
        const PAD: usize = 6;
        const LINE: usize = CHAR_H + 3;
        let w = HELP.iter().map(|s| osd::text_width(s)).max().unwrap_or(0) + 2 * PAD;
        let h = 4 * LINE + CHAR_H - 1 + 2 * PAD;
        let (x0, y0) = ((WIDTH - w) / 2, (HEIGHT - h) / 2);
        osd::fill(frame, x0 - 1, y0 - 1, w + 2, h + 2, osd::WHITE);
        osd::fill(frame, x0, y0, w, h, osd::BLACK);
        let (x, y) = (x0 + PAD, y0 + PAD);
        osd::text(frame, x, y, TITLE, osd::WHITE);
        // The field, wide enough for the longest number and the cursor.
        osd::fill(frame, x - 2, y + LINE - 2, (MAX_DIGITS + 1) * CHAR_W + 3, CHAR_H + 3, osd::DARK_GRAY);
        let cursor = if self.digits.len() < MAX_DIGITS { "_" } else { "" };
        osd::text(frame, x, y + LINE, &format!("{}{cursor}", self.digits), osd::WHITE);
        let lengths = if self.bad_length { osd::RED } else { osd::LIGHT_GRAY };
        osd::text(frame, x, y + 2 * LINE, LENGTHS, lengths);
        for (i, help) in HELP.iter().enumerate() {
            osd::text(frame, x, y + (3 + i) * LINE, help, osd::LIGHT_GRAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(b: &mut BarcodeBox, keys: &[Key]) -> BoxKey {
        let mut last = BoxKey::Open;
        for &k in keys {
            last = b.key(k, false, false, || None);
        }
        last
    }

    const DIGITS_7351353: [Key; 7] = [Key::Digit7, Key::Digit3, Key::Digit5, Key::Digit1, Key::Kp3, Key::Kp5, Key::Kp3];

    #[test]
    fn enter_swipes_the_typed_card_with_its_check_digit() {
        let mut b = BarcodeBox::default();
        b.open();
        assert_eq!(press(&mut b, &DIGITS_7351353), BoxKey::Open);
        assert_eq!(press(&mut b, &[Key::Digit4, Key::Backspace, Key::Z]), BoxKey::Open);
        assert_eq!(b.digits, "7351353");
        assert_eq!(press(&mut b, &[Key::Return]), BoxKey::Swipe("73513537".into()));
        assert!(!b.is_open());

        // Up brings the card back; Escape closes without swiping.
        b.open();
        assert_eq!(b.digits, "");
        assert_eq!(press(&mut b, &[Key::Up, Key::KpEnter]), BoxKey::Swipe("73513537".into()));
        b.open();
        assert_eq!(press(&mut b, &[Key::Digit1, Key::Escape]), BoxKey::Cancel);
        assert!(!b.is_open());
    }

    #[test]
    fn a_number_no_card_has_keeps_the_box_open() {
        let mut b = BarcodeBox::default();
        b.open();
        assert_eq!(press(&mut b, &[Key::Digit1, Key::Digit2, Key::Return]), BoxKey::Open);
        assert!(b.is_open() && b.bad_length);
        press(&mut b, &[Key::Backspace]);
        assert!(!b.bad_length, "an edit clears the error");
        // No more digits than EAN-13 has.
        press(&mut b, &[Key::Digit9; 20]);
        assert_eq!(b.digits, "1999999999999");
    }

    #[test]
    fn held_keys_repeat_only_digits_and_backspace() {
        let mut b = BarcodeBox::default();
        b.open();
        for k in DIGITS_7351353 {
            b.key(k, false, true, || None);
        }
        b.key(Key::Backspace, false, true, || None);
        assert_eq!(b.digits, "735135");
        b.key(Key::Digit3, false, false, || None);
        // Enter held since before F9 does not swipe.
        assert_eq!(b.key(Key::Return, false, true, || None), BoxKey::Open);
        assert_eq!(b.key(Key::Escape, false, true, || None), BoxKey::Open);
        assert!(b.is_open());
    }

    #[test]
    fn ctrl_v_pastes_the_digits_of_the_clipboard() {
        let mut b = BarcodeBox::default();
        b.open();
        b.key(Key::V, false, false, || panic!("V alone does not paste"));
        b.key(Key::Digit4, false, false, || None);
        b.key(Key::V, true, false, || Some(" 006381 333931 77".into()));
        assert_eq!(b.digits, "4006381333931");
        assert_eq!(press(&mut b, &[Key::Return]), BoxKey::Swipe("4006381333931".into()));
    }

    #[test]
    fn the_box_fits_the_picture_and_its_font() {
        let mut b = BarcodeBox::default();
        b.open();
        b.digits = "8".repeat(MAX_DIGITS);
        b.bad_length = true;
        let mut frame = vec![0x3Fu16; WIDTH * HEIGHT];
        b.draw(&mut frame);
        // The picture stays visible around the box.
        for (x, y) in [(0, 0), (WIDTH - 1, 0), (0, HEIGHT - 1), (WIDTH - 1, HEIGHT - 1), (WIDTH / 2, 40)] {
            assert_eq!(frame[y * WIDTH + x], 0x3F, "({x}, {y})");
        }
        assert!(frame.contains(&osd::RED));
        for s in [TITLE, LENGTHS, HELP[0], HELP[1]] {
            assert!(s.chars().all(osd::has_glyph), "{s}");
        }
    }
}
