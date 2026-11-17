//! Cheats: codes of the Pro Action Replay and of the Game Genie, and raw ones. A code for an
//! address of ROM changes what reads there see ([`oksfc_core::patch`]); one for another
//! address (WRAM, SRAM) writes its value there before every frame.
//!
//! The Game Genie's codes are `XXXX-XXXX`: eight digits, each a hexadecimal digit written
//! with the letters `DF4709156BC8A23E` (for 0 to F); the first two are the value, the other
//! six the address with its bits in another order (fullsnes, "SNES Cart Cheat Devices - Game
//! Genie").

use oksfc_core::patch::RomPatch;
use serde::{Deserialize, Serialize};

const GG_DIGITS: &[u8; 16] = b"DF4709156BC8A23E";

/// What a cheat does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CheatEffect {
    /// Reads of the ROM at `addr` see `value` (if the ROM holds `compare` there).
    RomPatch { addr: u32, value: u8, compare: Option<u8> },
    /// `value` is written at `addr` before every frame (if it holds `compare` then).
    Freeze { addr: u32, value: u8, compare: Option<u8> },
}

/// A cheat of the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cheat {
    pub id: u32,
    /// The code as entered (`7E0DBE05`, `DD62-6DAD`, `7E0DBE:05`, `7E0DBE:03:05`).
    pub code: String,
    pub effect: CheatEffect,
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

/// The address and value of a Game Genie code.
pub fn decode_game_genie(code: &str) -> Result<(u32, u8), String> {
    let digits: Vec<u32> = code
        .trim()
        .to_ascii_uppercase()
        .bytes()
        .filter(|&c| c != b'-')
        .map(|c| GG_DIGITS.iter().position(|&d| d == c).map(|p| p as u32))
        .collect::<Option<_>>()
        .ok_or_else(|| format!("'{code}' has a character that is no Game Genie digit"))?;
    if digits.len() != 8 {
        return Err(format!("a Game Genie code has 8 digits, '{code}' has {}", digits.len()));
    }
    let value = (digits[0] << 4 | digits[1]) as u8;
    // The address bits ijklqrst opabcduv wxefghmn are abcdefgh ijklmnop qrstuvwx.
    let t = digits[2..].iter().fold(0, |t, &d| t << 4 | d);
    let addr = (t & 0x00_3C00) << 10
        | (t & 0x00_003C) << 14
        | (t & 0xF0_0000) >> 8
        | (t & 0x00_0003) << 10
        | (t & 0x00_C000) >> 6
        | (t & 0x0F_0000) >> 12
        | (t & 0x00_03C0) >> 6;
    Ok((addr, value))
}

/// The Game Genie code of `value` at `addr`.
pub fn encode_game_genie(addr: u32, value: u8) -> String {
    let a = addr & 0xFF_FFFF;
    let t = (a >> 10) & 0x00_3C00
        | (a >> 14) & 0x00_003C
        | (a << 8) & 0xF0_0000
        | (a >> 10) & 0x00_0003
        | (a << 6) & 0x00_C000
        | (a << 12) & 0x0F_0000
        | (a << 6) & 0x00_03C0;
    let n = u32::from(value) << 24 | t;
    let digit = |i: u32| char::from(GG_DIGITS[(n >> (28 - 4 * i) & 0xF) as usize]);
    let s: String = (0..8).map(digit).collect();
    format!("{}-{}", &s[..4], &s[4..])
}

fn hex(s: &str, what: &str, max: u32) -> Result<u32, String> {
    let digits = s.trim().trim_start_matches('$').trim_start_matches("0x");
    match u32::from_str_radix(digits, 16) {
        Ok(v) if v <= max => Ok(v),
        _ => Err(format!("bad {what} '{s}'")),
    }
}

/// The address, value and compare value of a code: Pro Action Replay (`7E0DBE05`), Game
/// Genie (`DD62-6DAD`), or raw (`7E0DBE:05`, `7E0DBE:03:05`: address, compare value, value).
pub fn parse_code(code: &str) -> Result<(u32, u8, Option<u8>), String> {
    let code = code.trim();
    let parts: Vec<&str> = code.split(':').collect();
    match parts.as_slice() {
        [one] if one.contains('-') => decode_game_genie(one).map(|(a, v)| (a, v, None)),
        [one] if one.len() == 8 => {
            let n = hex(one, "Pro Action Replay code", u32::MAX)?;
            Ok((n >> 8, n as u8, None))
        }
        [addr, value] => Ok((hex(addr, "address", 0xFF_FFFF)?, hex(value, "value", 0xFF)? as u8, None)),
        [addr, compare, value] => Ok((
            hex(addr, "address", 0xFF_FFFF)?,
            hex(value, "value", 0xFF)? as u8,
            Some(hex(compare, "compare value", 0xFF)? as u8),
        )),
        _ => Err(format!(
            "'{code}' is no code: Pro Action Replay (7E0DBE05), Game Genie (DD62-6DAD) or raw \
             (7E0DBE:05, 7E0DBE:03:05)"
        )),
    }
}

impl CheatEffect {
    /// What the code does: patch ROM where `is_rom` says the address is ROM, else freeze.
    pub fn of(code: &str, is_rom: impl Fn(u32) -> bool) -> Result<Self, String> {
        let (addr, value, compare) = parse_code(code)?;
        Ok(if is_rom(addr) {
            CheatEffect::RomPatch { addr, value, compare }
        } else {
            CheatEffect::Freeze { addr, value, compare }
        })
    }

    pub fn rom_patch(&self) -> Option<RomPatch> {
        match *self {
            CheatEffect::RomPatch { addr, value, compare } => Some(RomPatch { addr, value, compare }),
            CheatEffect::Freeze { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_genie_digits_and_address_bits() {
        // Value $EA: digits E and A are 3 and C. Address $008000: bit 15 is the address's i,
        // the code's first bit after the value (digit 8, written 6).
        assert_eq!(encode_game_genie(0x00_8000, 0xEA), "3C6D-DDDD");
        assert_eq!(decode_game_genie("3c6d-dddd"), Ok((0x00_8000, 0xEA)));
        for (addr, value) in [(0x12_3456, 0x78), (0xFF_FFFF, 0x00), (0x80_0001, 0xFF), (0xC0_8421, 0x5A)] {
            assert_eq!(decode_game_genie(&encode_game_genie(addr, value)), Ok((addr, value)));
        }
        assert!(decode_game_genie("XXXX-XXXX").is_err());
        assert!(decode_game_genie("DDDD-DDD").is_err());
    }

    #[test]
    fn codes_of_every_form() {
        assert_eq!(parse_code("7E0DBE05"), Ok((0x7E_0DBE, 0x05, None)));
        assert_eq!(parse_code("3C6D-DDDD"), Ok((0x00_8000, 0xEA, None)));
        assert_eq!(parse_code("7E0DBE:05"), Ok((0x7E_0DBE, 0x05, None)));
        assert_eq!(parse_code("$7E0DBE:03:05"), Ok((0x7E_0DBE, 0x05, Some(0x03))));
        assert!(parse_code("7E0DBE:100").is_err());
        assert!(parse_code("1000000:00").is_err());
        assert!(parse_code("7E0DBE").is_err());
        let rom = |a: u32| a & 0x8000 != 0;
        assert!(matches!(CheatEffect::of("008000:EA", rom), Ok(CheatEffect::RomPatch { .. })));
        assert!(matches!(CheatEffect::of("7E0010:EA", rom), Ok(CheatEffect::Freeze { .. })));
    }
}
