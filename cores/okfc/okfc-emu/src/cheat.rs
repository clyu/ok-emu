//! Cheats: Game Genie codes (ROM read patches) and RAM freezes.

use okfc_core::system::RomPatch;
use serde::{Deserialize, Serialize};

const GG_LETTERS: &[u8; 16] = b"APZLGITYEOXUKSVN";

/// What a cheat does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CheatEffect {
    /// Reads of `addr` ($8000-$FFFF) return `value` (if the original equals `compare`).
    RomPatch { addr: u16, value: u8, compare: Option<u8> },
    /// `addr` is rewritten with `value` every frame (if it currently equals `compare`).
    Freeze { addr: u16, value: u8, compare: Option<u8> },
}

/// A cheat entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cheat {
    pub id: u32,
    /// The code as entered (`SXIOPO`, `0075:09`, `0075:03:09`).
    pub code: String,
    pub effect: CheatEffect,
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

/// Decode a 6- or 8-letter Game Genie code.
pub fn decode_game_genie(code: &str) -> Result<RomPatch, String> {
    let n: Vec<u16> = code
        .trim()
        .to_ascii_uppercase()
        .bytes()
        .map(|c| GG_LETTERS.iter().position(|&l| l == c).map(|p| p as u16))
        .collect::<Option<_>>()
        .ok_or_else(|| format!("'{code}' contains letters that are not Game Genie letters"))?;
    if n.len() != 6 && n.len() != 8 {
        return Err(format!("Game Genie codes have 6 or 8 letters, '{code}' has {}", n.len()));
    }
    // Bit layout (nesdev wiki): address bits A..O, data bits 1..8, compare bits on 8 letters.
    let addr = 0x8000
        | ((n[3] & 7) << 12)
        | ((n[4] & 8) << 8)
        | ((n[5] & 7) << 8)
        | ((n[1] & 8) << 4)
        | ((n[2] & 7) << 4)
        | (n[3] & 8)
        | (n[4] & 7);
    let low_data = n[0] & 7;
    let high = ((n[0] & 8) << 4) | ((n[1] & 7) << 4);
    if n.len() == 6 {
        Ok(RomPatch { addr, value: (high | (n[5] & 8) | low_data) as u8, compare: None })
    } else {
        let value = (high | (n[7] & 8) | low_data) as u8;
        let compare = ((n[6] & 8) << 4) | ((n[7] & 7) << 4) | (n[5] & 8) | (n[6] & 7);
        Ok(RomPatch { addr, value, compare: Some(compare as u8) })
    }
}

/// Encode a patch as a Game Genie code.
pub fn encode_game_genie(p: &RomPatch) -> String {
    let a = p.addr & 0x7FFF;
    let v = u16::from(p.value);
    let mut n = [0u16; 8];
    n[0] = ((v >> 4) & 8) | (v & 7);
    n[1] = ((a >> 4) & 8) | ((v >> 4) & 7);
    n[2] = (a >> 4) & 7;
    n[3] = (a & 8) | ((a >> 12) & 7);
    n[4] = ((a >> 8) & 8) | (a & 7);
    n[5] = (a >> 8) & 7;
    let len = match p.compare {
        None => {
            n[5] |= v & 8;
            6
        }
        Some(c) => {
            let c = u16::from(c);
            n[2] |= 8;
            n[5] |= c & 8;
            n[6] = ((c >> 4) & 8) | (c & 7);
            n[7] = (v & 8) | ((c >> 4) & 7);
            8
        }
    };
    n[..len].iter().map(|&x| GG_LETTERS[x as usize] as char).collect()
}

fn hex(s: &str, what: &str) -> Result<u16, String> {
    let s = s.trim().trim_start_matches('$').trim_start_matches("0x");
    u16::from_str_radix(s, 16).map_err(|_| format!("bad {what} '{s}'"))
}

/// Parse a cheat code: Game Genie (`SXIOPO`, `SXIOPOVE`), RAM freeze (`AAAA:VV`) or
/// conditional freeze (`AAAA:CC:VV`). Raw codes for $8000-$FFFF become ROM patches.
pub fn parse_code(code: &str) -> Result<CheatEffect, String> {
    let parts: Vec<&str> = code.split([':', '?']).collect();
    match parts.as_slice() {
        [gg] => {
            let p = decode_game_genie(gg)?;
            Ok(CheatEffect::RomPatch { addr: p.addr, value: p.value, compare: p.compare })
        }
        [addr, value] | [addr, _, value] => {
            let addr = hex(addr, "address")?;
            let value = u8::try_from(hex(value, "value")?).map_err(|_| "value must be one byte".to_string())?;
            let compare = match parts.as_slice() {
                [_, c, _] => {
                    Some(u8::try_from(hex(c, "compare value")?).map_err(|_| "compare must be one byte".to_string())?)
                }
                _ => None,
            };
            Ok(if addr >= 0x8000 {
                CheatEffect::RomPatch { addr, value, compare }
            } else {
                CheatEffect::Freeze { addr, value, compare }
            })
        }
        _ => Err(format!("unrecognised cheat code '{code}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_codes() {
        // Super Mario Bros. infinite lives.
        assert_eq!(decode_game_genie("SXIOPO"), Ok(RomPatch { addr: 0x91D9, value: 0xAD, compare: None }));
        // An 8-letter code round-trips.
        let p = decode_game_genie("SXIOPOVE").unwrap();
        assert_eq!(p.addr, 0x91D9);
        assert!(p.compare.is_some());
        assert_eq!(decode_game_genie(&encode_game_genie(&p)), Ok(p));
        assert_eq!(encode_game_genie(&decode_game_genie("SXIOPO").unwrap()), "SXIOPO");
        assert!(decode_game_genie("SXIOP").is_err());
        assert!(decode_game_genie("SXIOPB").is_err());
    }

    #[test]
    fn encode_decode_exhaustive_sample() {
        for i in 0..5000u32 {
            let p = RomPatch {
                addr: 0x8000 | ((i * 7919) & 0x7FFF) as u16,
                value: (i * 31) as u8,
                compare: if i % 2 == 0 { None } else { Some((i * 17) as u8) },
            };
            assert_eq!(decode_game_genie(&encode_game_genie(&p)), Ok(p));
        }
    }

    #[test]
    fn raw_codes() {
        assert_eq!(parse_code("0075:09"), Ok(CheatEffect::Freeze { addr: 0x75, value: 9, compare: None }));
        assert_eq!(parse_code("$0075:03:09"), Ok(CheatEffect::Freeze { addr: 0x75, value: 9, compare: Some(3) }));
        assert_eq!(parse_code("C000:EA"), Ok(CheatEffect::RomPatch { addr: 0xC000, value: 0xEA, compare: None }));
        assert!(parse_code("zz:1").is_err());
    }
}
