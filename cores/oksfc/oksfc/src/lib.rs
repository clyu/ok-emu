//! OK-SFC, the SNES/Super Famicom core of ok-emu.
//!
//! The emulator is `oksfc_emu`'s (on `oksfc_core`), which ok-emu's shared code runs as its
//! machine. This crate makes the core of it that the executable lists ([`CORE`]): the options
//! and subcommands that are the console's own ([`cli`]), its part of the window ([`ui`]) and
//! its MCP tools (`oksfc_mcp`).

pub mod cli;
pub mod disasm;
pub mod input;
pub mod lockstep;
pub mod ui;
pub mod video;

use std::path::Path;

use anyhow::Context;
use ok_api::Host;
use ok_gfx::View;
use ok_mcp::{Handle, Transport};
use ok_run::{Console, CoreOf, Session, Shutdown};
use oksfc_core::cart::Cartridge;
use oksfc_emu::{Config, Emulator};

/// OK-SFC as a core.
#[derive(Debug)]
pub struct Oksfc;

/// What the `ok-emu` executable lists among its cores.
pub static CORE: CoreOf<Oksfc> = CoreOf::new();

impl Console for Oksfc {
    type Machine = Emulator;
    type Options = cli::Options;
    type ViewOptions = cli::ViewOptions;
    type Ui = ui::SnesUi;

    const ROM_HELP: &'static str = "SNES ROM image (.sfc, or .smc with a 512-byte copier header)";
    const CHEAT_HELP: &'static str = "Enable a cheat: Pro Action Replay (`7E0DBE05`), Game Genie (`DD62-6DAD`) or raw \
                                      (`7E0DBE:05`, or `7E0DBE:03:05` with the value it must hold); a code for ROM \
                                      changes what reads there see, one for WRAM or SRAM freezes the value. \
                                      Repeatable";
    const PRESS_HELP: &'static str = "";

    fn config(options: &cli::Options, host: &Host<'_>) -> Config {
        Config {
            engine: options.engine.into(),
            region: options.region.map(Into::into),
            firmware_dirs: host.bios_dirs(),
        }
    }

    fn view(options: &cli::ViewOptions) -> View {
        video::view(options.overscan)
    }

    fn commands() -> Vec<clap::Command> {
        cli::commands()
    }

    fn command(matches: &clap::ArgMatches, host: &Host<'_>) -> anyhow::Result<()> {
        cli::command(matches, host)
    }

    fn serve_mcp(handle: Handle<Session<Emulator>>, transport: Transport, shutdown: Shutdown) -> anyhow::Result<()> {
        oksfc_mcp::serve(handle, transport, shutdown)
    }
}

fn load_cart(rom: &Path, host: &Host<'_>) -> anyhow::Result<Cartridge> {
    Cartridge::load(rom, &host.bios_dirs()).with_context(|| format!("failed to load {}", rom.display()))
}
