//! OK-FC (Overkill FC) executable.

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use okfc_core::cart::Cartridge;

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
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Info { rom } => {
            let cart = Cartridge::load(&rom).with_context(|| format!("failed to load {}", rom.display()))?;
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
    }
    Ok(())
}
