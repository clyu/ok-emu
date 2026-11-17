//! Runs the machine of any core ([`ok_api::Machine`]): what every console needs around its
//! emulation, written once.
//!
//! - [`Session`]: a machine with its run state, input held by remote control, input movies
//!   ([`movie`]) and the files of its ROM (battery saves, cheats, saved states).
//! - [`emu_thread`]: the thread that runs a session at the console's speed, plays its audio
//!   and takes commands from the window and jobs from MCP tools.
//! - [`window`]: the window, on any UI backend ([`ok_ui`]) and with the shared renderer
//!   ([`ok_gfx`]); [`headless`]: runs without one; [`bench`]: emulation speed.
//! - [`Console`] is what a core adds to its machine to make a whole core of it, and
//!   [`CoreOf`] the [`ok_api::Core`] that the executable gets: the `run` and `bench`
//!   commands here with the core's options, and the core's own commands.

pub mod bench;
pub mod console;
pub mod emu_thread;
pub mod frame_hash;
pub mod headless;
pub mod media;
pub mod movie;
pub mod paths;
pub mod session;
pub mod setup;
pub mod window;

mod cli;

use thiserror::Error;

pub use cli::CoreOf;
pub use console::{Console, CoreUi, Shutdown, UiCtx};
pub use emu_thread::{Command, EmuThread, Shared};
pub use movie::{MovieMode, MovieStatus};
pub use session::{DisplayInfo, Held, Outcome, Playback, Session};

/// What a session cannot do.
#[derive(Debug, Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The machine's own error.
    #[error(transparent)]
    Machine(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// A machine's error.
    pub fn machine(e: impl std::error::Error + Send + Sync + 'static) -> Self {
        Error::Machine(Box::new(e))
    }
}
