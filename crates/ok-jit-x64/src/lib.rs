//! What the x86-64 JITs of ok-emu's cores share, on Linux (elsewhere the crate is empty, and
//! the cores run their interpreters):
//!
//! - [`CodeMemory`]: the code cache's memory, writable and executable through two mappings.
//! - [`fault`]: fastmem accesses that fault on a protected guest page, backpatched to a thunk
//!   by a `SIGSEGV` handler that every code cache in the process shares.
//! - [`align_jump`], [`align_fused`] and [`nops`]: jumps kept inside 32-byte chunks, which
//!   [`split_jumps`] checks.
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
    use dynasmrt::{AssemblyOffset, DynasmApi, VecAssembler};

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

    /// Where [`align_fused`] assembles a compare or test: the bytes of one instruction, which
    /// refers to no label. Blocks have dozens of them, and an assembler, even one kept for them
    /// all, does its bookkeeping of labels and relocations for each.
    #[derive(Debug, Default)]
    pub struct Compare {
        /// An instruction has 15 bytes at most.
        code: [u8; 15],
        len: usize,
    }

    impl Extend<u8> for Compare {
        fn extend<T: IntoIterator<Item = u8>>(&mut self, bytes: T) {
            bytes.into_iter().for_each(|b| self.push(b));
        }
    }

    impl<'a> Extend<&'a u8> for Compare {
        fn extend<T: IntoIterator<Item = &'a u8>>(&mut self, bytes: T) {
            bytes.into_iter().for_each(|&b| self.push(b));
        }
    }

    impl DynasmApi for Compare {
        #[inline]
        fn offset(&self) -> AssemblyOffset {
            AssemblyOffset(self.len)
        }

        #[inline]
        fn push(&mut self, byte: u8) {
            self.code[self.len] = byte;
            self.len += 1;
        }

        fn align(&mut self, _alignment: usize, _with: u8) {
            unreachable!("a compare is one instruction")
        }
    }

    /// Emit `cmp`, a compare or test, and `jcc`, the conditional jump that fuses with it, which
    /// takes a rel32, inside a 32-byte chunk ([`align_jump`]). `base` is the host address of
    /// `ops`. `cmp` is assembled apart, for its length, and copied, so its bytes may not depend
    /// on where it is.
    pub fn align_fused(
        ops: &mut VecAssembler<X64Relocation>,
        base: usize,
        cmp: impl FnOnce(&mut Compare),
        jcc: impl FnOnce(&mut VecAssembler<X64Relocation>),
    ) {
        let mut compare = Compare::default();
        cmp(&mut compare);
        align_jump(ops, base, compare.len + 6);
        ops.extend(&compare.code[..compare.len]);
        let at = ops.offset().0;
        jcc(ops);
        debug_assert_eq!(ops.offset().0 - at, 6, "conditional jumps take a rel32");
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

        /// A compare and the jump that fuses with it, 11 bytes, at every alignment:
        /// [`split_jumps`] finds them where they cross or end at a 32-byte boundary, and
        /// [`align_fused`] keeps them from it.
        #[test]
        fn fused_jumps_stay_inside_32_byte_chunks() {
            fn cmp(ops: &mut impl DynasmApi) {
                dynasm!(ops ; .arch x64 ; cmp eax, 0x1234);
            }
            let base = 0x1000;
            for at in 0..32 {
                for aligned in [false, true] {
                    let mut ops = VecAssembler::<X64Relocation>::new(base);
                    nops(&mut ops, at);
                    let jcc = |ops: &mut VecAssembler<X64Relocation>| dynasm!(ops ; .arch x64 ; jne >out);
                    if aligned {
                        align_fused(&mut ops, base, cmp, jcc);
                    } else {
                        cmp(&mut ops);
                        jcc(&mut ops);
                    }
                    dynasm!(ops ; .arch x64 ; out: ; nop);
                    let code = ops.finalize().unwrap();
                    let split = split_jumps(base as u64, &code, |_| false);
                    let expected = usize::from(!aligned && at + 11 >= 32);
                    assert_eq!(split.len(), expected, "at +{at}, aligned: {aligned}: {split:?}");
                }
            }
        }
    }
}
