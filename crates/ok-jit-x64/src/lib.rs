//! What the x86-64 JITs of ok-emu's cores share, on Linux (elsewhere the crate is empty, and
//! the cores run their interpreters):
//!
//! - [`CodeMemory`]: the code cache's memory, writable and executable through two mappings.
//! - [`fault`]: fastmem accesses that fault on a protected guest page, backpatched to a thunk
//!   by a `SIGSEGV` handler that every code cache in the process shares.
//! - [`map_ready`] and [`vec_ready`]: tables whose memory is there before a game needs it.
//! - [`Assembler`]: what compiled code is assembled with.
//! - [`align_jump`], [`align_fused`] and [`align_fused_short`]: jumps kept inside 32-byte chunks,
//!   which [`split_jumps`] checks.
//! - [`disassemble`]: listings of generated code.

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod asm;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod code;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub mod fault;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod ready;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use asm::Assembler;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use code::CodeMemory;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use ready::{map_ready, vec_ready};

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use x64::*;

#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
mod x64 {
    use dynasmrt::DynasmApi;

    use crate::Assembler;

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
    #[inline]
    pub fn align_jump(ops: &mut Assembler, base: usize, len: usize) {
        let at = ops.offset().0;
        ops.pad(at, padding(base + at, len));
    }

    /// The bytes to pad before the `len` bytes at the host address `at` for [`align_jump`].
    #[inline]
    fn padding(at: usize, len: usize) -> usize {
        debug_assert!(len < 32);
        let end = at + len;
        if at / 32 != (end - 1) / 32 || end.is_multiple_of(32) { 32 - at % 32 } else { 0 }
    }

    /// Emit `cmp`, a compare or test, and `jcc`, the conditional jump that fuses with it, which
    /// takes a rel32, inside a 32-byte chunk ([`align_jump`]). `base` is the host address of
    /// `ops`. `cmp` moves if it needs padding before it, so its bytes may not depend on where it
    /// is, nor refer to a label.
    #[inline]
    pub fn align_fused(
        ops: &mut Assembler,
        base: usize,
        cmp: impl FnOnce(&mut Assembler),
        jcc: impl FnOnce(&mut Assembler),
    ) {
        fused::<6>(ops, base, cmp, jcc);
    }

    /// The same with a jump that takes a rel8.
    #[inline]
    pub fn align_fused_short(
        ops: &mut Assembler,
        base: usize,
        cmp: impl FnOnce(&mut Assembler),
        jcc: impl FnOnce(&mut Assembler),
    ) {
        fused::<2>(ops, base, cmp, jcc);
    }

    #[inline]
    fn fused<const JCC: usize>(
        ops: &mut Assembler,
        base: usize,
        cmp: impl FnOnce(&mut Assembler),
        jcc: impl FnOnce(&mut Assembler),
    ) {
        let start = ops.offset().0;
        cmp(ops);
        let len = ops.offset().0 - start + JCC;
        ops.pad(start, padding(base + start, len));
        let at = ops.offset().0;
        jcc(ops);
        debug_assert_eq!(ops.offset().0 - at, JCC, "the bytes of the conditional jump");
    }

    /// The jumps of `code`, assembled for host address `base`, that cross or end at a 32-byte
    /// boundary, as [`align_jump`] keeps them from, but those to an address for which `exempt`
    /// holds: each as its listing and the span of its bytes. A jump is a conditional jump, from
    /// the compare, test or arithmetic right before it, which may fuse with it; an
    /// unconditional or indirect jump; a call; or a return.
    pub fn split_jumps(base: u64, code: &[u8], exempt: impl Fn(u64) -> bool) -> Vec<String> {
        use Mnemonic::*;
        use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind};
        const JCC: [Mnemonic; 16] = [Jo, Jno, Jb, Jae, Je, Jne, Jbe, Ja, Js, Jns, Jp, Jnp, Jl, Jge, Jle, Jg];
        const FUSES: [Mnemonic; 7] = [Cmp, Test, And, Add, Sub, Inc, Dec];
        let mut out = Vec::new();
        let mut prev: Option<Instruction> = None;
        for insn in Decoder::with_ip(64, code, base, DecoderOptions::NONE) {
            let jcc = JCC.contains(&insn.mnemonic());
            let jump = jcc || matches!(insn.mnemonic(), Jmp | Call | Ret);
            let exempted = insn.op0_kind() == OpKind::NearBranch64 && exempt(insn.near_branch_target());
            if jump && !exempted {
                let start = match prev {
                    Some(p) if jcc && FUSES.contains(&p.mnemonic()) => p.ip(),
                    _ => insn.ip(),
                };
                let end = insn.next_ip();
                if start / 32 != (end - 1) / 32 || end.is_multiple_of(32) {
                    out.push(format!("{insn} spans {start:X}..{end:X}"));
                }
            }
            prev = Some(insn);
        }
        out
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

    #[cfg(test)]
    mod tests {
        use super::*;
        use dynasmrt::{DynasmLabelApi, dynasm};

        /// A compare and the jump that fuses with it, 11 bytes or 7, at every alignment:
        /// [`split_jumps`] finds them where they cross or end at a 32-byte boundary, and
        /// [`align_fused`] and [`align_fused_short`] keep them from it.
        #[test]
        fn fused_jumps_stay_inside_32_byte_chunks() {
            fn cmp(ops: &mut Assembler) {
                dynasm!(ops ; .arch x64 ; cmp eax, 0x1234);
            }
            let base = 0x1000;
            for at in 0..32 {
                for (aligned, short) in [(false, false), (false, true), (true, false), (true, true)] {
                    let mut ops = Assembler::new();
                    ops.pad(0, at);
                    let long_jcc = |ops: &mut Assembler| dynasm!(ops ; .arch x64 ; jne >out);
                    let short_jcc = |ops: &mut Assembler| dynasm!(ops ; .arch x64 ; jne BYTE >out);
                    match (aligned, short) {
                        (true, true) => align_fused_short(&mut ops, base, cmp, short_jcc),
                        (true, false) => align_fused(&mut ops, base, cmp, long_jcc),
                        (false, _) => {
                            cmp(&mut ops);
                            if short { short_jcc(&mut ops) } else { long_jcc(&mut ops) }
                        }
                    }
                    dynasm!(ops ; .arch x64 ; out: ; nop);
                    let code = ops.finalize();
                    let split = split_jumps(base as u64, &code, |_| false);
                    let len = if short { 7 } else { 11 };
                    let expected = usize::from(!aligned && at + len >= 32);
                    assert_eq!(split.len(), expected, "at +{at}, aligned: {aligned}, short: {short}: {split:?}");
                    let padded = aligned && at + len >= 32;
                    assert_eq!(code.len(), if padded { 32 } else { at } + len + 1, "at +{at}, short: {short}");
                }
            }
        }
    }
}
