//! The memory card: 128 KiB in sectors of 128 bytes, which the console reads and writes one at a
//! time.

use serde::{Deserialize, Serialize};

pub const SIZE: usize = 0x2_0000;
/// Bytes that are read or written at once.
pub const FRAME: usize = 128;
/// Cycles from a byte to the card's acknowledgement of it, and to that of the byte after which it
/// looks up the sector.
const ACK: u32 = 420;
const LATE_ACK: u32 = 31_000;

/// What the card does with the bytes that come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Command {
    #[default]
    None,
    Read,
    Write,
    Id,
}

/// A memory card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCard {
    #[serde(with = "crate::arrays::bytes")]
    pub data: Box<[u8; SIZE]>,
    /// The first byte of its replies: bit 3 until something is written to it.
    flag: u8,
    command: Command,
    /// Bytes of the command that have come.
    step: u16,
    sector: u16,
    checksum: u8,
    /// The byte that came last, which it sends back while it takes an address or data.
    last: u8,
    #[serde(with = "crate::arrays::items")]
    buffer: [u8; FRAME],
    /// How often a sector was written.
    pub writes: u64,
}

impl MemoryCard {
    pub fn new(data: Box<[u8; SIZE]>) -> Self {
        Self {
            data,
            flag: 8,
            command: Command::None,
            step: 0,
            sector: 0,
            checksum: 0,
            last: 0,
            buffer: [0; FRAME],
            writes: 0,
        }
    }

    /// The contents of a card that a console formatted: its directory has 15 free blocks.
    pub fn formatted() -> Box<[u8; SIZE]> {
        let mut data: Box<[u8; SIZE]> = vec![0; SIZE].into_boxed_slice().try_into().expect("its size");
        for (i, sector) in data.chunks_exact_mut(FRAME).take(64).enumerate() {
            match i {
                0 | 63 => sector[..2].copy_from_slice(b"MC"),
                1..16 => {
                    sector[0] = 0xA0;
                    sector[8..10].fill(0xFF);
                }
                16..36 => {
                    sector[..4].fill(0xFF);
                    sector[8..10].fill(0xFF);
                }
                _ => {}
            }
            sector[FRAME - 1] = sector.iter().fold(0, |sum, b| sum ^ b);
        }
        data
    }

    /// Whether nothing was written to it since it was plugged in.
    pub fn is_new(&self) -> bool {
        self.flag & 8 != 0
    }

    /// Writes frame `n`, as the console's command does.
    pub fn write_frame(&mut self, n: usize, bytes: &[u8; FRAME]) {
        self.flag &= !8;
        self.data[n * FRAME..][..FRAME].copy_from_slice(bytes);
        self.writes += 1;
    }

    /// The console starts to address devices anew.
    pub fn deselect(&mut self) {
        self.command = Command::None;
        self.step = 0;
    }

    /// Takes a byte that comes after the card's address: the one that it sends meanwhile, and the
    /// cycles until it acknowledges it, unless it wants no more.
    pub fn exchange(&mut self, v: u8) -> (u8, Option<u32>) {
        let step = self.step;
        self.step += 1;
        let before = std::mem::replace(&mut self.last, v);
        if step == 0 {
            self.command = match v {
                b'R' => Command::Read,
                b'W' => Command::Write,
                b'S' => Command::Id,
                _ => Command::None,
            };
            return (self.flag, (self.command != Command::None).then_some(ACK));
        }
        let more = |reply| (reply, Some(ACK));
        match (self.command, step) {
            (Command::None, _) => (0xFF, None),
            (_, 1) => more(0x5A),
            (_, 2) => more(0x5D),
            (Command::Id, _) => match step {
                3..=8 => more([0x5C, 0x5D, 0x04, 0x00, 0x00, 0x80][usize::from(step) - 3]),
                _ => (0x80, None),
            },
            (_, 3) => {
                self.sector = u16::from(v) << 8;
                self.checksum = v;
                more(0)
            }
            (_, 4) => {
                self.sector |= u16::from(v);
                self.checksum ^= v;
                (before, Some(if self.command == Command::Read { LATE_ACK } else { ACK }))
            }
            (Command::Read, _) => {
                let valid = usize::from(self.sector) < SIZE / FRAME;
                match step {
                    5 => more(0x5C),
                    6 => more(0x5D),
                    7 if !valid => more(0xFF),
                    8 if !valid => (0xFF, None),
                    7 => more((self.sector >> 8) as u8),
                    8 => more(self.sector as u8),
                    9..137 => {
                        let v = self.data[usize::from(self.sector) * FRAME + usize::from(step) - 9];
                        self.checksum ^= v;
                        more(v)
                    }
                    137 => more(self.checksum),
                    _ => (b'G', None),
                }
            }
            (Command::Write, 5..133) => {
                self.buffer[usize::from(step) - 5] = v;
                self.checksum ^= v;
                more(before)
            }
            (Command::Write, 133) => {
                // The end tells whether it was the right one.
                self.checksum ^= v;
                more(before)
            }
            (Command::Write, 134) => more(0x5C),
            (Command::Write, 135) => more(0x5D),
            (Command::Write, _) => {
                let n = usize::from(self.sector);
                if n >= SIZE / FRAME {
                    return (0xFF, None);
                }
                if self.checksum != 0 {
                    return (b'N', None);
                }
                let buffer = self.buffer;
                self.write_frame(n, &buffer);
                (b'G', None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(card: &mut MemoryCard, bytes: impl IntoIterator<Item = u8>) -> Vec<u8> {
        card.deselect();
        let bytes: Vec<u8> = bytes.into_iter().collect();
        let replies: Vec<_> = bytes.iter().map(|&b| card.exchange(b)).collect();
        assert!(replies[..replies.len() - 1].iter().all(|r| r.1.is_some()), "it stopped early");
        assert!(replies.last().unwrap().1.is_none(), "it wants more");
        replies.iter().map(|r| r.0).collect()
    }

    #[test]
    fn sectors_are_written_and_read_back() {
        let mut card = MemoryCard::new(MemoryCard::formatted());
        let data: Vec<u8> = (0..128).map(|i| i ^ 0x35).collect();
        let sum = data.iter().fold(1 ^ 0x23, |s, b| s ^ b);
        let write = |sum: u8| {
            let start = [b'W', 0, 0, 1, 0x23].into_iter();
            start.chain(data.clone()).chain([sum, 0, 0, 0])
        };
        assert_eq!(send(&mut card, write(sum ^ 1)).last(), Some(&b'N'));
        let replies = send(&mut card, write(sum));
        assert_eq!((replies[0], replies.last()), (8, Some(&b'G')));
        let replies = send(&mut card, [b'R', 0, 0, 1, 0x23].into_iter().chain([0; 134]));
        assert_eq!(replies[0], 0, "the card was written to");
        assert_eq!((&replies[5..9], &replies[9..137]), (&[0x5C, 0x5D, 1, 0x23][..], &data[..]));
        assert_eq!(replies[137..], [sum, b'G']);
    }

    #[test]
    fn a_formatted_card_has_its_checksums() {
        let data = MemoryCard::formatted();
        assert_eq!((data[127], data[128 + 127], data[16 * 128 + 127]), (0x0E, 0xA0, 0));
    }
}
