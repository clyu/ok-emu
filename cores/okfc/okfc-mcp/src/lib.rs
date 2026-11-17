//! The MCP tools that let an LLM drive and debug OK-FC, on the transports of `ok_mcp`.
//!
//! The server never touches the emulator directly: every tool call becomes a [`Job`] that
//! runs on the emulation thread (which owns the [`Session`]) and sends its result back. The
//! frontend decides how jobs are delivered by constructing an [`EmuHandle`].

mod params;
mod tools;

use std::future::Future;

pub use ok_mcp::{DEFAULT_PORT, Stopped, Transport, ctrl_c};
use okfc_emu::Session;

pub use tools::OkfcServer;

/// Work for the emulation thread.
pub type Job = ok_mcp::Job<Session>;

/// Delivers jobs to the emulation thread.
pub type EmuHandle = ok_mcp::Handle<Session>;

/// Serve the tools on `transport` until the client disconnects (stdio) or `shutdown`
/// completes (HTTP). Blocks the calling thread.
pub fn serve(
    handle: EmuHandle,
    transport: Transport,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    ok_mcp::serve(move || OkfcServer::new(handle.clone()), transport, shutdown)
}
