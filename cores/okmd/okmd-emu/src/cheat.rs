//! Cheats: codes of the Pro Action Replay and of the Game Genie, and raw ones. A code for an
//! address of ROM changes what is read there ([`okmd_core::patch`]); one for another address
//! (work RAM, SRAM, the Z80's RAM) writes its value there before every frame.
//!
//! A Game Genie code is `XXXX-XXXX`: eight characters of `ABCDEFGHJKLMNPRSTVWXYZ0123456789`, 5
//! bits each, which hold the 24 bits of an address (A to X) and the 16 of a word (a to p) in the
//! order `ijklm nopIJ KLMNO PABCD EFGHd efgha bcQRS TUVWX`.
//!
//! A Pro Action Replay code is ten hexadecimal digits, an address and a word; for work RAM, a word
//! below $0100 is a byte.
//!
//! References: <https://cdn.preterhuman.net/texts/computing/internet_information/FAQ/videog2.faq>
//! for the Game Genie, <https://gendev.spritesmind.net/forum/viewtopic.php?t=813> for the Pro
//! Action Replay.

use okmd_core::patch::RomPatch;
use serde::{Deserialize, Serialize};

const GG_LETTERS: &[u8; 32] = b"ABCDEFGHJKLMNPRSTVWXYZ0123456789";

/// What an address is to hold: a word at an even address or a byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Code {
    pub addr: u32,
    pub value: u16,
    /// A word rather than a byte.
    pub word: bool,
    /// Only where this is what it holds.
    #[serde(default)]
    pub compare: Option<u16>,
}

/// What a cheat does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CheatEffect {
    /// Reads of the ROM see the value.
    RomPatch(Code),
    /// The value is written before every frame.
    Freeze(Code),
}

/// A cheat of the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cheat {
    pub id: u32,
    /// The code as entered (`FFFE120009`, `SCRA-BJX0`, `FFFE12:09`, `FFFE12:03:09`).
    pub code: String,
    pub effect: CheatEffect,
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

/// The address and the word of a Game Genie code.
pub fn decode_game_genie(code: &str) -> Result<(u32, u16), String> {
    let mut bits = 0_u64;
    let mut letters = 0;
    for c in code.trim().to_ascii_uppercase().bytes().filter(|&c| c != b'-') {
        let v = GG_LETTERS
            .iter()
            .position(|&l| l == c)
            .ok_or_else(|| format!("'{code}' has a character that no Game Genie code has"))?;
        bits = bits << 5 | v as u64;
        letters += 1;
    }
    if letters != 8 {
        return Err(format!("a Game Genie code has 8 letters and digits, '{code}' has {letters}"));
    }
    let field = |shift: u32, width: u32| (bits >> shift) as u32 & ((1 << width) - 1);
    // From the top: i-p, I-P, A-H, d-h, a-c, Q-X.
    let (low, high) = (field(32, 8), field(8, 3) << 5 | field(11, 5));
    let addr = field(16, 8) << 16 | field(24, 8) << 8 | field(0, 8);
    Ok((addr, (high << 8 | low) as u16))
}

/// The Game Genie code of `value` at `addr`.
pub fn encode_game_genie(addr: u32, value: u16) -> String {
    let [low, high] = value.to_le_bytes().map(u64::from);
    let addr = u64::from(addr & 0xFF_FFFF);
    let bits = low << 32
        | (addr >> 8 & 0xFF) << 24
        | (addr >> 16) << 16
        | (high & 0x1F) << 11
        | (high >> 5) << 8
        | addr & 0xFF;
    let letters: String = (0..8).map(|i| char::from(GG_LETTERS[(bits >> (35 - 5 * i) & 31) as usize])).collect();
    format!("{}-{}", &letters[..4], &letters[4..])
}

/// A number of hexadecimal digits, and how many there are.
fn hex(s: &str, what: &str) -> Result<(u32, usize), String> {
    let digits = s.trim().trim_start_matches('$').trim_start_matches("0x");
    match u32::from_str_radix(digits, 16) {
        Ok(v) => Ok((v, digits.len())),
        Err(_) => Err(format!("bad {what} '{s}'")),
    }
}

/// What a code says: Pro Action Replay (`FFFE120009`, in any groups), Game Genie (`SCRA-BJX0`), or
/// raw (`FFFE12:09` a byte, `FFFE12:0009` a word, `FFFE12:03:09`: address, compare value, value).
pub fn parse_code(code: &str) -> Result<Code, String> {
    let code = code.trim();
    let parts: Vec<&str> = code.split(':').collect();
    let parsed = match parts.as_slice() {
        [one] => {
            let digits: String = one.chars().filter(|c| !matches!(c, '-' | ' ')).collect();
            match digits.len() {
                8 => {
                    let (addr, value) = decode_game_genie(&digits)?;
                    Code { addr, value, word: true, compare: None }
                }
                10 => {
                    let v =
                        u64::from_str_radix(&digits, 16).map_err(|_| format!("bad Pro Action Replay code '{code}'"))?;
                    let (addr, value) = ((v >> 16) as u32, v as u16);
                    let word = value >= 0x100 || addr < 0xE0_0000;
                    Code { addr, value, word, compare: None }
                }
                _ => return Err(unknown(code)),
            }
        }
        [addr, rest @ ..] if matches!(rest.len(), 1 | 2) => {
            let (addr, _) = hex(addr, "address")?;
            let value = |s: &str, what: &str| match hex(s, what)? {
                (v, 1 | 2) => Ok((v as u16, false)),
                (v, 3 | 4) => Ok((v as u16, true)),
                _ => Err(format!("bad {what} '{s}'")),
            };
            let (v, word) = value(rest[rest.len() - 1], "value")?;
            let compare = match rest {
                [compare, _] => match value(compare, "compare value")? {
                    (c, wide) if wide == word => Some(c),
                    _ => return Err(format!("the values of '{code}' differ in size")),
                },
                _ => None,
            };
            Code { addr, value: v, word, compare }
        }
        _ => return Err(unknown(code)),
    };
    if parsed.addr > 0xFF_FFFF {
        return Err(format!("bad address in '{code}'"));
    }
    if parsed.word && parsed.addr & 1 != 0 {
        return Err(format!("'{code}' changes a word, whose address is even"));
    }
    Ok(parsed)
}

fn unknown(code: &str) -> String {
    format!(
        "'{code}' is no code: Pro Action Replay (FFFE120009), Game Genie (SCRA-BJX0) or raw (FFFE12:09, \
         FFFE12:0009, FFFE12:03:09)"
    )
}

impl CheatEffect {
    /// What the code does: patch ROM where `is_rom` says the address is ROM, else freeze.
    pub fn of(code: &str, is_rom: impl Fn(u32) -> bool) -> Result<Self, String> {
        let code = parse_code(code)?;
        Ok(if is_rom(code.addr) { CheatEffect::RomPatch(code) } else { CheatEffect::Freeze(code) })
    }

    pub fn rom_patch(&self) -> Option<RomPatch> {
        let CheatEffect::RomPatch(code) = *self else { return None };
        let (addr, repeat, mask) = match (code.word, code.addr & 1) {
            (true, _) => (code.addr, 1, 0xFFFF),
            (false, 0) => (code.addr, 0x101, 0xFF00),
            _ => (code.addr & !1, 0x101, 0x00FF),
        };
        Some(RomPatch { addr, value: code.value * repeat, mask, compare: code.compare.map(|c| c * repeat) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_genie_letters_and_bits() {
        // A code that the format's descriptions decode.
        assert_eq!(decode_game_genie("SCRA-BJX0"), Ok((0x00_9C76, 0x5478)));
        assert_eq!(encode_game_genie(0x00_9C76, 0x5478), "SCRA-BJX0");
        for (addr, value) in [(0x12_3456, 0x789A), (0xFF_FFFE, 0), (0x3F_0000, 0xFFFF), (0x20_8420, 0x5AA5)] {
            assert_eq!(decode_game_genie(&encode_game_genie(addr, value)), Ok((addr, value)));
        }
        assert!(decode_game_genie("OOOO-OOOO").is_err());
        assert!(decode_game_genie("AAAA-AAA").is_err());
    }

    #[test]
    fn codes_of_every_form() {
        let code = |addr, value, word, compare| Ok(Code { addr, value, word, compare });
        assert_eq!(parse_code("FFFE120009"), code(0xFF_FE12, 9, false, None), "a byte of RAM");
        assert_eq!(parse_code("FFFE1-21234"), code(0xFF_FE12, 0x1234, true, None));
        assert_eq!(parse_code("0004000009"), code(0x00_0400, 9, true, None), "a word of ROM");
        assert_eq!(parse_code("scra-bjx0"), code(0x00_9C76, 0x5478, true, None));
        assert_eq!(parse_code("FFFE13:09"), code(0xFF_FE13, 9, false, None));
        assert_eq!(parse_code("FFFE12:0009"), code(0xFF_FE12, 9, true, None));
        assert_eq!(parse_code("$FFFE12:03:09"), code(0xFF_FE12, 9, false, Some(3)));
        for wrong in ["FFFE13:0009", "1000000:00", "FFFE12:00:0001", "FFFE12:12345", "FFFE12", "FFFE12:", "1:2:3:4"] {
            assert!(parse_code(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn codes_for_rom_patch_words_or_half_of_one() {
        let patch = |code: &str| CheatEffect::of(code, |a| a < 0x40_0000).unwrap().rom_patch();
        let of = |addr, value, mask, compare| Some(RomPatch { addr, value, mask, compare });
        assert_eq!(patch("000200:4E71"), of(0x200, 0x4E71, 0xFFFF, None));
        assert_eq!(patch("000200:12"), of(0x200, 0x1212, 0xFF00, None));
        assert_eq!(patch("000201:10:12"), of(0x200, 0x1212, 0x00FF, Some(0x1010)));
        assert_eq!(patch("FF0200:12"), None);
    }
}
