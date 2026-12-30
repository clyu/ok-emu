//! 6502 → host-native JIT compiler (x86-64 today; aarch64 reserved).
//!
//! The JIT is an alternative execution engine for [`okfc_core::Nes`]: it runs the CPU with
//! compiled basic blocks, which have the core's bus do most I/O, and falls back to the core's
//! cycle-exact interpreter for interrupts and anything near a scheduled event, so both engines
//! produce identical results. See [`frontend`] for what gets compiled, the second time that the JIT
//! comes to it ([`JitConfig::eager`]), and why the timing stays exact.
//!
//! On targets without a backend, [`Jit::new`] returns [`JitError::Unsupported`] and callers
//! use the interpreter.

pub mod ctx;
pub mod frontend;
pub mod lockstep;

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
    /// Compile code the first time it runs, so that the most of it runs compiled, not the second.
    pub eager: bool,
    /// Code cache size in bytes.
    pub cache_size: usize,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self { chaining: true, eager: false, cache_size: 32 << 20 }
    }
}

okfc_core::counters! {
    /// Counters.
    pub struct JitStats {
        pub blocks_compiled,
        pub code_bytes,
        /// Entries into generated code from the dispatcher.
        pub dispatches,
        /// Instructions executed by the interpreter on the JIT's behalf.
        pub interpreted,
        /// Instructions completed by generated code (exact only without chaining).
        pub compiled_insns,
        /// Instructions of loops skipped because they would change nothing but the time, counters and
        /// a sum: those that poll $2002 (see [`frontend::poll_loop`]) or wait for an interrupt
        /// (see [`frontend::BlockIr::waits`]); and of the iterations of loops that fill VRAM that were
        /// done at once (see [`frontend::Fill`]).
        pub skipped_insns,
        /// CPU cycles that passed in generated code and in skipped loops, if the build
        /// keeps counters ([`okfc_core::counters::ENABLED`]); the other cycles the JIT ran
        /// passed in the interpreter. Those of an OAM DMA that generated code starts are among
        /// its own.
        pub compiled_cycles,
        pub skipped_cycles,
        pub links,
        pub fastmem_faults,
        pub self_modified,
        pub flushes,
    }
}

impl JitStats {
    /// Each counter that the build keeps, with its name: all but the cycles, which stay 0
    /// in builds that keep no counters ([`okfc_core::counters::ENABLED`]).
    pub fn kept(&self) -> impl Iterator<Item = (&'static str, u64)> {
        self.fields().filter(|&(name, _)| okfc_core::counters::ENABLED || !name.ends_with("_cycles"))
    }
}

/// What the JIT knows about the code at one guest address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInfo {
    /// Guest instructions of the block, one listing line each.
    pub guest: Vec<String>,
    /// Worst-case cycle count.
    pub max_cycles: u32,
    /// The code lives in writable memory and is revalidated on entry.
    pub self_check: bool,
    /// Generated code, if the block is currently compiled.
    pub host: Option<HostCode>,
}

/// Generated machine code of a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCode {
    pub addr: u64,
    pub bytes: Vec<u8>,
    /// Host disassembly, one instruction per line.
    pub listing: Vec<String>,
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

    /// Have 2 MiB of memory for code ready, which the first frames would otherwise wait for: a
    /// page fault each time that compiled code reaches a new page, and another when it first runs
    /// there. So too the tables of blocks, which also moved as they grew: 51 pages in a frame of
    /// Major League that compiles 524 blocks, and a sixth of its time.
    pub fn prepare(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.prepare();
    }

    /// Run until the current frame completes.
    pub fn run_frame(&mut self, nes: &mut Nes) {
        nes.bus.frame_done = false;
        self.begin();
        while !nes.bus.frame_done {
            self.slice(nes);
        }
    }

    /// Run until at least `cycles` CPU cycles have elapsed in total. Slices may end well past
    /// it: a skipped loop runs up to the next event.
    pub fn run_until_cycle(&mut self, nes: &mut Nes, cycles: u64) {
        self.begin();
        while nes.cycles() < cycles {
            self.slice(nes);
        }
    }

    /// Execute one dispatcher slice: a chain of compiled blocks, one interpreted instruction, those
    /// of new code up to a jump, or an iteration of a $2002 polling loop and the identical
    /// iterations after it. After a read of $2002 that changed nothing, slices go on until something
    /// else reaches the bus: compiled code may repeat the read until then (see
    /// [`frontend::MemClass::Status`]).
    pub fn step(&mut self, nes: &mut Nes) {
        self.begin();
        self.slice(nes);
        while self.status_known() {
            self.slice(nes);
        }
    }

    /// Start a run of slices. Compiled code may repeat a read of $2002 that the slice before
    /// found to change nothing, which only holds while nothing else changes the console: the
    /// run ends before the caller gets it back.
    fn begin(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.forget_status();
    }

    fn slice(&mut self, nes: &mut Nes) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.step(nes);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        nes.step();
    }

    fn status_known(&self) -> bool {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            self.inner.status_known()
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            false
        }
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.flush();
    }

    /// Describe the block starting at `pc`: the guest instructions the frontend would
    /// compile and, when it is compiled, the generated host code. `None` if the code at `pc`
    /// is not compilable (e.g. it lies in I/O or starts with an interpreted instruction).
    pub fn block_info(&self, nes: &Nes, pc: u16) -> Option<BlockInfo> {
        let ir = frontend::build_block(&nes.bus.arena, pc)?;
        let guest = ir
            .insns
            .iter()
            .map(|i| {
                let bytes: Vec<String> =
                    i.d.bytes[..usize::from(i.d.size())].iter().map(|b| format!("{b:02X}")).collect();
                let mut line = format!("{:04X}  {:<9} {}", i.pc(), bytes.join(" "), i.d.text());
                if i.mem != frontend::MemClass::None {
                    line.push_str(&format!("  ; {:?}", i.mem));
                }
                line
            })
            .collect();
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let host = self.inner.host_code(nes, pc).map(|(addr, bytes)| {
            let listing = ok_jit_x64::disassemble(addr, &bytes);
            HostCode { addr, bytes, listing }
        });
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let host = None;
        Some(BlockInfo { guest, max_cycles: ir.max_cycles, self_check: ir.self_check, host })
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
