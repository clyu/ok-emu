//! Input movies: the input of every frame from a save state on. Emulation is deterministic,
//! so loading the state and feeding the same input frame by frame plays the session again
//! exactly as it happened, which also makes a recorded bug reproducible.
//!
//! File layout (little-endian):
//!
//! - the core's 8-byte magic ([`Machine::MOVIE_MAGIC`]), `u32` format version;
//! - `u32` length + JSON [`MovieHeader`] (ROM, enabled cheats, emulator version);
//! - `u32` length + the save state the movie starts from;
//! - one record per frame, in the core's encoding ([`Machine::encode_frame`]): the
//!   controllers, a reset or power cycle before the frame, and the core's own events.
//!
//! Records are appended while recording and flushed regularly, so the file of a recording
//! cut short by a crash still plays up to that point; a partial last record is ignored.
//!
//! Frames are counted by the machine's frame counter rather than by calls, so a frame
//! interrupted by a breakpoint and then finished counts once. A frame's input is fixed when
//! the frame starts and applied for all of it.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use ok_api::{FrameCommand, FrameInput, Machine};
use serde::{Deserialize, Serialize};

use crate::Error;

/// The input of one frame of a machine `M`.
pub type Frame<M> = FrameInput<<M as Machine>::Input, <M as Machine>::Event>;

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

impl MovieHeader {
    /// The header of a movie that this build of the core of `M` records.
    pub fn new<M: Machine>(rom: String, rom_sha1: String, cheats: Vec<String>) -> Self {
        Self { rom, rom_sha1, cheats, emulator: format!("{} {}", M::NAME, M::VERSION) }
    }
}

/// A movie read from a file.
pub struct Movie<M: Machine> {
    pub header: MovieHeader,
    pub state: Vec<u8>,
    pub frames: Vec<Frame<M>>,
}

impl<M: Machine> std::fmt::Debug for Movie<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Movie")
            .field("header", &self.header)
            .field("frames", &self.frames.len())
            .finish_non_exhaustive()
    }
}

impl<M: Machine> Movie<M> {
    pub fn read(path: &Path) -> Result<Self, Error> {
        let data = std::fs::read(path).map_err(|e| Error::Invalid(format!("cannot read {}: {e}", path.display())))?;
        Self::parse(&data).map_err(|e| Error::Invalid(format!("{}: {e}", path.display())))
    }

    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        let bad = |what: &str| Error::Invalid(format!("not an input movie of {} ({what})", M::NAME));
        let rest = data.strip_prefix(M::MOVIE_MAGIC.as_slice()).ok_or_else(|| bad("bad magic"))?;
        let (version, rest) = take_u32(rest).ok_or_else(|| bad("truncated"))?;
        if version != M::MOVIE_VERSION {
            return Err(Error::Invalid(format!("unsupported movie version {version} (expected {})", M::MOVIE_VERSION)));
        }
        let (header, rest) = take_block(rest).ok_or_else(|| bad("truncated header"))?;
        let header: MovieHeader =
            serde_json::from_slice(header).map_err(|e| Error::Invalid(format!("corrupt movie header: {e}")))?;
        let (state, mut rest) = take_block(rest).ok_or_else(|| bad("truncated start state"))?;
        let mut frames = Vec::new();
        // A partial last record (of a recording cut short) ends the movie.
        while let Some((frame, len)) = M::decode_frame(rest).map_err(Error::Invalid)? {
            frames.push(frame);
            rest = &rest[len..];
        }
        Ok(Self { header, state: state.to_vec(), frames })
    }

    /// Write the movie to `path`, replacing the file.
    pub fn write(&self, path: &Path) -> Result<(), Error> {
        let write = || -> std::io::Result<()> {
            let mut out = create::<M>(path, &self.header, &self.state)?;
            for frame in &self.frames {
                write_record::<M>(&mut out, frame)?;
            }
            out.flush()
        };
        write().map_err(|e| Error::Invalid(format!("cannot write {}: {e}", path.display())))
    }
}

/// Create `path` and write the header and start state of a movie.
fn create<M: Machine>(path: &Path, header: &MovieHeader, state: &[u8]) -> std::io::Result<BufWriter<File>> {
    let json = serde_json::to_vec(header)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut out = BufWriter::new(File::create(path)?);
    out.write_all(M::MOVIE_MAGIC)?;
    out.write_all(&M::MOVIE_VERSION.to_le_bytes())?;
    put_block(&mut out, &json)?;
    put_block(&mut out, state)?;
    out.flush()?;
    Ok(out)
}

fn take_u32(data: &[u8]) -> Option<(u32, &[u8])> {
    let (n, rest) = data.split_first_chunk::<4>()?;
    Some((u32::from_le_bytes(*n), rest))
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

fn write_record<M: Machine>(out: &mut BufWriter<File>, frame: &Frame<M>) -> std::io::Result<()> {
    let mut record = Vec::with_capacity(16);
    M::encode_frame(frame, &mut record);
    out.write_all(&record)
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

/// What the session does before the machine runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Begin<I, E> {
    /// Run with this input (after performing its command and its event, at the start of a
    /// frame).
    Run(FrameInput<I, E>),
    /// Playback has passed its last frame.
    End,
}

enum Tape<M: Machine> {
    Recording {
        out: BufWriter<File>,
        /// Records written.
        len: u64,
        /// The most recent record (the frame being run, once it started).
        last: Frame<M>,
        /// Reset or power cycle to store with the next frame.
        pending: FrameCommand,
    },
    Playing {
        frames: Vec<Frame<M>>,
        /// First frame whose start (command) has not been performed.
        next_start: u64,
    },
}

/// A movie being recorded or played, attached to a session.
pub struct MovieRun<M: Machine> {
    tape: Tape<M>,
    path: PathBuf,
    /// Movie frame `base_pos` began when the machine's frame counter read `base_frame`. A
    /// power cycle restarts the counter, so it moves the base.
    base_frame: u64,
    base_pos: u64,
}

impl<M: Machine> std::fmt::Debug for MovieRun<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MovieRun")
            .field("path", &self.path)
            .field("playing", &self.is_playing())
            .finish_non_exhaustive()
    }
}

impl<M: Machine> MovieRun<M> {
    /// Create `path` and write the header and start state; `frame_count` is the machine's
    /// frame counter at the start state.
    pub fn record(path: &Path, header: &MovieHeader, state: &[u8], frame_count: u64) -> Result<Self, Error> {
        let out = create::<M>(path, header, state)
            .map_err(|e| Error::Invalid(format!("cannot write {}: {e}", path.display())))?;
        Ok(Self {
            tape: Tape::Recording { out, len: 0, last: Frame::<M>::default(), pending: FrameCommand::None },
            path: path.to_owned(),
            base_frame: frame_count,
            base_pos: 0,
        })
    }

    /// Play `frames`; the start state has just been loaded and the machine's frame counter
    /// reads `frame_count`.
    pub fn play(path: &Path, frames: Vec<Frame<M>>, frame_count: u64) -> Self {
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

    /// Called whenever the machine is about to run. Recording stores `live` as the input of
    /// a frame that starts now, with the event in `event`, which it takes then: an event
    /// posted in the middle of a frame waits for the next one, where playback performs it
    /// too. Playback returns the recorded input. The caller performs the command (a power
    /// cycle is accounted for here) and the event.
    pub fn begin(
        &mut self,
        frame_count: u64,
        live: M::Input,
        event: &mut Option<M::Event>,
    ) -> std::io::Result<Begin<M::Input, M::Event>> {
        let pos = self.pos(frame_count);
        match &mut self.tape {
            Tape::Recording { out, len, last, pending } => {
                // Frames entered by stepping across a frame end ran with the previous input.
                while *len < pos {
                    *last = FrameInput { input: last.input, command: std::mem::take(pending), event: None };
                    write_record::<M>(out, last)?;
                    *len += 1;
                }
                if *len == pos {
                    *last = FrameInput { input: live, command: std::mem::take(pending), event: event.take() };
                    write_record::<M>(out, last)?;
                    *len += 1;
                    // The command was performed when it was recorded.
                    return Ok(Begin::Run(FrameInput { command: FrameCommand::None, ..*last }));
                }
                Ok(Begin::Run(FrameInput { input: last.input, ..FrameInput::default() }))
            }
            Tape::Playing { frames, next_start } => {
                let Some(&input) = usize::try_from(pos).ok().and_then(|i| frames.get(i)) else {
                    return Ok(Begin::End);
                };
                if pos < *next_start {
                    // Finishing a frame that was interrupted (breakpoint, stepping).
                    return Ok(Begin::Run(FrameInput { input: input.input, ..FrameInput::default() }));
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
