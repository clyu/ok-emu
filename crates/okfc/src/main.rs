//! OK-FC (Overkill FC) executable.

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};
use okfc_core::bus::SimpleBus;
use okfc_core::cart::Cartridge;
use okfc_core::cpu::disasm::nestest_line;
use okfc_core::cpu::{Cpu, CpuBus};

#[derive(Debug, Parser)]
#[command(name = "okfc", version, about = "OK-FC (Overkill FC) NES/Famicom emulator")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Print ROM header information.
    Info {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
    },
    /// Run the CPU interpreter on a bare NROM bus and print a nestest-format trace.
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
}

fn parse_hex16(s: &str) -> Result<u16, String> {
    let s = s.trim_start_matches("0x").trim_start_matches('$');
    u16::from_str_radix(s, 16).map_err(|e| format!("invalid hex address '{s}': {e}"))
}

fn load_cart(rom: &Path) -> anyhow::Result<Cartridge> {
    Cartridge::load(rom).with_context(|| format!("failed to load {}", rom.display()))
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Info { rom } => {
            let cart = load_cart(&rom)?;
            let h = &cart.header;
            println!("File      : {}", rom.display());
            println!("Format    : {:?}", h.format);
            println!("Mapper    : {} (submapper {})", h.mapper, h.submapper);
            println!("PRG-ROM   : {} KiB", h.prg_rom_size / 1024);
            println!("CHR-ROM   : {} KiB", h.chr_rom_size / 1024);
            println!("PRG-RAM   : {} KiB (NV {} KiB)", h.prg_ram_size / 1024, h.prg_nvram_size / 1024);
            println!("CHR-RAM   : {} KiB (NV {} KiB)", h.chr_ram_size / 1024, h.chr_nvram_size / 1024);
            println!("Mirroring : {:?}", h.mirroring);
            println!("Timing    : {:?}", h.timing);
            println!("Console   : {:?}", h.console);
            println!("Trainer   : {}", h.trainer);
            println!("SHA-1     : {}", cart.sha1_hex());
        }
        Command::Trace { rom, pc, count } => {
            let cart = load_cart(&rom)?;
            anyhow::ensure!(cart.header.mapper == 0, "trace only supports mapper 0 (NROM) for now");
            let mut bus = SimpleBus::new(&cart);
            let mut cpu = Cpu::new();
            cpu.reset(&mut bus);
            if let Some(pc) = pc {
                cpu.pc = pc;
            }
            let mut out = BufWriter::new(std::io::stdout().lock());
            for _ in 0..count {
                if cpu.jammed {
                    tracing::warn!(pc = format_args!("{:04X}", cpu.pc), "CPU jammed");
                    break;
                }
                writeln!(out, "{}", nestest_line(&cpu, |a| bus.peek(a), bus.ppu_position(), bus.cycles))?;
                cpu.step(&mut bus);
            }
            out.flush()?;
        }
    }
    Ok(())
}
