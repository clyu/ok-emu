//! The kernel's functions for files, on discs and memory cards.
//!
//! The original has the handler of the vertical blanking read and write cards, a frame of 128 bytes each
//! time, in turns for the two slots: a frame takes two fields. Functions that work in the background
//! have an event delivered with each of their frames, and are refused while the card still works; those
//! that wait take the time of theirs. How many frames each takes was measured with the original.

use std::sync::Arc;

use ok_disc::{Disc, LEAD_IN};

use super::kernel::{B, at};
use super::{Again, DEVICE_SIZE, FILE_SIZE, Go, Kernel, Return, Then, var};
use crate::gpu::timing::CPU_CLOCK;
use crate::memcard::{FRAME, MemoryCard};

/// Cycles that a drive at double speed takes for a sector, and that finding a file costs.
pub const SECTOR: u64 = 33_868_800 / 150;
pub const SEEK: u64 = 33_868_800 / 30;
/// The most sectors that a function reads at once and that are loaded ahead: those of a program that fills
/// RAM, with its header.
pub const AHEAD: u32 = crate::arena::RAM_SIZE as u32 / 2048 + 1;

const NONE: u32 = u32::MAX;
/// Blocks of a memory card that files can have, and the frames of one.
const BLOCKS: usize = 15;
const BLOCK_FRAMES: u32 = 64;
/// The frames that tell what is on a card: the header, the directory and the list of bad frames.
const DIRECTORY_FRAMES: u32 = 36;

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
    pub const DEVICE: u32 = 0x13;
    pub const POSITION: u32 = 0x16;
    pub const HANDLES: u32 = 0x18;
    pub const BLOCKS: u32 = 0x1C;
}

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

/// Classes and specs of events.
const CARD_HARDWARE: u32 = 0xF000_0011;
const CARD_SOFTWARE: u32 = 0xF400_0001;
const CD: u32 = 0xF000_0003;
const DONE: u32 = 0x0004;
const TIMEOUT: u32 = 0x0100;
const NEW: u32 = 0x2000;

/// What a card does, for [`var::CARD_STATUS`].
mod status {
    pub const READY: u32 = 0x01;
    pub const READS: u32 = 0x02;
    pub const WRITES: u32 = 0x04;
    pub const ANSWERS: u32 = 0x08;
    pub const MISSING: u32 = 0x11;
}

/// What a card does in the background, as it is in RAM: 0 frames for nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CardWork {
    /// The frames that are still to come. An event of the hardware tells of each,
    frames: u32,
    /// with this spec for the last one.
    hardware: u32,
    /// The spec of the software's event that then comes too, or 0,
    software: u32,
    /// and the number of a file with an event of its own, or 0.
    file: u32,
}

impl CardWork {
    /// A frame that ends with both events.
    fn frame(spec: u32) -> Self {
        Self { frames: 1, hardware: spec, software: spec, file: 0 }
    }
}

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

/// Files on memory cards.
impl MemoryCard {
    fn frame(&self, n: usize) -> &[u8] {
        &self.data[n * FRAME..][..FRAME]
    }

    fn is_formatted(&self) -> bool {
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

    fn create(&mut self, name: &str, blocks: usize) -> Option<usize> {
        let free: Vec<usize> = (0..BLOCKS).filter(|&b| self.frame(b + 1)[0] & 0xF0 == 0xA0).take(blocks).collect();
        if free.len() < blocks || blocks == 0 {
            return None;
        }
        for (i, &block) in free.iter().enumerate() {
            self.change_entry(block, |frame| {
                frame.fill(0);
                frame[0] = if i == 0 {
                    0x51
                } else if i + 1 == blocks {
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
                    self.set_word(file + fcb::MODE, 0);
                    Return(a0)
                }
                None => self.fail(error::HANDLE, NONE),
            },
            0x137 => self.fail(error::POSITION, NONE),
            0x139 => Return(0),
            0x13A | 0x13B => self.fail(error::GENERAL, NONE),
            0x140 => {
                let path = self.text(a0);
                let path = without_device(&path).trim_end_matches('\\').to_owned();
                self.set_bytes(var::DIRECTORY, &path.bytes().take(0x7F).chain([0]).collect::<Vec<_>>());
                Return(1)
            }
            0x142 => self.first_file(a0, a1),
            0x143 => self.next_file(a0),
            0x141 | 0x144..=0x146 => self.change_files(n, a0, a1),
            0x154 => Return(self.word(var::ERROR)),
            0x155 => match self.file(a0) {
                Some(file) => Return(self.word(file + fcb::ERROR)),
                None => Return(NONE),
            },
            0x159 => {
                let path = self.text(a0);
                Return(u32::from(self.device(&path).is_some()))
            }
            // ---------------------------------------------- memory cards
            0x55 | 0x70 => self.start_files(),
            0xAB | 0x14D => self
                .card_command(n, a0, status::ANSWERS, |card| CardWork::frame(if card.is_new() { NEW } else { DONE })),
            0xAC => self.card_command(n, a0, status::READS, |card| match (card.is_new(), card.is_formatted()) {
                (true, _) => CardWork::frame(NEW),
                (_, false) => CardWork { software: NEW, ..CardWork::frame(DONE) },
                _ => CardWork { frames: DIRECTORY_FRAMES, ..CardWork::frame(DONE) },
            }),
            0xAF => self.card_command(n, a0, status::WRITES, |card| {
                let frame = card.frame(0x3F).try_into().expect("a frame");
                card.write_frame(0x3F, &frame);
                CardWork::frame(DONE)
            }),
            0x14E | 0x14F => {
                if a1 > 0x400 || self.card_works(a0) {
                    return Return(0);
                }
                let ignore_new = self.word(var::NEW_CARD) != 0;
                self.set_word(var::NEW_CARD, 0);
                let (doing, data) =
                    if n == 0x14E { (status::WRITES, self.bytes(a2, FRAME as u32)) } else { (status::READS, vec![]) };
                let mut read = None;
                let then = self.card_command(n, a0, doing, |card| {
                    if card.is_new() && !ignore_new {
                        return CardWork::frame(NEW);
                    }
                    let at = a1 as usize & 0x3FF;
                    match <&[u8; FRAME]>::try_from(&data[..]) {
                        Ok(frame) => card.write_frame(at, frame),
                        Err(_) => read = Some(card.frame(at).to_vec()),
                    }
                    CardWork::frame(DONE)
                });
                if let Some(bytes) = read {
                    self.set_bytes(a2, &bytes);
                }
                then
            }
            0x150 => {
                self.set_word(var::NEW_CARD, 1);
                Return(1)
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
            0xA4 => {
                let path = self.text(a0);
                Return(self.disc_file(&path).map_or(NONE, |(_, place)| place.0 - LEAD_IN))
            }
            0xA5 | 0x7E => {
                // CdReadSector(count, sector, buffer), CdAsyncReadSector(count, buffer, mode).
                let (count, sector, to) =
                    if n == 0xA5 { (a0, a1.wrapping_add(LEAD_IN), a2) } else { (a0, self.word(var::CD_SECTOR), a1) };
                let Some(disc) = self.board.cdrom.disc().cloned() else {
                    return Return(if n == 0xA5 { NONE } else { 0 });
                };
                let sectors = count.min(0x1000);
                if self.is_reading(&disc, (sector, 2048 * sectors), SEEK) {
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

    fn fail(&mut self, error: u32, v: u32) -> Then {
        self.set_word(var::ERROR, error);
        Return(v)
    }

    fn drive_status(&self) -> u8 {
        self.board.cdrom.view().status
    }

    /// The device that a path names; those of discs have the port number for nothing.
    fn device(&mut self, path: &str) -> Option<Device> {
        let (name, _) = path.split_once(':')?;
        let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_hexdigit()).len();
        // The name itself may end like a number, as that of cards does not.
        let (name, port) = name.split_at(name.len() - digits);
        let port = u32::from_str_radix(port, 16).unwrap_or(0);
        match name {
            "cdrom" => Some(Device::Disc),
            "bu" => Some(Device::Card(port)),
            "tty" => Some(Device::Tty),
            _ => None,
        }
    }

    fn card(&mut self, port: u32) -> Option<&mut MemoryCard> {
        self.board.controllers.cards.get_mut((port >> 4) as usize)?.as_mut().filter(|_| port & 0xF == 0)
    }

    fn card_work_at(port: u32) -> u32 {
        var::CARD_WORK + 16 * (port >> 4 & 1)
    }

    /// Whether the card still works in the background, which lets it do nothing else.
    fn card_works(&mut self, port: u32) -> bool {
        self.word(Self::card_work_at(port)) != 0
    }

    /// Function `n` does something with a card at once and has it take the time and tell the events that `f`
    /// returns, unless it still works: whether it does it. The functions of table B tell no software's event.
    fn card_command(&mut self, n: u32, port: u32, doing: u32, f: impl FnOnce(&mut MemoryCard) -> CardWork) -> Then {
        if self.card_works(port) {
            return Return(0);
        }
        let mut work = self.card(port).map_or(CardWork::frame(TIMEOUT), f);
        if n >= B {
            work.software = 0;
        }
        self.start_card(port, doing, work);
        Return(1)
    }

    fn start_card(&mut self, port: u32, doing: u32, work: CardWork) {
        self.set_word(var::CARD_STATUS + 4 * (port >> 4 & 1), doing);
        for (i, v) in (0..).zip([work.frames, work.hardware, work.software, work.file]) {
            self.set_word(Self::card_work_at(port) + 4 * i, v);
        }
    }

    /// Goes on with what the card of a slot does in the background, at each vertical blanking that of the
    /// other slot.
    pub(super) fn give_card_its_turn(&mut self) {
        let slot = self.word(var::CARD_TURN) & 1 ^ 1;
        self.set_word(var::CARD_TURN, slot);
        let at = Self::card_work_at(slot << 4);
        let [frames, hardware, software, file] = [0, 4, 8, 12].map(|field| self.word(at + field));
        if frames == 0 {
            return;
        }
        self.set_word(at, frames - 1);
        self.set_word(var::CARD_PORT, slot << 4);
        if frames > 1 {
            return self.post(CARD_HARDWARE, DONE);
        }
        let status = if hardware == TIMEOUT { status::MISSING } else { status::READY };
        self.set_word(var::CARD_STATUS + 4 * slot, status);
        self.post(CARD_HARDWARE, hardware);
        if file != 0 {
            self.post(file, DONE);
        }
        if software != 0 {
            self.post(CARD_SOFTWARE, software);
        }
    }

    /// Whether a function that waits for `frames` frames of a card is not done yet, as [`Kernel::busy`].
    fn waits_for_card(&mut self, frames: u32) -> bool {
        self.waits_for_fields(2 * frames)
    }

    fn waits_for_fields(&mut self, fields: u32) -> bool {
        let field = CPU_CLOCK as f64 / self.board.gpu.video.frame_rate();
        self.busy((f64::from(fields) * field) as u64)
    }

    /// _bu_init(): reads what is on the cards.
    fn start_files(&mut self) -> Then {
        let mut fields = 0;
        for slot in 0..2 {
            fields += match self.board.controllers.cards[slot] {
                // It also writes a frame.
                Some(ref card) if card.is_formatted() => 2 * (DIRECTORY_FRAMES + 1),
                Some(_) => 2,
                None => 1,
            };
        }
        if self.waits_for_fields(fields) {
            return Again;
        }
        for slot in 0..2 {
            let status = match &mut self.board.controllers.cards[slot as usize] {
                Some(card) => {
                    if card.is_formatted() {
                        // This is what makes a card no longer new, as the frame has no use.
                        let frame = card.frame(0).try_into().expect("a frame");
                        card.write_frame(0x3F, &frame);
                    }
                    status::READY
                }
                None => status::MISSING,
            };
            if !self.card_works(slot << 4) {
                self.set_word(var::CARD_STATUS + 4 * slot, status);
            }
        }
        Return(0)
    }

    /// The path on the disc, with the current directory before it.
    fn disc_path(&mut self, path: &str) -> String {
        let directory = self.text(var::DIRECTORY);
        let is_whole = path.split_once(':').map_or(path, |(_, rest)| rest).starts_with(['\\', '/']);
        let path = without_device(path);
        if is_whole || directory.is_empty() { path.to_owned() } else { format!("{directory}\\{path}") }
    }

    /// The file on the disc at `path`: its first sector and size.
    pub(super) fn disc_file(&mut self, path: &str) -> Option<(Arc<Disc>, (u32, u32))> {
        let path = self.disc_path(path);
        let disc = self.board.cdrom.disc()?.clone();
        let place = disc.find_file(&path)?;
        Some((disc, place))
    }

    fn open(&mut self, name: u32, mode: u32) -> Then {
        if self.is_busy() {
            return Again;
        }
        let path = self.text(name);
        let Some(device) = self.device(&path) else { return self.fail(error::DEVICE, NONE) };
        let Some(number) = (0..16).find(|n| self.word(var::FILES + n * FILE_SIZE) == 0) else {
            return self.fail(error::HANDLES, NONE);
        };
        let (port, size, start) = match device {
            Device::Tty => (0, 0, 0),
            Device::Disc => {
                if self.busy(SEEK) {
                    return Again;
                }
                match self.disc_file(&path) {
                    Some((_, (sector, size))) => (0, size, sector),
                    None => return self.fail(error::NOT_FOUND, NONE),
                }
            }
            Device::Card(port) => {
                let name = without_device(&path).to_owned();
                let card = self.card(port).filter(|c| c.is_formatted());
                let is_ready = card.is_some();
                let there = card.and_then(|card| card.find(&name, false));
                // A file for the background is not looked for on the card, but one is made there.
                let creates = mode & mode::CREATE != 0 && is_ready && there.is_none();
                let new = if creates { (mode >> 16).min(BLOCKS as u32) + 2 } else { 0 };
                let frames = u32::from(mode & mode::BACKGROUND == 0) + new;
                if frames != 0 {
                    if self.card_works(port) {
                        return self.fail(error::GENERAL, NONE);
                    }
                    if self.waits_for_card(frames) {
                        return Again;
                    }
                }
                let Some(card) = self.card(port).filter(|c| c.is_formatted()) else {
                    return self.fail(error::GENERAL, NONE);
                };
                let block = if mode & mode::CREATE != 0 {
                    if there.is_some() {
                        return self.fail(error::EXISTS, NONE);
                    }
                    let Some(block) = card.create(&name, (mode >> 16) as usize) else {
                        return self.fail(error::BLOCKS, NONE);
                    };
                    block
                } else {
                    let Some(block) = there else { return self.fail(error::NOT_FOUND, NONE) };
                    block
                };
                (port, card.size_of(block), block as u32)
            }
        };
        let file = var::FILES + number * FILE_SIZE;
        let kind = match device {
            Device::Tty => 0,
            Device::Disc => 1,
            Device::Card(_) => 2,
        };
        for (field, v) in [
            (fcb::MODE, if mode == 0 { 1 } else { mode }),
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

    fn seek(&mut self, handle: u32, offset: u32, from: u32) -> Then {
        let Some(file) = self.file(handle) else { return self.fail(error::HANDLE, NONE) };
        let position = match from {
            0 => offset,
            1 => self.word(file + fcb::POSITION).wrapping_add(offset),
            2 => self.word(file + fcb::SIZE).wrapping_add(offset),
            _ => return self.fail(error::POSITION, NONE),
        };
        self.set_word(file + fcb::POSITION, position);
        Return(position)
    }

    /// Reads or writes a part of a file: how much, or 0 if that goes on in the background.
    fn transfer(&mut self, handle: u32, memory: u32, len: u32, write: bool) -> Then {
        let Some(file) = self.file(handle) else { return self.fail(error::HANDLE, NONE) };
        let device = (self.word(file + fcb::DEVICE) - var::DEVICES) / DEVICE_SIZE;
        let [position, size, start, port, mode] =
            [fcb::POSITION, fcb::SIZE, fcb::START, fcb::PORT, fcb::MODE].map(|field| self.word(file + field));
        if device == 0 {
            if write {
                let text = self.bytes(memory, len.min(0x1_0000));
                self.board.print(&text);
            }
            return Return(if write { len } else { 0 });
        }
        let unit = if device == 1 { 0x800 } else { 0x80 };
        if position % unit != 0 || position >= size || device == 2 && !len.is_multiple_of(unit) {
            self.set_word(file + fcb::ERROR, error::POSITION);
            return self.fail(error::POSITION, NONE);
        }
        let len = len.min(size - position);
        let mut done = len;
        if device == 1 {
            if write {
                return Return(0);
            }
            let Some(disc) = self.board.cdrom.disc().cloned() else { return self.fail(error::GENERAL, NONE) };
            let part = (start + position / 2048, len);
            if self.is_reading(&disc, part, SEEK / 4) {
                return Again;
            }
            let bytes = disc.read_file(part).unwrap_or_default();
            self.set_bytes(memory, &bytes);
        } else {
            let in_background = mode & mode::BACKGROUND != 0;
            if self.card_works(port) {
                self.set_word(file + fcb::ERROR, error::GENERAL);
                return if in_background { self.fail(error::GENERAL, NONE) } else { self.fail(error::HANDLE, 0) };
            }
            // Writing takes one more.
            let frames = len / unit + u32::from(write);
            if !in_background && self.waits_for_card(frames) {
                return Again;
            }
            let data = if write { self.bytes(memory, len) } else { Vec::new() };
            let mut read = Vec::new();
            let Some(card) = self.card(port) else { return self.fail(error::GENERAL, NONE) };
            let blocks = card.chain(start as usize);
            for i in 0..len / unit {
                let frame = position / unit + i;
                let Some(block) = blocks.get((frame / BLOCK_FRAMES) as usize) else { break };
                let at = (*block + 1) * BLOCK_FRAMES as usize + (frame % BLOCK_FRAMES) as usize;
                if write {
                    let bytes = &data[(i * unit) as usize..][..FRAME];
                    card.write_frame(at, bytes.try_into().expect("a frame"));
                } else {
                    read.extend_from_slice(card.frame(at));
                }
            }
            self.set_bytes(memory, &read);
            if in_background {
                let work = CardWork { frames: frames.max(1), file: handle, ..CardWork::frame(DONE) };
                self.start_card(port, if write { status::WRITES } else { status::READS }, work);
                done = 0;
            }
        }
        self.set_word(file + fcb::POSITION, position + len);
        Return(done)
    }

    /// firstfile2(path, entry).
    fn first_file(&mut self, name: u32, entry: u32) -> Then {
        if self.is_busy() {
            return Again;
        }
        let path = self.text(name);
        let (port, pattern) = match self.device(&path) {
            Some(Device::Card(port)) => (port, without_device(&path).to_owned()),
            Some(Device::Disc) => (NONE, self.disc_path(&path)),
            _ => return self.fail(error::DEVICE, 0),
        };
        if port != NONE {
            if self.card_works(port) {
                return self.fail(error::HANDLE, 0);
            }
            if self.waits_for_card(1) {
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
            let (directory, pattern) = pattern.rsplit_once(['\\', '/']).unwrap_or(("", &pattern));
            let pattern = pattern.split(';').next().unwrap_or("").to_owned();
            self.board.cdrom.disc().cloned().and_then(|disc| {
                let files = disc.directory(disc.find_file(directory)?);
                let (i, file) = files.into_iter().enumerate().skip(next).find(|(_, f)| fits(&pattern, &f.name))?;
                Some((i, format!("{};1", file.name), 0, file.size, file.sector - LEAD_IN))
            })
        } else {
            self.card(port).and_then(|card| {
                let block = card.files(erased).find(|&b| b >= next && fits(&pattern, &card.name_of(b)))?;
                let state = u32::from(card.frame(block + 1)[0] & 0xF0);
                Some((block, card.name_of(block), state, card.size_of(block), (block as u32 + 1) * BLOCK_FRAMES))
            })
        };
        let Some((i, name, attribute, size, sector)) = found else { return Return(0) };
        self.set_word(var::SEARCH_NEXT, i as u32 + 1);
        let mut text = name.into_bytes();
        text.resize(0x14, 0);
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
        let Some(Device::Card(port)) = self.device(&path) else { return self.fail(error::DEVICE, 0) };
        if self.card_works(port) {
            return self.fail(error::GENERAL, 0);
        }
        let name = without_device(&path);
        let new = without_device(&new_path);
        let changes = self.card(port).is_some_and(|card| {
            card.find(name, n == 0x146).is_some() && (n != 0x144 || card.find(new, false).is_none())
        });
        if self.waits_for_card(match n {
            0x141 => DIRECTORY_FRAMES,
            _ if changes => 4,
            _ => 1,
        }) {
            return Again;
        }
        let Some(card) = self.card(port) else { return self.fail(error::GENERAL, 0) };
        if n == 0x141 {
            let empty = MemoryCard::formatted();
            for i in 0..64 {
                card.write_frame(i, empty[i * FRAME..][..FRAME].try_into().expect("a frame"));
            }
            return Return(1);
        }
        let Some(block) = card.find(name, n == 0x146) else { return self.fail(error::NOT_FOUND, 0) };
        match n {
            0x145 => card.set_erased(block, true),
            0x146 => card.set_erased(block, false),
            _ => {
                if card.find(new, false).is_some() {
                    return self.fail(error::EXISTS, 0);
                }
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
