//! What a core adds to its machine to make a whole core of it.

use std::cell::Cell;
use std::fmt::Debug;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use ok_api::{Host, Machine};
use ok_gfx::View;
use ok_mcp::{Handle, Transport};
use ok_ui::{KeyEvent, MouseEvent, PadEvent, Window};

use crate::emu_thread::{Command, Shared};
use crate::session::Session;

/// A signal for an MCP server to stop.
pub type Shutdown = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A core: its machine, and what of the command line, the window and the MCP tools is the
/// console's own. [`crate::CoreOf`] makes the [`ok_api::Core`] of it that the executable
/// lists.
///
/// Adding a core takes:
/// - under `cores/<name>/`, its emulator, an [`ok_api::Machine`] for it, and a type that
///   implements this trait, with the window's part in a [`CoreUi`]; the crates also go into the
///   workspace's `Cargo.toml`;
/// - an entry for `CoreOf` of that type in `CORES` in `crates/ok-emu/src/main.rs`, and the
///   crate among the dependencies of `crates/ok-emu` (and its `counters` feature, if the core
///   has counters to keep);
/// - for the scripts that run the cores' ROMs and movies (`check-regression.py`,
///   `slowest-frames.py`, `bench-compare.py`), the ROM extensions and the machine's
///   `MOVIE_MAGIC` in `scripts/console_roms.py`, without which they leave both out; they
///   run `info` (which prints a `SHA-1 :` line), `run --headless --hash` and `bench` (both
///   with `--engine interp` as well, and `bench` with `--engine jit`);
/// - a function and an entry in `CORES` in `scripts/fetch-test-roms.sh` for its test ROMs, which
///   go to `cores/<name>/tests/roms/external/`;
/// - its `<name>_mcp_stdio.rs` and `<name>_gui_smoke.rs` in `crates/ok-emu/tests/`;
/// - a headless server in `.mcp.json`, its ROMs' extensions in `.gitignore`, and the console in
///   `CLAUDE.md` and in what `.claude/skills/check-screen/` says of each console's pictures.
///
/// The order that worked for the third core: the processors, against vectors of single
/// instructions with their bus cycles; the other chips; the whole console, against test ROMs;
/// the JIT, against the interpreter; the machine, the MCP tools and the executable. With all
/// the tests passing, `lockstep` still found a fault, which showed at frame 648 of a game and at
/// 6220 and 7453 of two demos, past the 3600 frames that it runs by default; and the pictures of
/// those demos up to their end showed modes of the VDP that were missing. Both changed the core
/// again, and the commits that had been cut from the work by then were made anew.
pub trait Console: Sized + Send + Sync + 'static {
    type Machine: Machine;
    /// The options of `run` and `bench` that say how to build the machine.
    type Options: clap::Args + Debug;
    /// The options of `run` that say what part of the picture the window shows.
    type ViewOptions: clap::Args + Debug;
    /// The console's part of the window.
    type Ui: CoreUi<Self::Machine>;

    /// Help of the ROM argument: the file formats that the core reads.
    const ROM_HELP: &'static str;
    /// Help of `--cheat`: the forms of the core's cheat codes.
    const CHEAT_HELP: &'static str;
    /// Help of `--press`, after what every core has (resets and power cycles): the names of
    /// the buttons and the core's events.
    const PRESS_HELP: &'static str;

    fn config(options: &Self::Options, host: &Host<'_>) -> <Self::Machine as Machine>::Config;

    /// What `run` loads if the command line names no ROM: a file of `options` that also runs
    /// without a game, such as the console's BIOS.
    fn rom_of(_options: &Self::Options) -> Option<PathBuf> {
        None
    }

    /// The part of the picture to show, with the pixels in the shape of the console's.
    fn view(options: &Self::ViewOptions) -> View;

    /// The core's own subcommands (`info`, a disassembler, ...).
    fn commands() -> Vec<clap::Command>;

    /// Run the one that `matches` names, the parsed command line.
    fn command(matches: &clap::ArgMatches, host: &Host<'_>) -> anyhow::Result<()>;

    /// Serve the core's MCP tools, which work on the session through `handle`, until the
    /// client disconnects or `shutdown` completes (see [`ok_mcp::serve`]).
    fn serve_mcp(
        handle: Handle<Session<Self::Machine>>,
        transport: Transport,
        shutdown: Shutdown,
    ) -> anyhow::Result<()>;
}

/// The console's part of the window: which keys and gamepad buttons are its controllers, and
/// what it adds to the window of its own (keys, a box drawn over the picture). It runs on the
/// window's thread, and reaches the machine through [`UiCtx`].
pub trait CoreUi<M: Machine>: Default + 'static {
    /// The keys of the first controller, for the line of help printed when the window opens.
    const PAD_KEYS: &'static str;
    /// The core's other keys in that line, each followed by ", "; empty if it has none.
    const OTHER_KEYS: &'static str;

    /// A key was pressed or released; `true` if the core took it. It comes here before the
    /// window's own keys (pause, fast-forward, reset, states, movies), but `fullscreen` says
    /// that it is the key that toggles fullscreen, which stays the window's.
    fn key(&mut self, key: &KeyEvent, fullscreen: bool, ui: &UiCtx<'_, M>) -> bool;

    /// Something a gamepad did.
    fn pad(&mut self, event: &PadEvent);

    /// Something the mouse did. It points at pixels of the machine's picture at its usual size
    /// (the size of [`Machine::video`]), or at None outside the picture.
    fn mouse(&mut self, _event: &MouseEvent, _ui: &UiCtx<'_, M>) {}

    /// Whether the mouse pointer is a crosshair now, while the mouse aims a light gun.
    fn crosshair(&self, _shared: &M::Shared) -> bool {
        false
    }

    /// What the controllers hold now; `shared` is what the emulation thread publishes about
    /// the machine.
    fn input(&self, shared: &M::Shared) -> M::Input;

    /// Whether the core draws over the picture now.
    fn overlay(&self) -> bool;

    /// Draw over `picture`, a copy of the machine's of `width`×`height` pixels, which is not deep.
    fn draw(&self, picture: &mut [u16], width: u32, height: u32);
}

/// What a [`CoreUi`] can do to the window and the emulation thread.
pub struct UiCtx<'a, M: Machine> {
    pub window: &'a dyn Window,
    /// What the emulation thread publishes, the core's own facts among it.
    pub shared: &'a Arc<Shared<M>>,
    pub(crate) commands: &'a Sender<Command<M>>,
    pub(crate) redraw: &'a Cell<bool>,
}

impl<M: Machine> Debug for UiCtx<'_, M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiCtx").finish_non_exhaustive()
    }
}

impl<M: Machine> UiCtx<'_, M> {
    /// Send a command to the emulation thread.
    pub fn send(&self, command: Command<M>) {
        let _ = self.commands.send(command);
    }

    /// Run `job` on the session, on the emulation thread.
    pub fn job(&self, job: impl FnOnce(&mut Session<M>) + Send + 'static) {
        self.send(Command::Job(Box::new(job)));
    }

    /// Draw the picture again, as what the core draws over it changed.
    pub fn redraw(&self) {
        self.redraw.set(true);
    }
}
