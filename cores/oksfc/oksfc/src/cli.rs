//! The console's own part of the command line: the options it adds to `run` and `bench`,
//! and the subcommands `info`, `trace` and `disasm`.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::{FromArgMatches, Subcommand};
use oksfc_core::Snes;
use oksfc_core::cart::Region;

use crate::{disasm, load_cart};

/// What runs the S-CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineArg {
    /// The cycle-exact interpreter.
    Interp,
    /// The JIT compiler (falls back to the interpreter where it cannot compile; until the
    /// 65816 has one, the interpreter).
    Jit,
}

impl From<EngineArg> for oksfc_emu::EngineKind {
    fn from(k: EngineArg) -> Self {
        match k {
            EngineArg::Interp => oksfc_emu::EngineKind::Interp,
            EngineArg::Jit => oksfc_emu::EngineKind::Jit,
        }
    }
}

/// The video timing of a console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum RegionArg {
    /// 60 frames a second of 262 lines.
    Ntsc,
    /// 50 frames a second of 312 lines.
    Pal,
}

impl From<RegionArg> for Region {
    fn from(r: RegionArg) -> Self {
        match r {
            RegionArg::Ntsc => Region::Ntsc,
            RegionArg::Pal => Region::Pal,
        }
    }
}

/// How to build the machine (`run`, `bench`).
#[derive(Debug, clap::Args)]
pub struct Options {
    /// S-CPU execution engine.
    #[arg(long, value_enum, default_value_t = EngineArg::Jit)]
    pub engine: EngineArg,
    /// The console's region [default: the one the cartridge's header names].
    #[arg(long, value_enum)]
    pub region: Option<RegionArg>,
}

/// What part of the picture the window shows (`run`).
#[derive(Debug, clap::Args)]
pub struct ViewOptions {
    /// Show lines 1-239, which games that set the PPU's overscan draw (mostly PAL ones),
    /// rather than lines 1-224. Screenshots always contain the full picture.
    #[arg(long)]
    pub overscan: bool,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print what the ROM's header says and how the board maps it.
    Info {
        /// SNES ROM image.
        rom: PathBuf,
    },
    /// Run the interpreter from power-on and print a line for each instruction: its address,
    /// bytes and text, the registers, and the line and master cycle in it.
    Trace {
        /// SNES ROM image.
        rom: PathBuf,
        /// Number of instructions to trace.
        #[arg(long, default_value_t = 100)]
        count: u64,
    },
    /// Disassemble ROM from the file, without running it.
    ///
    /// The bytes are read as the cartridge's board maps them onto the S-CPU's bus. Immediate
    /// operands take the widths of the accumulator and the index registers, which only the
    /// running program knows: they start as given and follow the REP and SEP met on the way.
    /// Each line gives the address, the ROM offset in brackets, the bytes and the
    /// instruction.
    Disasm {
        /// SNES ROM image.
        rom: PathBuf,
        /// Where to start: an address (hex, 24 bits: 808000 or 80:8000), or `reset`, `nmi`
        /// or `irq` for the address in that vector (the native one for nmi and irq).
        #[arg(long, default_value = "reset", value_parser = disasm::parse_start)]
        start: disasm::Start,
        /// Number of instructions.
        #[arg(long, default_value_t = 32)]
        count: usize,
        /// The accumulator is 16 bits wide at the start (M clear).
        #[arg(long)]
        m16: bool,
        /// The index registers are 16 bits wide at the start (X clear).
        #[arg(long)]
        x16: bool,
    },
}

/// The subcommands, as clap describes them.
pub fn commands() -> Vec<clap::Command> {
    Command::augment_subcommands(clap::Command::new("oksfc")).get_subcommands().cloned().collect()
}

/// Run the one that `matches` names.
pub fn command(matches: &clap::ArgMatches) -> anyhow::Result<()> {
    match Command::from_arg_matches(matches)? {
        Command::Info { rom } => info(&rom),
        Command::Trace { rom, count } => trace(&rom, count),
        Command::Disasm { rom, start, count, m16, x16 } => disasm::run(&rom, start, count, !m16, !x16),
    }
}

/// A size in KiB.
fn kib(bytes: usize) -> String {
    format!("{} KiB", bytes / 1024)
}

fn info(rom: &Path) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    let h = &cart.header;
    let sum = cart.rom.iter().fold(0u16, |s, &b| s.wrapping_add(u16::from(b)));
    println!("File      : {}", rom.display());
    println!("Title     : {}", h.title);
    println!("Map       : {}{}", h.map, if h.fast_rom { " (FastROM)" } else { "" });
    println!("ROM       : {}", kib(cart.rom.len()));
    println!("SRAM      : {}{}", kib(h.sram_size), if h.battery { " with a battery" } else { "" });
    println!("Chipset   : ${:02X}", h.chipset);
    println!("Region    : {} (country ${:02X})", cart.region(), h.country);
    println!("Version   : 1.{}", h.version);
    println!("Checksum  : ${:04X}, complement ${:04X} (the bytes add up to ${sum:04X})", h.checksum, h.complement);
    println!("SHA-1     : {}", cart.sha1_hex());
    Ok(())
}

fn trace(rom: &Path, count: u64) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    let mut snes = Snes::new(&cart, None)?;
    let mut out = BufWriter::new(std::io::stdout().lock());
    for _ in 0..count {
        if snes.cpu.stopped {
            tracing::warn!(pc = format_args!("{:06X}", snes.cpu.pc24()), "the processor stopped (STP)");
            break;
        }
        writeln!(out, "{}", snes.trace_line())?;
        snes.step();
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
        assert!(parses(&["run", "game.sfc", "--engine", "interp", "--region", "pal", "--overscan"]));
        assert!(parses(&["run", "game.sfc", "--headless", "--frames", "9", "--press", "a+start@3"]));
        assert!(parses(&["bench", "game.sfc", "--engine", "interp", "--repeat", "3"]));
        assert!(!parses(&["bench", "game.sfc", "--overscan"]), "bench shows no picture");
        assert!(parses(&["info", "game.sfc"]));
        assert!(parses(&["trace", "game.sfc", "--count", "10"]));
        assert!(parses(&["disasm", "game.sfc", "--start", "80:8000", "--m16"]));
        assert!(parses(&["disasm", "game.sfc", "--start", "nmi"]));
        assert!(!parses(&["disasm", "game.sfc", "--start", "1234567"]));
    }
}
