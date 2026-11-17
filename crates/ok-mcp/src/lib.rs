//! How ok-emu serves MCP, so that an LLM can drive and debug a machine with the tools of its
//! core.
//!
//! A core's tools never touch its machine directly: every tool call becomes a [`Job`] that
//! runs on the emulation thread, which owns the session, and sends its result back. The
//! frontend decides how jobs are delivered by constructing a [`Handle`].
//!
//! Transports: stdio (the client launches `ok-emu`) and Streamable HTTP on
//! `127.0.0.1:<port>/mcp` (attach to a running instance).

pub mod tools;

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;

use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ServerHandler, ServiceExt};

/// Work for the emulation thread, on its session `S`.
pub type Job<S> = Box<dyn FnOnce(&mut S) + Send>;

/// Default HTTP port: the number of the CPU of the first console ok-emu ran.
pub const DEFAULT_PORT: u16 = 6502;

/// Delivers jobs to the emulation thread.
pub struct Handle<S> {
    submit: Arc<dyn Fn(Job<S>) -> bool + Send + Sync>,
}

impl<S> Clone for Handle<S> {
    fn clone(&self) -> Self {
        Self { submit: self.submit.clone() }
    }
}

impl<S> std::fmt::Debug for Handle<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handle")
    }
}

/// The emulation thread is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped;

impl<S: 'static> Handle<S> {
    /// `submit` queues a job and returns `false` if the emulation thread has stopped.
    pub fn new(submit: impl Fn(Job<S>) -> bool + Send + Sync + 'static) -> Self {
        Self { submit: Arc::new(submit) }
    }

    /// Run `f` on the emulation thread and wait for its result.
    pub async fn call<R: Send + 'static>(&self, f: impl FnOnce(&mut S) -> R + Send + 'static) -> Result<R, Stopped> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let job: Job<S> = Box::new(move |s| {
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

/// Serve the tools of the servers that `server` makes, one per client connection, on
/// `transport` until the client disconnects (stdio) or `shutdown` completes (HTTP). Blocks
/// the calling thread; runs its own Tokio runtime.
pub fn serve<H: ServerHandler>(
    server: impl Fn() -> H + Send + Sync + 'static,
    transport: Transport,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_name("mcp").enable_all().build()?;
    let result = rt.block_on(async move {
        match transport {
            Transport::Stdio => serve_stdio(server()).await,
            Transport::Http(port) => serve_http(server, port, shutdown).await,
        }
    });
    // Don't wait for a blocking stdin read that will never finish.
    rt.shutdown_timeout(std::time::Duration::from_millis(100));
    result
}

async fn serve_stdio<H: ServerHandler>(server: H) -> anyhow::Result<()> {
    tracing::info!("MCP server on stdio");
    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    tracing::info!("MCP client disconnected");
    Ok(())
}

async fn serve_http<H: ServerHandler>(
    server: impl Fn() -> H + Send + Sync + 'static,
    port: u16,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let service: StreamableHttpService<H, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(server()), Default::default(), StreamableHttpServerConfig::default());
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
