//! The command line that every core has: `run` and `bench`, with the core's options among
//! theirs, and the core's own subcommands.

use std::marker::PhantomData;
use std::path::PathBuf;

use anyhow::Context;
use clap::{Arg, ArgAction, ArgMatches, Args, FromArgMatches};
use ok_api::{Core, Host, Machine};
use ok_gfx::RendererConfig;
use ok_mcp::Transport;

use crate::Session;
use crate::bench::{self, BenchOptions};
use crate::console::Console;
use crate::emu_thread::{self, Command, Shared};
use crate::headless::{self, HeadlessOptions, PressOf};
use crate::setup::{self, MovieStart};
use crate::window::{self, GuiOptions};

/// Picture scaling (windowed mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum ScaleArg {
    /// Largest size that fits, keeping the aspect ratio.
    Fit,
    /// Largest integer multiple that fits.
    Integer,
    /// Fill the window.
    Stretch,
}

/// Texture filter (windowed mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum FilterArg {
    /// Crisp pixels with anti-aliased edges at non-integer scales.
    Sharp,
    /// Plain nearest neighbour.
    Nearest,
}

/// Presentation mode (windowed mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum PresentArg {
    /// Queue frames and show one per refresh (adds latency on a 60 Hz display).
    Fifo,
    /// Show the newest frame at each refresh, without tearing.
    Mailbox,
    /// Show frames at once; may tear.
    Immediate,
}

/// The arguments of `run` that every core has. `--press` and the core's options are added
/// by [`run_command`].
#[derive(Debug, Args)]
struct RunArgs {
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
    /// Use square pixels instead of the pixel aspect ratio of the console's display.
    #[arg(long)]
    square_pixels: bool,
    /// Swapchain present mode. Falls back to fifo if the display does not support it.
    #[arg(long, value_enum, default_value_t = PresentArg::Mailbox)]
    present: PresentArg,
    /// Windowed mode: quit after this many frames (for smoke tests).
    #[arg(long, conflicts_with = "headless")]
    exit_after_frames: Option<u64>,
    #[arg(long = "cheat")]
    cheats: Vec<String>,
    /// Number of frames to run in headless mode [default: 600, or the length of the
    /// movie given with --play].
    #[arg(long, requires = "headless", conflicts_with = "mcp")]
    frames: Option<u64>,
    /// Headless mode: save the last frame as a PNG file.
    #[arg(long, requires = "headless", conflicts_with = "mcp")]
    screenshot: Option<PathBuf>,
    /// Headless mode: record the audio as a 16-bit WAV file.
    #[arg(long, requires = "headless", conflicts_with = "mcp")]
    wav: Option<PathBuf>,
    /// Print hashes of the picture and audio of every frame: builds that print the same
    /// ones emulated the run alike, as the engines of a core must.
    #[arg(long, requires = "headless", conflicts_with = "mcp")]
    hash: bool,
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
    /// Serve MCP: `stdio` (headless: the client launches ok-emu and talks over
    /// stdin/stdout; starts paused) or `http[:PORT]` (http://127.0.0.1:PORT/mcp, default
    /// port 6502).
    #[arg(long, value_name = "TRANSPORT")]
    mcp: Option<Transport>,
}

/// The arguments of `bench` that every core has.
#[derive(Debug, Args)]
struct BenchArgs {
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
    /// Write every frame's wall time and counts of work (those the report sums up, under
    /// the names that the core gives them) to this CSV file, one line per frame.
    #[arg(long, value_name = "FILE")]
    frame_log: Option<PathBuf>,
}

/// The heading of a core's own options in the help of a command.
const CORE_OPTIONS: &str = "Options of the core";

/// Say what `command` does. The structs of arguments it was made of each set their own
/// description as the command's, so this comes after them.
fn about(command: clap::Command, text: &'static str) -> clap::Command {
    command.about(text).long_about(clap::builder::Resettable::Reset)
}

fn run_command<C: Console>() -> clap::Command {
    let press = Arg::new("presses")
        .long("press")
        .value_name("PRESSES")
        .action(ArgAction::Append)
        .value_parser(headless::parse_press::<C::Machine>)
        .requires("headless")
        .conflicts_with_all(["mcp", "play"])
        .help(format!(
            "Headless mode: hold controller-1 buttons, e.g. `start@60` or `a+right@100-160`, or before a frame \
             press reset (`reset@N`) or switch the power off and on (`power@N`), which keeps the battery-backed \
             saves as a cartridge does{} (repeatable; --record records them too). Not with --play: the movie \
             gives the input, and the run stops where it ends",
            C::PRESS_HELP
        ));
    let command = RunArgs::augment_args(clap::Command::new("run"))
        .mut_arg("rom", |a| a.help(format!("{} (optional with --mcp: load one with the load_rom tool)", C::ROM_HELP)))
        .mut_arg("cheats", |a| a.help(C::CHEAT_HELP))
        .arg(press)
        .next_help_heading(CORE_OPTIONS);
    about(C::Options::augment_args(C::ViewOptions::augment_args(command)), "Run a ROM (in a window unless --headless)")
}

fn bench_command<C: Console>() -> clap::Command {
    let command = BenchArgs::augment_args(clap::Command::new("bench"))
        .mut_arg("rom", |a| a.help(C::ROM_HELP))
        .next_help_heading(CORE_OPTIONS);
    about(
        C::Options::augment_args(command),
        "Run frames headlessly as fast as possible and report emulation speed, the work done per frame (the counts \
         that the core keeps of it) and the slowest frames",
    )
}

/// Headless MCP server: emulation thread plus the server on this thread. Starts paused so
/// the client controls every frame.
fn serve_headless<C: Console>(
    rom: Option<&std::path::Path>,
    config: <C::Machine as Machine>::Config,
    host: &Host<'_>,
    cheats: &[String],
    movie: Option<&MovieStart>,
    transport: Transport,
) -> anyhow::Result<()> {
    let mut session = setup::open_session::<C::Machine>(rom, config, &host.data_dir, cheats, movie)?;
    session.paused = true;
    let shared = Shared::new();
    let (tx, emu) = emu_thread::spawn(session, None, &shared, None)?;
    let result = C::serve_mcp(emu_thread::mcp_handle(&tx), transport, Box::pin(ok_mcp::ctrl_c()));
    let _ = tx.send(Command::Quit);
    emu.join().map_err(|_| anyhow::anyhow!("emulation thread panicked"))?;
    result
}

fn run<C: Console>(matches: &ArgMatches, host: &Host<'_>) -> anyhow::Result<()> {
    let args = RunArgs::from_arg_matches(matches)?;
    let options = C::Options::from_arg_matches(matches)?;
    let config = C::config(&options, host);
    let rom = args.rom.or_else(|| C::rom_of(&options));
    let movie = match (args.record, args.play) {
        (Some(path), _) => Some(MovieStart::Record(path)),
        (None, Some(path)) => Some(MovieStart::Play(path)),
        (None, None) => None,
    };
    if args.headless
        && let Some(transport) = args.mcp
    {
        return serve_headless::<C>(rom.as_deref(), config, host, &args.cheats, movie.as_ref(), transport);
    }
    if !args.headless {
        let mut view = C::view(&C::ViewOptions::from_arg_matches(matches)?);
        if args.square_pixels {
            view.pixel_aspect = 1.0;
        }
        let renderer = RendererConfig {
            present_mode: match args.present {
                PresentArg::Fifo => ok_gfx::PresentMode::Fifo,
                PresentArg::Mailbox => ok_gfx::PresentMode::Mailbox,
                PresentArg::Immediate => ok_gfx::PresentMode::Immediate,
            },
            filter: match args.filter {
                FilterArg::Sharp => ok_gfx::Filter::SharpBilinear,
                FilterArg::Nearest => ok_gfx::Filter::Nearest,
            },
            scale: match args.scale {
                ScaleArg::Fit => ok_gfx::Scale::Fit,
                ScaleArg::Integer => ok_gfx::Scale::Integer,
                ScaleArg::Stretch => ok_gfx::Scale::Stretch,
            },
            ..RendererConfig::new(view)
        };
        return window::run::<C>(
            GuiOptions {
                rom,
                config,
                renderer,
                fullscreen: args.fullscreen,
                exit_after: args.exit_after_frames,
                cheats: args.cheats,
                movie,
                mcp: args.mcp,
            },
            host,
        );
    }
    let rom = rom.context("a ROM is required")?;
    // No data directory: headless runs neither use nor change saved cheats, states and
    // battery saves.
    let mut session = Session::<C::Machine>::new(config, None);
    session.load_rom(&rom)?;
    setup::add_cheats(&mut session, &args.cheats)?;
    let frames = match (args.frames, &movie) {
        (Some(n), _) => n,
        (None, Some(MovieStart::Play(_))) => u64::MAX,
        (None, _) => 600,
    };
    setup::start_movie(&mut session, movie.as_ref())?;
    let presses: Vec<PressOf<C::Machine>> =
        matches.get_many("presses").map(|presses| presses.cloned().collect()).unwrap_or_default();
    let options = HeadlessOptions { frames, screenshot: args.screenshot, wav: args.wav, presses, hash: args.hash };
    headless::run(&mut session, &options)
}

fn bench<C: Console>(matches: &ArgMatches, host: &Host<'_>) -> anyhow::Result<()> {
    let args = BenchArgs::from_arg_matches(matches)?;
    let config = C::config(&C::Options::from_arg_matches(matches)?, host);
    bench::run::<C::Machine>(&BenchOptions {
        rom: args.rom,
        config,
        frames: args.frames,
        play: args.play,
        repeat: args.repeat,
        frame_log: args.frame_log,
    })
}

/// The core that the executable gets of a [`Console`]: `run` and `bench` on its machine, and
/// its own subcommands.
pub struct CoreOf<C>(PhantomData<fn() -> C>);

impl<C> CoreOf<C> {
    pub const fn new() -> Self {
        Self(PhantomData)
    }
}

impl<C> Default for CoreOf<C> {
    fn default() -> Self {
        Self::new()
    }
}

impl<C> std::fmt::Debug for CoreOf<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CoreOf")
    }
}

impl<C: Console> Core for CoreOf<C> {
    fn name(&self) -> &'static str {
        C::Machine::NAME
    }

    fn system(&self) -> &'static str {
        C::Machine::SYSTEM
    }

    fn extensions(&self) -> &'static [&'static str] {
        C::Machine::EXTENSIONS
    }

    fn cli(&self) -> clap::Command {
        clap::Command::new("ok-emu")
            .subcommand_required(true)
            .arg_required_else_help(true)
            .subcommand(run_command::<C>())
            .subcommand(bench_command::<C>())
            .subcommands(C::commands())
    }

    fn run(&self, matches: &ArgMatches, host: &Host<'_>) -> anyhow::Result<()> {
        match matches.subcommand() {
            Some(("run", m)) => run::<C>(m, host),
            Some(("bench", m)) => bench::<C>(m, host),
            Some(_) => C::command(matches, host),
            None => anyhow::bail!("no command given"),
        }
    }
}
