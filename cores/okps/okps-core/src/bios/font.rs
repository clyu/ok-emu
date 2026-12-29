//! The characters in the replacement's ROM, for programs that draw with those of the original.
//!
//! They are where the original has them: those of JIS X 0208 that are no kanji, then its kanji of
//! level 1, in the order of their codes in Shift JIS. Each is 15 lines of 16 dots, the left dot in
//! the high bit of the first of a line's two bytes. The narrow characters that the original has
//! behind them are missing: no function tells where they are.

use std::ops::RangeInclusive;

use crate::bus::ROM_SIZE;

/// The address of the first one,
const FIRST: u32 = 0xBFC6_6000;
/// how many there are,
const COUNT: usize = 3489;
/// and the bytes of each.
const SIZE: usize = 2 * 15;

/// The codes of those that are no kanji; the others up to the last are of no character.
const SYMBOLS: [RangeInclusive<u32>; 19] = [
    0x8140..=0x817E,
    0x8180..=0x81AC,
    0x81B8..=0x81BF,
    0x81C8..=0x81CE,
    0x81DA..=0x81E8,
    0x81F0..=0x81F7,
    0x81FC..=0x81FC,
    0x824F..=0x8258,
    0x8260..=0x8279,
    0x8281..=0x829A,
    0x829F..=0x82F1,
    0x8340..=0x837E,
    0x8380..=0x8396,
    0x839F..=0x83B6,
    0x83BF..=0x83D6,
    0x8440..=0x8460,
    0x8470..=0x847E,
    0x8480..=0x8491,
    0x849F..=0x84BE,
];
/// How many these are.
const FIRST_KANJI: u32 = 524;
const KANJI: RangeInclusive<u32> = 0x889F..=0x9872;

/// The full-width question mark.
const QUESTION_MARK: [u16; SIZE / 2] = [
    0b0000_0000_0000_0000,
    0b0000_0011_1110_0000,
    0b0000_0110_0011_0000,
    0b0000_1100_0001_1000,
    0b0000_1100_0001_1000,
    0b0000_0000_0001_1000,
    0b0000_0000_0011_0000,
    0b0000_0000_0110_0000,
    0b0000_0000_1100_0000,
    0b0000_0000_1100_0000,
    0b0000_0000_1100_0000,
    0b0000_0000_0000_0000,
    0b0000_0000_1100_0000,
    0b0000_0000_1100_0000,
    0b0000_0000_0000_0000,
];

/// Makes each character in `rom` a question mark.
pub(super) fn put(rom: &mut [u8; ROM_SIZE]) {
    let characters = &mut rom[FIRST as usize & (ROM_SIZE - 1)..][..COUNT * SIZE];
    for (line, dots) in characters.chunks_exact_mut(2).zip(QUESTION_MARK.into_iter().cycle()) {
        line.copy_from_slice(&dots.to_be_bytes());
    }
}

/// Which one has this code; `None` if that comes before or after all of a kind. One in between that is
/// of no character gives another one's place, as in the original.
fn number(code: u16) -> Option<u32> {
    let code = u32::from(code);
    if KANJI.contains(&code) {
        // 94 kanji have the first byte $88, 188 each one after it, without a second byte $7F.
        let (lead, trail) = (code >> 8, code & 0xFF);
        return Some(FIRST_KANJI + 188 * (lead - 0x88) + trail - 0x40 - 94 - u32::from(trail >= 0x7F));
    }
    if !(*SYMBOLS[0].start()..=*SYMBOLS[SYMBOLS.len() - 1].end()).contains(&code) {
        return None;
    }
    let mut before = 0;
    for codes in SYMBOLS {
        if codes.contains(&code) {
            return Some(before + code - codes.start());
        }
        before += codes.end() - codes.start() + 1;
    }
    Some(code - SYMBOLS[0].start())
}

/// The address of the character with this code of Shift JIS.
pub(super) fn address(code: u16) -> Option<u32> {
    Some(FIRST + number(code)? * SIZE as u32)
}

/// Which one the character with this code of Shift JIS is of its kind, kanji or not.
pub(super) fn number_of_kind(code: u16) -> Option<u32> {
    number(code).map(|n| n.checked_sub(FIRST_KANJI).unwrap_or(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_are_where_the_original_has_them() {
        let mut next = 0;
        for codes in SYMBOLS {
            for code in codes {
                assert_eq!(number(code as u16), Some(next), "{code:04X}");
                next += 1;
            }
        }
        assert_eq!(next, FIRST_KANJI);
        for code in KANJI.filter(|code| matches!(code & 0xFF, 0x40..=0x7E | 0x80..=0xFC)) {
            assert_eq!(number(code as u16), Some(next), "{code:04X}");
            next += 1;
        }
        assert_eq!(next as usize, COUNT);
        for (code, at) in [(0x8140, 0xBFC6_6000), (0x889F, 0xBFC6_9D68), (0x9872, 0xBFC7_F8C0), (0x81AD, 0xBFC6_6CC6)] {
            assert_eq!(address(code), Some(at));
        }
        for code in [0, 0x41, 0x813F, 0x84BF, 0x889E, 0x9873, 0xFFFF] {
            assert_eq!(address(code), None, "{code:04X}");
        }
        assert_eq!([0x84BE, 0x889F, 0x9872].map(number_of_kind), [Some(523), Some(0), Some(0xB94)]);
    }
}
