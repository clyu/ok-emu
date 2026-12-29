//! OK-MD, the Mega Drive/Genesis core of ok-emu.
//!
//! The emulator is `okmd_emu`'s (on `okmd_core`), which ok-emu's shared code runs as its machine.
//! This crate makes the core of it that the executable lists ([`CORE`]): the options and
//! subcommands that are the console's own ([`cli`]), its part of the window ([`ui`]) and its MCP
//! tools (`okmd_mcp`).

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
use okmd_core::cart::Cartridge;
use okmd_emu::{Config, Emulator};

/// OK-MD as a core.
#[derive(Debug)]
pub struct Okmd;

/// What the `ok-emu` executable lists among its cores.
pub static CORE: CoreOf<Okmd> = CoreOf::new();

impl Console for Okmd {
    type Machine = Emulator;
    type Options = cli::Options;
    type ViewOptions = cli::ViewOptions;
    type Ui = ui::MdUi;

    const ROM_HELP: &'static str = "Mega Drive ROM image (.md, .gen, .bin, or .smd of a copier)";
    const CHEAT_HELP: &'static str = "Enable a cheat: Pro Action Replay (`FFFE120009`; for RAM a value below $0100 is \
                                      a byte), Game Genie (`SCRA-BJX0`) or raw (`FFFE12:09` a byte, `FFFE12:0009` a \
                                      word, or `FFFE12:03:09` with the value it must hold); a code for ROM changes \
                                      what reads there see, one for RAM or SRAM freezes the value. Repeatable";
    const PRESS_HELP: &'static str = "";

    fn config(options: &cli::Options, _host: &Host<'_>) -> Config {
        Config {
            engine: options.engine.into(),
            region: options.region.map(Into::into),
            pads: [options.pad1.into(), options.pad2.into()],
        }
    }

    fn view(options: &cli::ViewOptions) -> View {
        video::view(options.overscan)
    }

    fn commands() -> Vec<clap::Command> {
        cli::commands()
    }

    fn command(matches: &clap::ArgMatches, _host: &Host<'_>) -> anyhow::Result<()> {
        cli::command(matches)
    }

    fn serve_mcp(handle: Handle<Session<Emulator>>, transport: Transport, shutdown: Shutdown) -> anyhow::Result<()> {
        okmd_mcp::serve(handle, transport, shutdown)
    }
}

fn load_cart(rom: &Path) -> anyhow::Result<Cartridge> {
    let image = std::fs::read(rom).with_context(|| format!("failed to read {}", rom.display()))?;
    Cartridge::parse(&image).with_context(|| format!("failed to load {}", rom.display()))
}
