//! The CD-ROM drive: its controller's registers and commands, the reading of sectors, and the audio
//! that it sends to the SPU.
//!
//! The controller answers a command with up to two interrupts, and announces each sector of data
//! with one. An interrupt waits until the one before is acknowledged; one sector can wait, which the
//! next one replaces.

mod tables;
mod xa;

use std::sync::Arc;

use ok_disc::{Disc, Kind, LEAD_IN, RAW_SECTOR, SECTORS_PER_SECOND, When, from_bcd, to_bcd, to_msf};
use serde::{Deserialize, Serialize};

use crate::gpu::timing::CPU_CLOCK;
use crate::sched::{Event, Irq, Line, NEVER, Scheduler};
use crate::spu::Spu;

/// Cycles from a command to its first answer, as programs measured them.
const ANSWER: u64 = 36_000;
/// From the acknowledgement of an interrupt to the next.
const GAP: u64 = 3_000;
/// To the second answer of the commands that have one: when something had to stop, and when
/// nothing had.
const PAUSE: u64 = 1_010_000;
const PAUSE_IDLE: u64 = 7_600;
const STOP: u64 = 13_000_000;
const INIT: u64 = 480_000;
const GET_ID: u64 = 18_900;
const READ_TOC: u64 = CPU_CLOCK;
/// Cycles that a seek takes at least.
const SEEK: u64 = 450_000;
/// The sectors, from the next one on, that the disc has loaded ahead: a tenth of a second's at double speed.
const AHEAD: u32 = 16;

/// Bits of the status that the commands return.
mod stat {
    pub const ERROR: u8 = 1 << 0;
    pub const MOTOR: u8 = 1 << 1;
    pub const SEEK_ERROR: u8 = 1 << 2;
    pub const ID_ERROR: u8 = 1 << 3;
    pub const SHELL: u8 = 1 << 4;
    pub const READING: u8 = 1 << 5;
    pub const SEEKING: u8 = 1 << 6;
    pub const PLAYING: u8 = 1 << 7;
}

/// Bits of the mode that command $0E sets.
mod mode {
    pub const CDDA: u8 = 1 << 0;
    pub const AUTO_PAUSE: u8 = 1 << 1;
    pub const REPORT: u8 = 1 << 2;
    pub const FILTER: u8 = 1 << 3;
    pub const IGNORE: u8 = 1 << 4;
    pub const WHOLE: u8 = 1 << 5;
    pub const XA: u8 = 1 << 6;
    pub const DOUBLE_SPEED: u8 = 1 << 7;
}

/// Error bytes.
const BAD_PARAMETER: u8 = 0x10;
const WRONG_COUNT: u8 = 0x20;
const BAD_COMMAND: u8 = 0x40;
const NOT_READY: u8 = 0x80;

/// The mode of the sectors of data on the console's discs, which an image without their headers leaves out.
pub const DATA_MODE: u8 = 2;

/// The line of the license in the disc's fourth sector that names the region.
pub fn license(disc: &Disc) -> Option<String> {
    let data = disc.read_data(LEAD_IN + 4)?;
    let text: String = data[32..72].iter().take_while(|&&c| c >= b' ').map(|&c| char::from(c)).collect();
    let text: Vec<&str> = text.split_whitespace().collect();
    (data[..32].trim_ascii().starts_with(b"Licensed")).then(|| text.join(" "))
}

/// The region that a console and its discs are of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Region {
    Japan,
    #[default]
    America,
    Europe,
}

impl Region {
    /// The region that a disc's license names.
    pub fn of(disc: &Disc) -> Option<Self> {
        let license = license(disc)?;
        Self::named(&license).or(license.contains("Inc.").then_some(Self::Japan))
    }

    /// The region of a program, which its file's header names.
    pub fn of_program(file: &[u8]) -> Option<Self> {
        Self::named(&String::from_utf8_lossy(file.get(0x4C..0x800)?))
    }

    /// The region of a BIOS, which the end of its version names; the first version has none.
    pub fn of_bios(rom: &[u8]) -> Self {
        let version = rom.get(0x7FF32..).and_then(|text| text.split(|&c| c == 0).next());
        match version.and_then(|text| text.trim_ascii_end().strip_prefix(b"System ROM Version")) {
            Some([.., b'A']) => Self::America,
            Some([.., b'E']) => Self::Europe,
            _ => Self::Japan,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Japan => "Japan",
            Self::America => "the Americas",
            Self::Europe => "Europe",
        }
    }

    fn named(text: &str) -> Option<Self> {
        [("Japan", Self::Japan), ("Amer", Self::America), ("Euro", Self::Europe)]
            .into_iter()
            .find(|(word, _)| text.contains(word))
            .map(|(_, region)| region)
    }

    fn letter(self) -> u8 {
        [b'I', b'A', b'E'][self as usize]
    }
}

/// What the drive does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Activity {
    #[default]
    Idle,
    Seeking(After),
    Reading,
    Playing,
}

/// What follows a seek.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum After {
    /// The second answer; the seek was one by the headers of data sectors or not.
    Answer {
        data: bool,
    },
    Read,
    Play,
}

/// The second answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Second {
    Status,
    /// The motor stopped.
    Stopped,
    Id,
    Seek {
        data: bool,
    },
    /// The status and an error byte.
    Error(u8, u8),
}

/// What waits to be announced with interrupt 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Ready {
    Sector,
    Report([u8; 7]),
}

/// The drive.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cdrom {
    #[serde(skip)]
    disc: Option<Arc<Disc>>,
    pub region: Region,

    bank: u8,
    parameters: Vec<u8>,
    answer: Vec<u8>,
    answer_read: usize,
    irq_enable: u8,
    irq_flag: u8,

    /// A command that waits, and when it is carried out.
    command: Option<(u8, u64)>,
    second: Option<(Second, u64)>,
    /// A sector or a report that waits, and since when.
    ready: Option<(Ready, u64)>,
    /// No interrupt comes before this cycle.
    quiet: u64,

    shell_open: bool,
    /// It was open since the status told so.
    shell_was_open: bool,
    motor: bool,
    mode: u8,
    filter: (u8, u8),
    muted: bool,
    /// The place that command 2 set, until something goes there.
    target: Option<u32>,
    activity: Activity,
    /// The sector that comes next.
    sector: u32,
    /// When the seek ends, or the next sector has come.
    next: u64,
    /// A sector was read since the drive got to its place.
    any_read: bool,
    /// The header and subheader of the sector read last.
    header: Option<[u8; 8]>,
    /// The track that plays, for pausing at its end.
    track: Option<u8>,

    /// The sector that came last, and the one announced last.
    #[serde(with = "crate::arrays::bytes")]
    incoming: Box<[u8; RAW_SECTOR]>,
    #[serde(with = "crate::arrays::bytes")]
    announced: Box<[u8; RAW_SECTOR]>,
    /// The part of the announced one that is read: from, to and the next byte.
    data: (u16, u16, u16),

    /// The volumes from left to left, left to right, right to right and right to left, as written
    /// and as they apply.
    volumes: [[u8; 4]; 2],
    xa_muted: bool,
    xa: xa::Decoder,
    /// The cycle up to which the audio of the last XA sector plays.
    xa_until: u64,
}

/// What an event of the drive works on.
#[derive(Debug)]
pub struct Around<'a> {
    pub now: u64,
    pub irq: &'a mut Irq,
    pub sched: &'a mut Scheduler,
    /// Run up to now.
    pub spu: &'a mut Spu,
}

impl Cdrom {
    pub fn new(region: Region, disc: Option<Arc<Disc>>) -> Self {
        let zeros = || vec![0; RAW_SECTOR].into_boxed_slice().try_into().expect("its size");
        Self {
            motor: disc.is_some(),
            disc,
            region,
            bank: 0,
            parameters: Vec::new(),
            answer: Vec::new(),
            answer_read: 0,
            irq_enable: 0,
            irq_flag: 0,
            command: None,
            second: None,
            ready: None,
            quiet: 0,
            shell_open: false,
            shell_was_open: false,
            mode: mode::WHOLE,
            filter: (0, 0),
            muted: false,
            target: None,
            activity: Activity::Idle,
            sector: LEAD_IN,
            next: NEVER,
            any_read: false,
            header: None,
            track: None,
            incoming: zeros(),
            announced: zeros(),
            data: (0, 0, 0),
            volumes: [[0x80, 0, 0x80, 0]; 2],
            xa_muted: false,
            xa: xa::Decoder::default(),
            xa_until: 0,
        }
    }

    pub fn disc(&self) -> Option<&Arc<Disc>> {
        self.disc.as_ref()
    }

    /// Puts the disc of `self` into a drive that a state gave, which has none.
    pub fn set_disc(&mut self, disc: Option<Arc<Disc>>) {
        self.disc = disc;
    }

    /// Leaves the drive as a BIOS does that has read a program with it: its interrupts are on, and it reads at
    /// double speed.
    pub(crate) fn leave_initialized(&mut self) {
        self.irq_enable = 0x1F;
        self.mode = mode::DOUBLE_SPEED;
    }

    /// Opens the lid and takes the disc out.
    pub fn open(&mut self, irq: &mut Irq, sched: &mut Scheduler, now: u64) {
        self.shell_open = true;
        self.shell_was_open = true;
        self.disc = None;
        self.motor = false;
        self.halt();
        (self.command, self.ready) = (None, None);
        self.second = Some((Second::Error(stat::SHELL | stat::ERROR, 0x08), now));
        self.schedule(irq, sched);
    }

    /// Closes the lid over `disc`.
    pub fn close(&mut self, disc: Option<Arc<Disc>>) {
        self.motor = disc.is_some();
        self.disc = disc;
        self.shell_open = false;
        self.sector = LEAD_IN;
        self.header = None;
    }

    pub fn is_open(&self) -> bool {
        self.shell_open
    }

    // ------------------------------------------------------------------ registers

    /// Reads register `n`.
    pub fn read(&mut self, n: u32, now: u64) -> u8 {
        match n {
            1 => {
                let v = self.peek(1, now);
                self.answer_read = (self.answer_read + 1) % 16;
                v
            }
            2 => self.read_data(),
            _ => self.peek(n, now),
        }
    }

    pub fn peek(&self, n: u32, now: u64) -> u8 {
        match n {
            0 => {
                self.bank
                    | u8::from(now < self.xa_until) << 2
                    | u8::from(self.parameters.is_empty()) << 3
                    | u8::from(self.parameters.len() < 16) << 4
                    | u8::from(self.answer_read < self.answer.len()) << 5
                    | u8::from(self.data.2 < self.data.1) << 6
                    | u8::from(self.command.is_some()) << 7
            }
            1 => self.answer.get(self.answer_read).copied().unwrap_or(0),
            2 => self.announced[usize::from(self.data.2)],
            _ if self.bank & 1 == 0 => self.irq_enable | 0xE0,
            _ => self.irq_flag | 0xE0,
        }
    }

    /// The next byte of the sector: past its end, one near there again and again.
    fn read_data(&mut self) -> u8 {
        let (from, to, at) = self.data;
        if at < to {
            self.data.2 += 1;
            return self.announced[usize::from(at)];
        }
        if to == from { 0 } else { self.announced[usize::from(to) - if to - from == 0x800 { 8 } else { 4 }] }
    }

    /// Fills `words` for DMA.
    pub fn dma_out(&mut self, words: &mut [u32]) {
        for w in words {
            *w = u32::from_le_bytes(std::array::from_fn(|_| self.read_data()));
        }
    }

    /// Whether there are data to read.
    pub fn has_data(&self) -> bool {
        self.data.2 < self.data.1
    }

    /// Writes register `n`.
    pub fn write(&mut self, n: u32, v: u8, now: u64, irq: &mut Irq, sched: &mut Scheduler) {
        match (n, self.bank) {
            (0, _) => self.bank = v & 3,
            (1, 0) => self.command = Some((v, now + ANSWER)),
            (2, 0) => {
                if self.parameters.len() < 16 {
                    self.parameters.push(v);
                }
            }
            (3, 0) => {
                if v & 0x80 == 0 {
                    self.data = (0, 0, 0);
                } else if self.data.2 >= self.data.1 {
                    let raw = &self.announced;
                    let (from, len) = match (self.mode & mode::WHOLE != 0, raw[15]) {
                        (true, _) => (12, 0x924),
                        (_, 1) => (16, 0x800),
                        _ => (24, 0x800),
                    };
                    self.data = (from, from + len, from);
                }
            }
            (2, 1) => {
                self.irq_enable = v & 0x1F;
                self.request(irq);
            }
            (3, 1) => {
                if self.irq_flag != 0 && self.irq_flag & !v == 0 {
                    self.quiet = now + GAP;
                }
                self.irq_flag &= !v;
                if v & 0x40 != 0 {
                    self.parameters.clear();
                }
            }
            (2, 2) => self.volumes[0][0] = v,
            (3, 2) => self.volumes[0][1] = v,
            (1, 3) => self.volumes[0][2] = v,
            (2, 3) => self.volumes[0][3] = v,
            (3, 3) => {
                self.xa_muted = v & 1 != 0;
                if v & 0x20 != 0 {
                    self.volumes[1] = self.volumes[0];
                }
            }
            _ => {}
        }
        self.schedule(irq, sched);
    }

    /// Requests the processor's interrupt if one that is enabled is flagged.
    fn request(&self, irq: &mut Irq) {
        if self.irq_flag & self.irq_enable != 0 {
            irq.raise(Line::Cdrom);
        }
    }

    fn schedule(&self, _irq: &mut Irq, sched: &mut Scheduler) {
        let mut at = self.next;
        if self.irq_flag == 0 {
            let waiting = [self.command.map(|c| c.1), self.second.map(|s| s.1), self.ready.map(|r| r.1)];
            for due in waiting.into_iter().flatten() {
                at = at.min(due.max(self.quiet));
            }
        }
        sched.set(Event::Cdrom, at);
    }

    // ------------------------------------------------------------------ what happens

    /// Something is due.
    pub fn event(&mut self, a: &mut Around<'_>) {
        if a.now >= self.next {
            match self.activity {
                Activity::Seeking(after) => self.arrive(after, a.now),
                Activity::Reading | Activity::Playing => self.next_sector(a),
                Activity::Idle => self.next = NEVER,
            }
        }
        if self.irq_flag == 0 && a.now >= self.quiet {
            // What came first is told first.
            let due = [self.ready.map(|r| r.1), self.second.map(|s| s.1), self.command.map(|c| c.1)];
            let first = (0..3).filter(|&i| due[i].is_some_and(|t| t <= a.now)).min_by_key(|&i| due[i]);
            match first {
                Some(0) => self.announce(),
                Some(1) => self.finish(),
                Some(2) => self.carry_out(a.now),
                _ => {}
            }
            self.request(a.irq);
        }
        self.schedule(a.irq, a.sched);
    }

    /// Answers with interrupt `irq`.
    fn reply(&mut self, irq: u8, answer: &[u8]) {
        self.irq_flag = irq;
        self.answer.clear();
        self.answer.extend(answer);
        self.answer_read = 0;
    }

    fn status(&self) -> u8 {
        let activity = match self.activity {
            Activity::Idle => 0,
            Activity::Seeking(_) => stat::SEEKING,
            Activity::Reading => stat::READING,
            Activity::Playing => stat::PLAYING,
        };
        let id_error = if self.mode & mode::IGNORE != 0 { stat::ID_ERROR } else { 0 };
        activity
            | id_error
            | if self.motor { stat::MOTOR } else { 0 }
            | if self.shell_was_open { stat::SHELL } else { 0 }
    }

    fn fail(&mut self, error: u8) {
        let status = self.status() | stat::ERROR;
        self.reply(5, &[status, error]);
    }

    fn announce(&mut self) {
        match self.ready.take() {
            Some((Ready::Sector, _)) => {
                self.announced.copy_from_slice(&self.incoming[..]);
                let status = self.status();
                self.reply(1, &[status]);
            }
            Some((Ready::Report(r), _)) => {
                let mut answer = [self.status(); 8];
                answer[1..].copy_from_slice(&r);
                self.reply(1, &answer);
            }
            None => {}
        }
    }

    /// Gives the second answer.
    fn finish(&mut self) {
        let Some((second, _)) = self.second.take() else { return };
        match second {
            Second::Status => {}
            Second::Stopped => self.motor = false,
            Second::Error(status, error) => return self.reply(5, &[status, error]),
            Second::Seek { data } => {
                let track = self.disc.as_ref().and_then(|d| d.track_at(self.sector));
                let fails = track.is_none_or(|t| data && t.kind == Kind::Audio);
                // Past the end of the disc, it stops.
                self.motor = track.is_some();
                if fails {
                    let status = self.status() | stat::SEEK_ERROR;
                    return self.reply(5, &[status, 4]);
                }
            }
            Second::Id => {
                let Some(disc) = &self.disc else { return self.reply(5, &[8, 0x40, 0, 0, 0, 0, 0, 0]) };
                if disc.tracks[0].kind == Kind::Audio {
                    return self.reply(5, &[0x0A, 0x90, 0, 0, 0, 0, 0, 0]);
                }
                let region = [b'S', b'C', b'E', self.region.letter()];
                let status = self.status();
                return self.reply(2, &[status, 0, 0x20, 0, region[0], region[1], region[2], region[3]]);
            }
        }
        let status = self.status();
        self.reply(2, &[status]);
    }

    /// Cycles between two sectors.
    fn sector_time(&self) -> u64 {
        (CPU_CLOCK / u64::from(SECTORS_PER_SECOND)) >> u32::from(self.mode & mode::DOUBLE_SPEED != 0)
    }

    /// The cycles that the head takes from a sector to another. It moves faster over longer distances.
    pub(crate) fn seek_time(from: u32, to: u32) -> u64 {
        SEEK + 40_000 * f64::from(to.abs_diff(from)).sqrt() as u64
    }

    /// The sector that the head is at.
    pub(crate) fn head(&self) -> u32 {
        self.sector
    }

    /// The head is at `sector` now, as something read up to there without commands.
    pub(crate) fn move_head(&mut self, sector: u32) {
        if matches!(self.activity, Activity::Idle) {
            self.sector = sector;
        }
    }

    /// Goes to the place that was set, if one was, and does `after` there.
    fn seek(&mut self, after: After, now: u64) {
        let to = self.target.take().unwrap_or(self.sector);
        let time = if self.motor { Self::seek_time(self.sector, to) } else { CPU_CLOCK };
        self.motor = true;
        self.sector = to;
        if let Some(disc) = &self.disc {
            disc.expect(When::Next, to..to + AHEAD);
        }
        self.any_read = false;
        self.activity = Activity::Seeking(after);
        self.next = now + time;
    }

    /// The seek is over.
    fn arrive(&mut self, after: After, now: u64) {
        match after {
            After::Answer { data } => {
                self.activity = Activity::Idle;
                self.next = NEVER;
                self.second = Some((Second::Seek { data }, now));
                self.header = None;
                let mut raw = [0; RAW_SECTOR];
                if self.disc.as_ref().and_then(|d| d.read(self.sector, &mut raw)) == Some(true) {
                    self.header = raw[12..20].try_into().ok();
                }
            }
            After::Read => {
                self.activity = Activity::Reading;
                self.next = now + self.sector_time();
            }
            After::Play => {
                self.activity = Activity::Playing;
                self.next = now + self.sector_time();
                self.track = self.disc.as_ref().and_then(|d| d.position(self.sector).track);
            }
        }
    }

    /// Stops reading, playing and seeking.
    fn halt(&mut self) {
        if self.activity == Activity::Reading && self.any_read {
            // It reads the last sector once more when it goes on.
            self.sector -= 1;
        }
        self.activity = Activity::Idle;
        self.any_read = false;
        self.next = NEVER;
        self.ready = None;
    }

    /// The next sector has come.
    fn next_sector(&mut self, a: &mut Around<'_>) {
        self.next += self.sector_time();
        let Some(disc) = self.disc.clone() else { return self.halt() };
        let mut raw = [0; RAW_SECTOR];
        let kind = disc.read(self.sector, &mut raw);
        disc.expect(When::Next, self.sector + 1..self.sector + 1 + AHEAD);
        let position = disc.position(self.sector);
        if self.activity == Activity::Playing {
            let ended = kind.is_none();
            if ended || self.mode & mode::AUTO_PAUSE != 0 && position.track != self.track {
                self.halt();
                self.motor = !ended;
                let status = self.status();
                self.second = None;
                self.reply(4, &[status]);
                return self.request(a.irq);
            }
            self.play(&raw, kind == Some(false), a);
            if self.mode & mode::REPORT != 0 {
                self.report(&raw, &position, a.now);
            }
        } else {
            if kind.is_none() {
                self.halt();
                let status = self.status();
                self.reply(4, &[status]);
                return self.request(a.irq);
            }
            self.any_read = true;
            if kind == Some(true) {
                self.header = raw[12..20].try_into().ok();
            }
            self.deliver(&raw, kind == Some(true), a);
        }
        self.sector += 1;
    }

    /// A sector was read: it goes to the audio decoder, or it waits for the processor.
    fn deliver(&mut self, raw: &[u8; RAW_SECTOR], data: bool, a: &mut Around<'_>) {
        if data && raw[15] == 2 {
            let is_audio = raw[18] & 0x44 == 0x44;
            let fits = self.mode & mode::FILTER == 0 || (raw[16], raw[17]) == self.filter;
            if is_audio && self.mode & mode::XA != 0 {
                if fits {
                    let mut samples = Vec::new();
                    self.xa.sector(raw, &mut samples);
                    self.xa_until = a.now + samples.len() as u64 * crate::spu::SAMPLE_CYCLES;
                    if self.xa_muted || self.muted {
                        samples.fill([0; 2]);
                    }
                    self.play_samples(samples, a.spu);
                }
                return;
            }
            if is_audio && self.mode & mode::FILTER != 0 {
                return;
            }
        }
        *self.incoming = *raw;
        let since = self.ready.map_or(a.now, |r| r.1);
        self.ready = Some((Ready::Sector, since));
    }

    /// Sends a sector of a track to the SPU; tracks of data are silent.
    fn play(&mut self, raw: &[u8; RAW_SECTOR], audio: bool, a: &mut Around<'_>) {
        // At double speed, every other sample is left out.
        let step = if self.mode & mode::DOUBLE_SPEED != 0 { 8 } else { 4 };
        let heard = audio && !self.muted;
        let samples = raw
            .chunks_exact(step)
            .map(|s| if heard { [i16::from_le_bytes([s[0], s[1]]), i16::from_le_bytes([s[2], s[3]])] } else { [0; 2] })
            .collect();
        self.play_samples(samples, a.spu);
    }

    fn play_samples(&self, mut samples: Vec<[i16; 2]>, spu: &mut Spu) {
        let [ll, lr, rr, rl] = self.volumes[1].map(i32::from);
        for s in &mut samples {
            let [l, r] = s.map(i32::from);
            *s = [(l * ll + r * rl) >> 7, (l * lr + r * rr) >> 7].map(|v| v.clamp(-0x8000, 0x7FFF) as i16);
        }
        // What does not fit a second is lost: the SPU plays at its own speed.
        if spu.cd_waiting() < crate::spu::SAMPLE_RATE as usize {
            spu.play_cd(samples);
        }
    }

    /// Reports the place that plays, every tenth sector.
    fn report(&mut self, raw: &[u8; RAW_SECTOR], p: &ok_disc::Position, now: u64) {
        let [amm, ass, asect] = to_msf(p.sector);
        if asect & 0xF != 0 {
            return;
        }
        let side = usize::from(asect >> 4 & 1);
        let peak = raw.chunks_exact(4).map(|s| i16::from_le_bytes([s[2 * side], s[2 * side + 1]]).unsigned_abs());
        let peak = (peak.max().unwrap_or(0).min(0x7FFF) | (side as u16) << 15).to_le_bytes();
        let [m, s, f] = if asect & 0x10 == 0 {
            [amm, ass, asect]
        } else {
            let [m, s, f] = to_msf(p.in_track);
            [m, s | 0x80, f]
        };
        let track = p.track.map_or(0xAA, |t| to_bcd(t.into()));
        self.ready = Some((Ready::Report([track, p.index, m, s, f, peak[0], peak[1]]), now));
    }

    // ------------------------------------------------------------------ commands

    fn carry_out(&mut self, now: u64) {
        let Some((command, _)) = self.command.take() else { return };
        let parameters = std::mem::take(&mut self.parameters);
        let count = parameters.len();
        let expected = match command {
            0x03 => usize::from(count > 0),
            0x02 => 3,
            0x0D | 0x1D => 2,
            0x0E | 0x12 | 0x14 => 1,
            0x19 => count.max(1),
            0x1C | 0x1F => count,
            _ => 0,
        };
        if !matches!(command, 0x01..=0x16 | 0x19..=0x1E) {
            return self.fail(BAD_COMMAND);
        }
        if count != expected {
            return self.fail(WRONG_COUNT);
        }
        if self.disc.is_none() && matches!(command, 0x02..=0x09 | 0x0B..=0x0D | 0x10..=0x16 | 0x1B | 0x1D) {
            return self.fail(NOT_READY);
        }
        let before = self.status();
        let mut answer = vec![before];
        match command {
            0x01 => self.shell_was_open = self.shell_open,
            0x02 => match [0, 1, 2].map(|i| from_bcd(parameters[i])) {
                [Some(m), Some(s @ 0..60), Some(f @ 0..75)] => {
                    self.target = Some((m * 60 + s) * SECTORS_PER_SECOND + f);
                }
                _ => return self.fail(BAD_PARAMETER),
            },
            0x03 => {
                let track = parameters.first().and_then(|&t| from_bcd(t)).filter(|&t| t != 0);
                if let (Some(track), Some(disc)) = (track, &self.disc) {
                    let chosen = disc.tracks.iter().find(|t| u32::from(t.number) == track);
                    let track = chosen.or_else(|| disc.track_at(self.sector)).unwrap_or(&disc.tracks[0]);
                    self.target = Some(track.start);
                }
                if self.target.is_some() || self.activity != Activity::Playing {
                    self.ready = None;
                    self.seek(After::Play, now);
                }
            }
            // Fast forward and backward: from second to second, while something plays.
            0x04 | 0x05 => {
                if self.activity != Activity::Playing {
                    return self.fail(NOT_READY);
                }
                let step = 4 * SECTORS_PER_SECOND;
                self.sector =
                    if command == 4 { self.sector + step } else { self.sector.saturating_sub(step).max(LEAD_IN) };
            }
            0x06 | 0x1B => {
                let to = self.target.unwrap_or(self.sector);
                let audio = self.disc.as_ref().and_then(|d| d.track_at(to)).is_some_and(|t| t.kind == Kind::Audio);
                if audio && self.mode & mode::CDDA == 0 {
                    return self.fail(BAD_COMMAND);
                }
                if self.target.is_some() || self.activity != Activity::Reading {
                    self.ready = None;
                    self.seek(After::Read, now);
                }
            }
            0x07 => {
                if self.motor {
                    return self.fail(WRONG_COUNT);
                }
                self.motor = true;
                self.second = Some((Second::Status, now + CPU_CLOCK));
            }
            0x08 => {
                let time = if self.motor { STOP } else { PAUSE_IDLE };
                self.halt();
                self.second = Some((Second::Stopped, now + time));
                answer[0] = self.status();
            }
            0x09 => {
                if matches!(self.activity, Activity::Seeking(_)) {
                    self.halt();
                    return self.fail(NOT_READY);
                }
                let time = if self.activity == Activity::Idle { PAUSE_IDLE } else { PAUSE };
                self.halt();
                self.second = Some((Second::Status, now + time));
            }
            0x0A => {
                self.halt();
                self.motor = self.disc.is_some();
                self.mode = mode::WHOLE;
                self.target = None;
                answer[0] = self.status();
                self.second = Some((Second::Status, now + INIT));
            }
            0x0B => self.muted = true,
            0x0C => self.muted = false,
            0x0D => self.filter = (parameters[0], parameters[1]),
            0x0E => {
                let kept = if parameters[0] & mode::IGNORE != 0 { self.mode & mode::WHOLE } else { 0 };
                self.mode = parameters[0] & !(if kept != 0 { mode::WHOLE } else { 0 }) | kept;
            }
            0x0F => answer.extend([self.mode, 0, self.filter.0, self.filter.1]),
            0x10 => match self.header {
                Some(h) if !matches!(self.activity, Activity::Seeking(_) | Activity::Playing) => answer = h.to_vec(),
                _ => return self.fail(NOT_READY),
            },
            0x11 => {
                let Some(disc) = self.disc.as_ref().filter(|_| self.motor) else { return self.fail(NOT_READY) };
                let read = matches!(self.activity, Activity::Reading | Activity::Playing);
                let p = disc.position(if read { self.sector.max(1) - 1 } else { self.sector });
                answer = vec![p.track.map_or(0xAA, |t| to_bcd(t.into())), p.index];
                answer.extend(to_msf(p.in_track));
                answer.extend(to_msf(p.sector));
            }
            0x12 => {
                match parameters[0] {
                    0 => return self.fail(BAD_PARAMETER),
                    1 => self.second = Some((Second::Status, now + SEEK)),
                    _ => self.second = Some((Second::Error(stat::SEEK_ERROR | stat::MOTOR, 0x40), now + SEEK)),
                }
                self.halt();
            }
            0x13 => {
                if let Some(disc) = &self.disc {
                    let numbers = [&disc.tracks[0], &disc.tracks[disc.tracks.len() - 1]].map(|t| t.number);
                    answer.extend(numbers.map(|n| to_bcd(n.into())));
                }
            }
            0x14 => {
                let Some(disc) = &self.disc else { return self.fail(NOT_READY) };
                let start = match from_bcd(parameters[0]) {
                    Some(0) => Some(disc.end),
                    Some(n) => disc.tracks.iter().find(|t| u32::from(t.number) == n).map(|t| t.start),
                    None => None,
                };
                let Some(start) = start else { return self.fail(BAD_PARAMETER) };
                answer.extend(&to_msf(start)[..2]);
            }
            0x15 | 0x16 => {
                self.ready = None;
                self.seek(After::Answer { data: command == 0x15 }, now);
            }
            0x19 => match self.test(&parameters) {
                Some(v) => answer = v,
                None => return self.fail(BAD_PARAMETER),
            },
            0x1A => {
                if self.shell_open {
                    self.reply(5, &[0x11, 0x80]);
                    return;
                }
                self.second = Some((Second::Id, now + GET_ID));
            }
            0x1C => {
                self.halt();
                self.mode = mode::WHOLE;
            }
            0x1D => {
                // The table of contents, whose entries this does not have.
                self.second = Some((Second::Error(stat::MOTOR | stat::SEEK_ERROR, 4), now + 6 * CPU_CLOCK));
            }
            0x1E => {
                self.halt();
                self.second = Some((Second::Status, now + READ_TOC));
            }
            _ => return self.fail(BAD_COMMAND),
        }
        if command != 0x1A && command != 0x01 && self.activity != Activity::Idle {
            // A command that starts something takes the place of what was to be answered yet.
            if matches!(command, 0x03 | 0x06 | 0x1B | 0x15 | 0x16) {
                self.second = None;
            }
        }
        self.reply(3, &answer);
    }

    /// The commands for testing: those that programs use.
    fn test(&self, parameters: &[u8]) -> Option<Vec<u8>> {
        Some(match parameters[0] {
            0x04 => vec![self.status()],
            0x05 => vec![0, 0],
            0x20 => vec![0x95, 0x05, 0x16, 0xC1],
            0x21 => vec![u8::from(self.shell_open) << 1],
            0x22 => [&b"for Japan"[..], b"for U/C", b"for Europe"][self.region as usize].to_vec(),
            _ => return None,
        })
    }

    /// What a debugger shows of the drive.
    pub fn view(&self) -> DriveState {
        DriveState {
            status: self.status(),
            mode: self.mode,
            sector: self.sector,
            target: self.target,
            activity: match self.activity {
                Activity::Idle => "idle",
                Activity::Seeking(_) => "seeking",
                Activity::Reading => "reading",
                Activity::Playing => "playing",
            },
            filter: self.filter,
            interrupt: self.irq_flag,
            interrupt_enable: self.irq_enable,
            command_waits: self.command.map(|c| c.0),
            data_left: self.data.1 - self.data.2,
        }
    }
}

/// The drive's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DriveState {
    pub status: u8,
    pub mode: u8,
    /// Counted from minute 0 of the disc on.
    pub sector: u32,
    pub target: Option<u32>,
    pub activity: &'static str,
    pub filter: (u8, u8),
    pub interrupt: u8,
    pub interrupt_enable: u8,
    pub command_waits: Option<u8>,
    pub data_left: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Host {
        cd: Cdrom,
        irq: Irq,
        sched: Scheduler,
        spu: Spu,
        now: u64,
    }

    impl Host {
        fn new() -> Self {
            Self::with(ok_disc::testing::iso(&[("A", &[1; 5000])]))
        }

        fn with(mut image: Vec<u8>) -> Self {
            image[4 * 2048..][..72]
                .copy_from_slice(b"          Licensed  by          Sony Computer Entertainment Euro pe     ");
            let disc = Disc::from_bytes(image, DATA_MODE).unwrap();
            assert_eq!(Region::of(&disc), Some(Region::Europe));
            let cd = Cdrom::new(Region::Europe, Some(Arc::new(disc)));
            let mut h = Self { cd, irq: Irq::default(), sched: Scheduler::default(), spu: Spu::default(), now: 1000 };
            h.write(0, 1);
            h.write(2, 0x1F);
            h
        }

        fn write(&mut self, n: u32, v: u8) {
            self.cd.write(n, v, self.now, &mut self.irq, &mut self.sched);
        }

        /// The next interrupt and its answer, acknowledged.
        fn wait(&mut self) -> (u8, Vec<u8>) {
            loop {
                self.now = self.sched.deadline();
                assert_ne!(self.now, NEVER, "nothing is to come");
                assert!(self.sched.take(Event::Cdrom, self.now));
                let (now, irq, sched, spu) = (self.now, &mut self.irq, &mut self.sched, &mut self.spu);
                let _ = spu.run(now);
                self.cd.event(&mut Around { now, irq, sched, spu });
                self.write(0, 1);
                let flag = self.cd.read(3, self.now) & 7;
                if flag != 0 {
                    assert_eq!(std::mem::take(&mut self.irq.status), 1 << Line::Cdrom as u32);
                    let mut answer = Vec::new();
                    while self.cd.read(0, self.now) & 0x20 != 0 {
                        answer.push(self.cd.read(1, self.now));
                    }
                    self.write(3, 0x1F);
                    return (flag, answer);
                }
            }
        }

        fn command(&mut self, command: u8, parameters: &[u8]) -> (u8, Vec<u8>) {
            self.write(0, 0);
            for &p in parameters {
                self.write(2, p);
            }
            self.write(1, command);
            assert_eq!(self.cd.read(0, self.now) & 0x80, 0x80);
            self.wait()
        }
    }

    #[test]
    fn sectors_are_read_from_the_place_set() {
        let mut h = Host::new();
        assert_eq!(h.command(0x0E, &[0x80]), (3, vec![2]));
        assert_eq!(h.command(0x02, &[0x00, 0x02, 0x16]), (3, vec![2]));
        assert_eq!(h.command(0x06, &[]), (3, vec![2]));
        assert_eq!(h.command(0x01, &[]), (3, vec![0x42]));
        assert_eq!(h.wait(), (1, vec![0x22]));
        h.write(0, 0);
        h.write(3, 0x80);
        let mut words = [0; 0x200];
        assert!(h.cd.has_data());
        h.cd.dma_out(&mut words);
        assert_eq!(words[0].to_le_bytes(), *b"\x01CD0");
        assert!(!h.cd.has_data());
        assert_eq!(h.command(0x10, &[]), (3, vec![0, 2, 0x16, 2, 0, 0, 8, 0]));
        let before = h.now;
        assert_eq!(h.wait().0, 1);
        assert!(h.now - before < 225_792);
        assert_eq!(h.command(0x09, &[]), (3, vec![0x22]));
        assert_eq!(h.wait(), (2, vec![2]));
        assert_eq!(h.sched.deadline(), NEVER);
    }

    /// The disc is told which sectors are next before the first of them is read, from the seek on.
    #[test]
    fn the_disc_is_told_which_sectors_are_next() {
        let mut h = Host::with(ok_disc::testing::iso(&[("A", &[1; 700 * 2048])]));
        assert_eq!(h.command(0x02, &[0, 2, 0x52]), (3, vec![2]));
        assert_eq!(h.command(0x06, &[]), (3, vec![2]));
        let first = 2 * SECTORS_PER_SECOND + 52;
        for sector in first..first + 100 {
            assert_eq!(h.cd.disc().unwrap().expected(When::Next), sector..sector + AHEAD);
            assert_eq!(h.wait().0, 1);
        }
    }

    #[test]
    fn a_seek_past_the_disc_stops_it() {
        let mut h = Host::new();
        assert_eq!(h.command(0x02, &[0x70, 0, 0]), (3, vec![2]));
        assert_eq!(h.command(0x15, &[]), (3, vec![2]));
        assert_eq!(h.wait(), (5, vec![4, 4]));
        assert_eq!(h.command(0x11, &[]), (5, vec![1, 0x80]));
        assert_eq!(h.command(0x02, &[0, 2, 0x16]), (3, vec![0]));
        assert_eq!(h.command(0x15, &[]), (3, vec![0]));
        assert_eq!(h.wait(), (2, vec![2]));
        assert_eq!(h.command(0x11, &[]), (3, vec![1, 1, 0, 0, 0x16, 0, 2, 0x16]));
    }

    #[test]
    fn the_disc_is_identified() {
        let mut h = Host::new();
        assert_eq!(h.command(0x1A, &[]), (3, vec![2]));
        assert_eq!(h.wait(), (2, vec![2, 0, 0x20, 0, b'S', b'C', b'E', b'E']));
        assert_eq!(h.command(0x13, &[]), (3, vec![2, 1, 1]));
        assert_eq!(h.command(0x14, &[1]), (3, vec![2, 0, 2]));
        assert_eq!(h.command(0x14, &[2]), (5, vec![3, 0x10]));
        assert_eq!(h.command(0x02, &[0x0A, 0, 0]), (5, vec![3, 0x10]));
        assert_eq!(h.command(0x02, &[0]), (5, vec![3, 0x20]));
        assert_eq!(h.command(0x57, &[]), (5, vec![3, 0x40]));
        h.cd.open(&mut h.irq, &mut h.sched, h.now);
        assert_eq!(h.wait(), (5, vec![0x11, 8]));
        assert_eq!(h.command(0x01, &[]), (3, vec![0x10]));
        h.cd.close(None);
        assert_eq!(h.command(0x01, &[]), (3, vec![0x10]));
        assert_eq!(h.command(0x01, &[]), (3, vec![0]));
        assert_eq!(h.command(0x06, &[]), (5, vec![1, 0x80]));
    }
}
