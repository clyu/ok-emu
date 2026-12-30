//! 65816 → x86-64 JIT compiler for OK-SFC: runs the S-CPU's code in compiled blocks between the
//! console's events, and leaves the rest to the core's cycle-exact interpreter, so that both
//! engines produce the same results. [`frontend`] says what is compiled, once it has run a few
//! times ([`JitConfig::eager`]). The Super FX's GSU has a compiler of its own ([`gsu`]), which the
//! JIT gives the chip as it runs the S-CPU; the SA-1's 65816 has its own code cache and engine,
//! which compiles its code as the S-CPU's is ([`oksfc_core::sa1::Sa1Engine`]); and so has the
//! Cx4, which compiles the program a cache page at a time ([`oksfc_core::cx4::Cx4Engine`]).
//!
//! On other targets, [`Jit::new`] returns [`JitError::Unsupported`] and callers use the
//! interpreter.

pub mod ctx;
pub mod frontend;
pub mod gsu;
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
    /// Compile code the first time it runs, so that the most of it runs compiled, not once it has
    /// run a few times, or the GSU's once. The Cx4's program always is.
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
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub dispatches: u64,
    /// Instructions the interpreter ran for the JIT.
    pub interpreted: u64,
    /// Instructions of polling loops skipped ([`frontend::poll_loop`]).
    pub skipped: u64,
    /// Times compiled code ran on through events rather than stopping before them
    /// ([`oksfc_core::bus::SysBus::pass_events`]).
    pub passed: u64,
    pub fastmem_faults: u64,
    /// Exits made to jump to the blocks they lead to.
    pub links: u64,
    /// Blocks in RAM dropped as their code changed.
    pub self_modified: u64,
    pub flushes: u64,
    /// The GSU's compiled code ([`gsu`]).
    pub gsu: GsuStats,
    /// The SA-1's compiled code.
    pub sa1: Sa1Stats,
    /// The Cx4's compiled code.
    pub cx4: Cx4Stats,
}

/// Counts of the Cx4's compiled code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cx4Stats {
    /// Cache pages compiled, a program page and the wait states each.
    pub pages_compiled: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub runs: u64,
    /// Runs left to the interpreter at once, a skip or an access to the bus pending.
    pub declined: u64,
    pub flushes: u64,
}

impl std::ops::Sub for Cx4Stats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            pages_compiled: self.pages_compiled - o.pages_compiled,
            code_bytes: self.code_bytes - o.code_bytes,
            runs: self.runs - o.runs,
            declined: self.declined - o.declined,
            flushes: self.flushes - o.flushes,
        }
    }
}

/// Counts of the SA-1's compiled code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sa1Stats {
    pub blocks_compiled: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub runs: u64,
    pub links: u64,
    /// Blocks in I-RAM or BW-RAM dropped as their code changed.
    pub self_modified: u64,
    pub flushes: u64,
    /// The times the SA-1's pages were worked out anew, as its layout changed.
    pub remaps: u64,
}

impl std::ops::Sub for Sa1Stats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            blocks_compiled: self.blocks_compiled - o.blocks_compiled,
            code_bytes: self.code_bytes - o.code_bytes,
            runs: self.runs - o.runs,
            links: self.links - o.links,
            self_modified: self.self_modified - o.self_modified,
            flushes: self.flushes - o.flushes,
            remaps: self.remaps - o.remaps,
        }
    }
}

/// Counts of the GSU's compiled code.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GsuStats {
    pub blocks_compiled: u64,
    pub code_bytes: u64,
    /// Entries into compiled code.
    pub runs: u64,
    /// Entries left at once, as the first block's bytes were not as compiled, loaded or in
    /// the cache's window.
    pub entries_failed: u64,
    /// Instructions where no block is compiled, or not yet, which the interpreter ran.
    pub declined: u64,
    pub links: u64,
    pub flushes: u64,
}

impl std::ops::Sub for GsuStats {
    type Output = Self;

    fn sub(self, o: Self) -> Self {
        Self {
            blocks_compiled: self.blocks_compiled - o.blocks_compiled,
            code_bytes: self.code_bytes - o.code_bytes,
            runs: self.runs - o.runs,
            entries_failed: self.entries_failed - o.entries_failed,
            declined: self.declined - o.declined,
            links: self.links - o.links,
            flushes: self.flushes - o.flushes,
        }
    }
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
            passed: self.passed - o.passed,
            fastmem_faults: self.fastmem_faults - o.fastmem_faults,
            links: self.links - o.links,
            self_modified: self.self_modified - o.self_modified,
            flushes: self.flushes - o.flushes,
            gsu: self.gsu - o.gsu,
            sa1: self.sa1 - o.sa1,
            cx4: self.cx4 - o.cx4,
        }
    }
}

/// What the dispatcher has for a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatched {
    /// Nothing: the code has run a few times at most, where compiled code may run, with these
    /// widths and MEMSEL.
    Nothing,
    Compiled,
    /// A polling loop, whose iterations it skips ([`frontend::poll_loop`]).
    PollLoop,
    /// The interpreter runs it: its code changed too often, or the code cache is full.
    Interpreter,
    /// Something whose memory is mapped otherwise since, which it compiles anew.
    Stale,
}

/// What the JIT does with the code at an address, for the widths of A, X and Y and MEMSEL now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInfo {
    /// The block's instructions, a listing line each, and a last line on where it ends.
    pub guest: Vec<String>,
    /// The block is in WRAM: its code compares its bytes on entry.
    pub self_check: bool,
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

/// The GSU's compiler, to give [`oksfc_core::gsu::Gsu::run_compiled`] ([`gsu`]); `None` on
/// platforms without a backend, or if its code memory could not be had. [`Jit`] has one of
/// its own, which it gives the bus while it runs a frame. With `eager`, it compiles code the
/// first time it runs, not the second ([`JitConfig::eager`]).
pub fn gsu_engine(eager: bool) -> Option<Box<dyn oksfc_core::gsu::GsuEngine>> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        x64::gsu::X64GsuJit::new(eager).ok().map(|j| Box::new(j) as Box<dyn oksfc_core::gsu::GsuEngine>)
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        None
    }
}

/// The Cx4's compiler, to give [`oksfc_core::cx4::Cx4::run_compiled`]; `None` on platforms
/// without a backend, or if its code memory could not be had. [`Jit`] has one of its own, which
/// it gives the bus while it runs a frame.
pub fn cx4_engine() -> Option<Box<dyn oksfc_core::cx4::Cx4Engine>> {
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    {
        x64::cx4::X64Cx4Jit::new().ok().map(|j| Box::new(j) as Box<dyn oksfc_core::cx4::Cx4Engine>)
    }
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    {
        None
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

    /// Have ready what the first frames of `snes`, and those with new code, would otherwise wait
    /// for: 2 MB of memory for the S-CPU's code, 2 MB for the SA-1's if there is one, and 4 MB for
    /// the GSU's with a Super FX, and for each some 2 MB for what is known of its blocks. This
    /// takes three to seven milliseconds.
    pub fn prepare(&mut self, snes: &Snes) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        self.inner.prepare(snes);
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let _ = snes;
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

    /// The block at `pc` (24 bits) for the widths of A, X and Y and MEMSEL now: `None` if its
    /// first instruction is the interpreter's.
    pub fn block_info(&self, snes: &Snes, pc: u32) -> Option<BlockInfo> {
        use frontend::{BlockEnd, BlockKey, code_byte, decode_block};
        let key = BlockKey { pc, m8: snes.cpu.m8(), x8: snes.cpu.x8(), memsel: snes.bus.memsel };
        let block = decode_block(key, |addr| code_byte(snes, addr));
        if block.insns.is_empty() {
            return None;
        }
        let at = |pc: u32| format!("{:02X}:{:04X}", pc >> 16, pc & 0xFFFF);
        let mut guest: Vec<String> = block
            .insns
            .iter()
            .map(|i| {
                let bytes: Vec<String> = (0..u32::from(i.d.len))
                    .filter_map(|n| code_byte(snes, i.pc & 0xFF_0000 | (i.pc + n) & 0xFFFF))
                    .map(|b| format!("{:02X}", b.value))
                    .collect();
                format!("{}  {:<12} {}", at(i.pc), bytes.join(" "), i.d.text(i.pc))
            })
            .collect();
        guest.push(match block.end {
            BlockEnd::Control => "(ends with its jump, call, return, branch, block move, PLP or CLI)".into(),
            BlockEnd::Next(pc) => format!("(goes on at {} in another block)", at(pc)),
            BlockEnd::Interpret(pc) => format!("(leaves the instruction at {} to the interpreter)", at(pc)),
        });
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        let (dispatched, host) = {
            let (dispatched, host) = self.inner.lookup(snes, key);
            let host =
                host.map(|(addr, bytes)| HostCode { addr, listing: ok_jit_x64::disassemble(addr, &bytes), bytes });
            (dispatched, host)
        };
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        let (dispatched, host) = (Dispatched::Nothing, None);
        Some(BlockInfo { guest, self_check: block.check.is_some(), dispatched, host })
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
