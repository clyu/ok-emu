//! Cheats: codes of the GameShark and Action Replay, and raw ones. Before every frame, each enabled
//! one does to memory what its lines say.
//!
//! A raw line is an address of RAM or the scratchpad and a value, `80012345:63`: two digits are a
//! byte, four a halfword and eight a word. `80012345:00:63` writes the second value only while the
//! memory holds the first.
//!
//! A GameShark line is eight hexadecimal digits, a type and an address, and four of a value (eight
//! in the types that take a word):
//!
//! | line | what it does |
//! |---|---|
//! | `30aaaaaa 00dd`, `80aaaaaa dddd` | writes a byte or a halfword |
//! | `10`, `11`, `12` / `20`, `21`, `22` | adds to and subtracts from a halfword, a halfword, a word / a byte, a byte, a word: `10`, `12`, `20` add |
//! | `D0`-`D3aaaaaa dddd` | the next line only if the halfword is equal, not equal, less, greater |
//! | `E0`-`E3aaaaaa 00dd` | the same for a byte |
//! | `D4000000 dddd` | the next line only while just these buttons are held |
//! | `C0aaaaaa dddd` | the lines after it only if the halfword is equal |
//! | `5000nnss iiii`, `t0aaaaaa dddd` | the second line `nn` times, each `ss` bytes further and `iiii` more |
//! | `C2aaaaaa nnnn`, `80bbbbbb 0000` | copies `nnnn` bytes from a to b |
//! | `C3aaaaaa 000n`, `9100bbbb dddddddd` | writes a byte, a halfword or a word (n = 0-2) `bbbb` bytes after where the word at a points |
//!
//! Buttons are the sum of L2 1, R2 2, L1 4, R1 8, triangle 10, circle 20, cross 40, square 80,
//! select 100, L3 200, R3 400, start 800, up 1000, right 2000, down 4000, left 8000, as the
//! console's libraries give them. A condition that fails skips the conditions after it too, up to
//! and with the first line that does something.
//!
//! The devices' types that switch all codes on or off (`D5`, `D6`) or wait (`C1`) are refused: they
//! would change something that a saved state does not hold. A cheat is switched as a whole instead.
//!
//! Reference: <https://psx-spx.consoledev.net/cheatdevices/>.

use okps_core::arena::{RAM_SIZE, SCRATCHPAD_SIZE};
use okps_core::system::PlayStation;
use okps_core::watch::canonical;
use serde::{Deserialize, Serialize};

/// 1, 2 or 4 bytes at an address, the low one first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    pub addr: u32,
    pub bytes: u32,
}

/// What a condition compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operand {
    Memory(Place),
    /// The buttons held on the first controller.
    Buttons,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Test {
    Equal,
    NotEqual,
    Less,
    Greater,
}

/// One thing that a cheat does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Writes a value, with the second one only while the memory holds that.
    Write(Place, u32, Option<u32>),
    /// Adds to the value there.
    Add(Place, u32),
    /// Without this, the next step is left out.
    If(Operand, Test, u32),
    /// Without the halfword at the address equal to this, the rest is left out.
    IfRest(u32, u32),
    /// Writes values that grow by `more` to places `stride` bytes apart.
    Repeat {
        first: Place,
        value: u32,
        count: u32,
        stride: u32,
        more: u32,
    },
    Copy {
        from: u32,
        to: u32,
        bytes: u32,
    },
    /// Writes `offset` bytes after where the word at `pointer` points.
    Indirect {
        pointer: u32,
        offset: u32,
        bytes: u32,
        value: u32,
    },
}

impl std::fmt::Display for Step {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        /// A place with its size as the raw codes have it.
        fn place(at: Place) -> String {
            format!("{} at ${:08X}", ["", "byte", "halfword", "", "word"][at.bytes as usize], at.addr)
        }
        match *self {
            Step::Write(at, v, None) => write!(f, "{} = ${v:X}", place(at)),
            Step::Write(at, v, Some(c)) => write!(f, "{} = ${v:X} if it is ${c:X}", place(at)),
            Step::Add(at, v) => write!(f, "{} += {}", place(at), v as i32),
            Step::If(operand, test, v) => {
                let what = match operand {
                    Operand::Memory(at) => place(at),
                    Operand::Buttons => "the buttons held".into(),
                };
                let sign = ["==", "!=", "<", ">"][test as usize];
                write!(f, "the next one if {what} {sign} ${v:X}")
            }
            Step::IfRest(addr, v) => write!(f, "the rest if {} == ${v:X}", place(Place { addr, bytes: 2 })),
            Step::Repeat { first, value, count, stride, more } => {
                write!(f, "{count} times {} + {stride} each = ${value:X} + {more} each", place(first))
            }
            Step::Copy { from, to, bytes } => write!(f, "{bytes} bytes at ${to:08X} = those at ${from:08X}"),
            Step::Indirect { pointer, offset, bytes, value } => {
                let what = ["", "byte", "halfword", "", "word"][bytes as usize];
                write!(f, "{what} at the word at ${pointer:08X} + ${offset:X} = ${value:X}")
            }
        }
    }
}

/// A cheat of the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cheat {
    pub id: u32,
    /// The code as entered, its lines joined by `+`.
    pub code: String,
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
    /// What the code says.
    #[serde(skip)]
    pub steps: Vec<Step>,
}

/// Whether `addr` is one of RAM or the scratchpad.
fn is_memory(addr: u32) -> bool {
    let at = canonical(addr);
    !(0x2000_0000..0x8000_0000).contains(&addr)
        && (at < RAM_SIZE as u32 || (0x1F80_0000..0x1F80_0000 + SCRATCHPAD_SIZE as u32).contains(&at))
}

/// A number of hexadecimal digits, and how many there are.
fn hex(s: &str, what: &str) -> Result<(u32, usize), String> {
    let digits = s.trim().trim_start_matches('$').trim_start_matches("0x");
    match u32::from_str_radix(digits, 16) {
        Ok(v) => Ok((v, digits.len())),
        Err(_) => Err(format!("bad {what} '{}'", s.trim())),
    }
}

/// `ADDRESS:VALUE` or `ADDRESS:COMPARE:VALUE`; `None` if it is not of this form.
fn raw(line: &str) -> Result<Option<Step>, String> {
    let parts: Vec<&str> = line.split(':').collect();
    let (addr, compare, value) = match parts[..] {
        [addr, value] => (addr, None, value),
        [addr, compare, value] => (addr, Some(compare), value),
        _ => return Ok(None),
    };
    let (addr, _) = hex(addr, "address")?;
    if !is_memory(addr) {
        return match compare {
            // A GameShark code, written with a colon.
            None => Ok(None),
            Some(_) => Err(format!("there is no memory at ${addr:08X} to change")),
        };
    }
    let (value, digits) = hex(value, "value")?;
    let bytes = match digits {
        1 | 2 => 1,
        3 | 4 => 2,
        _ => 4,
    };
    let compare = compare.map(|c| hex(c, "value to compare").map(|(v, _)| v)).transpose()?;
    if compare.is_some_and(|c| c & mask(bytes) != c) {
        return Err(format!("the values of '{line}' are of different sizes"));
    }
    Ok(Some(Step::Write(Place { addr, bytes }, value, compare)))
}

fn mask(bytes: u32) -> u32 {
    u32::MAX >> (32 - 8 * bytes)
}

/// The two numbers of a GameShark line.
fn game_shark(line: &str) -> Result<(u32, u32), String> {
    let digits: String = line.chars().filter(|c| !matches!(c, ' ' | ':' | '-' | '\t')).collect();
    if !matches!(digits.len(), 12 | 16) || !digits.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "'{line}' is no code: a GameShark line has 8 and 4 hexadecimal digits (80012345 0063), a raw one an \
             address and a value of 2, 4 or 8 (80012345:63)"
        ));
    }
    let number = |s: &str| u32::from_str_radix(s, 16).expect("hexadecimal digits");
    Ok((number(&digits[..8]), number(&digits[8..])))
}

/// What a code says, whose lines are separated by line ends, `+`, `,` or `;`.
pub fn parse_code(code: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut lines = code.split(['\n', '+', ',', ';']).map(str::trim).filter(|line| !line.is_empty());
    while let Some(line) = lines.next() {
        if let Some(step) = raw(line)? {
            steps.push(step);
            continue;
        }
        let (first, value) = game_shark(line)?;
        let kind = first >> 24;
        let addr = 0x8000_0000 | first & 0xFF_FFFF;
        let there = |bytes: u32| match is_memory(addr) {
            true => Ok(Place { addr, bytes }),
            false => Err(format!("there is no memory at ${addr:08X}, which '{line}' names")),
        };
        let mut second = || {
            let next = lines.next().ok_or_else(|| format!("'{line}' needs a second line"))?;
            game_shark(next).map(|(a, v)| (a >> 24, 0x8000_0000 | a & 0xFF_FFFF, v))
        };
        let low = value & 0xFF;
        let test = [Test::Equal, Test::NotEqual, Test::Less, Test::Greater][kind as usize & 3];
        steps.push(match kind {
            0x30 => Step::Write(there(1)?, low, None),
            0x80 => Step::Write(there(2)?, value & 0xFFFF, None),
            0x10 => Step::Add(there(2)?, value),
            0x11 => Step::Add(there(2)?, value.wrapping_neg()),
            0x12 => Step::Add(there(4)?, value),
            0x20 => Step::Add(there(1)?, low),
            0x21 => Step::Add(there(1)?, low.wrapping_neg()),
            0x22 => Step::Add(there(4)?, value.wrapping_neg()),
            0xD0..=0xD3 => Step::If(Operand::Memory(there(2)?), test, value),
            0xE0..=0xE3 => Step::If(Operand::Memory(there(1)?), test, low),
            0xD4 => Step::If(Operand::Buttons, Test::Equal, value),
            0xC0 => Step::IfRest(there(2)?.addr, value),
            0x50 => {
                let (count, stride) = (first >> 8 & 0xFF, first & 0xFF);
                let (kind, addr, start) = second()?;
                let bytes = match kind {
                    0x30 => 1,
                    0x80 => 2,
                    _ => return Err(format!("the line after '{line}' is none that writes a value")),
                };
                let last = addr + count.saturating_sub(1) * stride;
                if !is_memory(addr) || !is_memory(last) {
                    return Err(format!("there is no memory at ${last:08X}, which '{line}' reaches"));
                }
                Step::Repeat { first: Place { addr, bytes }, value: start, count, stride, more: value }
            }
            0xC2 => {
                let (_, to, _) = second()?;
                if !is_memory(to) {
                    return Err(format!("there is no memory at ${to:08X}"));
                }
                Step::Copy { from: there(1)?.addr, to, bytes: value }
            }
            0xC3 => {
                let (kind, offset, v) = second()?;
                if kind != 0x91 || value > 2 {
                    return Err(format!("'{line}' needs a value from 0 to 2 and a line of type 91 after it"));
                }
                Step::Indirect { pointer: there(4)?.addr, offset: offset & 0xFFFF, bytes: 1 << value, value: v }
            }
            // Fillers and marks between the codes.
            0 | 0xFF => continue,
            0xC1 => return Err(format!("'{line}' waits: leave it out, and switch the cheat on once the game runs")),
            0xD5 | 0xD6 => {
                return Err(format!("'{line}' switches all codes by buttons: leave it out, and switch the cheat"));
            }
            0x40..=0x4F | 0x60..=0x7F | 0x90..=0x9F | 0xB0..=0xBF | 0xF0..=0xFE => {
                return Err(format!("'{line}' is a code of the Xplorer; only GameShark's are known"));
            }
            _ => return Err(format!("no code has the type {kind:02X} of '{line}'")),
        });
    }
    if steps.is_empty() {
        return Err("the code has no line that does anything".into());
    }
    Ok(steps)
}

fn read(console: &PlayStation, at: Place) -> u32 {
    (0..at.bytes).fold(0, |v, i| v | u32::from(console.bus.peek(at.addr + i).unwrap_or(0)) << (8 * i))
}

fn write(console: &mut PlayStation, at: Place, v: u32) {
    for i in 0..at.bytes {
        console.bus.poke(at.addr.wrapping_add(i), (v >> (8 * i)) as u8);
    }
}

/// Does what a cheat says.
pub fn apply(console: &mut PlayStation, steps: &[Step]) {
    let mut skip = false;
    for &step in steps {
        if skip {
            skip = matches!(step, Step::If(..));
            continue;
        }
        match step {
            Step::Write(at, v, compare) => {
                if compare.is_none_or(|c| c == read(console, at)) {
                    write(console, at, v);
                }
            }
            Step::Add(at, v) => write(console, at, read(console, at).wrapping_add(v)),
            Step::If(operand, test, v) => {
                let now = match operand {
                    Operand::Memory(at) => read(console, at),
                    Operand::Buttons => (console.bus.controllers.pads[0].input.buttons as u16).swap_bytes().into(),
                };
                skip = !match test {
                    Test::Equal => now == v,
                    Test::NotEqual => now != v,
                    Test::Less => now < v,
                    Test::Greater => now > v,
                };
            }
            Step::IfRest(addr, v) => {
                if read(console, Place { addr, bytes: 2 }) != v {
                    return;
                }
            }
            Step::Repeat { first, value, count, stride, more } => {
                for i in 0..count {
                    let at = Place { addr: first.addr + i * stride, ..first };
                    write(console, at, value.wrapping_add(i.wrapping_mul(more)));
                }
            }
            Step::Copy { from, to, bytes } => {
                for i in 0..bytes {
                    let v = read(console, Place { addr: from + i, bytes: 1 });
                    write(console, Place { addr: to + i, bytes: 1 }, v);
                }
            }
            Step::Indirect { pointer, offset, bytes, value } => {
                let addr = read(console, Place { addr: pointer, bytes: 4 }).wrapping_add(offset);
                if is_memory(addr) {
                    write(console, Place { addr, bytes }, value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(addr: u32, bytes: u32) -> Place {
        Place { addr, bytes }
    }

    #[test]
    fn raw_codes_take_their_size_from_the_digits() {
        let write = |addr, bytes, v, c| Ok(vec![Step::Write(at(addr, bytes), v, c)]);
        assert_eq!(parse_code("80012345:63"), write(0x8001_2345, 1, 0x63, None));
        assert_eq!(parse_code("$80012344:0063"), write(0x8001_2344, 2, 0x63, None));
        assert_eq!(parse_code("0x1F800010:00:12345678"), write(0x1F80_0010, 4, 0x1234_5678, Some(0)));
        assert!(parse_code("80012344:1234:12").is_err(), "a byte is never $1234");
        assert!(parse_code("1F801810:00:12").is_err(), "a register is no memory");
        assert!(parse_code("").is_err() && parse_code("8001234").is_err() && parse_code("8001234X 0001").is_err());
    }

    #[test]
    fn game_shark_codes() {
        let one = |code: &str| parse_code(code).map(|steps| steps[0]);
        assert_eq!(one("80012344 0063"), Ok(Step::Write(at(0x8001_2344, 2), 0x63, None)));
        assert_eq!(one("30012345:0063"), Ok(Step::Write(at(0x8001_2345, 1), 0x63, None)));
        assert_eq!(one("210123450002"), Ok(Step::Add(at(0x8001_2345, 1), 2u32.wrapping_neg())));
        assert_eq!(one("E2012345 0005"), Ok(Step::If(Operand::Memory(at(0x8001_2345, 1)), Test::Less, 5)));
        let repeat = Step::Repeat { first: at(0x8001_2344, 2), value: 0xC600, count: 0xA0, stride: 2, more: 1 };
        assert_eq!(parse_code("5000A002 0001\n8001 2344 C600"), Ok(vec![repeat]));
        for refused in ["5000A002 0001", "D5000000 0100", "C1000000 4000", "70012345 0001", "80812345 0001"] {
            assert!(parse_code(refused).is_err(), "{refused}");
        }
        let with_fillers = parse_code("FFFFFFFF 0001 + 80012344 0063; 00000000 0000, 80012346 0063").unwrap();
        assert_eq!(with_fillers.len(), 2);
    }
}
