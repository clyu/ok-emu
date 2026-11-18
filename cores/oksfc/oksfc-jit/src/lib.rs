//! 65816 → x86-64 JIT compiler for OK-SFC: runs the S-CPU's code in compiled blocks between the
//! console's events, and leaves the rest to the core's cycle-exact interpreter, so that both
//! engines produce the same results. [`frontend`] says what is compiled.
//!
//! On other targets, [`Jit::new`] returns [`JitError::Unsupported`] and callers use the
//! interpreter.

pub mod ctx;
pub mod frontend;
pub mod lockstep;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64;

use oksfc_core::Snes;
use thiserror::Error;

/// What keeps the JIT from starting.
#[derive(Debug, Error)]
pub enum JitError {
    #[error("the JIT is not supported on this platform")]
    Unsupported,
    #[error("code memory: {0}")]
    Memory(#[from] std::io::Error),
}

/// How the JIT runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitConfig {
    /// Exits jump to the compiled blocks they lead to. Without it every block returns to the
    /// dispatcher, which [`lockstep`] needs to compare each with the interpreter.
    pub linking: bool,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self { linking: true }
    }
}

/// Counts of the JIT's work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitStats {
    pub blocks_compiled: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub dispatches: u64,
    /// Instructions the interpreter ran for the JIT.
    pub interpreted: u64,
    /// Instructions of polling loops skipped ([`frontend::poll_loop`]).
    pub skipped: u64,
    pub fastmem_faults: u64,
    /// Exits made to jump to the blocks they lead to.
    pub links: u64,
    /// Blocks in RAM dropped as their code changed.
    pub self_modified: u64,
    pub flushes: u64,
}

impl std::ops::Sub for JitStats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            blocks_compiled: self.blocks_compiled - o.blocks_compiled,
            code_bytes: self.code_bytes - o.code_bytes,
            dispatches: self.dispatches - o.dispatches,
            interpreted: self.interpreted - o.interpreted,
            skipped: self.skipped - o.skipped,
            fastmem_faults: self.fastmem_faults - o.fastmem_faults,
            links: self.links - o.links,
            self_modified: self.self_modified - o.self_modified,
            flushes: self.flushes - o.flushes,
        }
    }
}

/// The JIT.
#[derive(Debug)]
pub struct Jit {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    inner: x64::X64Jit,
}

impl Jit {
    /// Whether this platform has a backend.
    pub fn supported() -> bool {
        cfg!(all(target_arch = "x86_64", target_os = "linux"))
    }

    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            Ok(Self { inner: x64::X64Jit::new(config)? })
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            let _ = config;
            Err(JitError::Unsupported)
        }
    }

    /// Run the console until the picture of a frame is done.
    pub fn run_frame(&mut self, snes: &mut Snes) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.run_frame(snes);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            let _ = snes;
            unreachable!("no JIT is built on this platform")
        }
    }

    /// Drop compiled code (the console's ROM or MEMSEL changed behind it, or another console).
    pub fn flush(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.flush();
    }

    pub fn stats(&self) -> JitStats {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            self.inner.stats()
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            JitStats::default()
        }
    }
}
