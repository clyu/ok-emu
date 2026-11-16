//! The barcode reader of the Bandai Datach Joint ROM System (mapper 157).
//!
//! The player swipes a card past the reader's light sensor, and the game reads the sensor in
//! bit 3 of $6000-$7FFF: 1 while it sees white (the card's margin or a space between bars), 0
//! while it sees a bar, and 0 without a card in front of it (NESdev wiki, "INES Mapper 157": the
//! reader "just returns a sequence of light and dark periods").
//!
//! The games time the periods themselves: they poll the sensor, four reads per poll, count the
//! polls of each period until the level changes or 256 polls pass without a change, which ends
//! the barcode, and then scale the periods to 95 or 67 modules (Dragon Ball Z: Gekitou
//! Tenkaichi Budoukai, at $EDC2 and $EECA in its last bank). Those are the widths of EAN-13
//! and EAN-8 barcodes, which the cards carry (GS1 General Specifications, section 5.2):
//!
//! * a start guard (bar, space, bar), the digits of the left half, a centre guard (space, bar,
//!   space, bar, space), those of the right half and an end guard, each digit 7 modules wide
//!   in two bars and two spaces;
//! * EAN-13 has six digits per half: the first digit of the number has no bars of its own,
//!   but chooses which of the left digits use the even-parity (G) patterns instead of the
//!   odd-parity (L) ones; EAN-8 has four per half, all L on the left;
//! * the last digit is a check digit: weighted 3, 1, 3, ... from the digit before it towards
//!   the first, the digits add up to a multiple of 10.
//!
//! How fast a hand swipes a card is not set: here the card moves by a module every
//! [`MODULE_CYCLES`] CPU cycles (0.56 ms, 0.6 m/s for the standard 0.33 mm module), at which a
//! poll of the games (73 cycles) samples every module more than ten times. The card's white
//! margin before the first bar lasts longer than a frame, so that a game that looks for a
//! card once per frame finds it before the bars arrive; the margin after the last bar lasts
//! longer than the 256 polls after which the games take the barcode as complete.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// CPU cycles in which the card moves by one module past the sensor.
pub const MODULE_CYCLES: u64 = 1000;
/// Modules of white margin before the first bar: 33,000 cycles, more than a frame (29,781).
const LEAD_MODULES: usize = 33;
/// Modules of white margin after the last bar: 32,000 cycles, more than 256 polls (18,700).
const TRAIL_MODULES: usize = 32;

/// Odd-parity (L) patterns of the digits 0-9, the leftmost module in bit 6; a 1 is a bar.
/// The right half uses their complements (R), and the even-parity (G) patterns are the R
/// patterns mirrored.
const L_PATTERNS: [u8; 10] = [0x0D, 0x19, 0x13, 0x3D, 0x23, 0x31, 0x2F, 0x3B, 0x37, 0x0B];
/// Per first digit of an EAN-13 number, which of the six left digits use the G patterns
/// (bit 5 for the leftmost).
const G_DIGITS: [u8; 10] = [0x00, 0x0B, 0x0D, 0x0E, 0x13, 0x19, 0x1C, 0x15, 0x16, 0x1A];

/// Why a barcode cannot be swiped.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BarcodeError {
    #[error("a barcode is 13 (EAN-13) or 8 (EAN-8) digits, or 12 or 7 without the check digit; got {0:?}")]
    Format(String),
    #[error("the board has no barcode reader (only the Datach, mapper 157, has one)")]
    NoReader,
}

/// A card swiped past the sensor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Swipe {
    /// The number the barcode encodes: 13 or 8 ASCII digits, with the check digit.
    pub code: String,
    /// CPU cycle count at which the margin before the bars reaches the sensor.
    pub start: u64,
}

/// The reader: the card swiped last, and what the sensor sees of it.
#[derive(Debug, Clone, Default)]
pub struct BarcodeReader {
    swipe: Option<Swipe>,
    /// What the sensor sees in each module of the swipe, margins included: true for white.
    modules: Vec<bool>,
}

impl BarcodeReader {
    /// Swipe a card with the barcode of `code` (13 or 8 digits, or 12 or 7, to which the check
    /// digit is added), starting at CPU cycle count `cycles`. It replaces a swipe in progress.
    /// Returns the number with its check digit.
    pub fn swipe(&mut self, code: &str, cycles: u64) -> Result<&Swipe, BarcodeError> {
        let code = complete(code)?;
        self.modules = modules(&code);
        Ok(&*self.swipe.insert(Swipe { code, start: cycles }))
    }

    /// The sensor's output at CPU cycle count `cycles`: true while it sees white.
    #[inline]
    pub fn output(&self, cycles: u64) -> bool {
        let Some(s) = &self.swipe else { return false };
        let Some(elapsed) = cycles.checked_sub(s.start) else { return false };
        usize::try_from(elapsed / MODULE_CYCLES).ok().and_then(|i| self.modules.get(i)).is_some_and(|&w| w)
    }

    /// The card swiped last, whether or not it has passed the sensor.
    pub fn swipe_state(&self) -> Option<&Swipe> {
        self.swipe.as_ref()
    }

    /// Is a card in front of the sensor at CPU cycle count `cycles`?
    pub fn is_reading(&self, cycles: u64) -> bool {
        self.swipe
            .as_ref()
            .is_some_and(|s| cycles.checked_sub(s.start).is_some_and(|e| e < self.modules.len() as u64 * MODULE_CYCLES))
    }

    /// No card at power-on.
    pub fn power_on(&mut self) {
        self.swipe = None;
        self.modules.clear();
    }

    /// Restore the swipe of a save state.
    pub fn restore(&mut self, swipe: Option<&Swipe>) -> Result<(), BarcodeError> {
        match swipe {
            None => self.power_on(),
            Some(s) => {
                let code = complete(&s.code)?;
                if code != s.code {
                    return Err(BarcodeError::Format(s.code.clone()));
                }
                self.modules = modules(&code);
                self.swipe = Some(s.clone());
            }
        }
        Ok(())
    }
}

/// `code` with its check digit: 13 or 8 digits (see [`BarcodeReader::swipe`]).
pub fn complete(code: &str) -> Result<String, BarcodeError> {
    let digits: Vec<u8> = code.bytes().map(|b| b.wrapping_sub(b'0')).collect();
    if digits.iter().any(|&d| d > 9) {
        return Err(BarcodeError::Format(code.to_string()));
    }
    match digits.len() {
        13 | 8 => Ok(code.to_string()),
        12 | 7 => Ok(format!("{code}{}", check_digit(&digits))),
        _ => Err(BarcodeError::Format(code.to_string())),
    }
}

/// The check digit of the digits before it.
pub fn check_digit(digits: &[u8]) -> u8 {
    let sum: u32 = digits.iter().rev().enumerate().map(|(i, &d)| u32::from(d) * if i % 2 == 0 { 3 } else { 1 }).sum();
    ((10 - sum % 10) % 10) as u8
}

/// The modules the sensor sees for the complete number `code`, margins included: true for
/// white.
fn modules(code: &str) -> Vec<bool> {
    let digits: Vec<u8> = code.bytes().map(|b| b - b'0').collect();
    // EAN-13 encodes its first digit in the parities of the left half.
    let (g_digits, digits) = match digits.len() {
        13 => (G_DIGITS[usize::from(digits[0])], &digits[1..]),
        _ => (0, &digits[..]),
    };
    let half = digits.len() / 2;
    let mut bars = Vec::with_capacity(95);
    let mut put = |pattern: u8, width: u32| bars.extend((0..width).rev().map(|i| pattern >> i & 1 != 0));
    put(0b101, 3);
    for (i, &d) in digits[..half].iter().enumerate() {
        let r = !L_PATTERNS[usize::from(d)] & 0x7F;
        let g = g_digits >> (half - 1 - i) & 1 != 0;
        put(if g { r.reverse_bits() >> 1 } else { L_PATTERNS[usize::from(d)] }, 7);
    }
    put(0b01010, 5);
    for &d in &digits[half..] {
        put(!L_PATTERNS[usize::from(d)] & 0x7F, 7);
    }
    put(0b101, 3);
    let mut out = vec![true; LEAD_MODULES];
    out.extend(bars.iter().map(|&bar| !bar));
    out.extend(std::iter::repeat_n(true, TRAIL_MODULES));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bars between the margins, as the 1s and 0s of the GS1 tables (1 for a bar).
    fn bars(code: &str) -> String {
        let m = modules(code);
        assert!(m[..LEAD_MODULES].iter().all(|&w| w) && m[m.len() - TRAIL_MODULES..].iter().all(|&w| w));
        m[LEAD_MODULES..m.len() - TRAIL_MODULES].iter().map(|&w| if w { '0' } else { '1' }).collect()
    }

    /// Read the digits back from the bars as a scanner does, by the patterns' table.
    fn decode(bars: &str) -> String {
        let bits: Vec<u8> = bars.bytes().map(|b| b - b'0').collect();
        let pattern = |at: usize| bits[at..at + 7].iter().fold(0u8, |p, &b| p << 1 | b);
        let half = (bits.len() - 11) / 14;
        let (mut out, mut parity) = (String::new(), 0u8);
        for i in 0..half {
            let p = pattern(3 + 7 * i);
            let l = L_PATTERNS.iter().position(|&l| l == p);
            let g = L_PATTERNS.iter().position(|&l| (!l & 0x7F).reverse_bits() >> 1 == p);
            out.push(char::from(b'0' + l.or(g).expect("an L or G pattern") as u8));
            parity = parity << 1 | u8::from(g.is_some());
        }
        for i in 0..half {
            let p = pattern(3 + 7 * half + 5 + 7 * i);
            let r = L_PATTERNS.iter().position(|&l| !l & 0x7F == p).expect("an R pattern");
            out.push(char::from(b'0' + r as u8));
        }
        if half == 6 {
            let first = G_DIGITS.iter().position(|&g| g == parity).expect("a parity pattern");
            out.insert(0, char::from(b'0' + first as u8));
        }
        out
    }

    #[test]
    fn ean13_and_ean8_layouts() {
        // GS1's examples, with their check digits.
        let ean13 = bars("4006381333931");
        assert_eq!(ean13.len(), 95);
        // Start guard, then 0 as L (first digit 4: L G L L G G), 0 as G, 6 as L.
        assert_eq!(&ean13[..24], "101000110101001110101111");
        assert_eq!(&ean13[45..50], "01010", "centre guard");
        assert_eq!(&ean13[92..], "101", "end guard");
        let ean8 = bars("73513537");
        assert_eq!(ean8.len(), 67);
        assert_eq!(&ean8[..10], "1010111011", "start guard, then 7 as L");
        assert_eq!(&ean8[31..36], "01010");
    }

    #[test]
    fn digits_read_back() {
        let mut seed = 0x1234_5678u32;
        for len in [12, 7] {
            for _ in 0..200 {
                let digits: String = (0..len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                        char::from(b'0' + (seed >> 16) as u8 % 10)
                    })
                    .collect();
                let code = complete(&digits).unwrap();
                assert_eq!(decode(&bars(&code)), code);
            }
        }
    }

    #[test]
    fn check_digits_are_added_and_codes_kept() {
        assert_eq!(complete("400638133393").unwrap(), "4006381333931");
        assert_eq!(complete("7351353").unwrap(), "73513537");
        // A full code is swiped as printed, whatever its check digit.
        assert_eq!(complete("4006381333930").unwrap(), "4006381333930");
        for bad in ["", "123", "40063813339312", "40063813339a1", " 4006381333931"] {
            assert!(complete(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn sensor_follows_the_card() {
        let mut r = BarcodeReader::default();
        assert!(!r.output(0), "no card: dark");
        let start = 5000;
        r.swipe("73513537", start).unwrap();
        assert!(!r.output(start - 1));
        assert!(r.output(start) && r.output(start + LEAD_MODULES as u64 * MODULE_CYCLES - 1), "margin");
        let first_bar = start + LEAD_MODULES as u64 * MODULE_CYCLES;
        assert!(!r.output(first_bar) && !r.output(first_bar + MODULE_CYCLES - 1), "start guard bar");
        assert!(r.output(first_bar + MODULE_CYCLES), "start guard space");
        let end = start + (LEAD_MODULES + 67 + TRAIL_MODULES) as u64 * MODULE_CYCLES;
        assert!(r.output(end - 1) && r.is_reading(end - 1), "margin after the bars");
        assert!(!r.output(end) && !r.is_reading(end), "card gone");
        // Save states keep the swipe.
        let saved = r.swipe_state().cloned();
        let mut loaded = BarcodeReader::default();
        loaded.restore(saved.as_ref()).unwrap();
        assert!((start..end + 10).all(|c| loaded.output(c) == r.output(c)));
        r.power_on();
        assert!(r.swipe_state().is_none() && !r.output(first_bar + MODULE_CYCLES));
    }
}
