//! The console's own part of the command line: the options it adds to `run` and `bench`,
//! and the subcommands `info`, `trace`, `disasm` and `lockstep`.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::{FromArgMatches, Subcommand};
use okmd_core::cart::{Region, SramWidth};
use okmd_core::io::Pad;
use okmd_core::m68k::State;
use okmd_core::system::MegaDrive;

use crate::{disasm, load_cart, lockstep};

/// What runs the 68000 and the Z80.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineArg {
    /// The cycle-exact interpreter.
    Interp,
    /// The JIT compiler (leaves to the interpreter what it does not compile).
    Jit,
}

impl From<EngineArg> for okmd_emu::EngineKind {
    fn from(k: EngineArg) -> Self {
        match k {
            EngineArg::Interp => okmd_emu::EngineKind::Interp,
            EngineArg::Jit => okmd_emu::EngineKind::Jit,
        }
    }
}

/// The console of a region.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RegionArg {
    /// 60 frames a second.
    Japan,
    /// 60 frames a second.
    Americas,
    /// 50 frames a second.
    Europe,
}

impl From<RegionArg> for Region {
    fn from(r: RegionArg) -> Self {
        match r {
            RegionArg::Japan => Region::Japan,
            RegionArg::Americas => Region::Americas,
            RegionArg::Europe => Region::Europe,
        }
    }
}

/// What is plugged into a controller port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PadArg {
    /// Nothing.
    None,
    /// A controller with A, B, C and Start.
    Three,
    /// One with X, Y, Z and Mode as well, which a few old games misread.
    Six,
}

impl From<PadArg> for Pad {
    fn from(p: PadArg) -> Self {
        match p {
            PadArg::None => Pad::None,
            PadArg::Three => Pad::ThreeButtons,
            PadArg::Six => Pad::SixButtons,
        }
    }
}

/// How to build the machine (`run`, `bench`).
#[derive(Debug, clap::Args)]
pub struct Options {
    /// Execution engine of the 68000 and the Z80.
    #[arg(long, value_enum, default_value_t = EngineArg::Jit)]
    pub engine: EngineArg,
    /// The console's region [default: one that the cartridge's header names].
    #[arg(long, value_enum)]
    pub region: Option<RegionArg>,
    /// The controller in port 1.
    #[arg(long, value_enum, default_value_t = PadArg::Six)]
    pub pad1: PadArg,
    /// The controller in port 2.
    #[arg(long, value_enum, default_value_t = PadArg::Six)]
    pub pad2: PadArg,
}

/// What part of the picture the window shows (`run`).
#[derive(Debug, clap::Args)]
pub struct ViewOptions {
    /// Show 240 lines, which a few games on European consoles draw, rather than 224 (the others
    /// then have borders above and below). Screenshots always contain the full picture.
    #[arg(long)]
    pub overscan: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print what the ROM's header says.
    Info {
        /// Mega Drive ROM image.
        rom: PathBuf,
    },
    /// Run the interpreter from power-on and print a line for each instruction of the 68000: its
    /// address and text, the registers, the line of the picture and the cycle.
    Trace {
        /// Mega Drive ROM image.
        rom: PathBuf,
        /// Number of instructions to trace.
        #[arg(long, default_value_t = 100)]
        count: u64,
    },
    /// Disassemble 68000 code in the ROM from the file, without running it.
    Disasm {
        /// Mega Drive ROM image.
        rom: PathBuf,
        /// Where to start: an address (hex), or `reset`, `hint` or `vint` for the address in that
        /// vector.
        #[arg(long, default_value = "reset", value_parser = disasm::parse_start)]
        start: disasm::Start,
        /// Number of instructions.
        #[arg(long, default_value_t = 32)]
        count: usize,
    },
    /// Run the JIT and the interpreter side by side and stop at the first frame in which they
    /// differ, telling in what, and after which block of compiled code.
    Lockstep {
        /// Mega Drive ROM image.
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
    },
}

/// The subcommands, as clap describes them.
pub fn commands() -> Vec<clap::Command> {
    Command::augment_subcommands(clap::Command::new("okmd")).get_subcommands().cloned().collect()
}

/// Run the one that `matches` names.
pub fn command(matches: &clap::ArgMatches) -> anyhow::Result<()> {
    match Command::from_arg_matches(matches)? {
        Command::Info { rom } => info(&rom),
        Command::Trace { rom, count } => trace(&rom, count),
        Command::Disasm { rom, start, count } => disasm::run(&rom, start, count),
        Command::Lockstep { rom, frames, play, save_movie } => {
            lockstep::run(&lockstep::LockstepOptions { rom, play, frames, save_movie })
        }
    }
}

fn info(rom: &Path) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    let h = &cart.header;
    let sram = h.sram.map_or("none".to_owned(), |s| {
        let half = match s.width {
            SramWidth::Both => "",
            SramWidth::Even => ", even addresses",
            SramWidth::Odd => ", odd addresses",
        };
        format!("${:06X}-${:06X}{half}{}", s.first, s.last, if s.battery { ", with a battery" } else { "" })
    });
    println!("File      : {}", rom.display());
    println!("Console   : {}", h.console);
    println!("Title     : {} (domestic: {})", h.overseas_title, h.domestic_title);
    println!("Copyright : {}", h.copyright);
    println!("Serial    : {}", h.serial);
    println!("ROM       : {} KiB{}", cart.rom.len() / 1024, if cart.banked { ", switched in banks" } else { "" });
    println!("SRAM      : {sram}");
    println!("Devices   : {}", h.devices);
    println!("Regions   : {} (runs on the console of {})", h.regions, cart.region().name());
    println!("Checksum  : ${:04X} (the words add up to ${:04X})", h.checksum, cart.checksum());
    println!("SHA-1     : {}", sha1_hex(&cart.sha1));
    Ok(())
}

pub(crate) fn sha1_hex(sha1: &[u8]) -> String {
    sha1.iter().map(|b| format!("{b:02x}")).collect()
}

fn trace(rom: &Path, count: u64) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    let mut md = MegaDrive::new(&cart, None, [Pad::default(); 2])?;
    let mut out = BufWriter::new(std::io::stdout().lock());
    let mut traced = 0;
    while traced < count {
        if md.prepare() {
            writeln!(out, "{}", md.trace_line())?;
            md.cpu.step(&mut md.bus);
            traced += 1;
        } else if md.cpu.regs.state == State::Halted {
            tracing::warn!(pc = format_args!("{:06X}", md.cpu.regs.pc), "the processor halted");
            break;
        } else if md.cpu.regs.state == State::Stopped && md.cpu.regs.mask() == 7 {
            tracing::warn!(pc = format_args!("{:06X}", md.cpu.regs.pc), "the processor stopped for good");
            break;
        }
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
        assert!(parses(&["run", "game.md", "--engine", "interp", "--region", "europe", "--overscan"]));
        assert!(parses(&["run", "game.md", "--headless", "--frames", "9", "--press", "a+start@3"]));
        assert!(parses(&["bench", "game.md", "--pad1", "three", "--pad2", "none", "--repeat", "3"]));
        assert!(!parses(&["bench", "game.md", "--overscan"]), "bench shows no picture");
        assert!(parses(&["info", "game.md"]));
        assert!(parses(&["trace", "game.md", "--count", "10"]));
        assert!(parses(&["disasm", "game.md", "--start", "$200"]));
        assert!(parses(&["disasm", "game.md", "--start", "vint"]));
        assert!(!parses(&["disasm", "game.md", "--start", "1234567"]));
        assert!(!parses(&["disasm", "game.md", "--start", "201"]));
        assert!(parses(&["lockstep", "game.md", "--frames", "60", "--save-movie", "x.okmv"]));
    }
}
