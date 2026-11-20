//! OK-FC's input movies (`ok_run::movie` describes the file): the record of a frame is
//! controller 1, controller 2 and the [`FrameCommand`] byte, whose bit 7 says that the frame
//! swipes a barcode card past the Datach's reader: its number follows, as a length byte and
//! as many ASCII digits ([`Barcode`]).
//!
//! Frames without a card take 3 bytes. The format version stays 1 with the cards: builds that
//! know none read movies without them, and refuse the others ("unknown frame command").

use ok_api::FrameCommand;

use crate::Emulator;

/// The first 8 bytes of a movie file.
pub const MAGIC: &[u8; 8] = b"OKFCMOVI";
pub const VERSION: u32 = 1;
/// In the command byte: a card swiped with the frame follows.
const SWIPE: u8 = 0x80;

/// The input of one frame: the buttons of the two controllers, a reset or power cycle, a card.
pub type FrameInput = ok_api::FrameInput<[u8; 2], Barcode>;
/// A movie read from a file.
pub type Movie = ok_run::movie::Movie<Emulator>;
pub use ok_run::movie::MovieHeader;

fn command_byte(command: FrameCommand) -> u8 {
    match command {
        FrameCommand::None => 0,
        FrameCommand::Reset => 1,
        FrameCommand::PowerCycle => 2,
    }
}

fn command_from_byte(b: u8) -> Result<FrameCommand, String> {
    Ok(match b {
        0 => FrameCommand::None,
        1 => FrameCommand::Reset,
        2 => FrameCommand::PowerCycle,
        _ => return Err(format!("corrupt movie: unknown frame command {b}")),
    })
}

/// The number of a barcode card swiped past the Datach's reader (mapper 157) with a frame: 8
/// or 13 ASCII digits, check digit included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Barcode {
    len: u8,
    digits: [u8; 13],
}

impl Barcode {
    /// `None` unless `code` is 8 or 13 ASCII digits.
    pub fn new(code: &str) -> Option<Self> {
        let b = code.as_bytes();
        if !matches!(b.len(), 8 | 13) || !b.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let mut digits = [0; 13];
        digits[..b.len()].copy_from_slice(b);
        Some(Self { len: b.len() as u8, digits })
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.digits[..usize::from(self.len)]).expect("ASCII digits")
    }
}

/// Append the record of a frame.
pub(crate) fn encode_frame(frame: &FrameInput, out: &mut Vec<u8>) {
    let swipe = if frame.event.is_some() { SWIPE } else { 0 };
    out.extend_from_slice(&[frame.input[0], frame.input[1], command_byte(frame.command) | swipe]);
    if let Some(card) = &frame.event {
        out.push(card.len);
        out.extend_from_slice(card.as_str().as_bytes());
    }
}

/// The record at the start of `data` and its length; `None` if `data` ends within it.
pub(crate) fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput, usize)>, String> {
    let Some((&[p0, p1, command], rest)) = data.split_first_chunk::<3>() else { return Ok(None) };
    let mut frame = FrameInput { input: [p0, p1], command: command_from_byte(command & !SWIPE)?, event: None };
    let mut len = 3;
    if command & SWIPE != 0 {
        // A barcode's length byte and its digits.
        let Some((&digits, rest)) = rest.split_first() else { return Ok(None) };
        let Some(code) = rest.get(..usize::from(digits)) else { return Ok(None) };
        let card = std::str::from_utf8(code).ok().and_then(Barcode::new);
        frame.event = Some(card.ok_or_else(|| "corrupt movie: bad barcode".to_owned())?);
        len += 1 + code.len();
    }
    Ok(Some((frame, len)))
}

#[cfg(test)]
mod tests {
    use ok_run::movie::{Begin, MovieRun};

    use super::*;

    fn header() -> MovieHeader {
        MovieHeader { rom: "game".into(), rom_sha1: "00".repeat(20), cheats: vec![], emulator: "okfc test".into() }
    }

    /// A length and as many bytes, as the header and the start state are in a movie file.
    fn put_block(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }

    /// A written movie reads back as it was.
    #[test]
    fn written_movie_reads_back() {
        let dir = std::env::temp_dir().join(format!("okfc-movie-write-{}", std::process::id()));
        let path = dir.join("m.okmv");
        let card = Barcode::new;
        let frames = vec![
            FrameInput { input: [1, 2], command: FrameCommand::None, event: None },
            FrameInput { input: [0, 0], command: FrameCommand::Reset, event: None },
            FrameInput { input: [0x80, 0], command: FrameCommand::PowerCycle, event: card("4006381333931") },
            FrameInput { input: [0, 0], command: FrameCommand::None, event: card("73513537") },
        ];
        Movie { header: header(), state: b"STATE".to_vec(), frames: frames.clone() }.write(&path).unwrap();
        let movie = Movie::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!((movie.header, movie.state, movie.frames), (header(), b"STATE".to_vec(), frames));
    }

    #[test]
    fn recording_writes_a_parsable_file_and_ignores_a_partial_record() {
        let dir = std::env::temp_dir().join(format!("okfc-movie-unit-{}", std::process::id()));
        let path = dir.join("m.okmv");
        let mut rec = MovieRun::<Emulator>::record(&path, &header(), b"STATE", 100).unwrap();
        let run = |input, event| Begin::Run(FrameInput { input, command: FrameCommand::None, event });
        let mut none = None;
        assert_eq!(rec.begin(100, [1, 2], &mut none).unwrap(), run([1, 2], None));
        // A breakpoint interrupted frame 0: new live input does not change it, and a card
        // swiped meanwhile waits for the next frame.
        let card = Barcode::new("73513537");
        let mut swipe = card;
        assert_eq!(rec.begin(100, [9, 9], &mut swipe).unwrap(), run([1, 2], None));
        assert_eq!(swipe, card, "still pending");
        rec.command(FrameCommand::Reset, 101);
        assert_eq!(rec.begin(101, [3, 0], &mut swipe).unwrap(), run([3, 0], card), "swiped now");
        assert_eq!(swipe, None);
        // Stepping ran into frames 2 and 3 with the old input; frame 4 starts with new input.
        rec.begin(104, [4, 0], &mut none).unwrap();
        // A power cycle inside frame 4 ends it, though the machine finished no frame.
        rec.command(FrameCommand::PowerCycle, 104);
        rec.begin(104, [5, 0], &mut none).unwrap();
        assert_eq!(rec.status(104).frames, 6);
        drop(rec);
        let mut data = std::fs::read(&path).unwrap();
        data.push(7);
        let movie = Movie::parse(&data).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(movie.header, header());
        assert_eq!(movie.state, b"STATE");
        let input = |p0, command, event| FrameInput { input: [p0, if p0 == 1 { 2 } else { 0 }], command, event };
        assert_eq!(
            movie.frames,
            [
                input(1, FrameCommand::None, None),
                input(3, FrameCommand::Reset, card),
                input(3, FrameCommand::None, None),
                input(3, FrameCommand::None, None),
                input(4, FrameCommand::None, None),
                input(5, FrameCommand::PowerCycle, None),
            ]
        );

        // Playback follows the same frames, finishing interrupted ones without new commands or
        // cards.
        let mut play = MovieRun::<Emulator>::play(&path, movie.frames, 100);
        let begin = |play: &mut MovieRun<Emulator>, frame| play.begin(frame, [0; 2], &mut None).unwrap();
        assert_eq!(begin(&mut play, 100), run([1, 2], None));
        assert_eq!(begin(&mut play, 101), Begin::Run(input(3, FrameCommand::Reset, card)));
        assert_eq!(begin(&mut play, 101), run([3, 0], None));
        assert_eq!(begin(&mut play, 105), Begin::Run(input(5, FrameCommand::PowerCycle, None)));
        assert_eq!(play.status(105).frame, 5, "a power cycle sets back no frames run");
        assert_eq!(begin(&mut play, 106), Begin::End);
    }

    #[test]
    fn rejects_other_files() {
        assert!(Movie::parse(b"OKFCSAVE\x03\0\0\0").is_err());
        assert!(Movie::parse(b"OKFCMOVI\x01\0\0\0\x05\0\0\0{}").is_err(), "truncated header");
        let mut bad_command = b"OKFCMOVI\x01\0\0\0".to_vec();
        let json = serde_json::to_vec(&header()).unwrap();
        put_block(&mut bad_command, &json);
        put_block(&mut bad_command, b"");
        let mut bad_card = bad_command.clone();
        bad_command.extend_from_slice(&[0, 0, 9]);
        assert!(Movie::parse(&bad_command).is_err());
        bad_card.extend_from_slice(&[0, 0, 0x80, 3, b'1', b'2', b'3']);
        assert!(Movie::parse(&bad_card).is_err(), "not an EAN-13 or EAN-8 number");
    }

    /// Frames without a card keep 3 bytes; a card cut short at the end of a recording is a
    /// partial record.
    #[test]
    fn cards_follow_their_frame() {
        let mut data = b"OKFCMOVI\x01\0\0\0".to_vec();
        put_block(&mut data, &serde_json::to_vec(&header()).unwrap());
        put_block(&mut data, b"S");
        data.extend_from_slice(&[1, 0, 0, 2, 0, 0x81, 8]);
        data.extend_from_slice(b"73513537");
        data.extend_from_slice(&[3, 0, 0]);
        let frames = Movie::parse(&data).unwrap().frames;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1].command, FrameCommand::Reset);
        assert_eq!(frames[1].event.as_ref().map(Barcode::as_str), Some("73513537"));
        assert_eq!(frames[2].input, [3, 0]);
        data.extend_from_slice(&[4, 0, 0x80, 13, b'4', b'0']);
        assert_eq!(Movie::parse(&data).unwrap().frames.len(), 3, "partial last record");
    }
}
