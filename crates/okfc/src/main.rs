//! OK-FC (Overkill FC) executable.

mod headless;

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};
use okfc_core::Nes;
use okfc_core::cart::Cartridge;
use okfc_jit::{Jit, JitConfig};

/// CPU execution engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineKind {
    /// Cycle-exact interpreter.
    Interp,
    /// JIT compiler (falls back to the interpreter where unsupported).
    Jit,
}

/// A CPU execution engine driving a console.
#[derive(Debug)]
pub enum Engine {
    Interp,
    Jit(Box<Jit>),
}

impl Engine {
    pub fn new(kind: EngineKind) -> anyhow::Result<Self> {
        Ok(match kind {
            EngineKind::Interp => Engine::Interp,
            EngineKind::Jit if Jit::supported() => Engine::Jit(Box::new(Jit::new(JitConfig::default())?)),
            EngineKind::Jit => {
                tracing::warn!("JIT not supported on this platform; using the interpreter");
                Engine::Interp
            }
        })
    }

    pub fn run_frame(&mut self, nes: &mut Nes) {
        match self {
            Engine::Interp => nes.run_frame(),
            Engine::Jit(jit) => jit.run_frame(nes),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Engine::Interp => "interpreter",
            Engine::Jit(_) => "jit",
        }
    }
}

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
    /// Run a ROM.
    Run {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
        /// Run without a window (the windowed frontend is not available yet).
        #[arg(long)]
        headless: bool,
        /// Number of frames to run in headless mode.
        #[arg(long, default_value_t = 600)]
        frames: u64,
        /// Save the last frame as a PNG file.
        #[arg(long)]
        screenshot: Option<PathBuf>,
        /// Record the audio as a 16-bit mono WAV file.
        #[arg(long)]
        wav: Option<PathBuf>,
        /// Hold controller-1 buttons, e.g. `start@60` or `a+right@100-160` (repeatable).
        #[arg(long = "press", value_parser = headless::parse_press)]
        presses: Vec<headless::Press>,
        /// CPU execution engine.
        #[arg(long, value_enum, default_value_t = EngineKind::Jit)]
        engine: EngineKind,
    },
    /// Run frames headlessly as fast as possible and report emulation speed.
    Bench {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
        /// Number of frames to run.
        #[arg(long, default_value_t = 3000)]
        frames: u64,
        /// CPU execution engine.
        #[arg(long, value_enum, default_value_t = EngineKind::Jit)]
        engine: EngineKind,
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
        }
        Command::Run { rom, headless, frames, screenshot, wav, presses, engine } => {
            if !headless {
                anyhow::bail!("the windowed frontend is not implemented yet; pass --headless");
            }
            let cart = load_cart(&rom)?;
            let mut nes = Nes::new(&cart)?;
            let mut engine = Engine::new(engine)?;
            headless::run(&mut nes, &mut engine, &headless::HeadlessOptions { frames, screenshot, wav, presses })?;
        }
        Command::Bench { rom, frames, engine } => {
            let cart = load_cart(&rom)?;
            let mut nes = Nes::new(&cart)?;
            let mut engine = Engine::new(engine)?;
            let start_cycles = nes.cycles();
            let t0 = std::time::Instant::now();
            for _ in 0..frames {
                engine.run_frame(&mut nes);
            }
            let secs = t0.elapsed().as_secs_f64();
            let cycles = nes.cycles() - start_cycles;
            let timing = nes.bus.timing;
            println!("engine    : {}", engine.name());
            if let Engine::Jit(jit) = &engine {
                println!("jit stats : {:?}", jit.stats());
            }
            println!("frames    : {frames} in {secs:.3} s ({:.1} fps)", frames as f64 / secs);
            println!(
                "CPU speed : {:.1} MHz ({:.1}x real time)",
                cycles as f64 / secs / 1e6,
                frames as f64 / secs / timing.frame_rate()
            );
        }
    }
    Ok(())
}
