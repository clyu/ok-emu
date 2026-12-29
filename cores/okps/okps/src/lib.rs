//! OK-PS, the PlayStation core of ok-emu.
//!
//! The emulator is `okps_emu`'s (on `okps_core`), which ok-emu's shared code runs as its machine.
//! This crate makes the core of it that the executable lists ([`CORE`]): the options and
//! subcommands that are the console's own ([`cli`]), its part of the window ([`ui`]) and its MCP
//! tools (`okps_mcp`).

pub mod cli;
pub mod disasm;
pub mod input;
pub mod lockstep;
pub mod ui;

use std::path::PathBuf;

use ok_api::Host;
use ok_gfx::View;
use ok_mcp::{Handle, Transport};
use ok_run::{Console, CoreOf, Session, Shutdown};
use okps_emu::{Bios, Config, Emulator};

/// OK-PS as a core.
#[derive(Debug)]
pub struct Okps;

/// What the `ok-emu` executable lists among its cores.
pub static CORE: CoreOf<Okps> = CoreOf::new();

/// Aspect ratio of the dots of a line of 320, on a television with 60 frames a second. The lines
/// of a PAL picture are more and its dots wider, which comes to the same shape of the picture.
pub const PIXEL_ASPECT: f32 = 32.0 / 35.0;

impl Console for Okps {
    type Machine = Emulator;
    type Options = cli::Options;
    type ViewOptions = cli::ViewOptions;
    type Ui = ui::PsUi;

    const ROM_HELP: &'static str = "PlayStation disc image (.cue with its .bin files, .chd, or one file of sectors: \
                                    .iso, .img), playlist of a game's discs (.m3u, a file name a line), program (.exe, \
                                    .psexe) or dump of the console's BIOS, which runs without a disc";
    const CHEAT_HELP: &'static str = "Enable a cheat: lines of a GameShark or Action Replay code joined by `+` \
                                      (`800A1234 0063`, `D00A1234 0100+800A5678 03E7`) or raw (`800A1234:63` a byte, \
                                      `800A1234:0063` a halfword, `800A1234:00000063` a word, or `800A1234:03:63` with \
                                      the value it must hold), applied before every frame. Repeatable";
    const PRESS_HELP: &'static str = ". Buttons are up, down, left, right, cross, circle, square, triangle, l1, l2, l3, \
                                      r1, r2, r3, start, select and analog; `lx=0` holds an axis of a stick (lx, ly, \
                                      rx, ry) at a place from 0 to 255; `open@N` opens the drive's lid and `disc2@N` \
                                      closes it over disc 2";

    fn config(options: &cli::Options, host: &Host<'_>) -> Config {
        options.config(host)
    }

    fn rom_of(options: &cli::Options) -> Option<PathBuf> {
        match &options.console.bios {
            Some(Bios::File(file)) => Some(file.clone()),
            _ => None,
        }
    }

    fn view(_options: &cli::ViewOptions) -> View {
        View { x: 0, y: 0, width: 320, height: 240, pixel_aspect: PIXEL_ASPECT }
    }

    fn commands() -> Vec<clap::Command> {
        cli::commands()
    }

    fn command(matches: &clap::ArgMatches, host: &Host<'_>) -> anyhow::Result<()> {
        cli::command(matches, host)
    }

    fn serve_mcp(handle: Handle<Session<Emulator>>, transport: Transport, shutdown: Shutdown) -> anyhow::Result<()> {
        okps_mcp::serve(handle, transport, shutdown)
    }
}
