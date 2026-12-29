//! CDs: images of them, as files that hold their sectors, and the files that are on them.
//!
//! [`Disc::open`] reads cue sheets, CHD files and files of one track. A drive says with [`Disc::expect`]
//! which sectors it reads next, and has them without waiting for the host's disk or a CHD's compression:
//! a thread loads them meanwhile, from any of the images. How long that takes changes nothing of what is
//! read.
//!
//! Sectors are counted from minute 0 of the disc on, 150 before the first one of an image. Of the
//! subchannels, only the position is there, worked out from the tracks.

use std::fs::File;
use std::io;
use std::num::NonZero;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use thiserror::Error;

mod chd;
mod reader;
pub mod testing;

use chd::Chd;
pub use reader::When;
use reader::{Reader, Source};

/// Bytes of a sector as it lies on the disc.
pub const RAW_SECTOR: usize = 2352;
/// Sectors a second.
pub const SECTORS_PER_SECOND: u32 = 75;
/// Sectors before the first of the image: two seconds.
pub const LEAD_IN: u32 = 150;
/// What a sector of data starts with.
const SYNC: [u8; 12] = [0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0];

#[derive(Debug, Error)]
pub enum DiscError {
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("{path}, line {line}: {why}")]
    Cue { path: PathBuf, line: usize, why: String },
    #[error("cannot use {path}: {why}")]
    Chd { path: PathBuf, why: String },
    #[error("the disc has no tracks")]
    Empty,
    #[error("{0} is no disc image: its size is not one of whole sectors")]
    Size(PathBuf),
}

/// The bytes of a disc in memory.
#[derive(Debug)]
struct Memory(Vec<u8>);

impl Source for Memory {
    fn block_size(&self) -> usize {
        1 << 16
    }

    fn load(&self, n: u64) -> io::Result<Vec<u8>> {
        let mut block = vec![0; self.block_size()];
        let from = self.0.len().min(n as usize * block.len());
        let len = block.len().min(self.0.len() - from);
        block[..len].copy_from_slice(&self.0[from..from + len]);
        Ok(block)
    }
}

/// What a track's sectors are, in the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Audio,
    /// Data, with these bytes of each sector: 2048, those after the header (2336), or all.
    Data {
        mode: u8,
        bytes: u32,
    },
}

impl Kind {
    fn bytes(self) -> u32 {
        match self {
            Self::Audio => RAW_SECTOR as u32,
            Self::Data { bytes, .. } => bytes,
        }
    }
}

/// A track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub number: u8,
    pub kind: Kind,
    /// The sector at which its pause starts (index 0), and the one at which it starts (index 1).
    pub pause: u32,
    pub start: u32,
}

/// Sectors that lie one after the other in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Extent {
    first: u32,
    count: u32,
    source: usize,
    offset: u64,
    /// Bytes from the start of a sector to that of the next.
    stride: u32,
    /// Whether the samples of audio are big-endian.
    swapped: bool,
    kind: Kind,
}

impl Extent {
    /// Where `sector` starts in the source.
    fn at(&self, sector: u32) -> u64 {
        self.offset + u64::from(sector - self.first) * u64::from(self.stride)
    }
}

/// Where a sector is on the disc, as its subchannel says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// `None` after the last track.
    pub track: Option<u8>,
    pub index: u8,
    /// Sectors from the track's start; those of its pause count down to it.
    pub in_track: u32,
    pub sector: u32,
}

/// A disc.
#[derive(Debug, Default)]
pub struct Disc {
    pub tracks: Vec<Track>,
    /// The first sector after the last track.
    pub end: u32,
    extents: Vec<Extent>,
    reader: Reader,
    /// Sectors whose subchannel is damaged on purpose, in their order.
    pub damaged: Vec<u32>,
    /// What [`Disc::expect`] was told, by [`When`].
    expected: Mutex<[Range<u32>; 2]>,
}

/// A byte as two decimal digits.
pub fn to_bcd(v: u32) -> u8 {
    (v / 10 % 10 * 16 + v % 10) as u8
}

/// The number that two decimal digits make, if they are digits.
pub fn from_bcd(v: u8) -> Option<u32> {
    (v >> 4 < 10 && v & 0xF < 10).then(|| u32::from(v >> 4) * 10 + u32::from(v & 0xF))
}

/// Minutes, seconds and sectors, as decimal digits.
pub fn to_msf(sector: u32) -> [u8; 3] {
    let second = sector / SECTORS_PER_SECOND;
    [second / 60, second % 60, sector % SECTORS_PER_SECOND].map(to_bcd)
}

/// `sector` in minutes, seconds and frames, for people to read.
pub fn msf_text(sector: u32) -> String {
    let [m, s, f] = to_msf(sector);
    format!("{m:02X}:{s:02X}:{f:02X}")
}

/// The sector at `mm:ss:ff`.
fn parse_msf(s: &str) -> Option<u32> {
    let mut parts = s.split(':').map(|p| p.parse::<u32>().ok());
    let (m, s, f) = (parts.next()??, parts.next()??, parts.next()??);
    (parts.next().is_none() && s < 60 && f < SECTORS_PER_SECOND).then_some((m * 60 + s) * SECTORS_PER_SECOND + f)
}

/// A line of a cue sheet, by words; quotes keep spaces in one.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        let (word, after) = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_once(char::is_whitespace).unwrap_or((rest, "")),
        };
        out.push(word.to_owned());
        rest = after.trim_start();
    }
    out
}

impl Disc {
    /// Opens a disc image: a cue sheet, a CHD, or a file of sectors that is one track of data. `mode` is
    /// that of the console's sectors of data, for an image that does not tell it. Damaged subchannels come
    /// from an `.sbi` file next to it.
    pub fn open(path: &Path, mode: u8) -> Result<Self, DiscError> {
        let read = |path: &Path| std::fs::read(path).map_err(|source| DiscError::Read { path: path.into(), source });
        let is = |name: &str| path.extension().is_some_and(|e| e.eq_ignore_ascii_case(name));
        let source = |source| DiscError::Read { path: path.into(), source };
        let mut disc = if is("cue") {
            let sheet = String::from_utf8_lossy(&read(path)?).into_owned();
            Self::from_cue(&sheet, path)?
        } else if is("chd") {
            let chd = Chd::open(File::open(path).map_err(source)?, mode);
            Self::from_chd(chd.map_err(|why| DiscError::Chd { path: path.into(), why })?)
        } else {
            let file = File::open(path).map_err(source)?;
            let len = file.metadata().map_err(source)?.len();
            Self::one_track(Box::new(file), len, mode).map_err(source)?.ok_or_else(|| DiscError::Size(path.into()))?
        };
        if let Ok(sbi) = std::fs::read(path.with_extension("sbi")) {
            disc.read_damage(&sbi);
        }
        Ok(disc)
    }

    /// A disc of one track of data, from the bytes of its sectors, with the `mode` of [`Disc::open`].
    pub fn from_bytes(image: Vec<u8>, mode: u8) -> Option<Self> {
        let len = image.len() as u64;
        Self::one_track(Box::new(Memory(image)), len, mode).ok().flatten()
    }

    fn one_track(source: Box<dyn Source>, len: u64, mode: u8) -> io::Result<Option<Self>> {
        if len < 2048 {
            return Ok(None);
        }
        let start = source.load(0)?;
        let kind = if start[..12] == SYNC {
            Kind::Data { mode: start[15] & 3, bytes: RAW_SECTOR as u32 }
        } else if len.is_multiple_of(2048) {
            Kind::Data { mode, bytes: 2048 }
        } else if len.is_multiple_of(2336) {
            Kind::Data { mode: 2, bytes: 2336 }
        } else {
            return Ok(None);
        };
        let count = (len / u64::from(kind.bytes())) as u32;
        Ok(Some(Self {
            tracks: vec![Track { number: 1, kind, pause: 0, start: LEAD_IN }],
            end: LEAD_IN + count,
            extents: vec![Extent {
                first: LEAD_IN,
                count,
                source: 0,
                offset: 0,
                stride: kind.bytes(),
                swapped: false,
                kind,
            }],
            reader: Reader::new(vec![source]),
            ..Self::default()
        }))
    }

    fn from_chd(chd: Chd) -> Self {
        let mut disc = Self { end: LEAD_IN, ..Self::default() };
        for t in &chd.tracks {
            let (pause, kind) = (disc.end, t.kind);
            let start = pause + t.pregap;
            let first = if t.has_pregap { pause } else { start };
            disc.tracks.push(Track { number: t.number, kind, pause, start });
            let (stride, swapped) = (chd::UNIT as u32, true);
            disc.extents.push(Extent { first, count: t.sectors, source: 0, offset: t.offset, stride, swapped, kind });
            disc.end = first + t.sectors + t.postgap;
        }
        disc.tracks[0].pause = 0;
        disc.reader = Reader::new(vec![Box::new(chd)]);
        disc
    }

    fn from_cue(sheet: &str, path: &Path) -> Result<Self, DiscError> {
        let mut disc = Self { end: LEAD_IN, ..Self::default() };
        let mut sources: Vec<Box<dyn Source>> = Vec::new();
        // The bytes of the file that hold sectors, and its first sector on the disc.
        let mut file = (0, 0);
        let mut first = LEAD_IN;
        // The offset in the file and the sector in it from which the sectors have the track's size.
        let mut mark = (0, 0);
        for (n, line) in sheet.lines().enumerate() {
            let bad = |why: &str| DiscError::Cue { path: path.into(), line: n + 1, why: why.to_owned() };
            let words = words(line.trim_start_matches('\u{FEFF}'));
            let word = |i: usize| words.get(i).map_or("", String::as_str);
            match word(0).to_ascii_uppercase().as_str() {
                "FILE" => {
                    disc.close_extent(file.1, mark);
                    first = disc.end;
                    let name = path.with_file_name(word(1).replace('\\', "/"));
                    let error = |source| DiscError::Read { path: name.clone(), source };
                    let source = File::open(&name).map_err(error)?;
                    let len = source.metadata().map_err(error)?.len();
                    file = match word(2).to_ascii_uppercase().as_str() {
                        "BINARY" => (0, len),
                        "WAVE" => wave_data(&source, len).ok_or_else(|| bad("the file is no 44100 Hz stereo WAVE"))?,
                        other => return Err(bad(&format!("files of type {other} are not supported"))),
                    };
                    sources.push(Box::new(source));
                    mark = (file.0, 0);
                }
                "TRACK" => {
                    let number = word(1).parse().map_err(|_| bad("the track has no number"))?;
                    let kind = match word(2).to_ascii_uppercase().as_str() {
                        "AUDIO" => Kind::Audio,
                        "MODE1/2048" => Kind::Data { mode: 1, bytes: 2048 },
                        "MODE1/2352" => Kind::Data { mode: 1, bytes: 2352 },
                        "MODE2/2048" => Kind::Data { mode: 2, bytes: 2048 },
                        "MODE2/2336" => Kind::Data { mode: 2, bytes: 2336 },
                        "MODE2/2352" => Kind::Data { mode: 2, bytes: 2352 },
                        other => return Err(bad(&format!("tracks of type {other} are not supported"))),
                    };
                    if sources.is_empty() {
                        return Err(bad("the track is in no file"));
                    }
                    disc.tracks.push(Track { number, kind, pause: u32::MAX, start: u32::MAX });
                }
                "PREGAP" => {
                    let gap = parse_msf(word(1)).ok_or_else(|| bad("no time"))?;
                    first += gap;
                }
                "INDEX" => {
                    let number: u8 = word(1).parse().map_err(|_| bad("the index has no number"))?;
                    let at = parse_msf(word(2)).ok_or_else(|| bad("no time"))?;
                    let track = disc.tracks.last_mut().ok_or_else(|| bad("the index is in no track"))?;
                    if number > 1 {
                        continue;
                    }
                    let kind = track.kind;
                    if track.pause == u32::MAX {
                        track.pause = first + at;
                    }
                    if number == 1 {
                        track.start = first + at;
                    }
                    let starts = disc.extents.last().is_none_or(|e| {
                        e.source + 1 != sources.len() || e.kind != kind || e.first + (at - mark.1) != first + at
                    });
                    if starts {
                        // The sectors before have the size of those of the track before.
                        let before = disc.extents.last().filter(|e| e.source + 1 == sources.len());
                        let offset = mark.0 + before.map_or(0, |e| u64::from(at - mark.1) * u64::from(e.kind.bytes()));
                        disc.close_extent(offset, mark);
                        mark = (offset, at);
                        let (first, source, stride) = (first + at, sources.len() - 1, kind.bytes());
                        disc.extents.push(Extent { first, count: 0, source, offset, stride, swapped: false, kind });
                    }
                }
                _ => {}
            }
        }
        disc.close_extent(file.1, mark);
        disc.reader = Reader::new(sources);
        disc.tracks.retain(|t| t.start != u32::MAX);
        if disc.tracks.is_empty() {
            return Err(DiscError::Empty);
        }
        disc.tracks[0].pause = 0;
        // The pause of a track that is in no file.
        for i in 1..disc.tracks.len() {
            let gap = disc.extents.iter().rev().find(|e| e.first <= disc.tracks[i].pause).map(|e| e.first);
            if gap == Some(disc.tracks[i].pause) && disc.tracks[i].pause == disc.tracks[i].start {
                let before = disc.extents.iter().map(|e| e.first + e.count).filter(|&end| end <= disc.tracks[i].start);
                disc.tracks[i].pause = before.max().unwrap_or(disc.tracks[i].start);
            }
        }
        Ok(disc)
    }

    /// The last extent ends at the byte `end` of its file.
    fn close_extent(&mut self, end: u64, mark: (u64, u32)) {
        if let Some(e) = self.extents.last_mut().filter(|e| e.count == 0) {
            debug_assert_eq!(e.offset, mark.0);
            e.count = (end.saturating_sub(e.offset) / u64::from(e.kind.bytes())) as u32;
            self.end = e.first + e.count;
        }
    }

    /// Takes the list of sectors with a damaged subchannel from an SBI file.
    fn read_damage(&mut self, sbi: &[u8]) {
        let Some(mut rest) = sbi.strip_prefix(b"SBI\0") else { return };
        while let [m, s, f, format, after @ ..] = rest {
            let (Some(m), Some(s), Some(f)) = (from_bcd(*m), from_bcd(*s), from_bcd(*f)) else { break };
            self.damaged.push((m * 60 + s) * SECTORS_PER_SECOND + f);
            rest = after.get(if *format == 1 { 10 } else { 3 }..).unwrap_or(&[]);
        }
        self.damaged.sort_unstable();
    }

    /// The track that `sector` is in, its pause included.
    pub fn track_at(&self, sector: u32) -> Option<&Track> {
        if sector >= self.end { None } else { self.tracks.iter().rev().find(|t| t.pause <= sector) }
    }

    /// What the subchannel says at `sector`: a damaged one keeps what the one before it said.
    pub fn position(&self, sector: u32) -> Position {
        let mut sector = sector;
        while self.damaged.binary_search(&sector).is_ok() {
            sector -= 1;
        }
        match self.track_at(sector) {
            Some(t) => Position {
                track: Some(t.number),
                index: u8::from(sector >= t.start),
                in_track: sector.abs_diff(t.start),
                sector,
            },
            None => Position { track: None, index: 1, in_track: sector.saturating_sub(self.end), sector },
        }
    }

    /// What has `sector` in the image, if that has it.
    fn extent(&self, sector: u32) -> Option<&Extent> {
        self.extents.iter().find(|e| (e.first..e.first + e.count).contains(&sector))
    }

    /// Reads the sector `sector` as it lies on the disc; whether it is one of data, or `None` if the
    /// disc has none there. What the image leaves out is made up.
    pub fn read(&self, sector: u32, out: &mut [u8; RAW_SECTOR]) -> Option<bool> {
        let track = self.track_at(sector)?;
        out.fill(0);
        let extent = self.extent(sector);
        let kind = extent.map_or(track.kind, |e| e.kind);
        let mut read = |at: usize, len: usize| {
            if let Some(e) = extent {
                self.reader.read(e.source, e.at(sector), &mut out[at..at + len]);
            }
        };
        match kind {
            Kind::Audio => {
                read(0, RAW_SECTOR);
                if extent.is_some_and(|e| e.swapped) {
                    out.chunks_exact_mut(2).for_each(|sample| sample.swap(0, 1));
                }
                return Some(false);
            }
            Kind::Data { bytes: 2048, mode } => read(if mode == 1 { 16 } else { 24 }, 2048),
            Kind::Data { bytes: 2336, .. } => read(16, 2336),
            Kind::Data { .. } => read(0, RAW_SECTOR),
        }
        if out[..12] != SYNC {
            out[..12].copy_from_slice(&SYNC);
            out[12..15].copy_from_slice(&to_msf(sector));
            out[15] = if let Kind::Data { mode, .. } = kind { mode } else { 0 };
            if out[15] == 2 && !matches!(kind, Kind::Data { bytes: 2336, .. }) {
                out[16..24].copy_from_slice(&[0, 0, 8, 0, 0, 0, 8, 0]);
            }
        }
        Some(true)
    }

    /// These sectors are read as soon as `when` says, in place of those that were expected then before: a
    /// thread loads what the image has of them meanwhile. All of it stays in memory until others are
    /// expected, so who tells it bounds them.
    pub fn expect(&self, when: When, sectors: Range<u32>) {
        let parts = self.extents.iter().filter_map(|e| {
            let (from, to) = (sectors.start.max(e.first), sectors.end.min(e.first + e.count));
            (from < to).then(|| (e.source, e.at(from)..e.at(to)))
        });
        self.reader.expect(when, parts);
        self.expected.lock().expect("nothing panics")[when as usize] = sectors;
    }

    /// The sectors that [`Disc::expect`] was told of last, for the tests of who tells it.
    pub fn expected(&self, when: When) -> Range<u32> {
        self.expected.lock().expect("nothing panics")[when as usize].clone()
    }

    /// Waits until what is expected is loaded.
    #[cfg(test)]
    fn settle(&self) {
        self.reader.settle();
    }

    /// Reads the 2048 bytes of data of `sector`.
    pub fn read_data(&self, sector: u32) -> Option<[u8; 2048]> {
        let mut raw = [0; RAW_SECTOR];
        self.read(sector, &mut raw)?.then(|| {
            let at = if raw[15] == 1 { 16 } else { 24 };
            raw[at..at + 2048].try_into().expect("its size")
        })
    }

    /// What tells the disc from others: a SHA-1 of its tracks and of its first 2048 sectors, which
    /// have the names of its files and its program.
    ///
    /// For before the console runs: all cores load these sectors, and what is expected [`When::Later`]. No
    /// others are expected [`When::Next`] after it.
    pub fn sha1(&self) -> [u8; 20] {
        let mut hash = sha1_smol::Sha1::new();
        for t in &self.tracks {
            hash.update(&[t.number, u8::from(t.kind == Kind::Audio)]);
            hash.update(&t.start.to_le_bytes());
        }
        hash.update(&self.end.to_le_bytes());
        let sectors = LEAD_IN..self.end.min(LEAD_IN + 2048);
        self.expect(When::Next, sectors.clone());
        self.reader.hurry(std::thread::available_parallelism().map_or(1, NonZero::get));
        let mut raw = [0; RAW_SECTOR];
        for sector in sectors {
            self.read(sector, &mut raw);
            hash.update(&raw);
        }
        self.expect(When::Next, 0..0);
        hash.digest().bytes()
    }

    /// The root directory: its first sector and its size in bytes.
    pub fn root(&self) -> Option<(u32, u32)> {
        let volume = self.read_data(LEAD_IN + 16)?;
        if &volume[1..6] != b"CD001" {
            return None;
        }
        extent_of(&volume[156..190])
    }

    /// The file `path` of the disc, directories separated by `\` or `/`: its first sector and its
    /// size in bytes. The version after a `;` does not matter, nor does the case.
    pub fn find_file(&self, path: &str) -> Option<(u32, u32)> {
        let mut place = self.root()?;
        let mut parts = path.split(['\\', '/']).filter(|p| !p.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let name = part.split(';').next().unwrap_or(part);
            place = self
                .directory(place)
                .into_iter()
                .find(|f| f.is_directory == parts.peek().is_some() && f.name.eq_ignore_ascii_case(name))
                .map(|f| (f.sector, f.size))?;
        }
        Some(place)
    }

    /// The files of the directory at `place`.
    pub fn directory(&self, (first, size): (u32, u32)) -> Vec<DiscFile> {
        let mut files = Vec::new();
        for i in 0..size.div_ceil(2048).min(1024) {
            let Some(data) = self.read_data(first + i) else { break };
            let mut rest = &data[..];
            while let Some(entry) = rest.first().and_then(|&len| rest.get(..usize::from(len))) {
                if entry.len() < 34 {
                    break;
                }
                let name = entry.get(33..33 + usize::from(entry[32])).unwrap_or(&[]);
                if let (Some((sector, size)), false) = (extent_of(entry), matches!(name, [0 | 1] | [])) {
                    let name = String::from_utf8_lossy(name);
                    let name = name.split(';').next().unwrap_or_default().to_owned();
                    files.push(DiscFile { name, sector, size, is_directory: entry[25] & 2 != 0 });
                }
                rest = &rest[entry.len()..];
            }
        }
        files
    }

    /// The bytes of the file at `place`.
    pub fn read_file(&self, (first, size): (u32, u32)) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(size as usize);
        for i in 0..size.div_ceil(2048) {
            out.extend(self.read_data(first + i)?);
        }
        out.truncate(size as usize);
        Some(out)
    }
}

/// A file of a disc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscFile {
    pub name: String,
    pub sector: u32,
    pub size: u32,
    pub is_directory: bool,
}

/// The place and size that a directory's entry has.
fn extent_of(entry: &[u8]) -> Option<(u32, u32)> {
    let word = |at: usize| Some(u32::from_le_bytes(entry.get(at..at + 4)?.try_into().ok()?));
    Some((word(2)?.checked_add(LEAD_IN)?, word(10)?))
}

/// The bytes of a WAVE file that hold its samples, from and to.
fn wave_data(file: &File, len: u64) -> Option<(u64, u64)> {
    let mut head = [0; 12];
    file.read_exact_at(&mut head, 0).ok()?;
    if &head[..4] != b"RIFF" || &head[8..] != b"WAVE" {
        return None;
    }
    let mut at = 12;
    let mut fits = false;
    loop {
        let mut chunk = [0; 8];
        file.read_exact_at(&mut chunk, at).ok()?;
        let size = u64::from(u32::from_le_bytes(chunk[4..].try_into().expect("four bytes")));
        at += 8;
        match &chunk[..4] {
            b"fmt " => {
                let mut format = [0; 16];
                file.read_exact_at(&mut format, at).ok()?;
                fits = format[..8] == [1, 0, 2, 0, 0x44, 0xAC, 0, 0] && format[14] == 16;
            }
            b"data" => return fits.then_some((at, (at + size).min(len))),
            _ => {}
        }
        at += size + (size & 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cue_sheets_place_their_tracks() {
        let dir = std::env::temp_dir().join(format!("ok-disc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 10 sectors of data, then a track of audio with a pause of 2 in the file; another file with
        // a track whose pause is in none.
        let mut one = Vec::new();
        for i in 0..20u8 {
            one.extend([i; RAW_SECTOR]);
        }
        std::fs::write(dir.join("a b.bin"), &one).unwrap();
        std::fs::write(dir.join("c.bin"), [0x55; 5 * RAW_SECTOR]).unwrap();
        let sheet = "FILE \"a b.bin\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n  TRACK 02 AUDIO\n    \
                     INDEX 00 00:00:10\n    INDEX 01 00:00:12\nFILE c.bin BINARY\n  TRACK 03 AUDIO\n    PREGAP \
                     00:00:03\n    INDEX 01 00:00:00\n";
        std::fs::write(dir.join("d.cue"), sheet).unwrap();
        std::fs::write(dir.join("d.sbi"), b"SBI\0\x00\x02\x01\x010123456789").unwrap();
        let disc = Disc::open(&dir.join("d.cue"), 2).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let places: Vec<_> = disc.tracks.iter().map(|t| (t.number, t.pause, t.start)).collect();
        assert_eq!(places, [(1, 0, 150), (2, 160, 162), (3, 170, 173)]);
        assert_eq!(disc.end, 178);
        let mut raw = [0; RAW_SECTOR];
        assert_eq!(disc.read(161, &mut raw), Some(false));
        assert_eq!(raw[100], 11);
        assert_eq!((disc.read(171, &mut raw), raw[100]), (Some(false), 0));
        assert_eq!((disc.read(177, &mut raw), raw[100]), (Some(false), 0x55));
        assert_eq!(disc.read(178, &mut raw), None);
        let at = |sector| {
            let p = disc.position(sector);
            (p.track, p.index, p.in_track, p.sector)
        };
        assert_eq!(at(160), (Some(2), 0, 2, 160));
        assert_eq!(at(151), (Some(1), 1, 0, 150), "a damaged one keeps the last");
        assert_eq!(at(178).0, None);
    }

    /// Save states name a disc by it.
    #[test]
    fn the_hash_is_that_of_one_sector_after_the_other() {
        for sectors in [1, 3, 2047, 2048, 2049, 2200] {
            let image = (0..sectors * 2048).map(|i| (i / 1000) as u8 ^ i as u8).collect();
            let disc = Disc::from_bytes(image, 1).unwrap();
            let mut data = [&[1, 0], &LEAD_IN.to_le_bytes()[..], &disc.end.to_le_bytes()].concat();
            for sector in (LEAD_IN..disc.end).take(2048) {
                let mut raw = [0; RAW_SECTOR];
                assert_eq!(disc.read(sector, &mut raw), Some(true));
                data.extend(raw);
            }
            disc.expect(When::Later, 150..153);
            assert_eq!(disc.sha1(), sha1_smol::Sha1::from(data).digest().bytes(), "{sectors} sectors");
            assert_eq!([When::Next, When::Later].map(|when| disc.expected(when)), [0..0, 150..153]);
        }
    }

    #[test]
    fn files_are_found_in_their_directories() {
        let data: Vec<u8> = (0..100_000).map(|i| (i / 1000) as u8).collect();
        let image = crate::testing::iso(&[("SYSTEM.CNF", b"BOOT = x"), ("DIR/A.DAT", &data)]);
        let disc = Disc::from_bytes(image, 1).expect("a disc");
        let read = |name: &str| disc.find_file(name).and_then(|place| disc.read_file(place));
        assert_eq!(read("\\system.cnf;1").as_deref(), Some(&b"BOOT = x"[..]));
        assert!(read("dir\\a.dat") == Some(data));
        assert!(read("A.DAT").is_none() && read("DIR").is_none());
        let mut raw = [0; RAW_SECTOR];
        assert_eq!((disc.read(LEAD_IN + 16, &mut raw), raw[15], &raw[16..22]), (Some(true), 1, &b"\x01CD001"[..]));
    }
}
