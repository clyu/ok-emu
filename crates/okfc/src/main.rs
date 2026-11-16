//! OK-FC (Overkill FC) executable.

mod app;
mod barcode_box;
mod bench;
mod disasm;
mod emu_thread;
mod frame_hash;
mod gamepad_db;
mod headless;
mod input;
mod lockstep;
mod osd;
mod sdl;

use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use clap::{Parser, Subcommand};
use okfc_core::Nes;
use okfc_core::cart::Cartridge;

/// Picture scaling (windowed mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ScaleArg {
    /// Largest size that fits, keeping the aspect ratio.
    Fit,
    /// Largest integer multiple that fits.
    Integer,
    /// Fill the window.
    Stretch,
}

/// Texture filter (windowed mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum FilterArg {
    /// Crisp pixels with anti-aliased edges at non-integer scales.
    Sharp,
    /// Plain nearest neighbour.
    Nearest,
}

/// Presentation mode (windowed mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PresentArg {
    /// Queue frames and show one per refresh (adds latency on a 60 Hz display).
    Fifo,
    /// Show the newest frame at each refresh, without tearing.
    Mailbox,
    /// Show frames at once; may tear.
    Immediate,
}

/// CPU execution engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineKind {
    /// Cycle-exact interpreter.
    Interp,
    /// JIT compiler (falls back to the interpreter where unsupported).
    Jit,
}

impl From<EngineKind> for okfc_emu::EngineKind {
    fn from(k: EngineKind) -> Self {
        match k {
            EngineKind::Interp => okfc_emu::EngineKind::Interp,
            EngineKind::Jit => okfc_emu::EngineKind::Jit,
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
    /// Run a ROM (in a window unless --headless).
    ///
    /// Gamepads use the mapping from SDL_GAMECONTROLLERCONFIG or SDL_GAMECONTROLLERCONFIG_FILE,
    /// else SDL's built-in one. Controllers SDL does not know (or only guesses a mapping for)
    /// are looked up in $XDG_CONFIG_HOME/okfc/gamecontrollerdb.txt (from
    /// https://github.com/mdqinc/SDL_GameControllerDB). RUST_LOG=info logs the mapping each
    /// gamepad uses.
    Run {
        /// iNES / NES 2.0 ROM file (optional with --mcp: load one with the load_rom tool).
        rom: Option<PathBuf>,
        /// Run without a window. Without --mcp, the run neither reads nor writes the save file
        /// of a cartridge with a battery (the .sav next to the ROM), saved cheats or states:
        /// it starts with the saves of a new cartridge and keeps none.
        #[arg(long)]
        headless: bool,
        /// Start in fullscreen.
        #[arg(long)]
        fullscreen: bool,
        /// Picture scaling.
        #[arg(long, value_enum, default_value_t = ScaleArg::Fit)]
        scale: ScaleArg,
        /// Texture filter.
        #[arg(long, value_enum, default_value_t = FilterArg::Sharp)]
        filter: FilterArg,
        /// Use square pixels instead of the NTSC 8:7 pixel aspect ratio.
        #[arg(long)]
        square_pixels: bool,
        /// Hide this many lines at the top and at the bottom of the window (0-32). NTSC TVs
        /// did not show them and games leave scrolling garbage there; 0 shows all 240 lines.
        /// Screenshots always contain the full picture.
        #[arg(long, default_value_t = okfc_gfx::DEFAULT_OVERSCAN,
              value_parser = clap::value_parser!(u32).range(0..=i64::from(okfc_gfx::MAX_OVERSCAN)))]
        overscan: u32,
        /// Show all 256 columns. By default the window hides 8 at the left and at the right,
        /// as TVs did: games that scroll horizontally with horizontal mirroring (e.g. Super
        /// Mario Bros. 3) leave tiles from the left edge at the right one. Screenshots always
        /// contain the full picture.
        #[arg(long)]
        full_width: bool,
        /// Swapchain present mode. Falls back to fifo if the display does not support it.
        #[arg(long, value_enum, default_value_t = PresentArg::Mailbox)]
        present: PresentArg,
        /// Windowed mode: quit after this many frames (for smoke tests).
        #[arg(long, conflicts_with = "headless")]
        exit_after_frames: Option<u64>,
        /// Enable a cheat: Game Genie (`SXIOPO`), RAM freeze (`0075:09`) or conditional
        /// freeze (`0075:03:09`). Repeatable.
        #[arg(long = "cheat")]
        cheats: Vec<String>,
        /// Number of frames to run in headless mode [default: 600, or the length of the
        /// movie given with --play].
        #[arg(long, requires = "headless", conflicts_with = "mcp")]
        frames: Option<u64>,
        /// Headless mode: save the last frame as a PNG file.
        #[arg(long, requires = "headless", conflicts_with = "mcp")]
        screenshot: Option<PathBuf>,
        /// Headless mode: record the audio as a 16-bit mono WAV file.
        #[arg(long, requires = "headless", conflicts_with = "mcp")]
        wav: Option<PathBuf>,
        /// Print hashes of the picture and audio of every frame: builds that print the same
        /// ones emulated the run alike, as the JIT and the interpreter must.
        #[arg(long, requires = "headless", conflicts_with = "mcp")]
        hash: bool,
        /// Headless mode: hold controller-1 buttons, e.g. `start@60` or `a+right@100-160`, or
        /// before a frame press reset (`reset@N`) or switch the power off and on (`power@N`),
        /// which keeps the battery-backed saves as a cartridge does, or swipe a barcode card
        /// past the reader of the Datach (mapper 157) as a frame starts
        /// (`barcode:4006381333931@N`: its 13 or 8 digits, or 12 or 7 without the check
        /// digit; the game must be asking for a card) (repeatable; --record records them too).
        /// Not with --play: the movie gives the input, and the run stops where it ends.
        #[arg(long = "press", value_parser = headless::parse_press, requires = "headless",
              conflicts_with_all = ["mcp", "play"])]
        presses: Vec<headless::Press>,
        /// Record the controller input of every frame, from power-on, into an input movie
        /// file (replaced). In the window, F6 starts and stops recording into the ROM's movie
        /// slot instead.
        #[arg(long, value_name = "FILE", conflicts_with = "play")]
        record: Option<PathBuf>,
        /// Play an input movie: load the state it was recorded from and feed its input frame
        /// by frame; local input is ignored until it ends. The window then pauses (P continues
        /// with your input); headless runs stop, and run the whole movie unless --frames is
        /// given. In the window, F7 plays the last movie (or the ROM's slot) and stops.
        /// The save file of a cartridge with a battery (the .sav next to the ROM) is not
        /// written while the movie plays, nor when it ends with the saves the movie made: they
        /// are not the player's. Only what the game saves after that reaches it.
        #[arg(long, value_name = "FILE")]
        play: Option<PathBuf>,
        /// CPU execution engine.
        #[arg(long, value_enum, default_value_t = EngineKind::Jit)]
        engine: EngineKind,
        /// Serve MCP: `stdio` (headless: the client launches okfc and talks over
        /// stdin/stdout; starts paused) or `http[:PORT]` (http://127.0.0.1:PORT/mcp, default
        /// port 6502).
        #[arg(long, value_name = "TRANSPORT")]
        mcp: Option<okfc_mcp::Transport>,
    },
    /// Run frames headlessly as fast as possible and report emulation speed, the work done per
    /// frame (where the CPU cycles went, how the PPU caught up, forecasts, bus accesses) and
    /// the slowest frames.
    Bench {
        /// iNES / NES 2.0 ROM file.
        rom: PathBuf,
        /// Number of frames to run [default: 3000, or the length of the movie given with
        /// --play].
        #[arg(long)]
        frames: Option<u64>,
        /// Play an input movie instead of running from power-on without input: start from its
        /// state and feed its input, as `run --play` does, to measure a stretch of play. Runs
        /// end with the movie.
        #[arg(long, value_name = "FILE")]
        play: Option<PathBuf>,
        /// Run this many times, each from the start, and report the fastest run. Each frame's
        /// time is then its fastest of the runs.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        repeat: u32,
        /// CPU execution engine.
        #[arg(long, value_enum, default_value_t = EngineKind::Jit)]
        engine: EngineKind,
        /// Write every frame's wall time and counts of work (those the report sums up, under
        /// the names of their fields in okfc-core's `counters` and okfc-jit's `JitStats`) to
        /// this CSV file, one line per frame.
        #[arg(long, value_name = "FILE")]
        frame_log: Option<PathBuf>,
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
        /// again quickly or to examine it with `run --play`.
        #[arg(long, value_name = "FILE")]
        save_movie: Option<PathBuf>,
    },
}

fn parse_hex16(s: &str) -> Result<u16, String> {
    let s = s.trim_start_matches("0x").trim_start_matches('$');
    u16::from_str_radix(s, 16).map_err(|e| format!("invalid hex address '{s}': {e}"))
}

/// A size from the header, in KiB, or in bytes if it is not a whole number of KiB: NES 2.0
/// headers give RAM sizes from 64 bytes up.
fn size_text(bytes: usize) -> String {
    if bytes.is_multiple_of(1024) { format!("{} KiB", bytes / 1024) } else { format!("{bytes} B") }
}

fn load_cart(rom: &Path) -> anyhow::Result<Cartridge> {
    Cartridge::load(rom).with_context(|| format!("failed to load {}", rom.display()))
}

/// Headless MCP server: emulation thread plus the server on this thread. Starts paused so
/// the client controls every frame.
fn serve_headless(
    rom: Option<&Path>,
    engine: okfc_emu::EngineKind,
    cheats: &[String],
    movie: Option<&app::MovieStart>,
    transport: okfc_mcp::Transport,
) -> anyhow::Result<()> {
    let mut session = app::open_session(rom, engine, cheats, movie)?;
    session.paused = true;
    let shared = emu_thread::Shared::new();
    let (tx, emu) = app::spawn_emu(session, None, &shared, None)?;
    let result = okfc_mcp::serve(app::mcp_handle(&tx), transport, okfc_mcp::ctrl_c());
    let _ = tx.send(emu_thread::Command::Quit);
    emu.join().map_err(|_| anyhow::anyhow!("emulation thread panicked"))?;
    result
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            // Warnings are shown by default: they explain problems the user can fix (e.g. a
            // gamepad without a mapping).
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive(tracing_subscriber::filter::LevelFilter::WARN.into())
                .from_env_lossy(),
        )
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
            println!("PRG-ROM   : {}", size_text(h.prg_rom_size));
            println!("CHR-ROM   : {}", size_text(h.chr_rom_size));
            println!("PRG-RAM   : {} (NV {})", size_text(h.prg_ram_size), size_text(h.prg_nvram_size));
            println!("CHR-RAM   : {} (NV {})", size_text(h.chr_ram_size), size_text(h.chr_nvram_size));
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
        Command::Disasm { rom, origin, offset, start, count, writes } => {
            disasm::run(&disasm::DisasmOptions { rom, origin, offset, start, count, writes })?;
        }
        Command::Run {
            rom,
            headless,
            fullscreen,
            scale,
            filter,
            square_pixels,
            overscan,
            full_width,
            present,
            exit_after_frames,
            cheats,
            frames,
            screenshot,
            wav,
            hash,
            presses,
            record,
            play,
            engine,
            mcp,
        } => {
            let movie = match (record, play) {
                (Some(path), _) => Some(app::MovieStart::Record(path)),
                (None, Some(path)) => Some(app::MovieStart::Play(path)),
                (None, None) => None,
            };
            if headless && let Some(transport) = mcp {
                return serve_headless(rom.as_deref(), engine.into(), &cheats, movie.as_ref(), transport);
            }
            if !headless {
                let renderer = okfc_gfx::RendererConfig {
                    present_mode: match present {
                        PresentArg::Fifo => okfc_gfx::PresentMode::Fifo,
                        PresentArg::Mailbox => okfc_gfx::PresentMode::Mailbox,
                        PresentArg::Immediate => okfc_gfx::PresentMode::Immediate,
                    },
                    filter: match filter {
                        FilterArg::Sharp => okfc_gfx::Filter::SharpBilinear,
                        FilterArg::Nearest => okfc_gfx::Filter::Nearest,
                    },
                    scale: match scale {
                        ScaleArg::Fit => okfc_gfx::Scale::Fit,
                        ScaleArg::Integer => okfc_gfx::Scale::Integer,
                        ScaleArg::Stretch => okfc_gfx::Scale::Stretch,
                    },
                    ntsc_aspect: !square_pixels,
                    overscan,
                    crop_sides: !full_width,
                    ..okfc_gfx::RendererConfig::default()
                };
                return app::run(app::GuiOptions {
                    rom,
                    engine: engine.into(),
                    renderer,
                    fullscreen,
                    exit_after: exit_after_frames,
                    cheats,
                    movie,
                    mcp,
                });
            }
            let rom = rom.context("a ROM is required")?;
            // No data directory: headless runs neither use nor change saved cheats, states
            // and battery saves.
            let mut session = okfc_emu::Session::new(engine.into(), None);
            session.load_rom(&rom)?;
            for code in &cheats {
                session.emu()?.add_cheat(code, "").with_context(|| format!("bad cheat '{code}'"))?;
            }
            let frames = match (frames, &movie) {
                (Some(n), _) => n,
                (None, Some(app::MovieStart::Play(_))) => u64::MAX,
                (None, _) => 600,
            };
            app::start_movie(&mut session, movie.as_ref())?;
            headless::run(&mut session, &headless::HeadlessOptions { frames, screenshot, wav, presses, hash })?;
        }
        Command::Bench { rom, frames, play, repeat, engine, frame_log } => {
            bench::run(&bench::BenchOptions { rom, engine: engine.into(), frames, play, repeat, frame_log })?;
        }
        Command::Lockstep { rom, frames, play, save_movie } => {
            lockstep::run(&lockstep::LockstepOptions { rom, play, frames, save_movie })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::Cli;

    fn parses(args: &[&str]) -> bool {
        Cli::try_parse_from([&["okfc", "run", "game.nes"], args].concat()).is_ok()
    }

    #[test]
    fn options_of_one_mode_are_refused_in_the_other() {
        Cli::command().debug_assert();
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
}
