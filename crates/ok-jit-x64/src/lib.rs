//! What the x86-64 JITs of ok-emu's cores share, on Linux (elsewhere the crate is empty, and
//! the cores run their interpreters):
//!
//! - [`CodeMemory`]: the code cache's memory, writable and executable through two mappings.
//! - [`fault`]: fastmem accesses that fault on a protected guest page, backpatched to a thunk
//!   by a `SIGSEGV` handler that every code cache in the process shares.
//! - [`align_jump`] and [`nops`]: jumps kept inside 32-byte chunks.
//! - [`disassemble`]: listings of generated code.

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod code;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub mod fault;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use code::CodeMemory;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use x64::*;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64 {
    use dynasmrt::x64::X64Relocation;
    use dynasmrt::{DynasmApi, VecAssembler};

    /// Pad with NOPs, if needed, so that the next `len` bytes, which end with a jump (and start
    /// with the compare or test fused with it, if any), neither cross nor end at a 32-byte
    /// boundary. `base` is the host address of `ops`.
    ///
    /// The microcode fix for Intel's jump erratum (Skylake to Comet Lake) keeps the 32-byte
    /// chunks with such jumps out of the decoded-instruction cache. Tight guest loops ran up to
    /// twice as slow when one of their jumps fell on a boundary, so how fast a game ran changed
    /// by several percent with where its blocks happened to land in the code cache.
    ///
    /// The build asks LLVM to do the same for ok-emu's own code (see `.cargo/config.toml`), but
    /// that cannot reach code generated at run time: this is its counterpart for compiled
    /// blocks.
    pub fn align_jump(ops: &mut VecAssembler<X64Relocation>, base: usize, len: usize) {
        debug_assert!(len < 32);
        let at = base + ops.offset().0;
        let end = at + len;
        if at / 32 != (end - 1) / 32 || end.is_multiple_of(32) {
            nops(ops, 32 - at % 32);
        }
    }

    /// `n` bytes of the recommended multi-byte NOPs.
    pub fn nops(ops: &mut VecAssembler<X64Relocation>, mut n: usize) {
        const NOPS: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0F, 0x1F, 0x00],
            &[0x0F, 0x1F, 0x40, 0x00],
            &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];
        while n > 0 {
            let k = n.min(NOPS.len());
            ops.extend(NOPS[k - 1].iter().copied());
            n -= k;
        }
    }

    /// Intel-syntax listing of x86-64 machine code located at `addr`.
    pub fn disassemble(addr: u64, code: &[u8]) -> Vec<String> {
        use iced_x86::{Decoder, DecoderOptions, Formatter, Instruction, IntelFormatter};
        let mut decoder = Decoder::with_ip(64, code, addr, DecoderOptions::NONE);
        let mut formatter = IntelFormatter::new();
        let mut insn = Instruction::default();
        let mut out = Vec::new();
        let mut text = String::new();
        while decoder.can_decode() {
            decoder.decode_out(&mut insn);
            text.clear();
            formatter.format(&insn, &mut text);
            out.push(format!("{:012X}  {text}", insn.ip()));
        }
        out
    }
}
