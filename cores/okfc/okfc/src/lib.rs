//! OK-FC (Overkill FC), the NES/Famicom core of ok-emu.
//!
//! The emulator is `okfc_emu`'s (on `okfc_core` and `okfc_jit`), which ok-emu's shared code
//! runs as its machine. This crate makes the core of it that the executable lists
//! ([`CORE`]): the options and subcommands that are the console's own ([`cli`]), its part of
//! the window ([`ui`]) and its MCP tools (`okfc_mcp`).

pub mod barcode_box;
pub mod cli;
pub mod disasm;
pub mod input;
pub mod lockstep;
pub mod osd;
pub mod ui;
pub mod video;

use std::path::Path;

use anyhow::Context;
use ok_api::Host;
use ok_gfx::View;
use ok_mcp::{Handle, Transport};
use ok_run::{Console, CoreOf, Shutdown};
use okfc_core::cart::Cartridge;
use okfc_emu::{Emulator, EngineKind, Session};

/// OK-FC as a core.
#[derive(Debug)]
pub struct Okfc;

/// What the `ok-emu` executable lists among its cores.
pub static CORE: CoreOf<Okfc> = CoreOf::new();

impl Console for Okfc {
    type Machine = Emulator;
    type Options = cli::Options;
    type ViewOptions = cli::ViewOptions;
    type Ui = ui::NesUi;

    const ROM_HELP: &'static str = "iNES / NES 2.0 ROM file";
    const CHEAT_HELP: &'static str = "Enable a cheat: Game Genie (`SXIOPO`), RAM freeze (`0075:09`) or \
                                      conditional freeze (`0075:03:09`). Repeatable";
    const PRESS_HELP: &'static str = ", or swipe a barcode card past the reader of the Datach (mapper 157) as a \
                                      frame starts (`barcode:4006381333931@N`: its 13 or 8 digits, or 12 or 7 \
                                      without the check digit; the game must be asking for a card)";

    fn config(options: &cli::Options, _host: &Host<'_>) -> EngineKind {
        options.engine.into()
    }

    fn view(options: &cli::ViewOptions) -> View {
        video::view(options.overscan, !options.full_width)
    }

    fn commands() -> Vec<clap::Command> {
        cli::commands()
    }

    fn command(matches: &clap::ArgMatches, _host: &Host<'_>) -> anyhow::Result<()> {
        cli::command(matches)
    }

    fn serve_mcp(handle: Handle<Session>, transport: Transport, shutdown: Shutdown) -> anyhow::Result<()> {
        okfc_mcp::serve(handle, transport, shutdown)
    }
}

fn parse_hex16(s: &str) -> Result<u16, String> {
    let s = s.trim_start_matches("0x").trim_start_matches('$');
    u16::from_str_radix(s, 16).map_err(|e| format!("invalid hex address '{s}': {e}"))
}

fn load_cart(rom: &Path) -> anyhow::Result<Cartridge> {
    Cartridge::load(rom).with_context(|| format!("failed to load {}", rom.display()))
}
