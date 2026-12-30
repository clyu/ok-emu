//! The kernel's functions for files, on discs and memory cards.
//!
//! Cards are read and written a frame at a time ([`super::cards`]). Functions that work in the background have an event
//! delivered with each of their frames, and are refused while the card still works; those that wait have the card do
//! what the original's do, and then what the program sees of it at once.
//!
//! The original reads discs a part at a time, and has the drive go there and pause for each. It has the directories'
//! places in memory, and one directory; a function that looks for a file in another reads that first.

use std::sync::Arc;

use ok_disc::{Disc, DiscFile, LEAD_IN};

use super::cards::{DONE, FRAME_WITHOUT_USE, NEW, TIMEOUT, Work, command, status};
use super::kernel::at;
use super::{Again, DEVICE_SIZE, FILE_SIZE, Go, Kernel, Return, Then, var};
use crate::exe::HEADER;
use crate::gpu::timing::CPU_CLOCK;
use crate::memcard::{FRAME, MemoryCard};

/// Cycles that a drive at double speed takes for a sector,
pub const SECTOR: u64 = CPU_CLOCK / 150;
/// that reading a part of the disc takes beside its sectors and the way there: the original goes there first, then
/// has the drive read from there on, which seeks again, and waits for it to pause;
pub const READ: u64 = 1_771_500;
/// that a function takes to look for a file, with a question for the drive's status if it has nothing to read;
pub const SEARCH: u64 = 34_500;
pub const STATUS: u64 = 36_500;
/// and that starting the drive takes, most of which is a wait that nothing ends sooner.
const START: u64 = 19_050_000;
/// The volume's descriptor and the table of the directories' places, which is somewhere behind it. Both are read when
/// the current directory changes and for each search.
const VOLUME: [(u32, u32); 2] = [(LEAD_IN + 16, 2048), (LEAD_IN + 18, 2048)];
/// The most sectors that a function reads at once and that are loaded ahead: those of a program that fills
/// RAM, with its header.
pub const AHEAD: u32 = crate::arena::RAM_SIZE as u32 / 2048 + 1;

const NONE: u32 = u32::MAX;

/// Instructions from ROM and other cycles of functions for files of cards: what one takes that opens a file, beside
/// the search for it, and what more if it is there;
const OPENS: (u32, i32) = (225, 2461);
const OPENS_FOUND: (u32, i32) = (5, 53);
const CLOSES: (u32, i32) = (76, 1094);
/// what one takes that starts to read and to write, that finds the card at work, and behind the end of the file;
const STARTS_READING: (u32, i32) = (387, 3276);
const STARTS_WRITING: (u32, i32) = (391, 3288);
const FINDS_BUSY: (u32, i32) = (35, 633);
const FINDS_END: (u32, i32) = (104, 1745);
/// what one takes that goes on with a search, beside that, what more if there is a file, and for each character of
/// its name;
const GOES_ON: (u32, i32) = (138, 1416);
const GOES_ON_FOUND: (u32, i32) = (31, 76);
const NAMES: (u32, i32) = (13, 20);
/// what a search takes that starts, beside the first file, what _bu_init and format do at last, and a function that waited
/// for a file's frames to be read;
const LOOKS_FIRST: (u32, i32) = (250, 2800);
const LEARNS: (u32, i32) = (2250, 2300);
const FORMATS: (u32, i32) = (127, 2800);
const HAS_READ: (u32, i32) = (174, 3100);
/// and what the search takes for a block without the start of a file, for one with it, for each character of its name,
/// and for each that is as in the name that is looked for, up to the first that is not.
const BLOCK: (u32, i32) = (15, 28);
const ENTRY: (u32, i32) = (46, 40);
const CHARACTER: (u32, i32) = (4, 4);
const SAME: (u32, i32) = (10, 8);

/// Blocks of a memory card that files can have, and the frames of one.
const BLOCKS: usize = 15;
const BLOCK_FRAMES: u32 = 64;
/// The frames that tell what is on a card: the header, the directory and the list of bad frames.
pub const DIRECTORY_FRAMES: u32 = 36;

/// Bits of the mode that a file is opened with.
mod mode {
    pub const CREATE: u32 = 1 << 9;
    pub const BACKGROUND: u32 = 1 << 15;
}

/// Numbers of errors.
mod error {
    pub const NOT_FOUND: u32 = 0x02;
    pub const HANDLE: u32 = 0x09;
    pub const GENERAL: u32 = 0x10;
    pub const EXISTS: u32 = 0x11;
    pub const DEVICES: u32 = 0x12;
    pub const DEVICE: u32 = 0x13;
    pub const POSITION: u32 = 0x16;
    pub const HANDLES: u32 = 0x18;
    pub const BLOCKS: u32 = 0x1C;
}

/// The error before any.
pub const NO_FILE: u32 = error::HANDLE;

/// Fields of a file's control block.
mod fcb {
    pub const MODE: u32 = 0x00;
    pub const PORT: u32 = 0x04;
    pub const POSITION: u32 = 0x10;
    pub const FLAGS: u32 = 0x14;
    pub const ERROR: u32 = 0x18;
    pub const DEVICE: u32 = 0x1C;
    pub const SIZE: u32 = 0x20;
    pub const START: u32 = 0x24;
    pub const NUMBER: u32 = 0x28;
}

/// What the devices are, as the kernel prints it.
const DEVICES: &str = "\ttty:\tCONSOLE\n\tcdrom:\tCD-ROM\n\tbu:\tMEMORY CARD\n";

/// In place of the spec that tells how work of a card went, that it was at other work.
const BUSY: u32 = 0;
/// The class of the drive's events.
const CD: u32 = 0xF000_0003;

/// The devices, in the order of their control blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Device {
    Tty,
    Disc,
    /// With the port, 10h for the second slot.
    Card(u32),
}

/// A path without its device and the directories' first separator.
pub fn without_device(path: &str) -> &str {
    path.split_once(':').map_or(path, |(_, rest)| rest).trim_start_matches(['\\', '/'])
}

/// Whether the file `name` fits `pattern`: `?` stands for any character, `*` for the rest.
fn fits(pattern: &str, name: &str) -> bool {
    let mut name = name.bytes();
    for p in pattern.bytes() {
        match (p, name.next()) {
            (b'*', _) => return true,
            (b'?', _) => {}
            (p, Some(c)) if p.eq_ignore_ascii_case(&c) => {}
            _ => return false,
        }
    }
    name.next().is_none()
}

/// A directory of a disc.
struct DiscDirectory {
    /// The first sectors and the sizes of itself and of the one that it is in,
    place: (u32, u32),
    parent: (u32, u32),
    files: Vec<DiscFile>,
}

/// A file on a disc, by its first sector and its size.
pub(super) type Place = (Arc<Disc>, (u32, u32));

/// Where a search for a file on a disc came to: its directory, and the file if it is there.
pub(super) struct Search {
    disc: Arc<Disc>,
    pub directory: (u32, u32),
    file: Option<(u32, u32)>,
}

impl DiscDirectory {
    /// The names and places of what is in it, as the search for files tells them: its parent is the first.
    fn entries(self) -> impl Iterator<Item = (String, (u32, u32))> {
        let files = self.files.into_iter().map(|f| {
            let name = if f.is_directory { f.name } else { format!("{};1", f.name) };
            (name, (f.sector, f.size))
        });
        [("\u{1}".to_owned(), self.parent)].into_iter().chain(files)
    }
}

/// Files on memory cards.
impl MemoryCard {
    fn frame(&self, n: usize) -> &[u8] {
        &self.data[n * FRAME..][..FRAME]
    }

    pub(super) fn is_formatted(&self) -> bool {
        self.data.starts_with(b"MC")
    }

    /// Changes the directory's frame of `block`, 0 for the first.
    fn change_entry(&mut self, block: usize, change: impl FnOnce(&mut [u8; FRAME])) {
        let mut frame: [u8; FRAME] = self.frame(block + 1).try_into().expect("a frame");
        change(&mut frame);
        frame[FRAME - 1] = frame[..FRAME - 1].iter().fold(0, |sum, b| sum ^ b);
        self.write_frame(block + 1, &frame);
    }

    fn name_of(&self, block: usize) -> String {
        self.frame(block + 1)[0xA..0x1F].iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect()
    }

    fn size_of(&self, block: usize) -> u32 {
        u32::from_le_bytes(self.frame(block + 1)[4..8].try_into().expect("four bytes"))
    }

    /// The first blocks of the files, or of those that were erased.
    fn files(&self, erased: bool) -> impl Iterator<Item = usize> + '_ {
        let state = if erased { 0xA1 } else { 0x51 };
        (0..if self.is_formatted() { BLOCKS } else { 0 }).filter(move |&b| self.frame(b + 1)[0] == state)
    }

    fn find(&self, pattern: &str, erased: bool) -> Option<usize> {
        self.files(erased).find(|&b| fits(pattern, &self.name_of(b)))
    }

    /// The blocks of the file that starts with `first`.
    fn chain(&self, first: usize) -> Vec<usize> {
        let mut blocks = vec![first];
        while let Some(&last) = blocks.last() {
            let next = u16::from_le_bytes([self.frame(last + 1)[8], self.frame(last + 1)[9]]);
            if usize::from(next) >= BLOCKS || blocks.len() == BLOCKS {
                break;
            }
            blocks.push(next.into());
        }
        blocks
    }

    /// The number of a frame of the file that starts with block `first`, unless it has none there.
    pub(super) fn frame_of_file(&self, first: u32, frame: u32) -> Option<u32> {
        let blocks = self.chain(first as usize);
        let block = *blocks.get((frame / BLOCK_FRAMES) as usize)? as u32;
        Some((block + 1) * BLOCK_FRAMES + frame % BLOCK_FRAMES)
    }

    fn free_blocks(&self) -> impl Iterator<Item = usize> + '_ {
        (0..BLOCKS).filter(|&b| self.frame(b + 1)[0] & 0xF0 == 0xA0)
    }

    /// Makes a file. One of no blocks has one that is not of its size.
    fn create(&mut self, name: &str, blocks: usize) -> Option<usize> {
        let free: Vec<usize> = self.free_blocks().take(blocks.max(1)).collect();
        if free.len() < blocks.max(1) {
            return None;
        }
        for (i, &block) in free.iter().enumerate() {
            self.change_entry(block, |frame| {
                frame.fill(0);
                frame[0] = if i == 0 {
                    0x51
                } else if i + 1 == free.len() {
                    0x53
                } else {
                    0x52
                };
                let next = free.get(i + 1).map_or(0xFFFF, |&n| n as u16);
                frame[8..10].copy_from_slice(&next.to_le_bytes());
                if i == 0 {
                    frame[4..8].copy_from_slice(&(blocks as u32 * 0x2000).to_le_bytes());
                    for (to, c) in frame[0xA..0x1E].iter_mut().zip(name.bytes()) {
                        *to = c;
                    }
                }
            });
        }
        Some(free[0])
    }

    /// Erases a file, or brings one back.
    fn set_erased(&mut self, first: usize, erased: bool) {
        for block in self.chain(first) {
            self.change_entry(block, |frame| frame[0] = frame[0] & 0xF | if erased { 0xA0 } else { 0x50 });
        }
    }
}

impl Kernel<'_> {
    pub(super) fn install_devices(&mut self) {
        let devices = [("tty", "CONSOLE", 1, 1), ("cdrom", "CD-ROM", 0x14, 0x800), ("bu", "MEMORY CARD", 0x14, 0x80)];
        for (i, (name, long_name, flags, sector)) in devices.into_iter().enumerate() {
            let i = i as u32;
            let (name_at, device) = (var::NAMES + 32 * i, var::DEVICES + DEVICE_SIZE * i);
            self.set_bytes(name_at, name.as_bytes());
            self.set_bytes(name_at + 16, long_name.as_bytes());
            // Its functions are none that a program could call: they do nothing.
            let nothing = self.board.ram_word(at::TABLES[0] + 4 * 0x57);
            for (field, v) in [name_at, flags, sector, name_at + 16].into_iter().chain([nothing; 16]).enumerate() {
                self.set_word(device + 4 * field as u32, v);
            }
        }
        for (table, first, size) in [(at::DCB, var::DEVICES, 10 * DEVICE_SIZE), (at::FCB, var::FILES, 16 * FILE_SIZE)] {
            self.set_word(table, first);
            self.set_word(table + 4, size);
        }
        for n in 0..16 {
            self.set_word(var::FILES + n * FILE_SIZE + fcb::NUMBER, n);
        }
        for n in 0..2 {
            let file = var::FILES + n * FILE_SIZE;
            self.set_word(file + fcb::MODE, 1 + n);
            self.set_word(file + fcb::FLAGS, 1);
            self.set_word(file + fcb::DEVICE, var::DEVICES);
        }
        for slot in 0..2 {
            self.set_word(var::CARD_STATUS + 4 * slot, status::READY);
        }
    }

    pub(super) fn file_function(&mut self, n: u32, [a0, a1, a2]: [u32; 3]) -> Then {
        match n {
            0x132 => self.open(a0, a1),
            0x133 => self.seek(a0, a1, a2),
            0x134 => self.transfer(a0, a1, a2, false),
            0x135 => self.transfer(a0, a1, a2, true),
            0x136 => match self.file(a0) {
                Some(file) => {
                    if self.word(file + fcb::DEVICE) == var::DEVICES + 2 * DEVICE_SIZE {
                        self.start_card_function();
                        self.takes_all(CLOSES);
                    }
                    self.set_word(file + fcb::MODE, 0);
                    Return(a0)
                }
                None => self.leave_error(error::HANDLE, NONE),
            },
            0x137 => match self.file(a0) {
                Some(_) => Return(1),
                None => self.leave_error(error::HANDLE, NONE),
            },
            0x139 | 0x13B => Return(0),
            0x13A => self.leave_error(error::GENERAL, NONE),
            0x140 => {
                let path = self.text(a0);
                match self.device(&path) {
                    Some(Device::Disc) => {
                        if let Some(disc) = self.board.cdrom.disc().cloned()
                            && self.is_reading_volume(&disc, None, SEARCH)
                        {
                            return Again;
                        }
                        let directory = path.split_once(':').map_or("", |(_, rest)| rest);
                        // One that is not from the root on finds no file, which its second separator tells.
                        let directory = match directory.strip_prefix('\\') {
                            None if !directory.is_empty() => format!("\\{directory}"),
                            rest => rest.unwrap_or_default().to_owned(),
                        };
                        self.set_bytes(var::DIRECTORY, &directory.bytes().take(0x7F).chain([0]).collect::<Vec<_>>());
                        self.leave_error(0, 0)
                    }
                    Some(Device::Card(_)) => Return(0),
                    Some(Device::Tty) => Return(1),
                    None => self.no_device(&path, 0),
                }
            }
            0x142 => self.first_file(a0, a1),
            0x143 => self.next_file(a0),
            0x141 | 0x144..=0x146 => self.change_files(n, a0, a1),
            0x154 => Return(self.word(var::ERROR)),
            0x155 => match self.file(a0) {
                Some(file) => Return(self.word(file + fcb::ERROR)),
                None => Return(NONE),
            },
            0x149 => {
                self.print(DEVICES);
                Go
            }
            0x159 => {
                let path = self.text(a0);
                match self.device(&path) {
                    Some(Device::Tty | Device::Disc) => self.leave_error(0, 1),
                    Some(Device::Card(_)) => self.leave_error(0, 0),
                    None => self.no_device(&path, 0),
                }
            }
            // ---------------------------------------------- memory cards
            0x55 | 0x70 => self.start_files(),
            0xAB => self.card_command(a0, Work::new(command::ASK, 0, 1).told()),
            0x14D => self.card_command(a0, Work::new(command::ASK, 0, 1)),
            0xAC => self.card_command(a0, Work::new(command::READ | command::DIRECTORY, 0, DIRECTORY_FRAMES).told()),
            0xAF => {
                let work = Work::new(command::WRITE | command::NEW_TOO, FRAME_WITHOUT_USE, 1);
                self.card_command(a0, work.told())
            }
            0x14E | 0x14F => {
                if a1 > 0x400 || self.card_works(a0) || self.word(var::NO_CARDS) != 0 {
                    return Return(0);
                }
                let new_too = if self.word(var::NEW_CARD) != 0 { command::NEW_TOO } else { 0 };
                self.set_word(var::NEW_CARD, 0);
                let kind = if n == 0x14E { command::WRITE } else { command::READ };
                self.card_command(a0, Work::new(kind | new_too, a1, 1).at(a2))
            }
            0x150 => {
                self.set_word(var::NEW_CARD, 1);
                Go
            }
            0x158 => Return(self.word(var::CARD_PORT)),
            0x15D if self.card_works(a0 << 4) => Again,
            0x15C | 0x15D => Return(self.word(var::CARD_STATUS + 4 * (a0 & 1))),
            0x21A => {
                self.set_word(var::FIND_DELETED, a0);
                Go
            }
            0x21D => Return(self.word(var::FIND_DELETED)),
            // ---------------------------------------------- the disc without files
            0x54 | 0x71 => {
                let Some(disc) = self.board.cdrom.disc().cloned() else { return Return(0) };
                if self.is_reading_volume(&disc, None, START) { Again } else { Return(1) }
            }
            0xA4 => {
                // The path has no device, but the whole name.
                let path = self.text(a0);
                let search = match path.ends_with(";1") && !path.contains(':') {
                    true => self.disc_file(&format!("cdrom:{path}")),
                    false => None,
                };
                if self.is_searching(search.as_ref(), &[]) {
                    return Again;
                }
                Return(search.and_then(|search| search.file).map_or(0, |place| place.0 - LEAD_IN))
            }
            0xA5 | 0x7E => {
                // CdReadSector(count, sector, buffer), CdAsyncReadSector(count, buffer, mode).
                let (count, sector, to) =
                    if n == 0xA5 { (a0, a1.wrapping_add(LEAD_IN), a2) } else { (a0, self.word(var::CD_SECTOR), a1) };
                let Some(disc) = self.board.cdrom.disc().cloned() else {
                    return Return(if n == 0xA5 { NONE } else { 0 });
                };
                let sectors = count.min(0x1000);
                let part = (sector, 2048 * sectors);
                if self.is_reading(&disc, part, &[part], 0) {
                    return Again;
                }
                for i in 0..sectors {
                    if let Some(data) = disc.read_data(sector.wrapping_add(i)) {
                        self.set_bytes(to.wrapping_add(2048 * i), &data);
                    }
                }
                if n == 0xA5 {
                    return Return(count);
                }
                self.post(CD, 0x20);
                Return(1)
            }
            0x78 => {
                let [minute, second, frame] = [0, 1, 2].map(|i| ok_disc::from_bcd(self.byte(a0 + i)).unwrap_or(0));
                self.set_word(var::CD_SECTOR, (60 * minute + second) * 75 + frame);
                self.post(CD, 0x20);
                Return(1)
            }
            0x7C => {
                let status = self.drive_status();
                self.set_byte(a0, status);
                self.post(CD, 0x20);
                Return(1)
            }
            0x81 => {
                self.post(CD, 0x20);
                Return(1)
            }
            0xA6 => Return(self.drive_status().into()),
            0x94 => {
                self.set_word(a0, 0);
                self.set_word(a1, 0);
                Go
            }
            _ => Return(0),
        }
    }

    /// Returns `v` and leaves `error`, 0 for none, to be asked for.
    fn leave_error(&mut self, error: u32, v: u32) -> Then {
        self.set_word(var::ERROR, error);
        Return(v)
    }

    fn drive_status(&self) -> u8 {
        self.board.cdrom.view().status
    }

    /// The device that a path names; those of discs have the port number for nothing.
    fn device(&self, path: &str) -> Option<Device> {
        // The name itself may end like a number, as that of cards does not.
        let (name, port) = match path.split_once(':') {
            Some((name, _)) => name.split_at(name.trim_end_matches(|c: char| c.is_ascii_hexdigit()).len()),
            None => (path, ""),
        };
        let port = u32::from_str_radix(port, 16).unwrap_or(0);
        match name {
            "cdrom" => Some(Device::Disc),
            "bu" => Some(Device::Card(port)),
            "tty" => Some(Device::Tty),
            _ => None,
        }
    }

    /// Fails with `v`, as there is no such device as that of `path`.
    pub(super) fn no_device(&mut self, path: &str, v: u32) -> Then {
        let name = path.split_once(':').map_or(path, |(name, _)| name);
        self.print(&format!("{name} is not known device\nKnown devices are:\n{DEVICES}"));
        self.leave_error(error::DEVICE, v)
    }

    /// Has the card in `port` do something in the background, unless it still works: whether it does it.
    fn card_command(&mut self, port: u32, work: Work) -> Then {
        if self.card_works(port) || self.word(var::NO_CARDS) != 0 {
            return Return(0);
        }
        self.start_work(port, work);
        Return(1)
    }

    pub(super) fn waits_for_fields(&mut self, fields: u32) -> bool {
        let field = CPU_CLOCK as f64 / self.board.gpu.video.frame_rate();
        self.busy((f64::from(fields) * field) as u64)
    }

    /// Whether InitCARD is still to come. What a program asks of a card's files until then fails, after some time.
    fn has_no_cards(&mut self) -> bool {
        let has_none = self.word(var::NO_CARDS) != 0;
        if has_none {
            self.takes(0, 66_000);
        }
        has_none
    }

    /// _bu_init(): reads what is on the cards.
    fn start_files(&mut self) -> Then {
        if self.has_no_cards() {
            self.takes(6260, 18_000);
            return Return(0);
        }
        if self.is_busy() {
            return Again;
        }
        self.start_card_function();
        // It does one after the other.
        for slot in self.word(var::CARD_SLOT)..2 {
            let mut works = vec![Work::new(command::READ | command::NEW_TOO, 0, 1)];
            if self.card(slot << 4).is_some_and(|card| card.is_formatted()) {
                works.extend(Self::works_to_load());
            }
            self.set_word(var::CARD_SLOT, slot);
            let Some(result) = self.wait_for_works(slot << 4, &works, true) else { return Again };
            if result == DONE
                && works.len() > 1
                && let Some(card) = self.card(slot << 4)
            {
                // It was written, unless the function had to go without.
                let frame: [u8; FRAME] = card.frame(0).try_into().expect("a frame");
                if card.is_new() || card.frame(FRAME_WITHOUT_USE as usize) != frame {
                    card.write_frame(FRAME_WITHOUT_USE as usize, &frame);
                }
            }
        }
        self.set_word(var::CARD_SLOT, 0);
        self.takes_all(LEARNS);
        Return(0)
    }

    /// The directory on the disc that a path is in, with its parent's place, its own and what it has, and the rest
    /// of the path. Only `\` separates directories, and they go from the root on.
    fn disc_directory(&mut self, path: &str) -> Option<(Arc<Disc>, DiscDirectory, String)> {
        let path = path.split_once(':').map_or("", |(_, rest)| rest);
        let current = self.text(var::DIRECTORY);
        let whole = match path.strip_prefix('\\') {
            Some(rest) => rest.to_owned(),
            None if current.is_empty() => path.to_owned(),
            None => format!("{current}\\{path}"),
        };
        let (directories, name) = whole.rsplit_once('\\').unwrap_or(("", &whole));
        let disc = self.board.cdrom.disc()?.clone();
        let root = disc.find_file("")?;
        let mut directory = DiscDirectory { place: root, parent: root, files: disc.directory(root) };
        if !directories.is_empty() {
            for part in directories.split('\\') {
                let found = directory.files.iter().find(|f| f.is_directory && f.name.eq_ignore_ascii_case(part))?;
                let place = (found.sector, found.size);
                directory = DiscDirectory { place, parent: directory.place, files: disc.directory(place) };
            }
        }
        Some((disc, directory, name.to_owned()))
    }

    /// The search for the file on the disc at `path`, if there are the disc and the directory.
    pub(super) fn disc_file(&mut self, path: &str) -> Option<Search> {
        let (disc, directory, name) = self.disc_directory(path)?;
        // All files are of the first version, which a path may leave out.
        let name = name.strip_suffix(";1").unwrap_or(&name);
        let file = directory.files.iter().find(|f| !f.is_directory && f.name.eq_ignore_ascii_case(name));
        Some(Search { disc, directory: directory.place, file: file.map(|f| (f.sector, f.size)) })
    }

    /// Whether the search for a file is still under way, and the reading of `parts` of it that follows.
    fn is_searching(&mut self, search: Option<&Search>, parts: &[(u32, u32)]) -> bool {
        let Some(search) = search else { return self.busy(SEARCH + STATUS) };
        let directory = (search.directory.0, 2048);
        let has = self.word(var::DIRECTORY_READ) == directory.0;
        // The parts come one after another.
        let file = parts.first().map_or((0, 0), |part| (part.0, parts.iter().map(|part| part.1).sum()));
        let parts: Vec<_> = (!has).then_some(directory).into_iter().chain(parts.iter().copied()).collect();
        let own = SEARCH + if parts.is_empty() { STATUS } else { 0 };
        let is_busy = self.is_reading(&search.disc, file, &parts, own);
        if !is_busy {
            self.set_word(var::DIRECTORY_READ, directory.0);
        }
        is_busy
    }

    /// Whether the places of the directories are still being read, which leaves none in memory, and then `directory`.
    fn is_reading_volume(&mut self, disc: &Disc, directory: Option<(u32, u32)>, own: u64) -> bool {
        let parts: Vec<_> = VOLUME.into_iter().chain(directory.map(|(first, _)| (first, 2048))).collect();
        let is_busy = self.is_reading(disc, (0, 0), &parts, own);
        if !is_busy {
            self.set_word(var::DIRECTORY_READ, directory.map_or(0, |place| place.0));
        }
        is_busy
    }

    /// The file at `path` for a function that loads a program, or its header alone: its first sector and size. If
    /// there is none, that is said as open does. The error is that the drive is still busy with it.
    pub(super) fn program_file(&mut self, path: &str, header: bool) -> Result<Option<Place>, Then> {
        if self.device(path).is_none() {
            self.no_device(path, 0);
            return Ok(None);
        }
        let search = self.disc_file(path);
        let file = search.as_ref().and_then(|search| search.file);
        let parts = file.map_or([(0, 0); 2], |(first, size)| {
            [(first, HEADER as u32), (first + 1, if header { 0 } else { size.saturating_sub(HEADER as u32) })]
        });
        let count = parts.iter().filter(|part| part.1 != 0).count();
        if self.is_searching(search.as_ref(), &parts[..count]) {
            return Err(Again);
        }
        if file.is_none() {
            self.set_word(var::ERROR, error::NOT_FOUND);
        }
        Ok(search.and_then(|search| Some((search.disc, search.file?))))
    }

    fn open(&mut self, name: u32, mode: u32) -> Then {
        if self.is_busy() {
            return Again;
        }
        let path = self.text(name);
        let Some(device) = self.device(&path) else { return self.no_device(&path, NONE) };
        let Some(number) = (0..16).find(|n| self.word(var::FILES + n * FILE_SIZE) == 0) else {
            return self.leave_error(error::HANDLES, NONE);
        };
        let (port, size, start) = match device {
            Device::Tty => (0, 0, 0),
            Device::Disc => {
                let search = self.disc_file(&path);
                if self.is_searching(search.as_ref(), &[]) {
                    return Again;
                }
                match search.and_then(|search| search.file) {
                    Some((sector, size)) => (0, size, sector),
                    None => return self.leave_error(error::NOT_FOUND, NONE),
                }
            }
            Device::Card(_) if self.has_no_cards() => return self.leave_error(error::GENERAL, NONE),
            Device::Card(port) => {
                self.start_card_function();
                let name = without_device(&path).to_owned();
                let card = self.card(port).filter(|c| c.is_formatted());
                let wanted = (mode >> 16) as usize;
                let has_room = card.as_ref().is_some_and(|card| card.free_blocks().count() >= wanted.max(1));
                let there = card.and_then(|card| card.find(&name, false));
                // A file for the background is not looked for on the card, but one is made there.
                let creates = mode & mode::CREATE != 0 && has_room && there.is_none();
                let mut works = if mode & mode::BACKGROUND == 0 { self.works_to_look(port) } else { Vec::new() };
                if creates && let Some(card) = self.card(port) {
                    let blocks: Vec<usize> = card.free_blocks().take(wanted.max(1)).collect();
                    works.extend(Self::works_to_change(&blocks));
                }
                match self.have_done(port, &works) {
                    None => return Again,
                    Some(DONE) => {}
                    Some(_) => return self.leave_error(error::GENERAL, NONE),
                }
                // A file that is made was looked for before it was.
                if !creates {
                    self.takes_entries(port, &name, 0, there);
                    self.takes_all(OPENS);
                }
                let Some(card) = self.card(port).filter(|c| c.is_formatted()) else {
                    return self.leave_error(error::GENERAL, NONE);
                };
                let block = if mode & mode::CREATE != 0 {
                    if there.is_some() {
                        return self.leave_error(error::EXISTS, NONE);
                    }
                    let Some(block) = card.create(&name, wanted) else {
                        return self.leave_error(error::BLOCKS, NONE);
                    };
                    block
                } else {
                    let Some(block) = there else { return self.leave_error(error::NOT_FOUND, NONE) };
                    block
                };
                let size = card.size_of(block);
                if !creates {
                    self.takes_all(OPENS_FOUND);
                    self.takes(0, 12 * number as i32);
                }
                (port, size, block as u32)
            }
        };
        let file = var::FILES + number * FILE_SIZE;
        let kind = match device {
            Device::Tty => 0,
            Device::Disc => 1,
            Device::Card(_) => 2,
        };
        for (field, v) in [
            // A file without a mode is as one that was closed.
            (fcb::MODE, mode),
            (fcb::PORT, port),
            (fcb::POSITION, 0),
            (fcb::FLAGS, if kind == 0 { 1 } else { 0x14 }),
            (fcb::ERROR, 0),
            (fcb::DEVICE, var::DEVICES + kind * DEVICE_SIZE),
            (fcb::SIZE, size),
            (fcb::START, start),
        ] {
            self.set_word(file + field, v);
        }
        Return(number)
    }

    /// Has the card in `port` do `works` while the function waits, as [`Kernel::wait_for_works`], unless the card still
    /// works in the background: then it is [`BUSY`].
    fn have_done(&mut self, port: u32, works: &[Work]) -> Option<u32> {
        if works.is_empty() {
            return Some(DONE);
        }
        if self.word(var::CARD_WAIT) == 0 && self.card_works(port) {
            return Some(BUSY);
        }
        self.wait_for_works(port, works, true)
    }

    fn seek(&mut self, handle: u32, offset: u32, from: u32) -> Then {
        let Some(file) = self.file(handle) else { return self.leave_error(error::HANDLE, NONE) };
        let position = match from {
            0 => offset,
            1 => self.word(file + fcb::POSITION).wrapping_add(offset),
            // It stays where it is, and not from the end on.
            2 => return Return(self.word(file + fcb::POSITION)),
            _ => {
                self.print("invalid lseek arg");
                return self.leave_error(error::POSITION, NONE);
            }
        };
        self.set_word(file + fcb::POSITION, position);
        Return(position)
    }

    /// Reads or writes a part of a file: how much, or 0 if that goes on in the background.
    fn transfer(&mut self, handle: u32, memory: u32, len: u32, write: bool) -> Then {
        let Some(file) = self.file(handle) else { return self.leave_error(error::HANDLE, NONE) };
        let device = (self.word(file + fcb::DEVICE) - var::DEVICES) / DEVICE_SIZE;
        let [position, size, start, port, mode] =
            [fcb::POSITION, fcb::SIZE, fcb::START, fcb::PORT, fcb::MODE].map(|field| self.word(file + field));
        if device == 0 {
            self.takes(2, 387);
            if write {
                let text = self.bytes(memory, len.min(0x1_0000));
                self.board.print(&text);
            }
            return Return(0);
        }
        let unit = if device == 1 { 0x800 } else { 0x80 };
        if device == 2 {
            self.start_card_function();
        }
        // Cards leave out what is no whole frame, and return 0 then.
        if position % unit != 0 || position >= size || device == 1 && !len.is_multiple_of(unit) {
            if device == 2 {
                self.takes_all(FINDS_END);
            }
            self.set_word(file + fcb::ERROR, error::POSITION);
            return self.leave_error(error::POSITION, NONE);
        }
        let mut done = len.min(size - position);
        let mut moves = done;
        if device == 1 {
            if write {
                return Return(0);
            }
            let Some(disc) = self.board.cdrom.disc().cloned() else { return self.leave_error(error::GENERAL, NONE) };
            let part = (start + position / 2048, done);
            if self.is_reading(&disc, part, &[part], 0) {
                return Again;
            }
            let bytes = disc.read_file(part).unwrap_or_default();
            self.set_bytes(memory, &bytes);
        } else {
            let in_background = mode & mode::BACKGROUND != 0;
            // It goes on behind the end of the file.
            let whole = len - len % unit;
            done = if whole == len { len } else { 0 };
            if whole == 0 {
                return Return(0);
            }
            let frames = whole / unit;
            let work = match write {
                // It asks the card at last.
                true => Work::new(command::OF_FILE | command::WRITE, start, frames + 1),
                false => Work::new(command::OF_FILE | command::READ, start, frames),
            };
            let work = Work { place: position / unit, ..work.at(memory) };
            if in_background {
                if self.card_works(port) {
                    self.takes_all(FINDS_BUSY);
                    self.set_word(file + fcb::ERROR, error::GENERAL);
                    return self.leave_error(error::GENERAL, NONE);
                }
                self.takes_all(if write { STARTS_WRITING } else { STARTS_READING });
                self.start_work(port, Work { file: handle, ..work }.told());
                return Return(0);
            }
            match self.have_done(port, &[work]) {
                None => return Again,
                Some(DONE) => {}
                Some(BUSY) => {
                    self.set_word(file + fcb::ERROR, error::GENERAL);
                    return self.leave_error(error::GENERAL, NONE);
                }
                Some(spec) => {
                    let answer = match spec {
                        TIMEOUT => -2,
                        NEW => -3,
                        _ => -1,
                    };
                    return self.leave_error(0, answer as u32);
                }
            }
            if !write {
                self.takes_all(HAS_READ);
            }
            moves = whole;
        }
        self.set_word(file + fcb::POSITION, position.wrapping_add(moves));
        Return(done)
    }

    fn takes_all(&mut self, (rom, cycles): (u32, i32)) {
        self.takes(rom, cycles);
    }

    /// The function looks for `name` among the entries of the card in `port` from that of block `from` on, up to that
    /// of block `found` if it is there.
    fn takes_entries(&mut self, port: u32, name: &str, from: usize, found: Option<usize>) {
        let Some(card) = self.card(port) else { return };
        let mut time = (0, 0);
        let mut add = |(rom, cycles): (u32, i32), count: usize| {
            time = (time.0 + rom * count as u32, time.1 + cycles * count as i32);
        };
        for block in from..found.map_or(BLOCKS, |block| block + 1) {
            if card.files(false).any(|b| b == block) {
                let there = card.name_of(block);
                add(ENTRY, 1);
                add(CHARACTER, there.len());
                add(SAME, there.bytes().zip(name.bytes()).take_while(|(a, b)| a == b).count());
            } else {
                add(BLOCK, 1);
            }
        }
        self.takes_all(time);
    }

    /// Has the file go on behind a frame that was read or written in the background.
    pub(super) fn move_position(&mut self, handle: u32) {
        let at = var::FILES + (handle & 0xF) * FILE_SIZE + fcb::POSITION;
        let position = self.word(at);
        self.set_word(at, position.wrapping_add(FRAME as u32));
    }

    /// firstfile2(path, entry).
    fn first_file(&mut self, name: u32, entry: u32) -> Then {
        if self.is_busy() {
            return Again;
        }
        let path = self.text(name);
        let (port, pattern) = match self.device(&path) {
            Some(Device::Card(port)) => (port, without_device(&path).to_owned()),
            Some(Device::Disc) => (NONE, path),
            Some(Device::Tty) => return Return(0),
            None => return self.no_device(&path, 0),
        };
        if port != NONE {
            if self.has_no_cards() {
                return self.leave_error(error::GENERAL, 0);
            }
            self.start_card_function();
            let works = self.works_to_look(port);
            match self.have_done(port, &works) {
                None => return Again,
                Some(DONE) => self.takes_all(LOOKS_FIRST),
                // The error of before stays.
                Some(_) => return Return(0),
            }
        } else if let Some(disc) = self.board.cdrom.disc().cloned() {
            let directory = self.disc_directory(&pattern).map(|(_, directory, _)| directory.place);
            if self.is_reading_volume(&disc, directory, 0) {
                return Again;
            }
        }
        self.set_word(var::SEARCH_PORT, port);
        self.set_word(var::SEARCH_NEXT, 0);
        self.set_bytes(var::SEARCH_PATTERN, &pattern.bytes().take(0x7F).chain([0]).collect::<Vec<_>>());
        self.next_file(entry)
    }

    fn next_file(&mut self, entry: u32) -> Then {
        let pattern = self.text(var::SEARCH_PATTERN);
        let (port, next) = (self.word(var::SEARCH_PORT), self.word(var::SEARCH_NEXT) as usize);
        let erased = self.word(var::FIND_DELETED) != 0;
        let found = if port == NONE {
            self.takes(0, 66_000);
            self.disc_directory(&pattern).and_then(|(_, directory, pattern)| {
                let pattern = pattern.split(';').next().unwrap_or("").to_owned();
                let (i, (name, (sector, size))) = directory
                    .entries()
                    .enumerate()
                    .skip(next)
                    .find(|(_, (name, _))| fits(&pattern, name.strip_suffix(";1").unwrap_or(name)))?;
                Some((i, name, 0, size, sector - LEAD_IN))
            })
        } else {
            self.start_card_function();
            let found = self.card(port).and_then(|card| {
                let block = card.files(erased).find(|&b| b >= next && fits(&pattern, &card.name_of(b)))?;
                let state = u32::from(card.frame(block + 1)[0] & 0xF0);
                Some((block, card.name_of(block), state, card.size_of(block), (block as u32 + 1) * BLOCK_FRAMES))
            });
            self.takes_entries(port, &pattern, next, found.as_ref().map(|found| found.0));
            self.takes_all(GOES_ON);
            if let Some((_, name, ..)) = &found {
                self.takes_all(GOES_ON_FOUND);
                self.takes_each(name.len() as u32, NAMES, (0, 0));
            }
            found
        };
        let Some((i, name, attribute, size, sector)) = found else { return Return(0) };
        self.set_word(var::SEARCH_NEXT, i as u32 + 1);
        let text: Vec<u8> = name.bytes().chain([0]).collect();
        self.set_bytes(entry, &text);
        for (field, v) in [(0x14, attribute), (0x18, size), (0x20, sector)] {
            self.set_word(entry + field, v);
        }
        Return(entry)
    }

    /// format(device), rename(old, new), erase(name) and undelete(name).
    fn change_files(&mut self, n: u32, name: u32, new_name: u32) -> Then {
        if self.is_busy() {
            return Again;
        }
        let (path, new_path) = (self.text(name), if n == 0x144 { self.text(new_name) } else { String::new() });
        let Some(device) = self.device(&path) else { return self.no_device(&path, 0) };
        let new_device = if n == 0x144 { self.device(&new_path) } else { Some(device) };
        let (port, new_port) = match (device, new_device) {
            (Device::Card(port), Some(Device::Card(new_port))) => (port, new_port),
            // The others change nothing and say that they did.
            (device, Some(new_device)) if device == new_device => return Return(1),
            _ => return self.leave_error(error::DEVICES, 0),
        };
        if self.has_no_cards() || self.word(var::CARD_WAIT) == 0 && self.card_works(port) {
            return self.leave_error(error::GENERAL, 0);
        }
        self.start_card_function();
        if n == 0x141 {
            // Errors do not end it.
            let works: Vec<Work> =
                (0..DIRECTORY_FRAMES).map(|i| Work::new(command::WRITE | command::NEW_TOO, i, 1)).collect();
            if self.wait_for_works(port, &works, false).is_none() {
                return Again;
            }
        }
        let name = without_device(&path);
        let new = without_device(&new_path);
        // What it finds on the cards.
        let is_usable = |card: Option<&mut MemoryCard>| card.is_some_and(|card| card.is_formatted());
        let found = if !is_usable(self.card(port)) || !is_usable(self.card(new_port)) {
            Err(error::GENERAL)
        } else {
            // The new name must not be there yet, nor that of a file to bring back.
            let taken = match n {
                0x144 => self.card(new_port).and_then(|card| card.find(new, false)),
                0x146 => self.card(port).and_then(|card| card.find(name, false)),
                _ => None,
            };
            let there = self.card(port).and_then(|card| card.find(name, n == 0x146));
            match (taken, there) {
                (Some(_), _) => Err(error::EXISTS),
                (None, there) => there.ok_or(error::NOT_FOUND),
            }
        };
        if n != 0x141 {
            let mut works = self.works_to_look(port);
            if let (Ok(block), Some(card)) = (found, self.card(port)) {
                // A new name only changes the first block's entry.
                let blocks = if n == 0x144 { vec![block] } else { card.chain(block) };
                works.extend(Self::works_to_change(&blocks));
            }
            match self.have_done(port, &works) {
                None => return Again,
                Some(DONE) => {}
                Some(_) => return self.leave_error(error::GENERAL, 0),
            }
        }
        if n == 0x141 {
            // Without a card the error of before stays.
            let Some(card) = self.card(port) else { return Return(1) };
            let empty = MemoryCard::formatted();
            for i in 0..64 {
                card.write_frame(i, empty[i * FRAME..][..FRAME].try_into().expect("a frame"));
            }
            self.takes_all(FORMATS);
            return Return(1);
        }
        let block = match found {
            Ok(block) => block,
            Err(error) => {
                self.takes_entries(port, name, 0, None);
                self.takes_all(OPENS);
                return self.leave_error(error, 0);
            }
        };
        let Some(card) = self.card(port) else { return self.leave_error(error::GENERAL, 0) };
        match n {
            0x145 => card.set_erased(block, true),
            0x146 => card.set_erased(block, false),
            _ => {
                card.change_entry(block, |frame| {
                    frame[0xA..0x1F].fill(0);
                    for (to, c) in frame[0xA..0x1E].iter_mut().zip(new.bytes()) {
                        *to = c;
                    }
                });
            }
        }
        Return(1)
    }
}
