//! What ok-emu and a console core see of each other.
//!
//! - [`Machine`] is a console with a ROM loaded, as the shared code runs it (`ok-run`:
//!   sessions, input movies, the emulation thread, the window, headless runs, benchmarks).
//!   A core implements it for its emulator. The shared code is generic over the machine, so
//!   a core's own tools (a debugger, MCP tools) work on the same session with the machine's
//!   real type.
//! - [`Core`] is a whole core as the `ok-emu` executable sees it: a name, the file names it
//!   takes, and a command line. `ok_run::CoreOf` makes one from a machine and the rest of
//!   what a core brings (`ok_run::Console`, whose documentation says what adding a core
//!   takes).

use std::fmt::{Debug, Display};
use std::path::{Path, PathBuf};

/// A console core, as the executable sees it.
pub trait Core: Sync {
    /// Short name, as `--core` takes it and as it names the core's data directory.
    fn name(&self) -> &'static str;

    /// The console it emulates, for people.
    fn system(&self) -> &'static str;

    /// The file name extensions of its ROMs, in lower case without the dot. A file with one
    /// of them on the command line chooses this core.
    fn extensions(&self) -> &'static [&'static str];

    /// Its command line: a command whose subcommands (`info`, `run`, ...) are the core's,
    /// with the arguments and the output that the core gives each.
    fn cli(&self) -> clap::Command;

    /// Run the subcommand in `matches`, which [`Core::cli`] parsed.
    fn run(&self, matches: &clap::ArgMatches, host: &Host<'_>) -> anyhow::Result<()>;
}

/// What the executable gives a core to run with.
#[derive(Clone)]
pub struct Host<'a> {
    /// The window system, for the commands that open a window.
    pub ui: &'a dyn ok_ui::Backend,
    /// The core's own directory for the user's data (saved states, cheats, input movies).
    pub data_dir: PathBuf,
    /// ok-emu's configuration directory, for files that the user puts there.
    pub config_dir: PathBuf,
}

impl Host<'_> {
    /// The directories in which a core looks for dumps of its console's own ROMs, such as a BIOS,
    /// after those of the game: `bios` in the current directory and in [`Host::config_dir`].
    pub fn bios_dirs(&self) -> Vec<PathBuf> {
        vec!["bios".into(), self.config_dir.join("bios")]
    }
}

impl Debug for Host<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("data_dir", &self.data_dir)
            .field("config_dir", &self.config_dir)
            .finish_non_exhaustive()
    }
}

/// A console with a ROM loaded.
///
/// Emulation is deterministic: a machine in a given state that gets the same input, events
/// and resets frame by frame goes through the same states, pictures and sound. Input movies
/// and the comparisons of builds rest on it.
pub trait Machine: Sized + Send + 'static {
    /// The core's name, as in [`Core::name`]; with [`Machine::VERSION`] it names the emulator
    /// in the header of an input movie.
    const NAME: &'static str;
    /// As in [`Core::system`].
    const SYSTEM: &'static str;
    /// As in [`Core::extensions`].
    const EXTENSIONS: &'static [&'static str];
    const VERSION: &'static str;
    /// The first 8 bytes and the format version of the core's input movies, whose frame
    /// records it encodes itself ([`Machine::encode_frame`]).
    const MOVIE_MAGIC: &'static [u8; 8];
    const MOVIE_VERSION: u32;
    /// The audio that [`Machine::take_audio`] gives: samples a second, and channels, whose
    /// samples alternate.
    const SAMPLE_RATE: u32;
    const CHANNELS: u32;

    /// How to build the machine, besides the ROM (e.g. which CPU engine runs it).
    type Config: Clone + Debug + Send + 'static;
    /// The state of the controllers, as a frame sees it.
    type Input: Input;
    /// Something else that is done to the console as a frame starts, and that an input movie
    /// records with the frame (e.g. a card swiped past a reader).
    type Event: Copy + Debug + PartialEq + Send + Sync + 'static;
    /// Why a frame stopped before its end (e.g. a breakpoint). It reads as a short message
    /// for the window title.
    type Stop: Clone + Debug + Display + PartialEq + Send + 'static;
    /// Counts of the work that emulating took, for the benchmark.
    type Work: Work;
    /// Facts about the machine that the window's thread reads while the emulation thread
    /// runs it.
    type Shared: Default + Debug + Send + Sync + 'static;
    type Error: std::error::Error + Send + Sync + 'static;

    /// Load the ROM image in `path` and power the machine on.
    fn load(path: &Path, config: &Self::Config) -> Result<Self, Self::Error>;

    /// What tells the ROM from every other: the SHA-1 of its contents in hex. It names the
    /// ROM's files in the data directory and ties an input movie to the ROM.
    fn rom_id(&self) -> String;

    /// The pictures of the core's machines.
    fn video() -> Video;

    /// What runs the CPU (e.g. "jit"), for the window title and reports.
    fn engine(&self) -> &'static str;

    /// Frames a second, as the console runs now: a program may be able to change it (PAL to NTSC,
    /// say).
    fn frame_rate(&self) -> f64;

    /// Frames finished since the machine was built. It only grows, through power cycles and
    /// state loads that set the console's own count back: a movie finds its frame by it.
    fn frames_run(&self) -> u64;

    /// Set the controllers for what runs next.
    fn set_input(&mut self, input: Self::Input);

    /// Whether `event` can be done to the console, and why not (e.g. the cartridge has
    /// nothing to swipe a card past).
    fn accepts(&self, event: &Self::Event) -> Result<(), Self::Error>;

    /// Do `event` to the console; a frame is about to start.
    fn deliver(&mut self, event: Self::Event);

    /// Press the reset button, or with `hard` switch the power off and on, which keeps what
    /// a battery keeps.
    fn reset(&mut self, hard: bool);

    /// Run to the end of the frame, or until something stops it. It ends with the
    /// instruction in which the frame ends, which (a long DMA, say) can run past the end of
    /// the next one too: [`Machine::frames_run`] then grows by more than one.
    fn run_frame(&mut self) -> Result<(), Self::Stop>;

    /// The last finished frame.
    fn picture(&self) -> Picture<'_>;

    /// The audio produced since the last call.
    fn take_audio(&mut self) -> Vec<f32>;

    /// The whole state of the machine, to load into a machine with the same ROM.
    fn save_state(&self) -> Vec<u8>;

    fn load_state(&mut self, data: &[u8]) -> Result<(), Self::Error>;

    /// The memory that a battery keeps (a game's saves); empty if the machine has none.
    fn battery(&self) -> Vec<u8>;

    /// Restore the battery-backed memory, as far as `data` fits it.
    fn load_battery(&mut self, data: &[u8]);

    /// Add and enable a cheat given by its code, whose forms are the core's.
    fn add_cheat(&mut self, code: &str) -> Result<(), Self::Error>;

    /// The cheat list as JSON, to keep with the ROM and give back to [`Machine::load_cheats`].
    fn cheats_json(&self) -> String;

    /// Replace the cheat list with a saved one; returns how many cheats it has.
    fn load_cheats(&mut self, json: &str) -> Result<usize, String>;

    /// The codes of the enabled cheats, sorted. An input movie names them: cheats change
    /// what a game does.
    fn enabled_cheats(&self) -> Vec<String>;

    /// Append the record of one frame of an input movie.
    fn encode_frame(frame: &FrameInput<Self::Input, Self::Event>, out: &mut Vec<u8>);

    /// Decode the record at the start of `data`: the frame and the bytes it took, `None` if
    /// `data` ends within it (a recording cut short), or what is wrong with it.
    #[allow(clippy::type_complexity)]
    fn decode_frame(data: &[u8]) -> Result<Option<(FrameInput<Self::Input, Self::Event>, usize)>, String>;

    /// What `--press WHAT@FRAME` of a headless run does: buttons held on the first
    /// controller (`a+right`), or an event.
    fn parse_press(what: &str) -> Result<Pressed<Self::Input, Self::Event>, String>;

    /// The work done since the machine was built. Its counts only grow, through power cycles
    /// and state loads that set the console's clocks back: the benchmark subtracts each
    /// frame's from the next one's.
    fn work(&self) -> Self::Work;

    /// Tell the window's thread about the machine, or that there is none; called when a ROM
    /// was loaded.
    fn publish(machine: Option<&Self>, shared: &Self::Shared);
}

/// The state of a console's controllers.
pub trait Input: Copy + Default + PartialEq + Debug + Send + Sync + 'static {
    /// The buttons that either holds: the keyboard's with a gamepad's, the player's with
    /// those that a remote control holds.
    fn merge(self, other: Self) -> Self;
}

/// One byte, or for controllers of more than 8 buttons one word, of buttons per controller,
/// for consoles with 1, 2 or 4 of them.
macro_rules! buttons_per_controller {
    ($($buttons:ty: $($controllers:literal),*;)*) => {$($(
        impl Input for [$buttons; $controllers] {
            fn merge(mut self, other: Self) -> Self {
                for (a, b) in self.iter_mut().zip(other) {
                    *a |= b;
                }
                self
            }
        }
    )*)*};
}
buttons_per_controller! {
    u8: 1, 2, 4;
    u16: 1, 2, 4;
}

/// A button on the console itself, pressed before a frame runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameCommand {
    #[default]
    None,
    Reset,
    PowerCycle,
}

/// What a frame runs with, as an input movie records it. The console performs the command,
/// then the event, before the frame runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInput<I, E> {
    pub input: I,
    pub command: FrameCommand,
    pub event: Option<E>,
}

impl<I: Default, E> Default for FrameInput<I, E> {
    fn default() -> Self {
        Self { input: I::default(), command: FrameCommand::None, event: None }
    }
}

/// What a `--press` names (see [`Machine::parse_press`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressed<I, E> {
    Input(I),
    Event(E),
}

/// The pictures of a core's machines.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Video {
    /// The size of a picture, in pixels of the console's usual shape (see [`Picture`]).
    pub width: u32,
    pub height: u32,
    /// How many times as many columns and lines a picture can have at most: `[1, 1]` for a
    /// console whose pictures keep the size above.
    pub max_scale: [u32; 2],
    /// Other counts of columns that a picture can have, at most as many as the largest above: for
    /// a console whose lines can also hold another number of dots, wider or narrower ones, in the
    /// same part of the screen.
    pub other_widths: &'static [u32],
    /// Other counts of lines, more or fewer: for a console whose fields can have another number of
    /// lines, as those of PAL and NTSC, in the same part of the screen.
    pub other_heights: &'static [u32],
    /// The colour of every value that a pixel can have, from 0 on.
    pub palette: Vec<[u8; 3]>,
    /// Whether some pictures have colours of 24 bits instead ([`Picture::deep`]).
    pub deep: bool,
}

/// A picture of a machine: `width`×`height` pixels, line by line. Its size is that of
/// [`Video`] with the columns and the lines each repeated a whole number of times, up to
/// [`Video::max_scale`]: a console that draws some frames with twice as many pixels to a line,
/// or interlaced with twice as many lines, gives those frames that size, and its others the
/// usual one. Its columns can also be as many as one of [`Video::other_widths`], its lines as many
/// as one of [`Video::other_heights`]. What is shown of it ([`Video`]'s part that a view chooses)
/// covers the same part of the screen either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture<'a> {
    /// From the first pixel of the first line to the last pixel of the last, a word each, or two
    /// if it is `deep`.
    pub pixels: &'a [u16],
    pub width: u32,
    pub height: u32,
    /// Words from the start of a line to the start of the next, those of a line or more: a core
    /// whose lines are drawn into a buffer wider than some of its pictures gives the buffer as
    /// it is, rather than copy the lines next to each other as every frame ends.
    pub stride: u32,
    /// The pixels are colours of 24 bits instead of values of [`Video::palette`]: red in the low
    /// byte of the first word, green in its high byte, blue in the low byte of the second.
    pub deep: bool,
}

impl<'a> Picture<'a> {
    /// A picture of [`Video::palette`]'s colours whose lines follow each other.
    pub fn packed(pixels: &'a [u16], width: u32, height: u32) -> Self {
        Self { pixels, width, height, stride: width, deep: false }
    }

    /// The words of a line.
    pub fn line_words(self) -> u32 {
        if self.deep { 2 * self.width } else { self.width }
    }

    /// Its lines, of `width` pixels each.
    pub fn lines(self) -> impl Iterator<Item = &'a [u16]> {
        let (words, stride) = (self.line_words() as usize, self.stride as usize);
        (0..self.height as usize).map(move |y| &self.pixels[y * stride..][..words])
    }
}

impl Video {
    /// Whether `picture` has the usual size, and the palette's colours.
    pub fn is_usual(&self, picture: Picture<'_>) -> bool {
        (picture.width, picture.height) == (self.width, self.height) && !picture.deep
    }

    /// The pixels of a picture of this size, `[columns, lines]` times as many, are allowed.
    pub fn allows(&self, picture: Picture<'_>) -> bool {
        let fits = |n: u32, of: u32, max: u32| of > 0 && n.is_multiple_of(of) && (1..=max).contains(&(n / of));
        (fits(picture.width, self.width, self.max_scale[0]) || self.other_widths.contains(&picture.width))
            && (fits(picture.height, self.height, self.max_scale[1]) || self.other_heights.contains(&picture.height))
            && (self.deep || !picture.deep)
            && picture.stride >= picture.line_words()
            && picture.pixels.len() == ((picture.height - 1) * picture.stride + picture.line_words()) as usize
    }

    /// A picture as RGBA8, its lines next to each other.
    pub fn rgba(&self, picture: Picture<'_>) -> Vec<u8> {
        let mut out = Vec::with_capacity((picture.width * picture.height * 4) as usize);
        if picture.deep {
            for px in picture.lines().flat_map(|line| line.as_chunks::<2>().0) {
                let ([r, g], [b, _]) = (px[0].to_le_bytes(), px[1].to_le_bytes());
                out.extend_from_slice(&[r, g, b, 0xFF]);
            }
            return out;
        }
        for &px in picture.lines().flatten() {
            let [r, g, b] = self.palette.get(usize::from(px)).copied().unwrap_or_default();
            out.extend_from_slice(&[r, g, b, 0xFF]);
        }
        out
    }
}

/// Counts of the work a machine did, between two moments or since power-on.
pub trait Work: Copy + Default + Send + 'static {
    /// Columns that [`Work::slowest_row`] adds to the table of the slowest frames, each
    /// headed by its name.
    const SLOWEST_COLUMNS: &'static str;

    /// Cycles of the console's CPU.
    fn cycles(&self) -> u64;

    /// The work done since `earlier`.
    fn since(self, earlier: Self) -> Self;

    /// Every count with its name, for the benchmark's frame log.
    fn fields(&self) -> Vec<(&'static str, u64)>;

    /// Where the work of `frames` frames went, as the lines of the benchmark's report.
    fn report(&self, frames: u64) -> String;

    /// The counts of one frame under [`Work::SLOWEST_COLUMNS`].
    fn slowest_row(&self) -> String;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inputs_merge_per_controller() {
        assert_eq!([0x01u8, 0x80].merge([0x10, 0x80]), [0x11, 0x80]);
        assert_eq!([0x0800u16, 0x0001].merge([0x0010, 0x8000]), [0x0810, 0x8001]);
    }

    #[test]
    fn pixels_without_a_colour_are_black() {
        let video = Video { width: 2, height: 1, max_scale: [1, 1], palette: vec![[1, 2, 3]], ..Video::default() };
        assert_eq!(video.rgba(Picture::packed(&[0, 7], 2, 1)), [1, 2, 3, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn pictures_repeat_the_usual_size() {
        let video = Video {
            width: 4,
            height: 2,
            max_scale: [2, 1],
            other_widths: &[3],
            other_heights: &[5],
            ..Video::default()
        };
        let px = [0u16; 20];
        let picture = |w: u32, h: u32| Picture::packed(&px[..(w * h) as usize], w, h);
        assert!(video.allows(picture(4, 2)) && video.is_usual(picture(4, 2)));
        assert!(video.allows(picture(8, 2)) && !video.is_usual(picture(8, 2)));
        assert!(!video.allows(picture(6, 2)), "not a whole number of times");
        assert!(video.allows(picture(3, 2)) && !video.is_usual(picture(3, 2)), "one of the other widths");
        assert!(video.allows(picture(4, 5)) && !video.is_usual(picture(4, 5)), "the other height");
        assert!(!video.allows(picture(4, 4)), "lines cannot double");
        assert!(!video.allows(Picture { pixels: &px[..3], ..picture(4, 2) }), "too few pixels");
        let wider = Picture { pixels: &px[..12], stride: 8, ..picture(4, 2) };
        assert!(video.allows(wider) && video.is_usual(wider), "lines 8 pixels apart");
        assert!(!video.allows(Picture { pixels: &px[..8], ..wider }), "too few pixels for the stride");
        assert!(!video.allows(Picture { stride: 2, ..picture(4, 2) }), "lines that overlap");
        let deep = Picture { pixels: &px[..16], stride: 8, deep: true, ..picture(4, 2) };
        assert!(!video.allows(deep));
        let video = Video { deep: true, ..video };
        assert!(video.allows(deep) && !video.is_usual(deep) && video.allows(picture(4, 2)));
        assert!(!video.allows(Picture { pixels: &px[..8], stride: 4, ..deep }), "a word a pixel");
    }

    #[test]
    fn deep_pictures_hold_their_colours() {
        let px = [0x0201, 0x0003, 0x0504, 0x0006, 9, 9, 0x0807, 0x0009, 0xFFFF, 0x00FF];
        let picture = Picture { pixels: &px, width: 2, height: 2, stride: 6, deep: true };
        let bytes = [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 255, 255, 255, 255];
        assert_eq!(Video::default().rgba(picture), bytes);
    }

    /// The pixels between the end of a line and the start of the next are not the picture's.
    #[test]
    fn a_picture_s_lines_are_stride_pixels_apart() {
        let px: Vec<u16> = (0..10).collect();
        let picture = Picture { pixels: &px, width: 3, height: 2, stride: 7, deep: false };
        assert_eq!(picture.lines().collect::<Vec<_>>(), [&[0, 1, 2], &[7, 8, 9]]);
        let video = Video {
            width: 3,
            height: 2,
            max_scale: [1, 1],
            palette: (0..10).map(|i| [i, 0, 0]).collect(),
            ..Video::default()
        };
        let reds: Vec<u8> = video.rgba(picture).chunks(4).map(|px| px[0]).collect();
        assert_eq!(reds, [0, 1, 2, 7, 8, 9]);
    }
}
