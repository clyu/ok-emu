//! CHD files: a disc in one file of compressed hunks, a few sectors each, as `chdman` makes them.
//!
//! All numbers are big-endian. A file of version 5, the only one read here, starts with:
//!
//! | offset | bytes  |                                                                          |
//! |--------|--------|--------------------------------------------------------------------------|
//! | 0      | 8      | `MComprHD`                                                               |
//! | 8      | 4      | the size of this header, 124                                             |
//! | 12     | 4      | the version                                                              |
//! | 16     | 4 × 4  | the names of up to four codecs; without any, nothing is compressed       |
//! | 32     | 8      | the size of all the data                                                 |
//! | 40     | 8      | where the map is                                                         |
//! | 48     | 8      | where the first metadata is                                              |
//! | 56     | 4      | the size of a hunk                                                       |
//! | 60     | 4      | the size of a unit: a sector and its 96 bytes of subchannel, on a CD     |
//! | 64     | 3 × 20 | SHA-1s of the data, of data and metadata, and of a parent, or zeros      |
//!
//! Metadata are a list: a tag of four letters, a byte of flags, the size in 3 bytes, where the next
//! are (0 after the last) in 8, and the contents. `CHT2` is a track, as text: `TRACK:2 TYPE:AUDIO
//! SUBTYPE:NONE FRAMES:11147 PREGAP:150 PGTYPE:VAUDIO PGSUB:NONE POSTGAP:0`. `FRAMES` are the
//! sectors in the file, with those of the pregap if `PGTYPE` starts with `V`. `CHTR` is the same
//! up to `FRAMES`. A track's sectors start at a multiple of four, and audio is big-endian.
//!
//! The map of a file without codecs has 4 bytes for each hunk: where it is, in hunks, or 0 if it is
//! all zeros. Otherwise it is compressed (see [`read_map`]), and a hunk may refer to another one
//! that is the same, or in a file with a parent, to that file.
//!
//! A hunk of the codecs `cdlz`, `cdzl` and `cdzs` has a bit for each sector, from the lowest one of
//! the first byte on, then the size of its compressed sectors, in 2 bytes or, if a hunk has 64 KiB
//! or more, 3; then those sectors, all of them in one, and their subchannels likewise. A sector
//! whose bit is set has zeros for what follows from the rest of it: its sync and its error
//! correction. `cdfl` has FLAC's frames without anything before them, the sectors as stereo samples
//! of 16 bits, and the subchannels after the last.

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use flate2::read::DeflateDecoder;

use crate::disc::{FILE_SECTORS, Kind, RAW_SECTOR, SECTORS_PER_SECOND, SYNC};

/// Bytes of a sector with those of its subchannel.
pub const UNIT: usize = RAW_SECTOR + SUBCHANNEL;
const SUBCHANNEL: usize = 96;
/// Bytes of the header.
const HEADER: usize = 124;
/// The sectors that a disc's times can count: 100 minutes.
const MOST_SECTORS: u32 = 100 * 60 * SECTORS_PER_SECOND;
/// Hunks that stay decompressed, besides those of a file of [`FILE_SECTORS`]. A drive reads one after the
/// other, of which the next [`NEXT`] wait here for it; two consoles that run side by side share the disc.
const KEPT: usize = 8;
/// Hunks that [`Chd::prepare`] has decompressed: the one that is read next, and the one after it.
const NEXT: usize = 2;
/// LZMA's parameters, as in the first byte of an `.lzma` file: lc 3, lp 0, pb 2.
const LZMA_PROPERTIES: u8 = (2 * 5) * 9 + 3;

/// How hunks are compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Codec {
    Lzma,
    Deflate,
    Zstd,
    Flac,
}

/// Where a hunk's data is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hunk {
    Zeros,
    Plain { offset: u64, crc: Option<u16> },
    Packed { codec: Codec, offset: u64, size: u32, crc: u16 },
}

/// A track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChdTrack {
    pub number: u8,
    pub kind: Kind,
    /// Its sectors in the file, and where in the data they start.
    pub sectors: u32,
    pub offset: u64,
    /// Sectors of the pause before it, and whether the file has them.
    pub pregap: u32,
    pub has_pregap: bool,
    /// Sectors after it, which the file does not have.
    pub postgap: u32,
}

/// A CHD file of a CD.
#[derive(Debug)]
pub struct Chd {
    pub tracks: Vec<ChdTrack>,
    hunks: Arc<Hunks>,
}

/// The hunks of a file, which readers share with the thread that loads those that are read next.
#[derive(Debug)]
struct Hunks {
    file: File,
    map: Vec<Hunk>,
    size: usize,
    loaded: Mutex<Loaded>,
    /// Told of a change of [`Loaded::next`] and [`Loaded::file`], for which the thread waits, and of
    /// [`Loaded::loading`], for which readers do.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Loaded {
    /// The last hunks read or loaded ahead, the latest one first.
    kept: Vec<(usize, Vec<u8>)>,
    /// What the thread is to load, if it is not kept: what the drive reads next,
    next: Range<usize>,
    /// then a file that is read later,
    file: Range<usize>,
    /// and what it is loading.
    loading: Option<usize>,
    /// Whether there is one.
    thread: Thread,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Thread {
    /// Not yet: some discs are only looked at.
    #[default]
    None,
    Runs,
    /// The file is closed, or no thread can be had.
    Ended,
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, &b| n << 8 | u64::from(b))
}

fn damaged(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

impl Chd {
    /// Reads all but the hunks of a file. The error says what is wrong with it.
    pub fn open(file: File) -> Result<Self, String> {
        let read = |offset: u64, size: usize| {
            let mut bytes = vec![0; size];
            file.read_exact_at(&mut bytes, offset).map(|()| bytes).map_err(|e| match e.kind() {
                io::ErrorKind::UnexpectedEof => "the file ends too early".to_owned(),
                _ => e.to_string(),
            })
        };
        if read(0, 16).ok().is_none_or(|start| &start[..8] != b"MComprHD") {
            return Err("it is no CHD file".to_owned());
        }
        let version = number(&read(12, 4)?);
        if version != 5 {
            return Err(format!("it is a CHD of version {version}, not 5, which `chdman copy` makes of it"));
        }
        let header = read(0, HEADER)?;
        let word = |at: usize| number(&header[at..at + 4]) as usize;
        let long = |at: usize| number(&header[at..at + 8]);
        let (size, hunk_size) = (long(32), word(56));
        if word(60) != UNIT {
            return Err("it is a CHD of something else than a CD".to_owned());
        }
        if header[104..124] != [0; 20] {
            return Err("it holds only what differs from another CHD, its parent; `chdman copy` with both makes a \
                        complete one"
                .to_owned());
        }
        if hunk_size == 0 || !hunk_size.is_multiple_of(UNIT) || size > u64::from(MOST_SECTORS) * UNIT as u64 {
            return Err("its header is damaged".to_owned());
        }
        if hunk_size > 1 << 20 {
            return Err(format!("its hunks of {hunk_size} bytes are too large"));
        }
        let tracks = read_tracks(&read, long(48), size)?;
        let hunks = size.div_ceil(hunk_size as u64) as usize;
        let names = || header[16..32].chunks_exact(4).take_while(|name| *name != [0; 4]);
        let codecs = names().map(|name| match name {
            b"cdlz" => Ok(Codec::Lzma),
            b"cdzl" => Ok(Codec::Deflate),
            b"cdzs" => Ok(Codec::Zstd),
            b"cdfl" => Ok(Codec::Flac),
            _ => Err(format!(
                "its codec `{}` is not supported; `chdman copy -c cdlz,cdzl,cdfl` changes it",
                name.escape_ascii()
            )),
        });
        let codecs = codecs.collect::<Result<Vec<_>, _>>()?;
        let map = if codecs.is_empty() {
            let entries = read(long(40), 4 * hunks)?;
            let place = |entry: &[u8]| match number(entry) {
                0 => Hunk::Zeros,
                n => Hunk::Plain { offset: n * hunk_size as u64, crc: None },
            };
            entries.chunks_exact(4).map(place).collect()
        } else {
            let head = read(long(40), 16)?;
            let packed = number(&head[..4]);
            if packed > file.metadata().map_err(|e| e.to_string())?.len() {
                return Err("the file ends too early".to_owned());
            }
            let packed = read(long(40) + 16, packed as usize)?;
            read_map(&head, &packed, hunks, hunk_size, &codecs).ok_or("its map is damaged")?
        };
        let (loaded, changed) = (Mutex::default(), Condvar::new());
        Ok(Self { tracks, hunks: Arc::new(Hunks { file, map, size: hunk_size, loaded, changed }) })
    }

    pub fn file(&self) -> &File {
        &self.hunks.file
    }

    /// The size of the data.
    pub fn len(&self) -> u64 {
        self.hunks.map.len() as u64 * self.hunks.size as u64
    }

    /// Reads data at `offset`. That of a damaged hunk is zeros, which the log tells.
    pub fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let hunks = &*self.hunks;
        let mut loaded = hunks.lock();
        let mut offset = usize::try_from(offset).map_err(io::Error::other)?;
        let mut out = out;
        while !out.is_empty() {
            let (n, at) = (offset / hunks.size, offset % hunks.size);
            while loaded.loading == Some(n) {
                loaded = hunks.wait(loaded);
            }
            match loaded.kept.iter().position(|k| k.0 == n) {
                Some(i) => loaded.kept[..=i].rotate_right(1),
                None => {
                    let hunk = *hunks.map.get(n).ok_or(io::ErrorKind::UnexpectedEof)?;
                    let data = hunks.load(hunk).unwrap_or_else(|e| {
                        tracing::warn!("hunk {n} of the disc's CHD cannot be read, its sectors are zeros: {e}");
                        vec![0; hunks.size]
                    });
                    hunks.keep(&mut loaded, n, data);
                }
            }
            let part = out.len().min(hunks.size - at);
            let (now, rest) = out.split_at_mut(part);
            now.copy_from_slice(&loaded.kept[0].1[at..at + part]);
            (out, offset) = (rest, offset + part);
        }
        Ok(())
    }

    /// The data from `offset` on are read next: a thread loads their hunks meanwhile. A hunk takes about a
    /// millisecond to decompress, which made each third frame of a game that plays sound from the disc a
    /// fourth longer than the others.
    pub fn prepare(&self, offset: u64) {
        let first = offset / self.hunks.size as u64;
        self.want(first..first + NEXT as u64, |loaded| &mut loaded.next);
    }

    /// The data `range`, those of [`FILE_SECTORS`] at most, are read later: the thread loads their hunks
    /// too, after those that the drive reads next.
    pub fn prepare_file(&self, range: Range<u64>) {
        let size = self.hunks.size as u64;
        self.want(range.start / size..range.end.div_ceil(size), |loaded| &mut loaded.file);
    }

    /// Has the thread load `wanted`, in place of what is left of what `list` has.
    fn want(&self, wanted: Range<u64>, list: fn(&mut Loaded) -> &mut Range<usize>) {
        let hunks = &self.hunks;
        let number = |n| usize::try_from(n).map_or(hunks.map.len(), |n| n.min(hunks.map.len()));
        let wanted = number(wanted.start)..number(wanted.end);
        let mut loaded = hunks.lock();
        *list(&mut loaded) = wanted.clone();
        if wanted.into_iter().all(|n| loaded.loading == Some(n) || loaded.has(n)) {
            return;
        }
        if loaded.thread == Thread::None {
            let shared = hunks.clone();
            let thread = std::thread::Builder::new().name("chd".into()).spawn(move || shared.load_wanted());
            // Without it, reads load what they need.
            loaded.thread = if thread.is_ok() { Thread::Runs } else { Thread::Ended };
        }
        hunks.changed.notify_all();
    }

    /// The parts of the file that have the data `range`.
    pub fn parts(&self, range: Range<u64>) -> Vec<Range<u64>> {
        let size = self.hunks.size as u64;
        let hunks = range.start / size..range.end.div_ceil(size);
        let mut parts: Vec<Range<u64>> = Vec::new();
        for hunk in hunks.filter_map(|n| self.hunks.map.get(usize::try_from(n).ok()?)) {
            let (at, size) = match *hunk {
                Hunk::Zeros => continue,
                Hunk::Plain { offset, .. } => (offset, size),
                Hunk::Packed { offset, size, .. } => (offset, size.into()),
            };
            match parts.last_mut() {
                Some(last) if last.end == at => last.end += size,
                _ => parts.push(at..at + size),
            }
        }
        parts
    }
}

impl Drop for Chd {
    fn drop(&mut self) {
        // A reader that panicked may be why the file is closed: another panic would end the program.
        self.hunks.loaded.lock().unwrap_or_else(PoisonError::into_inner).thread = Thread::Ended;
        self.hunks.changed.notify_all();
    }
}

impl Loaded {
    fn has(&self, n: usize) -> bool {
        self.kept.iter().any(|k| k.0 == n)
    }

    /// Takes what the thread is to load now from its lists.
    fn take_wanted(&mut self) -> Option<usize> {
        let Self { kept, next, file, .. } = self;
        next.chain(file).find(|n| kept.iter().all(|k| k.0 != *n))
    }
}

impl Hunks {
    fn lock(&self) -> MutexGuard<'_, Loaded> {
        self.loaded.lock().expect("no reader panicked")
    }

    fn wait<'a>(&self, loaded: MutexGuard<'a, Loaded>) -> MutexGuard<'a, Loaded> {
        self.changed.wait(loaded).expect("no reader panicked")
    }

    /// Hunk `n` was loaded, and is the latest one.
    fn keep(&self, loaded: &mut Loaded, n: usize, data: Vec<u8>) {
        let file = (FILE_SECTORS as usize * UNIT).div_ceil(self.size);
        loaded.kept.truncate(file + KEPT - 1);
        loaded.kept.insert(0, (n, data));
    }

    /// What the thread does until the file is closed.
    fn load_wanted(&self) {
        let mut loaded = self.lock();
        while loaded.thread != Thread::Ended {
            let Some(n) = loaded.take_wanted() else {
                loaded = self.wait(loaded);
                continue;
            };
            loaded.loading = Some(n);
            drop(loaded);
            // One that cannot be loaded is left to the read of it, if one comes, and so is a panic, after which
            // readers would wait for it.
            let data = catch_unwind(AssertUnwindSafe(|| self.load(self.map[n])));
            loaded = self.lock();
            loaded.loading = None;
            if let Ok(Ok(data)) = data {
                self.keep(&mut loaded, n, data);
            }
            self.changed.notify_all();
        }
    }

    fn load(&self, hunk: Hunk) -> io::Result<Vec<u8>> {
        let mut data = vec![0; self.size];
        let crc = match hunk {
            Hunk::Zeros => None,
            Hunk::Plain { offset, crc } => {
                self.file.read_exact_at(&mut data, offset)?;
                crc
            }
            Hunk::Packed { codec, offset, size, crc } => {
                let mut packed = vec![0; size as usize];
                self.file.read_exact_at(&mut packed, offset)?;
                unpack(codec, &packed, &mut data)?;
                Some(crc)
            }
        };
        if crc.is_some_and(|crc| crc != crc16(&data)) { Err(damaged("its checksum is wrong")) } else { Ok(data) }
    }
}

/// The tracks that the metadata from `at` on tell of, in data of `size` bytes.
fn read_tracks(
    read: &impl Fn(u64, usize) -> Result<Vec<u8>, String>,
    mut at: u64,
    size: u64,
) -> Result<Vec<ChdTrack>, String> {
    let mut tracks = Vec::new();
    let mut unit = 0;
    let mut length = 0;
    // A damaged list may lead back into itself.
    for _ in 0..1000 {
        if at == 0 {
            break;
        }
        let head = read(at, 16)?;
        if matches!(&head[..4], b"CHT2" | b"CHTR") {
            let text = read(at + 16, number(&head[5..8]) as usize)?;
            let text = String::from_utf8_lossy(&text);
            let bad = || format!("its track `{}` is not supported", text.trim_end_matches('\0'));
            let track = parse_track(&text, unit).ok_or_else(bad)?;
            unit = (unit + track.sectors).next_multiple_of(4);
            length += track.pregap + track.sectors + track.postgap;
            if length > MOST_SECTORS || u64::from(unit) * UNIT as u64 > size {
                return Err("its tracks are longer than its data or than a disc".to_owned());
            }
            tracks.push(track);
        }
        at = number(&head[8..16]);
    }
    if tracks.is_empty() { Err("it names no tracks of a CD".to_owned()) } else { Ok(tracks) }
}

/// The track that `text` tells of, if its kind is known; its sectors start with the one at `unit`.
fn parse_track(text: &str, unit: u32) -> Option<ChdTrack> {
    let value = |name: &str| {
        let mut fields = text.trim_end_matches('\0').split_ascii_whitespace().filter_map(|f| f.split_once(':'));
        fields.find(|f| f.0 == name).map(|f| f.1)
    };
    let sectors = |name: &str| value(name).map_or(Some(0), |v| v.parse().ok().filter(|&n| n <= MOST_SECTORS));
    let kind = match value("TYPE")? {
        "AUDIO" => Kind::Audio,
        // What an .iso file becomes, which does not tell its mode: a PlayStation's disc has mode 2.
        "MODE1" | "MODE2_FORM1" => Kind::Data { mode: 2, bytes: 2048 },
        "MODE1_RAW" => Kind::Data { mode: 1, bytes: 2352 },
        "MODE2" | "MODE2_FORM_MIX" => Kind::Data { mode: 2, bytes: 2336 },
        "MODE2_RAW" => Kind::Data { mode: 2, bytes: 2352 },
        _ => return None,
    };
    let (count, pregap) = (sectors("FRAMES")?, sectors("PREGAP")?);
    let has_pregap = value("PGTYPE").is_some_and(|t| t.starts_with('V'));
    Some(ChdTrack {
        number: value("TRACK")?.parse().ok()?,
        kind,
        sectors: count,
        offset: u64::from(unit) * UNIT as u64,
        pregap,
        has_pregap,
        postgap: sectors("POSTGAP")?,
    })
    .filter(|_| !has_pregap || pregap <= count)
}

/// Bits, the highest one of each byte first; zeros after the end.
struct Bits<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn take(&mut self, count: u8) -> u64 {
        (0..count).fold(0, |n, _| {
            let bit = self.bytes.get(self.at / 8).map_or(0, |b| b >> (7 - self.at % 8) & 1);
            self.at += 1;
            n << 1 | u64::from(bit)
        })
    }
}

/// The code of the map's 16 symbols: the length, the code and the symbol of each.
struct Tree(Vec<(u8, u32, u8)>);

impl Tree {
    /// Reads the lengths, 4 bits each. A 1 is an escape: another 1 is that length, and any other
    /// length is that of as many symbols as the next 4 bits say, and 3 more. The codes follow from
    /// the lengths: the longest are the lowest, in the order of their symbols.
    fn read(bits: &mut Bits<'_>) -> Self {
        let mut lengths = Vec::new();
        while lengths.len() < 16 {
            let (length, count) = match bits.take(4) as u8 {
                1 => match bits.take(4) as u8 {
                    1 => (1, 1),
                    length => (length, bits.take(4) as usize + 3),
                },
                length => (length, 1),
            };
            lengths.extend(std::iter::repeat_n(length, count));
        }
        let mut codes = Vec::new();
        let mut code = 0;
        for length in (1..16).rev() {
            for (symbol, _) in lengths[..16].iter().enumerate().filter(|(_, l)| **l == length) {
                codes.push((length, code, symbol as u8));
                code += 1;
            }
            code >>= 1;
        }
        Self(codes)
    }

    fn symbol(&self, bits: &mut Bits<'_>) -> Option<u8> {
        let mut code = 0;
        (1..16).find_map(|length| {
            code = code << 1 | bits.take(1) as u32;
            self.0.iter().find(|c| (c.0, c.1) == (length, code)).map(|c| c.2)
        })
    }
}

/// The compressed map of a file, `None` if it is damaged. Before it, `head` has its size in 4
/// bytes, where the first hunk is in 6, its CRC in 2, and the bits that a hunk's size, a hunk's
/// number and a parent's unit take, a byte each.
///
/// The code of the map's symbols comes first, then the symbols: what each hunk is, or that the last
/// one goes on, for 3 hunks and as many more as the next symbol says (7), or for 19 and as many
/// more as the next two say (8). Then, for a hunk that a codec compressed (0 to 3), its size and its
/// CRC; for one that is not compressed (4), its CRC; for a copy of another (5), the number of that
/// one. The other of a copy may also be the last one's (9), or the one after that (10). The hunks
/// lie one after the other in the file.
///
/// The CRC is that of the map as 12 bytes for each hunk: what it is, its size in 3, where it is (or
/// the number of the other) in 6, and its CRC in 2.
fn read_map(head: &[u8], packed: &[u8], hunks: usize, hunk_size: usize, codecs: &[Codec]) -> Option<Vec<Hunk>> {
    let mut bits = Bits { bytes: packed, at: 0 };
    let tree = Tree::read(&mut bits);
    let mut kinds: Vec<u8> = Vec::with_capacity(hunks);
    let mut last = 0;
    while kinds.len() < hunks {
        let mut more = || tree.symbol(&mut bits).map(usize::from);
        let count = match more()? {
            7 => 3 + more()?,
            8 => 19 + more()? * 16 + more()?,
            kind => {
                last = kind as u8;
                1
            }
        };
        kinds.extend(std::iter::repeat_n(last, count.min(hunks - kinds.len())));
    }
    let mut map: Vec<Hunk> = Vec::with_capacity(hunks);
    let mut plain = Vec::with_capacity(hunks * 12);
    let mut offset = number(&head[4..10]);
    let mut other = 0;
    for kind in kinds {
        let (kind, size, place, crc, hunk) = match kind {
            0..=4 => {
                let size = if kind == 4 { hunk_size as u32 } else { bits.take(head[12].min(24)) as u32 };
                let (place, crc) = (offset, bits.take(16) as u16);
                offset += u64::from(size);
                let hunk = match kind {
                    4 => Hunk::Plain { offset: place, crc: Some(crc) },
                    _ => Hunk::Packed { codec: *codecs.get(usize::from(kind))?, offset: place, size, crc },
                };
                (kind, size, place, crc, hunk)
            }
            5 | 9 | 10 => {
                other = match kind {
                    5 => bits.take(head[13].min(32)),
                    9 => other,
                    _ => other + 1,
                };
                (5, 0, other, 0, *map.get(usize::try_from(other).ok()?)?)
            }
            _ => return None,
        };
        plain.push(kind);
        plain.extend(&size.to_be_bytes()[1..]);
        plain.extend(&place.to_be_bytes()[2..]);
        plain.extend(crc.to_be_bytes());
        map.push(hunk);
    }
    (u64::from(crc16(&plain)) == number(&head[10..12])).then_some(map)
}

/// CRC-16 with the polynomial $1021, from $FFFF on, of eight bytes at a time.
fn crc16(data: &[u8]) -> u16 {
    /// What a byte adds to the sum with as many bytes after it as the table's number.
    static TABLES: [[u16; 256]; 8] = {
        let mut tables = [[0; 256]; 8];
        let mut i = 0;
        while i < 256 {
            let mut v = (i as u16) << 8;
            let mut n = 0;
            while n < 8 {
                let mut bit = 0;
                while bit < 8 {
                    v = if v & 0x8000 != 0 { v << 1 ^ 0x1021 } else { v << 1 };
                    bit += 1;
                }
                tables[n][i] = v;
                n += 1;
            }
            i += 1;
        }
        tables
    };
    let of = |n: usize, byte: u8| TABLES[n][usize::from(byte)];
    let (blocks, rest) = data.as_chunks();
    let crc = blocks.iter().fold(0xFFFF, |crc: u16, &[a, b, c, d, e, f, g, h]| {
        let [high, low] = crc.to_be_bytes();
        let first = of(7, a ^ high) ^ of(6, b ^ low) ^ of(5, c) ^ of(4, d);
        first ^ of(3, e) ^ of(2, f) ^ of(1, g) ^ of(0, h)
    });
    rest.iter().fold(crc, |crc, &b| crc << 8 ^ of(0, (crc >> 8) as u8 ^ b))
}

/// Decompresses a hunk.
fn unpack(codec: Codec, packed: &[u8], out: &mut [u8]) -> io::Result<()> {
    let count = out.len() / UNIT;
    let mut sectors = vec![0; count * RAW_SECTOR];
    let mut subchannels = vec![0; count * SUBCHANNEL];
    let mut shortened: &[u8] = &[];
    if codec == Codec::Flac {
        let size = unpack_flac(packed, &mut sectors)?;
        inflate(Codec::Deflate, &packed[size..], &mut subchannels)?;
    } else {
        let short = || damaged("it is too short");
        let rest;
        (shortened, rest) = packed.split_at_checked(count.div_ceil(8)).ok_or_else(short)?;
        let (size, rest) = rest.split_at_checked(if out.len() < 1 << 16 { 2 } else { 3 }).ok_or_else(short)?;
        let (first, second) = rest.split_at_checked(number(size) as usize).ok_or_else(short)?;
        inflate(codec, first, &mut sectors)?;
        inflate(if codec == Codec::Lzma { Codec::Deflate } else { codec }, second, &mut subchannels)?;
    }
    let parts = sectors.chunks_exact(RAW_SECTOR).zip(subchannels.chunks_exact(SUBCHANNEL));
    for (i, (unit, (sector, subchannel))) in out.chunks_exact_mut(UNIT).zip(parts).enumerate() {
        unit[..RAW_SECTOR].copy_from_slice(sector);
        unit[RAW_SECTOR..].copy_from_slice(subchannel);
        if shortened.get(i / 8).is_some_and(|bits| bits >> (i % 8) & 1 != 0) {
            unit[..12].copy_from_slice(&SYNC);
            correct_errors(&mut unit[12..RAW_SECTOR]);
        }
    }
    Ok(())
}

fn inflate(codec: Codec, packed: &[u8], out: &mut [u8]) -> io::Result<()> {
    match codec {
        Codec::Lzma => {
            let (size, dictionary) = (out.len() as u64, out.len() as u32);
            lzma_rust2::LzmaReader::new_with_props(packed, size, LZMA_PROPERTIES, dictionary, None)?.read_exact(out)
        }
        Codec::Deflate => DeflateDecoder::new(packed).read_exact(out),
        Codec::Zstd => ruzstd::decoding::StreamingDecoder::new(packed).map_err(io::Error::other)?.read_exact(out),
        Codec::Flac => unpack_flac(packed, out).map(drop),
    }
}

/// Fills `out` with samples, big-endian; the size of the frames that had them.
fn unpack_flac(packed: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut input = Cursor::new(packed);
    let mut frames = claxon::frame::FrameReader::new(&mut input);
    let mut buffer = Vec::new();
    let mut samples = out.chunks_exact_mut(4);
    while samples.len() != 0 {
        let block = frames.read_next_or_eof(buffer).map_err(io::Error::other)?;
        let block = block.ok_or_else(|| damaged("it is too short"))?;
        if block.channels() != 2 {
            return Err(damaged("its sound is not stereo"));
        }
        for ((left, right), out) in block.stereo_samples().zip(&mut samples) {
            out[..2].copy_from_slice(&(left as i16).to_be_bytes());
            out[2..].copy_from_slice(&(right as i16).to_be_bytes());
        }
        buffer = block.into_buffer();
    }
    Ok(input.position() as usize)
}

/// Computes the error correction of a sector without its sync, as in ECMA-130, annex A: the 86
/// columns of 24 bytes (P), then the 52 diagonals of 43 (Q), get two bytes each. It takes the
/// header of a sector of mode 2 for zeros.
fn correct_errors(sector: &mut [u8]) {
    let header: [u8; 4] = sector[..4].try_into().expect("four bytes");
    if header[3] == 2 {
        sector[..4].fill(0);
    }
    // Pairs of bytes make two codes, one of the first bytes and one of the second.
    for i in 0..86 {
        let parity = parity((0..24).map(|k| sector[86 * k + i]));
        [sector[2064 + i], sector[2150 + i]] = parity;
    }
    for i in 0..52 {
        let parity = parity((0..43).map(|k| sector[(88 * k + 86 * (i / 2)) % 2236 + i % 2]));
        [sector[2236 + i], sector[2288 + i]] = parity;
    }
    sector[..4].copy_from_slice(&header);
}

/// The two bytes after `data` with which the sum of all is 0, and that of all, each times 2 to the
/// power of the number of bytes after it, too; in GF(2^8) with the polynomial $11D.
fn parity(data: impl Iterator<Item = u8>) -> [u8; 2] {
    const fn double(v: u8) -> u8 {
        v << 1 ^ if v & 0x80 != 0 { 0x1D } else { 0 }
    }
    /// What gives each byte when multiplied by 3.
    const THIRD: [u8; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < 256 {
            table[(i as u8 ^ double(i as u8)) as usize] = i as u8;
            i += 1;
        }
        table
    };
    let (sum, weighted) = data.fold((0, 0), |(sum, weighted), d| (sum ^ d, double(weighted) ^ d));
    let first = THIRD[usize::from(sum ^ double(double(weighted)))];
    [first, sum ^ first]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disc::{Disc, LEAD_IN, to_msf};
    use crate::testing::Rng;
    use std::path::{Path, PathBuf};

    /// What `chdman createcd -c <name>` made of the disc that [`write_disc`] writes; `cdfl` with
    /// `-c cdfl,cdzl`, `large` with `-c cdlz -hs 78336`.
    const FILES: [(&str, &[u8]); 5] = [
        ("cdlz", include_bytes!("../tests/chd/cdlz.chd")),
        ("cdzl", include_bytes!("../tests/chd/cdzl.chd")),
        ("cdzs", include_bytes!("../tests/chd/cdzs.chd")),
        ("cdfl", include_bytes!("../tests/chd/cdfl.chd")),
        ("large", include_bytes!("../tests/chd/large.chd")),
    ];

    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("okps-chd-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, data: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn checksums_are_those_of_one_bit_at_a_time() {
        let one_by_one = |data: &[u8]| {
            data.iter().fold(0xFFFF, |crc: u16, &b| {
                (0..8).fold(crc ^ u16::from(b) << 8, |v, _| if v & 0x8000 != 0 { v << 1 ^ 0x1021 } else { v << 1 })
            })
        };
        assert_eq!(crc16(b"123456789"), 0x29B1);
        let mut rng = Rng(1);
        let data: Vec<u8> = (0..300).map(|_| rng.next() as u8).collect();
        for len in 0..data.len() {
            assert_eq!(crc16(&data[..len]), one_by_one(&data[..len]), "{len} bytes");
        }
    }

    /// Sectors of data, every fifth without error correction, as those of XA's form 2 are.
    fn data() -> Vec<u8> {
        let sector = |i: u32| {
            let mut s = [0; RAW_SECTOR];
            s[..12].copy_from_slice(&SYNC);
            s[12..15].copy_from_slice(&to_msf(LEAD_IN + i));
            s[15..24].copy_from_slice(&[2, 0, 0, 8, 0, 0, 0, 8, 0]);
            (24..2076).for_each(|k| s[k] = (i as usize * 7 + k / 64) as u8);
            if i % 5 != 4 {
                correct_errors(&mut s[12..]);
            }
            s
        };
        (0..37).flat_map(sector).collect()
    }

    /// Sectors of audio: `silent` ones, then waves whose left and right differ.
    fn audio(silent: usize, count: usize) -> Vec<u8> {
        let wave = |i: usize, period: usize| (i % period).abs_diff(period / 2) as i16 * 100 - 5000;
        let sample = |i| [wave(i, 64).to_le_bytes(), wave(i, 32).to_le_bytes()].concat();
        let mut out = vec![0; silent * RAW_SECTOR];
        out.extend((0..(count - silent) * RAW_SECTOR / 4).flat_map(sample));
        out
    }

    fn write_disc(dir: &Dir) -> PathBuf {
        dir.file("1.bin", &data());
        dir.file("2.bin", &audio(29, 42));
        dir.file("3.bin", &audio(0, 13));
        let sheet = "FILE 1.bin BINARY\n TRACK 01 MODE2/2352\n INDEX 01 00:00:00\nFILE 2.bin BINARY\n TRACK 02 \
                     AUDIO\n INDEX 00 00:00:00\n INDEX 01 00:00:06\nFILE 3.bin BINARY\n TRACK 03 AUDIO\n PREGAP \
                     00:00:09\n INDEX 01 00:00:00\n";
        dir.file("disc.cue", sheet.as_bytes())
    }

    /// All that a disc tells: its tracks, and its sectors with whether they are data.
    type Contents = (Vec<(u8, u32, u32)>, Vec<(Option<bool>, [u8; RAW_SECTOR])>);

    fn contents(disc: &Disc) -> Contents {
        let sector = |n| {
            let mut raw = [0; RAW_SECTOR];
            (disc.read(n, &mut raw), raw)
        };
        (disc.tracks.iter().map(|t| (t.number, t.pause, t.start)).collect(), (0..disc.end + 2).map(sector).collect())
    }

    fn open(path: &Path) -> Result<Disc, String> {
        Disc::open(path).map_err(|e| e.to_string())
    }

    /// A file without compression, with this version, size of a unit, parent and tracks.
    fn plain(version: u32, unit: u32, parent: u8, tracks: &[&str], hunks: &[Option<u8>]) -> Vec<u8> {
        let size = 2 * UNIT;
        let mut out = b"MComprHD".to_vec();
        out.extend([124, version, 0, 0, 0, 0].map(u32::to_be_bytes).concat());
        out.extend([(hunks.len() * size) as u64, 124, 124 + 4 * hunks.len() as u64].map(u64::to_be_bytes).concat());
        out.extend([size as u32, unit].map(u32::to_be_bytes).concat());
        out.extend([[0; 20], [0; 20], [parent; 20]].concat());
        let mut place = 0;
        for hunk in hunks {
            place += u32::from(hunk.is_some());
            out.extend(if hunk.is_some() { place } else { 0 }.to_be_bytes());
        }
        for (i, track) in tracks.iter().enumerate() {
            let next = if i + 1 == tracks.len() { 0 } else { (out.len() + 16 + track.len()) as u64 };
            out.extend(if track.contains("PREGAP") { b"CHT2" } else { b"CHTR" });
            out.extend((1 << 24 | track.len() as u32).to_be_bytes());
            out.extend(next.to_be_bytes());
            out.extend(track.as_bytes());
        }
        assert!(out.len() <= size);
        out.resize(size, 0);
        hunks.iter().flatten().for_each(|&fill| out.resize(out.len() + size, fill));
        out
    }

    #[test]
    fn files_of_each_codec_hold_the_disc() {
        let dir = Dir::new("codecs");
        let original = open(&write_disc(&dir)).unwrap();
        let expected = contents(&original);
        assert_eq!(expected.0, [(1, 0, 150), (2, 187, 193), (3, 229, 238)]);
        for (name, file) in FILES {
            let path = dir.file("disc.chd", file);
            let chd = Chd::open(File::open(&path).unwrap()).unwrap();
            for &hunk in &chd.hunks.map {
                assert!(chd.hunks.load(hunk).is_ok(), "{name}: {hunk:?}");
            }
            let first = chd.hunks.map[0];
            let Hunk::Packed { offset, .. } = first else { panic!("{name}: {first:?}") };
            assert_eq!(file[offset as usize], 0b1110_1111, "{name}: chdman found the error correction right");
            let disc = open(&path).unwrap();
            assert!(contents(&disc) == expected, "{name}");
            assert_eq!(disc.sha1(), original.sha1(), "{name}");
        }
    }

    /// Waits until `is_so` for what was loaded of a file.
    fn wait_until(chd: &Chd, is_so: impl Fn(&Loaded) -> bool) {
        let mut loaded = chd.hunks.lock();
        while !is_so(&loaded) {
            let (now, waited) = chd.hunks.changed.wait_timeout(loaded, std::time::Duration::from_secs(60)).unwrap();
            assert!(!waited.timed_out(), "{:?}, {:?} wanted, {:?} being loaded", now.next, now.file, now.loading);
            loaded = now;
        }
    }

    impl Chd {
        /// The hunks that are kept once all that is wanted is loaded, in their order.
        pub(crate) fn when_loaded(&self) -> Vec<usize> {
            let wanted = |loaded: &Loaded| loaded.next.clone().chain(loaded.file.clone());
            wait_until(self, |loaded| loaded.loading.is_none() && wanted(loaded).all(|n| loaded.has(n)));
            let mut kept: Vec<usize> = self.hunks.lock().kept.iter().map(|k| k.0).collect();
            kept.sort_unstable();
            kept
        }
    }

    #[test]
    fn hunks_that_are_read_next_are_loaded_meanwhile() {
        let dir = Dir::new("next");
        for (name, file) in FILES {
            let chd = Chd::open(File::open(dir.file("disc.chd", file)).unwrap()).unwrap();
            let (hunks, size) = (chd.hunks.map.len(), chd.hunks.size);
            assert_eq!(chd.hunks.lock().thread, Thread::None);
            for n in 0..hunks {
                chd.prepare((n * size + size / 2) as u64);
                let next = n..hunks.min(n + NEXT);
                wait_until(&chd, |loaded| next.clone().all(|n| loaded.kept.iter().any(|k| k.0 == n)));
                for (n, data) in &chd.hunks.lock().kept {
                    assert!(*data == chd.hunks.load(chd.hunks.map[*n]).unwrap(), "{name}, hunk {n}");
                }
            }
            // The thread ends with the file.
            let shared = chd.hunks.clone();
            drop(chd);
            let start = std::time::Instant::now();
            while Arc::strong_count(&shared) > 1 {
                assert!(start.elapsed().as_secs() < 60, "{name}: the thread goes on");
                std::thread::yield_now();
            }
        }
    }

    /// What the drive reads next comes before a file, which stays wanted, and all of it is kept.
    #[test]
    fn files_are_loaded_beside_what_the_drive_reads() {
        let mut loaded = Loaded { kept: vec![(2, vec![]), (7, vec![])], next: 7..9, file: 1..4, ..Loaded::default() };
        let taken: Vec<usize> = std::iter::from_fn(|| loaded.take_wanted()).collect();
        assert_eq!(taken, [8, 1, 3]);

        let dir = Dir::new("file");
        for (name, file) in FILES {
            let chd = Chd::open(File::open(dir.file("disc.chd", file)).unwrap()).unwrap();
            let (hunks, size) = (chd.hunks.map.len(), chd.hunks.size as u64);
            assert!(hunks > KEPT || name == "large", "{name}: {hunks} hunks");
            chd.prepare_file(1..chd.len() - size);
            // Each of them replaces the one before, but not the file.
            for n in 0..hunks as u64 {
                chd.prepare(n * size);
            }
            assert_eq!(chd.when_loaded(), (0..hunks).collect::<Vec<_>>(), "{name}");
        }
    }

    #[test]
    fn a_file_whose_reader_panicked_is_closed_without_another_panic() {
        let dir = Dir::new("panicked");
        let chd = Chd::open(File::open(dir.file("disc.chd", FILES[0].1)).unwrap()).unwrap();
        chd.prepare(0);
        let shared = chd.hunks.clone();
        let panicked = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let _loaded = chd.hunks.lock();
            panic!("a reader's");
        }));
        assert!(panicked.is_err() && shared.loaded.is_poisoned());
        drop(chd);
        assert_eq!(shared.loaded.lock().unwrap_or_else(PoisonError::into_inner).thread, Thread::Ended);
    }

    /// Whatever is loaded meanwhile, and whoever else reads, a read gives what the file has.
    #[test]
    fn reads_are_alike_beside_the_thread() {
        let dir = Dir::new("beside");
        for (name, file) in FILES {
            let mut damaged = file.to_vec();
            let middle = file.len() / 2;
            damaged[middle] ^= 1;
            for (n, file) in [file, &damaged].into_iter().enumerate() {
                let path = dir.file(&format!("{n}.chd"), file);
                let Ok(disc) = open(&path) else { continue };
                let whole = contents(&disc).1;
                let disc = open(&path).unwrap();
                std::thread::scope(|scope| {
                    for seed in 1..4 {
                        let (disc, whole) = (&disc, &whole);
                        scope.spawn(move || {
                            let mut random = crate::testing::Rng(seed);
                            for _ in 0..60 {
                                let from = random.next() as usize % whole.len();
                                for (sector, expected) in whole.iter().enumerate().skip(from).take(12) {
                                    let mut raw = [0; RAW_SECTOR];
                                    let kind = disc.read(sector as u32, &mut raw);
                                    assert!((kind, raw) == *expected, "{name}, sector {sector}");
                                    if !random.next().is_multiple_of(4) {
                                        disc.prepare(sector as u32 + 1);
                                    }
                                }
                            }
                        });
                    }
                });
            }
        }
    }

    /// Sectors are read alike from a file that has only the parts that [`Disc::parts`] gives for them.
    #[test]
    fn the_parts_of_a_file_have_all_that_their_sectors_need() {
        let dir = Dir::new("parts");
        for (name, file) in FILES {
            let whole = contents(&open(&dir.file("whole.chd", file)).unwrap()).1;
            let mut least = file.len() as u64;
            for from in (0..whole.len()).step_by(7) {
                let sectors = from..(from + 9).min(whole.len());
                let path = dir.file("part.chd", file);
                let disc = open(&path).unwrap();
                let mut kept = vec![0xFF; file.len()];
                let mut size = 0;
                for (_, part) in disc.parts(sectors.start as u32..sectors.end as u32) {
                    size += part.end - part.start;
                    let part = part.start as usize..part.end as usize;
                    kept[part.clone()].copy_from_slice(&file[part]);
                }
                least = least.min(size);
                std::fs::write(&path, kept).unwrap();
                for n in sectors {
                    let mut raw = [0; RAW_SECTOR];
                    assert!((disc.read(n as u32, &mut raw), raw) == whole[n], "{name}, sector {n}");
                }
            }
            assert!(least < file.len() as u64 / 2, "{name}: {least} of {} bytes", file.len());
        }
    }

    #[test]
    fn files_without_compression_and_tracks_without_all_their_bytes() {
        let dir = Dir::new("plain");
        let tracks = [
            "TRACK:1 TYPE:MODE1 SUBTYPE:NONE FRAMES:3\0",
            "TRACK:2 TYPE:MODE2 SUBTYPE:NONE FRAMES:2 PREGAP:0 PGTYPE:MODE1 PGSUB:NONE POSTGAP:5\0",
            "TRACK:3 TYPE:AUDIO SUBTYPE:NONE FRAMES:4 PREGAP:2 PGTYPE:VAUDIO PGSUB:NONE POSTGAP:0\0",
        ];
        let file = plain(5, UNIT as u32, 0, &tracks, &[Some(1), None, Some(3), None, None, Some(6)]);
        let disc = open(&dir.file("a.chd", &file)).unwrap();
        let (places, sectors) = contents(&disc);
        assert_eq!((places, disc.end), (vec![(1, 0, 150), (2, 153, 153), (3, 160, 162)], 164));
        let at = |n: usize, byte: usize| (sectors[n].0, sectors[n].1[byte]);
        assert_eq!([at(150, 24), at(150, 15), at(150, 2072)], [1, 2, 0].map(|v| (Some(true), v)));
        assert_eq!(at(152, 24), (Some(true), 0), "a hunk of zeros");
        assert_eq!([at(153, 16), at(154, 2351)], [(Some(true), 3); 2]);
        assert_eq!([at(157, 100), at(161, 100), at(163, 100)], [(Some(true), 0), (Some(false), 0), (Some(false), 6)]);
    }

    #[test]
    fn what_cannot_be_read_is_told() {
        let dir = Dir::new("errors");
        let error = |file: &[u8]| open(&dir.file("a.chd", file)).unwrap_err();
        let track = ["TRACK:1 TYPE:MODE2_RAW SUBTYPE:NONE FRAMES:4\0"];
        let unit = UNIT as u32;
        let hunks = [None; 2];
        assert!(open(&dir.file("a.chd", &plain(5, unit, 0, &track, &hunks))).is_ok());
        let mut codec = FILES[0].1.to_vec();
        codec[16..20].copy_from_slice(b"huff");
        for (file, why) in [
            (b"RIFF".to_vec(), "no CHD"),
            (plain(4, unit, 0, &track, &hunks), "version 4"),
            (plain(5, 2048, 0, &track, &hunks), "else than a CD"),
            (plain(5, unit, 1, &track, &hunks), "parent"),
            (plain(5, unit, 0, &[], &[]), "no tracks"),
            (plain(5, unit, 0, &["TRACK:1 TYPE:MODE2_FORM2 FRAMES:4"], &hunks), "MODE2_FORM2"),
            (plain(5, unit, 0, &["TRACK:1 TYPE:AUDIO FRAMES:5"], &hunks), "longer"),
            (codec, "`huff`"),
            (FILES[0].1[..FILES[0].1.len() - 1].to_vec(), "too early"),
        ] {
            let error = error(&file);
            assert!(error.contains(why), "{error}, not {why}");
        }
    }

    /// Damaged files give an error or zeros, and what is not damaged stays.
    #[test]
    fn damaged_files_are_survived() {
        let dir = Dir::new("damaged");
        let mut random = crate::testing::Rng(1);
        for (name, file) in FILES {
            let whole = contents(&open(&dir.file("whole.chd", file)).unwrap());
            for n in 0..60 {
                let mut file = file.to_vec();
                // The header and the tracks, or anything.
                let range = if n % 3 == 0 { 420 } else { file.len() };
                let at = random.next() as usize % range;
                file[at] ^= 1 << (random.next() % 8);
                let Ok(disc) = open(&dir.file("damaged.chd", &file)) else { continue };
                let read = contents(&disc);
                if read.0 == whole.0 && at >= 420 {
                    let differ = read.1.iter().zip(&whole.1).filter(|(a, b)| a != b);
                    let is_zeros = |s: &[u8]| s[16..].iter().all(|&b| b == 0) || s[24..].iter().all(|&b| b == 0);
                    assert!(differ.clone().all(|(a, _)| is_zeros(&a.1)), "{name}, byte {at}");
                }
            }
        }
    }
}
