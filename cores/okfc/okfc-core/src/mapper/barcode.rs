//! The barcode reader of the Bandai Datach Joint ROM System (mapper 157).
//!
//! The player swipes a card past the reader's light sensor, and the game reads the sensor in
//! bit 3 of $6000-$7FFF: 1 while it sees white (the card's margin or a space between bars), 0
//! while it sees a bar, and 0 without a card in front of it (NESdev wiki, "INES Mapper 157": the
//! reader "just returns a sequence of light and dark periods").
//!
//! The cards carry EAN-13 or EAN-8 barcodes (GS1 General Specifications, section 5.2):
//!
//! * a start guard (bar, space, bar), the digits of the left half, a centre guard (space, bar,
//!   space, bar, space), those of the right half and an end guard, each digit 7 modules wide
//!   in two bars and two spaces, 95 modules in all for EAN-13 and 67 for EAN-8;
//! * EAN-13 has six digits per half: the first digit of the number has no bars of its own,
//!   but chooses which of the left digits use the even-parity (G) patterns instead of the
//!   odd-parity (L) ones; EAN-8 has four per half, all L on the left;
//! * the last digit is a check digit: weighted 3, 1, 3, ... from the digit before it towards
//!   the first, the digits add up to a multiple of 10.
//!
//! # How the games read a card
//!
//! SD Gundam: Gundam Wars (from $E701 in its last bank) and Dragon Ball Z: Gekitou Tenkaichi
//! Budoukai (from $AD17 in bank 14) time the periods themselves, with the same routine. A poll
//! ($E820 and $E831, $AE13 and $AE24) is four reads within 34 cycles, ANDed while the game
//! waits for white and ORed while it waits for a bar, so a new level counts once all four reads
//! see it; the counting loops ($E7CF, $ADC2) poll every 73 cycles.
//!
//! * Once per frame the game polls once ($E701, $AD17). On white it turns off NMI and sound and,
//!   after some 1,400 cycles, waits for white (at most 256 polls), then for the first bar
//!   without limit.
//! * It counts the polls of each bar and space; 256 polls without a change end the barcode,
//!   whose 59 bars and spaces make EAN-13 and 43 EAN-8.
//! * It scales the counts to 224 for the widest, corrects a steady change of speed from how
//!   the first bar and space differ from the last, and sorts the bars, then the spaces, into
//!   groups of counts within 10 of each other. Neighbouring groups no further apart than half
//!   the widest gap merge, and the groups are named 1 to 4 modules: four groups are 1-4; three
//!   are 1-2-3 if their two gaps are about equal, else 1-2-4 or 1-3-4; Gundam Wars also takes
//!   two groups, the wider within 16 of 2, 3 or 4 times the narrower, where Dragon Ball Z
//!   refuses the number. The modules must add up to 95 or 67, and the check digit must hold.
//!
//! # What they need
//!
//! Swipes at 100 to 10,000 cycles per module of some 150 numbers of every mix of bar and space
//! widths and of the 76 on Gundam Wars' cards, at up to eight phases of the polls against the
//! module edges, decode as follows in both games:
//!
//! * A bar or space of 4 modules must last under 256 polls: at most 4,676 cycles per module.
//! * Each count comes out about 1.3 polls short (the poll that sees the change is not counted),
//!   which skews the ratios at speed. Numbers whose bars and spaces have three or four widths
//!   decode from a few hundred cycles per module (390 at most); Gundam Wars needs 1,530 for
//!   bars and spaces of widths 1 and 2 only and 1,954 for bars of widths 1 and 4 only.
//! * Bars or spaces of widths 1, 2 and 4 or 1, 3 and 4 tie in the merging: such numbers, one of
//!   the 76 cards among them, decode at scattered speeds only.
//! * The white before the bars must cover the time to the next poll for a card and the
//!   1,400 cycles after it: 31,400 cycles at the worst phase in both games.
//! * The white after the bars must last 256 polls: 18,780 cycles at most.
//!
//! # The card and the hand
//!
//! Gundam Wars' cards (an archived scan at 1,200 dpi) are 85.5 by 59.1 mm, with an EAN-13
//! barcode centred on each long edge at 0.393 mm per module (GS1 allows 0.264 to 0.66 mm) and
//! 61 modules of white card on either side. Barcode slot readers are specified for swipes of 3
//! to 60 in/s (7.6 to 152 cm/s): 9,231 to 461 cycles per module of these cards at the NTSC
//! Famicom's 1,789,773 Hz, a range that holds the games' 1,954 to 4,676 (36 to 15 cm/s).
//!
//! # The model
//!
//! The card moves at a steady speed by one module every [`MODULE_CYCLES`], the geometric mean
//! of the window both games read in, so that a hand may be 1.55 times faster or slower before
//! either fails. Its white margins are the card's own [`MARGIN_MODULES`], which outlast the
//! games' needs at any speed in the window. A swipe of an EAN-13 card takes 655,991 cycles,
//! 22 frames, and one of EAN-8 571,347 cycles, 19 frames.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// CPU cycles in which the card moves by one module past the sensor: 3,023, the geometric mean
/// of 1,954 and 4,676 (see the module documentation), 1.69 ms or 23 cm/s for the cards' 0.393
/// mm modules.
pub const MODULE_CYCLES: u64 = 3023;
/// Modules of white card before the first bar and after the last, as measured on Gundam Wars'
/// cards: 184,403 cycles, beyond the 31,400 and 18,780 the games need before and after the bars.
pub const MARGIN_MODULES: usize = 61;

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
    let mut out = vec![true; MARGIN_MODULES];
    out.extend(bars.iter().map(|&bar| !bar));
    out.extend(std::iter::repeat_n(true, MARGIN_MODULES));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bars between the margins, as the 1s and 0s of the GS1 tables (1 for a bar).
    fn bars(code: &str) -> String {
        let m = modules(code);
        assert!(m[..MARGIN_MODULES].iter().all(|&w| w) && m[m.len() - MARGIN_MODULES..].iter().all(|&w| w));
        m[MARGIN_MODULES..m.len() - MARGIN_MODULES].iter().map(|&w| if w { '0' } else { '1' }).collect()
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
        let margin = MARGIN_MODULES as u64 * MODULE_CYCLES;
        assert!(r.output(start) && r.output(start + margin - 1), "margin");
        let first_bar = start + margin;
        assert!(!r.output(first_bar) && !r.output(first_bar + MODULE_CYCLES - 1), "start guard bar");
        assert!(r.output(first_bar + MODULE_CYCLES), "start guard space");
        let end = first_bar + 67 * MODULE_CYCLES + margin;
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
