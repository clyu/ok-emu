//! 6502 → host-native JIT compiler (x86-64 today; aarch64 reserved).
//!
//! The JIT is an alternative execution engine for [`okfc_core::Nes`]: it runs the CPU with
//! compiled basic blocks and falls back to the core's cycle-exact interpreter for I/O,
//! interrupts and anything near a scheduled event, so both engines produce identical
//! results. See [`frontend`] for what gets compiled and why the timing stays exact.
//!
//! On targets without a backend, [`Jit::new`] returns [`JitError::Unsupported`] and callers
//! use the interpreter.

pub mod ctx;
pub mod frontend;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64;

use okfc_core::Nes;
use thiserror::Error;

/// JIT construction errors.
#[derive(Debug, Error)]
pub enum JitError {
    #[error("the JIT is not supported on this platform")]
    Unsupported,
    #[error("code memory: {0}")]
    Memory(#[from] std::io::Error),
}

/// JIT options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitConfig {
    /// Chain blocks directly (static links and the indirect-jump table). Disabling it makes
    /// every block return to the dispatcher, which allows exact per-block verification.
    pub chaining: bool,
    /// Code cache size in bytes.
    pub cache_size: usize,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self { chaining: true, cache_size: 32 << 20 }
    }
}

/// Counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitStats {
    pub blocks_compiled: u64,
    pub code_bytes: u64,
    /// Entries into generated code from the dispatcher.
    pub dispatches: u64,
    /// Instructions executed by the interpreter on the JIT's behalf.
    pub interpreted: u64,
    /// Instructions completed by generated code (exact only without chaining).
    pub compiled_insns: u64,
    pub links: u64,
    pub fastmem_faults: u64,
    pub self_modified: u64,
    pub flushes: u64,
}

/// The JIT execution engine.
#[derive(Debug)]
pub struct Jit {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    inner: x64::X64Jit,
}

impl Jit {
    /// Is a JIT backend available on this target?
    pub const fn supported() -> bool {
        cfg!(all(target_arch = "x86_64", target_os = "linux"))
    }

    /// Create a JIT engine.
    #[allow(unused_variables)]
    pub fn new(config: JitConfig) -> Result<Self, JitError> {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            Ok(Self { inner: x64::X64Jit::new(config)? })
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            Err(JitError::Unsupported)
        }
    }

    /// Run until the current frame completes.
    pub fn run_frame(&mut self, nes: &mut Nes) {
        nes.bus.frame_done = false;
        while !nes.bus.frame_done {
            self.step(nes);
        }
    }

    /// Run until at least `cycles` CPU cycles have elapsed in total.
    pub fn run_until_cycle(&mut self, nes: &mut Nes, cycles: u64) {
        while nes.cycles() < cycles {
            self.step(nes);
        }
    }

    /// Execute one dispatcher slice: a chain of compiled blocks or one interpreted instruction.
    pub fn step(&mut self, nes: &mut Nes) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.step(nes);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        nes.step();
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.flush();
    }

    /// Counters.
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
