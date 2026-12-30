//! 68000 and Z80 → x86-64 JIT compiler for OK-MD: runs the 68000's code in ROM and RAM in compiled
//! blocks, which stop for the console's events, and leaves the rest to the core's interpreter, so that
//! both engines produce the same results. [`frontend`] says what is compiled, once it has run a few
//! times ([`JitConfig::eager`]). The Z80's code in its RAM has a compiler of its own, for all that it
//! runs, which the core calls as it brings the Z80 up to the 68000 ([`okmd_core::sub::Engine`]).
//!
//! On other targets, [`Jit::new`] returns [`JitError::Unsupported`] and callers use the
//! interpreter.

pub mod ctx;
pub mod frontend;
pub mod lockstep;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64;

use okmd_core::system::MegaDrive;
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
    /// run a few times.
    pub eager: bool,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self { linking: true, eager: false }
    }
}

/// Counts of the JIT's work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitStats {
    pub blocks_compiled: u64,
    /// Entries compiled for instructions inside blocks, which run the rest of the block's code.
    pub inner_entries: u64,
    /// Blocks compiled once more, to stop for an event before any of their instructions.
    pub stopping_blocks: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub dispatches: u64,
    /// Instructions that the interpreter ran, interrupts it took and waits.
    pub interpreted: u64,
    /// Instructions of polling loops skipped ([`frontend::poll_loop`]), and those of loops that fill
    /// VRAM, run without compiled code or the interpreter ([`frontend::fill_loop`]).
    pub skipped: u64,
    /// Accesses of devices from compiled code ([`frontend::DeviceAccess`]).
    pub devices: u64,
    /// The times that compiled code had the events run that were due, without leaving for them.
    pub events: u64,
    pub fastmem_faults: u64,
    /// Exits made to jump to the blocks they lead to.
    pub links: u64,
    /// Blocks in RAM dropped as their code changed.
    pub self_modified: u64,
    pub flushes: u64,
    /// The Z80's compiled code.
    pub z80: Z80Stats,
}

/// Counts of the Z80's compiled code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Z80Stats {
    pub blocks_compiled: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub entries: u64,
    /// Accesses of something but RAM from it, or of bytes that code was compiled from.
    pub accesses: u64,
    /// Bytes found changed that code was compiled from.
    pub changes: u64,
    /// Times that all of the code was dropped, for another program in the RAM too.
    pub flushes: u64,
}

impl std::ops::Sub for Z80Stats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            blocks_compiled: self.blocks_compiled - o.blocks_compiled,
            code_bytes: self.code_bytes - o.code_bytes,
            entries: self.entries - o.entries,
            accesses: self.accesses - o.accesses,
            changes: self.changes - o.changes,
            flushes: self.flushes - o.flushes,
        }
    }
}

impl std::ops::Sub for JitStats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            blocks_compiled: self.blocks_compiled - o.blocks_compiled,
            inner_entries: self.inner_entries - o.inner_entries,
            stopping_blocks: self.stopping_blocks - o.stopping_blocks,
            code_bytes: self.code_bytes - o.code_bytes,
            dispatches: self.dispatches - o.dispatches,
            interpreted: self.interpreted - o.interpreted,
            skipped: self.skipped - o.skipped,
            devices: self.devices - o.devices,
            events: self.events - o.events,
            fastmem_faults: self.fastmem_faults - o.fastmem_faults,
            links: self.links - o.links,
            self_modified: self.self_modified - o.self_modified,
            flushes: self.flushes - o.flushes,
            z80: self.z80 - o.z80,
        }
    }
}

/// What the dispatcher has for a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatched {
    /// Nothing: the code has run a few times at most.
    Nothing,
    Compiled,
    /// A polling loop, whose iterations it skips ([`frontend::poll_loop`]).
    PollLoop,
    /// A loop that writes one value to the VDP, which it runs at once ([`frontend::fill_loop`]).
    FillLoop,
    /// The interpreter runs it: its first instruction is the interpreter's, or its code changed too
    /// often.
    Interpreter,
    /// Something whose memory is mapped otherwise since, which it compiles anew.
    Stale,
}

/// What the JIT does with the code at an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInfo {
    /// The block's instructions, a listing line each, and a last line on where it ends.
    pub guest: Vec<String>,
    /// The block is in RAM: its code compares its bytes on entry.
    pub self_check: bool,
    pub dispatched: Dispatched,
    /// It is the rest of the block at this address: the code compiled for it is an entry that
    /// jumps into that block's.
    pub inside: Option<u32>,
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

    /// Has 2 MB of memory for code ready, some for the Z80's, and 3 MB for what is known of blocks, which
    /// the first frames, and those with new code, would otherwise wait for.
    pub fn prepare(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.prepare();
    }

    /// Runs the console until the picture of a frame is done.
    pub fn run_frame(&mut self, console: &mut MegaDrive) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.run_frame(console);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            let _ = console;
            unreachable!("no JIT is built on this platform")
        }
    }

    /// Drops the compiled code (the console's ROM changed behind it, or another console runs).
    pub fn flush(&mut self) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.flush();
    }

    /// The block at `pc`: `None` if its first instruction is the interpreter's.
    pub fn block_info(&self, console: &MegaDrive, pc: u32) -> Option<BlockInfo> {
        use frontend::{BlockEnd, decode_block};
        let arena = &console.bus.arena;
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let inside = self.inner.block_around(pc);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let inside = None;
        let mut block = decode_block(arena, inside.unwrap_or(pc));
        block.insns.retain(|i| i.pc >= pc);
        if block.insns.is_empty() {
            return None;
        }
        let mut guest = lockstep::listing(console, &block, None);
        guest.push(match block.end {
            BlockEnd::Control => "(ends with its jump)".into(),
            BlockEnd::Next(pc) => format!("(goes on at {pc:06X} in another block)"),
            BlockEnd::Interpret(pc) => format!("(leaves the instruction at {pc:06X} to the interpreter)"),
        });
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let (dispatched, host) = {
            let (dispatched, host) = self.inner.lookup(arena, pc);
            let host =
                host.map(|(addr, bytes)| HostCode { addr, listing: ok_jit_x64::disassemble(addr, &bytes), bytes });
            (dispatched, host)
        };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let (dispatched, host) = (Dispatched::Nothing, None);
        Some(BlockInfo { guest, self_check: block.in_ram, dispatched, inside, host })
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
