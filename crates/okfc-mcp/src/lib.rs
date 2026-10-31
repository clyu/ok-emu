//! MCP server that lets an LLM drive and debug the emulator.
//!
//! The server never touches the emulator directly: every tool call becomes a [`Job`] that
//! runs on the emulation thread (which owns the [`Session`]) and sends its result back. The
//! frontend decides how jobs are delivered by constructing an [`EmuHandle`].
//!
//! Transports: stdio (the client launches `okfc`) and Streamable HTTP on
//! `127.0.0.1:<port>/mcp` (attach to a running instance).

mod params;
mod tools;

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;

use okfc_emu::Session;
use rmcp::ServiceExt;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};

pub use tools::OkfcServer;

/// Work for the emulation thread.
pub type Job = Box<dyn FnOnce(&mut Session) + Send>;

/// Default HTTP port (a nod to the CPU).
pub const DEFAULT_PORT: u16 = 6502;

/// Delivers jobs to the emulation thread.
#[derive(Clone)]
pub struct EmuHandle {
    submit: Arc<dyn Fn(Job) -> bool + Send + Sync>,
}

impl std::fmt::Debug for EmuHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmuHandle")
    }
}

/// The emulation thread is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

impl EmuHandle {
    /// `submit` queues a job and returns `false` if the emulation thread has stopped.
    pub fn new(submit: impl Fn(Job) -> bool + Send + Sync + 'static) -> Self {
        Self { submit: Arc::new(submit) }
    }

    /// Run `f` on the emulation thread and wait for its result.
    pub async fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Session) -> R + Send + 'static,
    ) -> Result<R, Stopped> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let job: Job = Box::new(move |s| {
            let _ = tx.send(f(s));
        });
        if !(self.submit)(job) {
            return Err(Stopped);
        }
        rx.await.map_err(|_| Stopped)
    }
}

/// How the server talks to its client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// JSON-RPC over stdin/stdout.
    Stdio,
    /// Streamable HTTP on a loopback port.
    Http(u16),
}

impl FromStr for Transport {
    type Err = String;

    /// `stdio`, `http` or `http:PORT`.
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "stdio" => Ok(Transport::Stdio),
            "http" => Ok(Transport::Http(DEFAULT_PORT)),
            _ => match s.strip_prefix("http:") {
                Some(port) => port.parse().map(Transport::Http).map_err(|e| format!("bad port '{port}': {e}")),
                None => Err(format!("expected 'stdio', 'http' or 'http:PORT', got '{s}'")),
            },
        }
    }
}

/// Completes on Ctrl+C (SIGINT); a shutdown signal for [`serve`].
pub async fn ctrl_c() {
    let _ = tokio::signal::ctrl_c().await;
}

/// Serve MCP on `transport` until the client disconnects (stdio) or `shutdown` completes
/// (HTTP). Blocks the calling thread; runs its own Tokio runtime.
pub fn serve(
    handle: EmuHandle,
    transport: Transport,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("mcp").enable_all().build()?;
    let result = rt.block_on(async move {
        match transport {
            Transport::Stdio => serve_stdio(handle).await,
            Transport::Http(port) => serve_http(handle, port, shutdown).await,
        }
    });
    // Don't wait for a blocking stdin read that will never finish.
    rt.shutdown_timeout(std::time::Duration::from_millis(100));
    result
}

async fn serve_stdio(handle: EmuHandle) -> anyhow::Result<()> {
    tracing::info!("MCP server on stdio");
    let service = OkfcServer::new(handle).serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    tracing::info!("MCP client disconnected");
    Ok(())
}

async fn serve_http(
    handle: EmuHandle,
    port: u16,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let service: StreamableHttpService<OkfcServer, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(OkfcServer::new(handle.clone())),
        Default::default(),
        StreamableHttpServerConfig::default(),
    );
    let router = axum::Router::new().nest_service("/mcp", service);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    // Printed unconditionally: the user needs the URL to connect a client.
    eprintln!("MCP server listening on http://{}/mcp", listener.local_addr()?);
    axum::serve(listener, router).with_graceful_shutdown(shutdown).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_syntax() {
        assert_eq!("stdio".parse(), Ok(Transport::Stdio));
        assert_eq!("http".parse(), Ok(Transport::Http(DEFAULT_PORT)));
        assert_eq!("http:7000".parse(), Ok(Transport::Http(7000)));
        assert!("http:x".parse::<Transport>().is_err());
        assert!("tcp".parse::<Transport>().is_err());
    }
}
