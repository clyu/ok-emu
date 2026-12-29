//! R3000A → x86-64 JIT compiler for OK-PS: runs the processor's code in RAM in compiled blocks, which
//! stop for the console's events, and leaves the rest to the core's interpreter, so that both engines
//! produce the same results, to the cycle. [`frontend`] says what is compiled, once it has run a few
//! times ([`JitConfig::eager`]), up to which an interpreter of its own runs it, decoded. Loops in which the program only waits for something to change are
//! skipped, up to the next event, where that is worth it.
//!
//! On other targets, [`Jit::new`] returns [`JitError::Unsupported`] and callers use the interpreter.

pub mod frontend;
pub mod lockstep;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64;

use okps_core::system::PlayStation;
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
    /// Compile code the first time it runs, so that the most of it runs compiled, not once it has
    /// run a few times, and look for a loop that waits at every event, not where it is likely to be one.
    pub eager: bool,
    /// Without it, code that is not [`JitConfig::eager`]'s is never compiled, however often it runs: all of it is
    /// left to what interprets new code.
    pub compiles: bool,
    /// Bytes of memory for compiled code, a power of two and 4 MB at least.
    pub cache: usize,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self { linking: true, eager: false, compiles: true, cache: 32 << 20 }
    }
}

/// Counts of the JIT's work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitStats {
    pub blocks_compiled: u64,
    /// Blocks compiled once more, to stop for an event before any of their instructions.
    pub stopping_blocks: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub dispatches: u64,
    /// Instructions that were interpreted.
    pub interpreted: u64,
    /// Instructions of loops in which the program waits, which nothing ran.
    pub skipped: u64,
    pub fastmem_faults: u64,
    /// Exits made to jump to the blocks they lead to.
    pub links: u64,
    /// Blocks dropped as their code changed.
    pub self_modified: u64,
    /// Blocks compiled once more, as what they were compiled to is in the way of other code,
    pub moved: u64,
    /// and those dropped for that, as they hardly ran any more.
    pub evicted: u64,
    pub flushes: u64,
}

impl std::ops::Sub for JitStats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            blocks_compiled: self.blocks_compiled - o.blocks_compiled,
            stopping_blocks: self.stopping_blocks - o.stopping_blocks,
            code_bytes: self.code_bytes - o.code_bytes,
            dispatches: self.dispatches - o.dispatches,
            interpreted: self.interpreted - o.interpreted,
            skipped: self.skipped - o.skipped,
            fastmem_faults: self.fastmem_faults - o.fastmem_faults,
            links: self.links - o.links,
            self_modified: self.self_modified - o.self_modified,
            moved: self.moved - o.moved,
            evicted: self.evicted - o.evicted,
            flushes: self.flushes - o.flushes,
        }
    }
}

/// Why compiled code returned to the dispatcher. The console is as it is between two instructions,
/// the next of which is at `pc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitReason {
    /// The block ended.
    Next = 0,
    /// The next instruction is not compiled.
    Interpret = 1,
    /// The next event might come before the last instruction of the block that is next.
    Budget = 2,
    /// The next event is due, or an access brought it nearer, or an interrupt, or changed code.
    Event = 3,
    /// A jump through a register leads to code that was not found among the targets.
    Jumped = 4,
    /// Nothing comes before the next instruction, as compiled code came to it, but nothing of it was
    /// done, unless the cache was filled for it: it is the interpreter's this time, as it raises an
    /// exception, or the instruction cache has something else there than RAM.
    Undone = 5,
    /// Events came before the next instruction, after which code changed, an interrupt comes or the picture
    /// ended: the interpreter has done that instruction.
    Came = 6,
    /// Not of compiled code: the dispatcher skipped iterations of a loop in which the program waits, from
    /// one start of it to another.
    Skipped = 7,
}

impl ExitReason {
    pub const COUNT: usize = 8;
    /// All of them, by their numbers.
    pub const ALL: [Self; Self::COUNT] =
        [Self::Next, Self::Interpret, Self::Budget, Self::Event, Self::Jumped, Self::Undone, Self::Came, Self::Skipped];
}

/// What the dispatcher has for a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatched {
    /// Nothing: the code has run a few times at most, or is not of the kind that is compiled.
    Nothing,
    Compiled,
    /// The interpreter runs its first instruction.
    Interpreter,
}

/// What the JIT does with the code at an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInfo {
    /// The block's instructions, a listing line each, and a last line on where it ends.
    pub guest: Vec<String>,
    pub dispatched: Dispatched,
    /// The code compiled for it.
    pub host: Option<HostCode>,
}

/// Generated code of a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCode {
    pub addr: u64,
    pub bytes: Vec<u8>,
    /// An instruction a line.
    pub listing: Vec<String>,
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

    /// Has 2 MB of memory for code ready, which the first frames would otherwise wait for.
    pub fn prepare(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.prepare();
    }

    /// Runs the console until the picture of a frame is done.
    pub fn run_frame(&mut self, console: &mut PlayStation) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.run_frame(console);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            let _ = console;
            unreachable!("no JIT is built on this platform")
        }
    }

    /// Drops the compiled code: another console runs, or the same after its power was switched off and
    /// on, or a state was loaded.
    pub fn flush(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.flush();
    }

    /// The block at `pc`: `None` if its first instruction is the interpreter's.
    pub fn block_info(&self, console: &PlayStation, pc: u32) -> Option<BlockInfo> {
        use frontend::End;
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let block = self.inner.decode(&console.bus, x64::Key::new(pc, 0));
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let block = frontend::decode_block(&console.bus, pc, |_| false);
        if block.insns.is_empty() {
            return None;
        }
        let mut guest = lockstep::listing(&block);
        guest.push(match block.end {
            End::Jump => "(ends with its jump)".into(),
            End::Next(pc) => format!("(goes on at {pc:08X} in another block)"),
            End::Interpret(pc) => format!("(leaves the instruction at {pc:08X} to the interpreter)"),
        });
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let (dispatched, host) = {
            let (dispatched, host) = self.inner.lookup(x64::Key::new(pc, 0));
            let host =
                host.map(|(addr, bytes)| HostCode { addr, listing: ok_jit_x64::disassemble(addr, &bytes), bytes });
            (dispatched, host)
        };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let (dispatched, host) = (Dispatched::Nothing, None);
        Some(BlockInfo { guest, dispatched, host })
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
