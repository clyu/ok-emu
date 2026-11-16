//! Input movies: the controller input of every frame from a save state on. The emulator is
//! deterministic, so loading the state and feeding the same input frame by frame plays the
//! session again exactly as it happened, which also makes a recorded bug reproducible.
//!
//! File layout (little-endian):
//!
//! - 8-byte magic `OKFCMOVI`, `u32` format version;
//! - `u32` length + JSON [`MovieHeader`] (ROM, enabled cheats, emulator version);
//! - `u32` length + the save state the movie starts from;
//! - one record per frame: controller 1, controller 2, the [`FrameCommand`] byte, whose bit 7
//!   says that the frame swipes a barcode card past the Datach's reader: its number follows,
//!   as a length byte and as many ASCII digits ([`Barcode`]).
//!
//! Frames without a card take 3 bytes. The format version stays 1 with the cards: builds that
//! know none read movies without them, and refuse the others ("unknown frame command").
//!
//! Records are appended while recording and flushed regularly, so the file of a recording
//! cut short by a crash still plays up to that point; a partial last record is ignored.
//!
//! Frames are counted by the PPU frame counter rather than by calls, so a frame interrupted
//! by a breakpoint and then finished counts once. A frame's input is fixed when the frame
//! starts and applied for all of it.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::EmuError;

const MAGIC: &[u8; 8] = b"OKFCMOVI";
const VERSION: u32 = 1;
/// In the command byte: a card swiped with the frame follows.
const SWIPE: u8 = 0x80;

/// A console button press recorded with a frame, performed before the frame runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameCommand {
    #[default]
    None,
    Reset,
    PowerCycle,
}

impl FrameCommand {
    fn to_byte(self) -> u8 {
        match self {
            FrameCommand::None => 0,
            FrameCommand::Reset => 1,
            FrameCommand::PowerCycle => 2,
        }
    }

    fn from_byte(b: u8) -> Result<Self, EmuError> {
        Ok(match b {
            0 => FrameCommand::None,
            1 => FrameCommand::Reset,
            2 => FrameCommand::PowerCycle,
            _ => return Err(EmuError::Invalid(format!("corrupt movie: unknown frame command {b}"))),
        })
    }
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

/// The input of one frame. The console performs the command, then swipes the card, before
/// the frame runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameInput {
    pub pads: [u8; 2],
    pub command: FrameCommand,
    pub swipe: Option<Barcode>,
}

/// What a movie was recorded with, besides the start state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovieHeader {
    /// ROM file name without extension (informational).
    pub rom: String,
    /// SHA-1 of the ROM (hex); playback refuses another ROM.
    pub rom_sha1: String,
    /// Codes of the cheats enabled when recording started. Cheats change what the game
    /// does, so playback with other cheats can go differently.
    pub cheats: Vec<String>,
    /// Emulator that recorded the movie. A later version with timing fixes can play an old
    /// movie differently.
    pub emulator: String,
}

/// A movie read from a file.
#[derive(Debug, Clone)]
pub struct Movie {
    pub header: MovieHeader,
    pub state: Vec<u8>,
    pub frames: Vec<FrameInput>,
}

impl Movie {
    pub fn read(path: &Path) -> Result<Self, EmuError> {
        let data =
            std::fs::read(path).map_err(|e| EmuError::Invalid(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&data).map_err(|e| EmuError::Invalid(format!("{}: {e}", path.display())))
    }

    pub fn parse(data: &[u8]) -> Result<Self, EmuError> {
        let bad = |what: &str| EmuError::Invalid(format!("not an OK-FC movie ({what})"));
        let rest = data.strip_prefix(MAGIC.as_slice()).ok_or_else(|| bad("bad magic"))?;
        let (version, rest) = take_u32(rest).ok_or_else(|| bad("truncated"))?;
        if version != VERSION {
            return Err(EmuError::Invalid(format!("unsupported movie version {version} (expected {VERSION})")));
        }
        let (header, rest) = take_block(rest).ok_or_else(|| bad("truncated header"))?;
        let header: MovieHeader =
            serde_json::from_slice(header).map_err(|e| EmuError::Invalid(format!("corrupt movie header: {e}")))?;
        let (state, mut rest) = take_block(rest).ok_or_else(|| bad("truncated start state"))?;
        let mut frames = Vec::new();
        // A partial last record (of a recording cut short) ends the movie.
        while let Some((&[p0, p1, command], tail)) = rest.split_first_chunk::<3>() {
            let mut input =
                FrameInput { pads: [p0, p1], command: FrameCommand::from_byte(command & !SWIPE)?, swipe: None };
            rest = tail;
            if command & SWIPE != 0 {
                let Some((code, tail)) = take_code(rest) else { break };
                let card = std::str::from_utf8(code).ok().and_then(Barcode::new);
                input.swipe = Some(card.ok_or_else(|| EmuError::Invalid("corrupt movie: bad barcode".into()))?);
                rest = tail;
            }
            frames.push(input);
        }
        Ok(Self { header, state: state.to_vec(), frames })
    }

    /// Write the movie to `path`, replacing the file.
    pub fn write(&self, path: &Path) -> Result<(), EmuError> {
        let write = || -> std::io::Result<()> {
            let mut out = create(path, &self.header, &self.state)?;
            for input in &self.frames {
                write_record(&mut out, input)?;
            }
            out.flush()
        };
        write().map_err(|e| EmuError::Invalid(format!("cannot write {}: {e}", path.display())))
    }
}

/// Create `path` and write the header and start state of a movie.
fn create(path: &Path, header: &MovieHeader, state: &[u8]) -> std::io::Result<BufWriter<File>> {
    let json = serde_json::to_vec(header)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = BufWriter::new(File::create(path)?);
    out.write_all(MAGIC)?;
    out.write_all(&VERSION.to_le_bytes())?;
    put_block(&mut out, &json)?;
    put_block(&mut out, state)?;
    out.flush()?;
    Ok(out)
}

fn take_u32(data: &[u8]) -> Option<(u32, &[u8])> {
    let (n, rest) = data.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*n), rest))
}

/// A barcode's length byte and its digits.
fn take_code(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&len, rest) = data.split_first()?;
    let len = usize::from(len);
    (rest.len() >= len).then(|| rest.split_at(len))
}

fn take_block(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (len, rest) = take_u32(data)?;
    let len = usize::try_from(len).ok()?;
    (rest.len() >= len).then(|| rest.split_at(len))
}

fn put_block(out: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    let len = u32::try_from(data.len()).map_err(|_| std::io::Error::other("movie block over 4 GiB"))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(data)
}

/// Is the session recording or playing a movie?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MovieMode {
    Recording,
    Playing,
}

/// Progress of the movie in a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MovieStatus {
    pub mode: MovieMode,
    /// Movie frame being run (or about to be): frames completed since the start.
    pub frame: u64,
    /// Frames recorded so far, or the length of the movie being played.
    pub frames: u64,
}

/// What the session does before the console runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Begin {
    /// Run with this input (after performing its command and swiping its card, at the start
    /// of a frame).
    Run(FrameInput),
    /// Playback has passed its last frame.
    End,
}

#[derive(Debug)]
enum Tape {
    Recording {
        out: BufWriter<File>,
        /// Records written.
        len: u64,
        /// The most recent record (the frame being run, once it started).
        last: FrameInput,
        /// Reset or power cycle to store with the next frame.
        pending: FrameCommand,
    },
    Playing {
        frames: Vec<FrameInput>,
        /// First frame whose start (command) has not been performed.
        next_start: u64,
    },
}

/// A movie being recorded or played, attached to a session.
#[derive(Debug)]
pub(crate) struct MovieRun {
    tape: Tape,
    path: PathBuf,
    /// Movie frame `base_pos` began when the PPU frame counter read `base_frame`. A power
    /// cycle restarts the counter, so it moves the base.
    base_frame: u64,
    base_pos: u64,
}

impl MovieRun {
    /// Create `path` and write the header and start state; `frame_count` is the console's
    /// PPU frame counter at the start state.
    pub fn record(path: &Path, header: &MovieHeader, state: &[u8], frame_count: u64) -> Result<Self, EmuError> {
        let out = create(path, header, state)
            .map_err(|e| EmuError::Invalid(format!("cannot write {}: {e}", path.display())))?;
        Ok(Self {
            tape: Tape::Recording { out, len: 0, last: FrameInput::default(), pending: FrameCommand::None },
            path: path.to_owned(),
            base_frame: frame_count,
            base_pos: 0,
        })
    }

    /// Play `frames`; the start state has just been loaded and the PPU frame counter reads
    /// `frame_count`.
    pub fn play(path: &Path, frames: Vec<FrameInput>, frame_count: u64) -> Self {
        Self {
            tape: Tape::Playing { frames, next_start: 0 },
            path: path.to_owned(),
            base_frame: frame_count,
            base_pos: 0,
        }
    }

    fn pos(&self, frame_count: u64) -> u64 {
        self.base_pos + frame_count.saturating_sub(self.base_frame)
    }

    pub fn status(&self, frame_count: u64) -> MovieStatus {
        let (mode, frames) = match &self.tape {
            Tape::Recording { len, .. } => (MovieMode::Recording, *len),
            Tape::Playing { frames, .. } => (MovieMode::Playing, frames.len() as u64),
        };
        MovieStatus { mode, frame: self.pos(frame_count), frames }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.tape, Tape::Playing { .. })
    }

    /// Called whenever the console is about to run. Recording stores `live` as the input of
    /// a frame that starts now, with the card in `swipe`, which it takes then: a card swiped
    /// in the middle of a frame waits for the next one, where playback swipes it too.
    /// Playback returns the recorded input. The caller performs the command (a power cycle is
    /// accounted for here) and swipes the card.
    pub fn begin(&mut self, frame_count: u64, live: [u8; 2], swipe: &mut Option<Barcode>) -> Result<Begin, EmuError> {
        let pos = self.pos(frame_count);
        match &mut self.tape {
            Tape::Recording { out, len, last, pending } => {
                // Frames entered by stepping across a frame end ran with the previous input.
                while *len < pos {
                    *last = FrameInput { pads: last.pads, command: std::mem::take(pending), swipe: None };
                    write_record(out, last)?;
                    *len += 1;
                }
                if *len == pos {
                    *last = FrameInput { pads: live, command: std::mem::take(pending), swipe: swipe.take() };
                    write_record(out, last)?;
                    *len += 1;
                    // The command was performed when it was recorded.
                    return Ok(Begin::Run(FrameInput { command: FrameCommand::None, ..*last }));
                }
                Ok(Begin::Run(FrameInput { pads: last.pads, ..FrameInput::default() }))
            }
            Tape::Playing { frames, next_start } => {
                let Some(&input) = usize::try_from(pos).ok().and_then(|i| frames.get(i)) else {
                    return Ok(Begin::End);
                };
                if pos < *next_start {
                    // Finishing a frame that was interrupted (breakpoint, stepping).
                    return Ok(Begin::Run(FrameInput { pads: input.pads, ..FrameInput::default() }));
                }
                *next_start = pos + 1;
                if input.command == FrameCommand::PowerCycle {
                    // The caller powers on, which restarts the frame counter at 0.
                    self.base_frame = 0;
                    self.base_pos = pos;
                }
                Ok(Begin::Run(input))
            }
        }
    }

    /// Recording: the console was reset or power cycled (already performed); the command is
    /// stored with the next frame. `frame_count` is the counter after the command.
    pub fn command(&mut self, command: FrameCommand, frame_count: u64) {
        let Tape::Recording { len, pending, .. } = &mut self.tape else { return };
        // A power cycle while a frame was being run ends it: what follows is a new frame.
        if command == FrameCommand::PowerCycle {
            self.base_frame = frame_count;
            self.base_pos = *len;
        }
        // A power cycle wins over a reset in the same frame: it clears everything a reset
        // would have done.
        if *pending != FrameCommand::PowerCycle {
            *pending = command;
        }
    }

    /// Write buffered records to the file.
    pub fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.tape {
            Tape::Recording { out, .. } => out.flush(),
            Tape::Playing { .. } => Ok(()),
        }
    }
}

fn write_record(out: &mut BufWriter<File>, input: &FrameInput) -> std::io::Result<()> {
    let swipe = if input.swipe.is_some() { SWIPE } else { 0 };
    out.write_all(&[input.pads[0], input.pads[1], input.command.to_byte() | swipe])?;
    if let Some(card) = &input.swipe {
        out.write_all(&[card.len])?;
        out.write_all(card.as_str().as_bytes())?;
    }
    Ok(())
}

/// Codes of the enabled cheats, sorted (for comparing a movie's with the session's).
pub(crate) fn enabled_cheats(cheats: &[crate::Cheat]) -> Vec<String> {
    let mut codes: Vec<String> = cheats.iter().filter(|c| c.enabled).map(|c| c.code.clone()).collect();
    codes.sort();
    codes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> MovieHeader {
        MovieHeader { rom: "game".into(), rom_sha1: "00".repeat(20), cheats: vec![], emulator: "okfc test".into() }
    }

    /// A written movie reads back as it was.
    #[test]
    fn written_movie_reads_back() {
        let dir = std::env::temp_dir().join(format!("okfc-movie-write-{}", std::process::id()));
        let path = dir.join("m.okmv");
        let card = Barcode::new;
        let frames = vec![
            FrameInput { pads: [1, 2], command: FrameCommand::None, swipe: None },
            FrameInput { pads: [0, 0], command: FrameCommand::Reset, swipe: None },
            FrameInput { pads: [0x80, 0], command: FrameCommand::PowerCycle, swipe: card("4006381333931") },
            FrameInput { pads: [0, 0], command: FrameCommand::None, swipe: card("73513537") },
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
        let mut rec = MovieRun::record(&path, &header(), b"STATE", 100).unwrap();
        let run = |pads, swipe| Begin::Run(FrameInput { pads, command: FrameCommand::None, swipe });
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
        rec.command(FrameCommand::PowerCycle, 0);
        rec.begin(0, [5, 0], &mut none).unwrap();
        assert_eq!(rec.status(0).frames, 6);
        drop(rec);
        let mut data = std::fs::read(&path).unwrap();
        data.push(7);
        let movie = Movie::parse(&data).unwrap();
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(movie.header, header());
        assert_eq!(movie.state, b"STATE");
        let input = |p0, command, swipe| FrameInput { pads: [p0, if p0 == 1 { 2 } else { 0 }], command, swipe };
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
        let mut play = MovieRun::play(&path, movie.frames, 100);
        let begin = |play: &mut MovieRun, frame| play.begin(frame, [0; 2], &mut None).unwrap();
        assert_eq!(begin(&mut play, 100), run([1, 2], None));
        assert_eq!(begin(&mut play, 101), Begin::Run(input(3, FrameCommand::Reset, card)));
        assert_eq!(begin(&mut play, 101), run([3, 0], None));
        assert_eq!(begin(&mut play, 105), Begin::Run(input(5, FrameCommand::PowerCycle, None)));
        assert_eq!(play.status(0).frame, 5, "the power cycle restarts the PPU frame counter");
        assert_eq!(begin(&mut play, 1), Begin::End);
    }

    #[test]
    fn rejects_other_files() {
        assert!(Movie::parse(b"OKFCSAVE\x03\0\0\0").is_err());
        assert!(Movie::parse(b"OKFCMOVI\x01\0\0\0\x05\0\0\0{}").is_err(), "truncated header");
        let mut bad_command = b"OKFCMOVI\x01\0\0\0".to_vec();
        let json = serde_json::to_vec(&header()).unwrap();
        put_block(&mut bad_command, &json).unwrap();
        put_block(&mut bad_command, b"").unwrap();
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
        put_block(&mut data, &serde_json::to_vec(&header()).unwrap()).unwrap();
        put_block(&mut data, b"S").unwrap();
        data.extend_from_slice(&[1, 0, 0, 2, 0, 0x81, 8]);
        data.extend_from_slice(b"73513537");
        data.extend_from_slice(&[3, 0, 0]);
        let frames = Movie::parse(&data).unwrap().frames;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1].command, FrameCommand::Reset);
        assert_eq!(frames[1].swipe.as_ref().map(Barcode::as_str), Some("73513537"));
        assert_eq!(frames[2].pads, [3, 0]);
        data.extend_from_slice(&[4, 0, 0x80, 13, b'4', b'0']);
        assert_eq!(Movie::parse(&data).unwrap().frames.len(), 3, "partial last record");
    }
}
