//! The console's own part of the command line: the options it adds to `run` and `bench`,
//! and the subcommands `info`, `trace`, `disasm` and `lockstep`.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::{FromArgMatches, Subcommand};
use okfc_core::Nes;

use crate::{disasm, load_cart, lockstep, parse_hex16, video};

/// CPU execution engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineArg {
    /// Cycle-exact interpreter.
    Interp,
    /// JIT compiler (falls back to the interpreter where unsupported).
    Jit,
}

impl From<EngineArg> for okfc_emu::EngineKind {
    fn from(k: EngineArg) -> Self {
        match k {
            EngineArg::Interp => okfc_emu::EngineKind::Interp,
            EngineArg::Jit => okfc_emu::EngineKind::Jit,
        }
    }
}

/// How to build the machine (`run`, `bench`).
#[derive(Debug, clap::Args)]
pub struct Options {
    /// CPU execution engine.
    #[arg(long, value_enum, default_value_t = EngineArg::Jit)]
    pub engine: EngineArg,
}

/// What part of the picture the window shows (`run`).
#[derive(Debug, clap::Args)]
pub struct ViewOptions {
    /// Hide this many lines at the top and at the bottom of the window (0-32). NTSC TVs
    /// did not show them and games leave scrolling garbage there; 0 shows all 240 lines.
    /// Screenshots always contain the full picture.
    #[arg(long, default_value_t = video::DEFAULT_OVERSCAN,
          value_parser = clap::value_parser!(u32).range(0..=i64::from(video::MAX_OVERSCAN)))]
    pub overscan: u32,
    /// Show all 256 columns. By default the window hides 8 at the left and at the right,
    /// as TVs did: games that scroll horizontally with horizontal mirroring (e.g. Super
    /// Mario Bros. 3) leave tiles from the left edge at the right one. Screenshots always
    /// contain the full picture.
    #[arg(long)]
    pub full_width: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print ROM header information.
    Info {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
    },
    /// Run the CPU interpreter and print a nestest-format trace.
    Trace {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
        /// Start address in hex (e.g. C000); defaults to the reset vector.
        #[arg(long, value_parser = parse_hex16)]
        pc: Option<u16>,
        /// Number of instructions to trace.
        #[arg(long, default_value_t = 100)]
        count: u64,
    },
    /// Disassemble PRG-ROM from the file, without running it.
    ///
    /// No mapper is involved, so this also reads ROMs whose board okfc does not support yet,
    /// and banks a game has not mapped in. Only the board knows where each bank appears, so
    /// one window of PRG-ROM is placed in the address space: by default its last 32 KiB (or
    /// all of it, if less) end at $FFFF, where boards that fix a bank fix the last one, with
    /// the vectors. Each line gives the CPU address, the PRG-ROM offset in brackets, the
    /// bytes and the instruction, with '*' before unofficial opcodes.
    Disasm {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
        /// CPU address (hex) of the window's first byte [default: 8000 with --offset, else
        /// the one that puts the end of PRG-ROM at FFFF].
        #[arg(long, value_parser = parse_hex16)]
        origin: Option<u16>,
        /// PRG-ROM offset (hex) of the byte at --origin, e.g. 4000 for the third 8 KiB bank
        /// [default: the one that puts the end of PRG-ROM at FFFF].
        #[arg(long, value_parser = disasm::parse_offset)]
        offset: Option<usize>,
        /// Where to start: an address (hex) in the window, or `reset`, `nmi` or `irq` for the
        /// address in that vector at the end of PRG-ROM [default: `reset` if the window puts
        /// the end of PRG-ROM at FFFF, else --origin].
        #[arg(long, value_parser = disasm::parse_start)]
        start: Option<disasm::Start>,
        /// Number of instructions.
        #[arg(long, default_value_t = 32)]
        count: usize,
        /// Instead, find the instructions in all of PRG-ROM that write an address in this range
        /// (hex: 8000-FFFF, or one address such as 079F), by the address they name before
        /// indexing (writes through pointers are not found), with the two instructions before
        /// each. Data decoded as code can add false ones, the more the wider the range.
        #[arg(long, value_name = "RANGE", value_parser = disasm::parse_range,
              conflicts_with_all = ["origin", "offset", "start", "count"])]
        writes: Option<disasm::Range>,
    },
    /// Run the JIT, the interpreter and a PPU stepped dot by dot side by side and stop at the
    /// first frame in which they differ, telling which of them and in what.
    Lockstep {
        /// iNES / NES 2.0 ROM file.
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
    Command::augment_subcommands(clap::Command::new("okfc")).get_subcommands().cloned().collect()
}

/// Run the one that `matches` names.
pub fn command(matches: &clap::ArgMatches) -> anyhow::Result<()> {
    match Command::from_arg_matches(matches)? {
        Command::Info { rom } => info(&rom),
        Command::Trace { rom, pc, count } => trace(&rom, pc, count),
        Command::Disasm { rom, origin, offset, start, count, writes } => {
            disasm::run(&disasm::DisasmOptions { rom, origin, offset, start, count, writes })
        }
        Command::Lockstep { rom, frames, play, save_movie } => {
            lockstep::run(&lockstep::LockstepOptions { rom, play, frames, save_movie })
        }
    }
}

/// A size from the header, in KiB, or in bytes if it is not a whole number of KiB: NES 2.0
/// headers give RAM sizes from 64 bytes up.
fn size_text(bytes: usize) -> String {
    if bytes.is_multiple_of(1024) { format!("{} KiB", bytes / 1024) } else { format!("{bytes} B") }
}

fn info(rom: &Path) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    let h = &cart.header;
    println!("File      : {}", rom.display());
    println!("Format    : {:?}", h.format);
    println!("Mapper    : {} (submapper {})", h.mapper, h.submapper);
    println!("PRG-ROM   : {}", size_text(h.prg_rom_size));
    println!("CHR-ROM   : {}", size_text(h.chr_rom_size));
    println!("PRG-RAM   : {} (NV {})", size_text(h.prg_ram_size), size_text(h.prg_nvram_size));
    println!("CHR-RAM   : {} (NV {})", size_text(h.chr_ram_size), size_text(h.chr_nvram_size));
    println!("Mirroring : {:?}", h.mirroring);
    println!("Timing    : {:?}", h.timing);
    println!("Console   : {:?}", h.console);
    println!("Trainer   : {}", h.trainer);
    println!("SHA-1     : {}", cart.sha1_hex());
    Ok(())
}

fn trace(rom: &Path, pc: Option<u16>, count: u64) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    let mut nes = Nes::new(&cart)?;
    if let Some(pc) = pc {
        nes.cpu.pc = pc;
    }
    let mut out = BufWriter::new(std::io::stdout().lock());
    for _ in 0..count {
        if nes.cpu.jammed {
            tracing::warn!(pc = format_args!("{:04X}", nes.cpu.pc), "CPU jammed");
            break;
        }
        writeln!(out, "{}", nes.trace_line())?;
        nes.step();
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use ok_api::Core;

    use crate::CORE;

    fn parses(args: &[&str]) -> bool {
        CORE.cli().try_get_matches_from([&["ok-emu", "run", "game.nes"], args].concat()).is_ok()
    }

    #[test]
    fn options_of_one_mode_are_refused_in_the_other() {
        CORE.cli().debug_assert();
        for opt in [["--frames", "9"], ["--screenshot", "a.png"], ["--wav", "a.wav"], ["--press", "start@9"]] {
            assert!(parses(&["--headless", opt[0], opt[1]]), "{opt:?} headless");
            assert!(!parses(&[opt[0], opt[1]]), "{opt:?} in the window, which would ignore it");
            assert!(!parses(&["--headless", "--mcp", "stdio", opt[0], opt[1]]), "{opt:?} with --mcp");
        }
        assert!(!parses(&["--headless", "--play", "a.okmv", "--press", "start@9"]), "the movie's input wins");
        assert!(parses(&["--headless", "--record", "a.okmv", "--press", "start@9"]));
        assert!(parses(&["--exit-after-frames", "9"]));
        assert!(!parses(&["--headless", "--exit-after-frames", "9"]));
    }

    #[test]
    fn every_command_takes_the_options_of_its_kind() {
        let parses = |args: &[&str]| CORE.cli().try_get_matches_from([&["ok-emu"], args].concat()).is_ok();
        assert!(parses(&["run", "game.nes", "--engine", "interp", "--overscan", "0", "--full-width"]));
        assert!(!parses(&["run", "game.nes", "--overscan", "33"]));
        assert!(parses(&["bench", "game.nes", "--engine", "interp", "--repeat", "3"]));
        assert!(!parses(&["bench", "game.nes", "--overscan", "0"]), "bench shows no picture");
        assert!(parses(&["info", "game.nes"]));
        assert!(parses(&["disasm", "game.nes", "--writes", "8000-FFFF"]));
        assert!(parses(&["lockstep", "game.nes", "--frames", "60"]));
    }
}
