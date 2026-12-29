//! The console's own part of the command line: the options it adds to `run` and `bench`,
//! and the subcommands `info`, `trace`, `disasm` and `lockstep`.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::{FromArgMatches, Subcommand};
use ok_api::Host;
use ok_disc::{Disc, Kind, msf_text};
use okps_core::bios::Configuration;
use okps_core::cdrom::{Region, license};
use okps_core::exe::{Exe, Header};
use okps_core::pad::PadKind;
use okps_core::system::PlayStation;
use okps_emu::{Bios, Config, loading};

use crate::{disasm, lockstep};

/// What runs the processor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineArg {
    /// The cycle-exact interpreter.
    Interp,
    /// The JIT compiler (leaves to the interpreter what it does not compile).
    Jit,
}

impl From<EngineArg> for okps_emu::EngineKind {
    fn from(k: EngineArg) -> Self {
        match k {
            EngineArg::Interp => okps_emu::EngineKind::Interp,
            EngineArg::Jit => okps_emu::EngineKind::Jit,
        }
    }
}

/// The console of a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RegionArg {
    Japan,
    Americas,
    Europe,
}

impl From<RegionArg> for Region {
    fn from(r: RegionArg) -> Self {
        match r {
            RegionArg::Japan => Region::Japan,
            RegionArg::Americas => Region::America,
            RegionArg::Europe => Region::Europe,
        }
    }
}

/// What is plugged into a controller port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PadArg {
    /// Nothing.
    None,
    /// The first controller, without sticks.
    Digital,
    /// One with sticks and motors, which starts as a digital one: its Analog button, or the game,
    /// switches the sticks on.
    Dualshock,
}

impl From<PadArg> for PadKind {
    fn from(p: PadArg) -> Self {
        match p {
            PadArg::None => PadKind::None,
            PadArg::Digital => PadKind::Digital,
            PadArg::Dualshock => PadKind::DualShock,
        }
    }
}

/// `--bios`: a file, or `none`.
#[expect(clippy::unnecessary_wraps, reason = "clap's parsers return a Result")]
fn parse_bios(s: &str) -> Result<Bios, String> {
    Ok(if s == "none" { Bios::Replacement } else { Bios::File(s.into()) })
}

/// The console and what is plugged into it (`run`, `bench`, `trace`, `lockstep`).
#[derive(Debug, Clone, clap::Args)]
pub struct ConsoleOptions {
    /// The console's region [default: the one that the disc or the program names].
    #[arg(long, value_enum)]
    pub region: Option<RegionArg>,
    /// A dump of the console's BIOS (512 KiB), or `none` for the replacement that is built in
    /// [default: the first dump of the region's console that lies next to the game or in a directory
    /// `bios` there, in the current directory or in ~/.config/ok-emu ($XDG_CONFIG_HOME/ok-emu), else
    /// the replacement]. `run` starts the dump without a disc if no ROM is given: the BIOS then shows
    /// its menu for memory cards and audio CDs.
    #[arg(long, value_name = "FILE", value_parser = parse_bios)]
    pub bios: Option<Bios>,
    /// The characters that the replacement has for games, a file that `scripts/okps-font.py` made of a
    /// bitmap font [default: the first one in the places where `--bios` looks for a dump, else each
    /// is a question mark].
    #[arg(long, value_name = "FILE")]
    pub font: Option<PathBuf>,
    /// Leave out what a dumped BIOS shows before it starts the disc.
    #[arg(long)]
    pub fast_boot: bool,
    /// The controller in port 1.
    #[arg(long, value_enum, default_value_t = PadArg::Dualshock)]
    pub pad1: PadArg,
    /// The controller in port 2.
    #[arg(long, value_enum, default_value_t = PadArg::Dualshock)]
    pub pad2: PadArg,
    /// How many memory cards are plugged in, from slot 1 on. They are kept in the .sav file next to
    /// the game.
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u8).range(0..=2))]
    pub cards: u8,
}

impl ConsoleOptions {
    /// The console, with the default engine.
    pub fn config(&self, host: &Host<'_>) -> Config {
        Config {
            region: self.region.map(Into::into),
            bios: self.bios.clone().unwrap_or_default(),
            font: self.font.clone(),
            bios_dirs: vec!["bios".into(), host.config_dir.join("bios")],
            fast_boot: self.fast_boot,
            pads: [self.pad1.into(), self.pad2.into()],
            cards: self.cards.into(),
            ..Config::default()
        }
    }
}

/// How to build the machine (`run`, `bench`).
#[derive(Debug, clap::Args)]
pub struct Options {
    /// Execution engine of the processor.
    #[arg(long, value_enum, default_value_t = EngineArg::Jit)]
    pub engine: EngineArg,
    #[command(flatten)]
    pub console: ConsoleOptions,
}

impl Options {
    pub fn config(&self, host: &Host<'_>) -> Config {
        Config { engine: self.engine.into(), ..self.console.config(host) }
    }
}

/// The window's options (`run`): this console has none.
#[derive(Debug, clap::Args)]
pub struct ViewOptions {}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print what is on a disc, or in a program's header.
    Info {
        /// Disc image, playlist or program.
        rom: PathBuf,
    },
    /// Run the interpreter from power-on and print a line for each instruction: its address and
    /// text, the registers, the line of the picture and the cycle.
    Trace {
        /// Disc image, playlist or program.
        rom: PathBuf,
        /// Number of instructions to trace.
        #[arg(long, default_value_t = 100)]
        count: u64,
        /// Leave out what runs before the instruction at this address (hex) is first reached:
        /// `entry` for the program's first one.
        #[arg(long, value_name = "ADDRESS", value_parser = disasm::parse_start)]
        from: Option<disasm::Start>,
        #[command(flatten)]
        console: ConsoleOptions,
    },
    /// Disassemble code of a program from its file, without running it.
    Disasm {
        /// Disc image, playlist or program.
        rom: PathBuf,
        /// The program on the disc [default: the one that the disc starts].
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Where to start: an address (hex), or `entry` for the program's first instruction.
        #[arg(long, default_value = "entry", value_parser = disasm::parse_start)]
        start: disasm::Start,
        /// Number of instructions.
        #[arg(long, default_value_t = 32)]
        count: u32,
    },
    /// Run the JIT and the interpreter side by side and stop at the first frame in which they
    /// differ, telling in what, and after which block of compiled code.
    Lockstep {
        /// Disc image, playlist or program.
        rom: PathBuf,
        /// Number of frames to run [default: 3600, or the length of the movie given with
        /// --play].
        #[arg(long)]
        frames: Option<u64>,
        /// Play an input movie instead of pseudo-random input from power-on: start from its
        /// state and feed its input, as `run --play` does, to check a stretch of play.
        #[arg(long, value_name = "FILE")]
        play: Option<PathBuf>,
        /// When the consoles differ, write a movie of the run from that frame on, to check it
        /// again quickly or to examine it with `run --play`. The JIT starts a movie with
        /// nothing compiled, so a difference that takes code compiled before that frame may not
        /// show in it.
        #[arg(long, value_name = "FILE")]
        save_movie: Option<PathBuf>,
        #[command(flatten)]
        console: ConsoleOptions,
    },
}

/// The subcommands, as clap describes them.
pub fn commands() -> Vec<clap::Command> {
    Command::augment_subcommands(clap::Command::new("okps")).get_subcommands().cloned().collect()
}

/// Run the one that `matches` names.
pub fn command(matches: &clap::ArgMatches, host: &Host<'_>) -> anyhow::Result<()> {
    match Command::from_arg_matches(matches)? {
        Command::Info { rom } => info(&rom),
        Command::Trace { rom, count, from, console } => trace(&rom, &console.config(host), count, from),
        Command::Disasm { rom, file, start, count } => disasm::run(&rom, file.as_deref(), start, count),
        Command::Lockstep { rom, frames, play, save_movie, console } => {
            let config = console.config(host);
            lockstep::run(&lockstep::LockstepOptions { rom, config, play, frames, save_movie })
        }
    }
}

/// The program that `disc` starts, or the one in its file `path`: that file's name, and the program.
pub(crate) fn program_on(disc: &Disc, path: Option<&str>) -> Result<(String, Exe), String> {
    let path = path.map_or_else(|| Configuration::of(Some(disc)).file, str::to_owned);
    let place = disc.find_file(&path).ok_or_else(|| format!("the disc has no file {path}"))?;
    let file = disc.read_file(place).ok_or_else(|| format!("{path} cannot be read"))?;
    let exe = Exe::parse(&file).map_err(|e| format!("{path}: {e}"))?;
    Ok((path, exe))
}

fn info(rom: &Path) -> anyhow::Result<()> {
    // No BIOS plays a part.
    let setup = loading::setup(rom, &Config { bios: Bios::Replacement, ..Config::default() })?;
    println!("File      : {}", rom.display());
    println!("Region    : {}", setup.region.name());
    if let Some(program) = &setup.program {
        print_program(&program.header);
    }
    for (n, disc) in setup.discs.iter().enumerate() {
        if setup.discs.len() > 1 {
            println!("Disc {}", n + 1);
        }
        print_disc(disc);
    }
    println!("SHA-1     : {}", sha1_hex(&PlayStation::new(setup)?.sha1));
    Ok(())
}

fn print_program(h: &Header) {
    println!("Code      : ${:08X}-${:08X}, {} KiB", h.address, h.address.wrapping_add(h.size), h.size / 1024);
    println!("Entry     : ${:08X} (gp ${:08X}, sp ${:08X})", h.pc, h.gp, h.stack);
    if h.clear.1 != 0 {
        println!("Cleared   : ${:08X}-${:08X}", h.clear.0, h.clear.0.wrapping_add(h.clear.1));
    }
}

fn print_disc(disc: &Disc) {
    println!("License   : {}", license(disc).as_deref().unwrap_or("none"));
    let audio = disc.tracks.iter().filter(|t| t.kind == Kind::Audio).count();
    println!("Length    : {}, {} track(s), {audio} of them audio", msf_text(disc.end), disc.tracks.len());
    for t in &disc.tracks {
        println!(
            "  {:<8}: from {}, {}",
            format!("track {}", t.number),
            msf_text(t.start),
            match t.kind {
                Kind::Audio => "audio".to_owned(),
                Kind::Data { mode, bytes } => format!("mode {mode}, {bytes} bytes a sector"),
            }
        );
    }
    if !disc.damaged.is_empty() {
        println!("Protected : {} sectors have damaged subchannels", disc.damaged.len());
    }
    match program_on(disc, None) {
        Ok((path, program)) => {
            println!("Program   : {path}");
            print_program(&program.header);
        }
        Err(e) => println!("Program   : none ({e})"),
    }
}

pub(crate) fn sha1_hex(sha1: &[u8]) -> String {
    sha1.iter().map(|b| format!("{b:02x}")).collect()
}

/// Frames to wait for the instruction that `trace --from` names: a minute.
const PATIENCE: u64 = 3600;

fn trace(rom: &Path, config: &Config, count: u64, from: Option<disasm::Start>) -> anyhow::Result<()> {
    let setup = loading::setup(rom, config)?;
    let from = match from {
        Some(disasm::Start::Entry) => Some(match (&setup.program, setup.discs.first()) {
            (Some(program), _) => program.header.pc,
            (None, Some(disc)) => program_on(disc, None).map_err(anyhow::Error::msg)?.1.header.pc,
            (None, None) => anyhow::bail!("there is no program"),
        }),
        Some(disasm::Start::Addr(a)) => Some(a),
        None => None,
    };
    let mut ps = PlayStation::new(setup)?;
    if let Some(from) = from {
        while ps.cpu.pc != from {
            if ps.bus.gpu.frames == PATIENCE {
                anyhow::bail!("the program did not get to ${from:08X} in {PATIENCE} frames");
            }
            ps.step();
        }
    }
    let mut out = BufWriter::new(std::io::stdout().lock());
    for _ in 0..count {
        ps.prepare();
        writeln!(out, "{}", ps.trace_line())?;
        ps.execute();
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ok_api::Core;

    use crate::CORE;

    #[test]
    fn every_command_takes_the_options_of_its_kind() {
        CORE.cli().debug_assert();
        let parses = |args: &[&str]| CORE.cli().try_get_matches_from([&["ok-emu"], args].concat()).is_ok();
        assert!(parses(&["run", "game.cue", "--engine", "interp", "--region", "europe", "--fast-boot"]));
        assert!(parses(&["run", "game.cue", "--bios", "none", "--font", "x.okft", "--cards", "2"]));
        assert!(!parses(&["run", "game.cue", "--cards", "3"]));
        assert!(parses(&["run", "--bios", "scph.bin"]));
        assert!(parses(&["run", "game.exe", "--headless", "--frames", "9", "--press", "cross+start@3"]));
        assert!(parses(&["bench", "game.cue", "--pad1", "digital", "--pad2", "none", "--repeat", "3"]));
        assert!(parses(&["info", "game.cue"]));
        assert!(parses(&["trace", "game.exe", "--count", "10", "--from", "entry", "--bios", "scph.bin"]));
        assert!(parses(&["disasm", "game.cue", "--start", "$80010000", "--file", "MAIN.EXE"]));
        assert!(!parses(&["disasm", "game.cue", "--start", "80010002"]));
        assert!(parses(&["lockstep", "game.cue", "--frames", "60", "--save-movie", "x.okmv", "--region", "japan"]));
    }
}
