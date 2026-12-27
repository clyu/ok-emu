//! The MCP tools that let an LLM drive and debug OK-PS, on the transports of `ok_mcp`.
//!
//! The server never touches the emulator directly: every tool call becomes a job that runs on
//! the emulation thread (which owns the [`Session`]) and sends its result back.

mod params;
mod tools;

use std::future::Future;

use okps_emu::Session;

pub use tools::OkpsServer;

/// Delivers jobs to the emulation thread.
pub type EmuHandle = ok_mcp::Handle<Session>;

/// Serve the tools on `transport` until the client disconnects (stdio) or `shutdown`
/// completes (HTTP). Blocks the calling thread.
pub fn serve(
    handle: EmuHandle,
    transport: ok_mcp::Transport,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    ok_mcp::serve(move || OkpsServer::new(handle.clone()), transport, shutdown)
}
