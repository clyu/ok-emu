//! The assembler that blocks are compiled with, through [`dynasmrt::dynasm!`].

use dynasmrt::components::LabelRegistry;
use dynasmrt::relocations::{Relocation, RelocationKind};
use dynasmrt::x64::X64Relocation;
use dynasmrt::{AssemblyOffset, DynamicLabel, DynasmApi, DynasmLabelApi};

/// Where [`Assembler::labels`] has a label that is not placed yet.
const NOWHERE: u32 = u32::MAX;

/// How a jump has the way to where it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rel {
    Byte,
    Four,
}

/// An assembler for the forms of labels that compiled code uses: dynamic labels, reached by a
/// rel32, and local labels that a jump comes before (`jz >done`, then `done:`), reached by a rel32
/// or, over code that is known to take 127 bytes at most, by a rel8 (`jz BYTE >done`).
///
/// Blocks have a few dozen of either and a jump for each, and dynasmrt's assemblers, which know
/// every form, look the names of local labels up in a hash table and keep the relocations to
/// resolve at the end: a fifth of the time that a block took to compile. Here a jump to a local
/// label waits in a short list until the label comes, a few instructions later.
#[derive(Debug)]
pub struct Assembler {
    code: Vec<u8>,
    /// The offsets of the dynamic labels in use, by their numbers, or [`NOWHERE`].
    labels: Vec<u32>,
    /// The jumps to dynamic labels not placed as they were assembled: the offset of the rel32 and
    /// the label's number.
    jumps: Vec<(u32, u32)>,
    /// The jumps to local labels to come: the offset of the rel32 or rel8, which of them it is, and
    /// the label's name.
    waiting: Vec<(u32, Rel, &'static str)>,
    /// The dynamic labels by their numbers, which `made` alone can make, once for all blocks.
    numbered: Vec<DynamicLabel>,
    made: LabelRegistry,
}

impl Default for Assembler {
    fn default() -> Self {
        Self::new()
    }
}

impl Assembler {
    /// An empty assembler, which allocates nothing yet.
    pub fn new() -> Self {
        Self {
            code: Vec::new(),
            labels: Vec::new(),
            jumps: Vec::new(),
            waiting: Vec::new(),
            numbered: Vec::new(),
            made: LabelRegistry::new(),
        }
    }

    /// A label to place once with `=>label`, for jumps before and after.
    #[inline]
    pub fn new_dynamic_label(&mut self) -> DynamicLabel {
        let n = self.labels.len();
        self.labels.push(NOWHERE);
        if n == self.numbered.len() {
            self.numbered.push(self.made.new_dynamic_label());
        }
        self.numbered[n]
    }

    /// Finish the code and give it in `code`, in place of what that held. The assembler is empty
    /// after it, and both keep their buffers.
    ///
    /// # Panics
    ///
    /// If a label that a jump goes to was not placed.
    pub fn finish(&mut self, code: &mut Vec<u8>) {
        assert!(self.waiting.is_empty(), "jumps to local labels that did not come: {:?}", self.waiting);
        for &(at, label) in &self.jumps {
            let to = self.labels[label as usize];
            assert!(to != NOWHERE, "a jump to a dynamic label that was not placed");
            set_rel32(&mut self.code, at, to);
        }
        self.jumps.clear();
        self.labels.clear();
        code.clear();
        std::mem::swap(&mut self.code, code);
    }

    /// The code finished, as [`Assembler::finish`] does.
    pub fn finalize(mut self) -> Vec<u8> {
        let mut code = Vec::new();
        self.finish(&mut code);
        code
    }

    /// Set the byte at `at`, assembled before.
    pub fn set_u8(&mut self, at: usize, value: u8) {
        self.code[at] = value;
    }

    /// Set the four bytes at `at`, assembled before.
    pub fn set_u32(&mut self, at: usize, value: u32) {
        self.code[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    /// Put `n` bytes of NOPs, at most [`MAX_PAD`], before the code from `at` on, an instruction at
    /// most, which must not hold a label or a jump.
    #[inline]
    pub(crate) fn pad(&mut self, at: usize, n: usize) {
        if n == 0 {
            return;
        }
        let end = self.code.len();
        // Copies of fixed sizes, into room for the most that they write.
        self.code.extend_from_slice(&[0; MAX_PAD + 1 + INSN]);
        let mut insn = [0; INSN];
        assert!(end - at <= INSN, "one instruction moves");
        insn.copy_from_slice(&self.code[at..at + INSN]);
        self.code[at..at + MAX_PAD + 1].copy_from_slice(&PADS[n]);
        self.code[at + n..at + n + INSN].copy_from_slice(&insn);
        self.code.truncate(end + n);
    }

    /// Assemble the conditional jump with the condition `cc`, as opcodes number them, to the local
    /// label `name` by a rel8: what `jz BYTE >name` is for a condition known beforehand.
    #[inline]
    pub fn jcc_short(&mut self, cc: u8, name: &'static str) {
        self.code.extend_from_slice(&[0x70 | cc, 0]);
        self.waiting.push((self.code.len() as u32 - 1, Rel::Byte, name));
    }

    /// Drop the code from `at` on, which has no label and no jump to one.
    pub fn truncate(&mut self, at: usize) {
        debug_assert!(
            self.labels.iter().all(|&to| to == NOWHERE || to as usize <= at)
                && self.jumps.last().is_none_or(|&(jump, _)| (jump as usize) < at)
                && self.waiting.last().is_none_or(|&(jump, ..)| (jump as usize) < at),
            "labels and jumps stay"
        );
        self.code.truncate(at);
    }

    /// The offset of the relative address just assembled, and its size.
    #[inline]
    fn rel(&self, offset: isize, field: u8, reference: u8, kind: X64Relocation) -> (u32, Rel) {
        let rel = if kind.size() == 1 { Rel::Byte } else { Rel::Four };
        assert!(
            offset == 0 && usize::from(field) == kind.size() && reference == 0 && matches!(field, 1 | 4),
            "a label is reached by a rel8 or a rel32 that ends its instruction"
        );
        assert!(matches!(kind.kind(), RelocationKind::Relative), "a label is reached by a relative address");
        (self.code.len() as u32 - u32::from(field), rel)
    }
}

/// Have the rel32 at `at` in `code` go to offset `to`.
#[inline]
fn set_rel32(code: &mut [u8], at: u32, to: u32) {
    let at = at as usize;
    let rel = to.wrapping_sub(at as u32 + 4);
    code[at..at + 4].copy_from_slice(&rel.to_le_bytes());
}

/// Have the rel8 at `at` in `code` go to offset `to`, after it.
#[inline]
fn set_rel8(code: &mut [u8], at: u32, to: u32) {
    let rel = i8::try_from(to - at - 1).expect("a jump of a byte goes over 127 bytes at most");
    code[at as usize] = rel as u8;
}

/// The most NOPs that [`Assembler::pad`] puts.
pub(crate) const MAX_PAD: usize = 31;

/// More bytes than an instruction has.
const INSN: usize = 16;

/// For each number of bytes up to [`MAX_PAD`], as many of the recommended multi-byte NOPs, the
/// long ones first, then bytes of no use.
static PADS: [[u8; MAX_PAD + 1]; MAX_PAD + 1] = {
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
    let mut pads = [[0; MAX_PAD + 1]; MAX_PAD + 1];
    let mut n = 0;
    while n <= MAX_PAD {
        let mut at = 0;
        while at < n {
            let nop = NOPS[if n - at < NOPS.len() { n - at } else { NOPS.len() } - 1];
            let mut k = 0;
            while k < nop.len() {
                pads[n][at + k] = nop[k];
                k += 1;
            }
            at += nop.len();
        }
        n += 1;
    }
    pads
};

impl Extend<u8> for Assembler {
    #[inline]
    fn extend<T: IntoIterator<Item = u8>>(&mut self, bytes: T) {
        self.code.extend(bytes);
    }
}

impl<'a> Extend<&'a u8> for Assembler {
    #[inline]
    fn extend<T: IntoIterator<Item = &'a u8>>(&mut self, bytes: T) {
        self.code.extend(bytes);
    }
}

impl DynasmApi for Assembler {
    #[inline]
    fn offset(&self) -> AssemblyOffset {
        AssemblyOffset(self.code.len())
    }

    #[inline]
    fn push(&mut self, byte: u8) {
        self.code.push(byte);
    }

    fn align(&mut self, alignment: usize, with: u8) {
        self.code.resize(self.code.len().next_multiple_of(alignment), with);
    }
}

impl DynasmLabelApi for Assembler {
    type Relocation = X64Relocation;

    #[inline]
    fn local_label(&mut self, name: &'static str) {
        let to = self.code.len() as u32;
        let code = &mut self.code;
        self.waiting.retain(|&(at, rel, label)| {
            let here = label == name;
            if here {
                match rel {
                    Rel::Byte => set_rel8(code, at, to),
                    Rel::Four => set_rel32(code, at, to),
                }
            }
            !here
        });
    }

    #[inline]
    fn dynamic_label(&mut self, label: DynamicLabel) {
        let place = &mut self.labels[label.get_id()];
        assert!(*place == NOWHERE, "a dynamic label is placed once");
        *place = self.code.len() as u32;
    }

    #[inline]
    fn forward_relocation(&mut self, name: &'static str, offset: isize, field: u8, reference: u8, kind: X64Relocation) {
        let (at, rel) = self.rel(offset, field, reference, kind);
        self.waiting.push((at, rel, name));
    }

    #[inline]
    fn dynamic_relocation(
        &mut self,
        label: DynamicLabel,
        offset: isize,
        field: u8,
        reference: u8,
        kind: X64Relocation,
    ) {
        let (at, rel) = self.rel(offset, field, reference, kind);
        assert!(rel == Rel::Four, "a dynamic label is reached by a rel32");
        self.jumps.push((at, label.get_id() as u32));
    }

    fn global_label(&mut self, name: &'static str) {
        unimplemented!("->{name}: compiled code has no global labels");
    }

    fn global_relocation(&mut self, name: &'static str, _: isize, _: u8, _: u8, _: X64Relocation) {
        unimplemented!("->{name}: compiled code has no global labels");
    }

    fn backward_relocation(&mut self, name: &'static str, _: isize, _: u8, _: u8, _: X64Relocation) {
        unimplemented!("<{name}: a jump back takes a dynamic label");
    }

    fn value_relocation(&mut self, value: usize, _: u8, _: u8, _: X64Relocation) {
        unimplemented!("extern {value:#X}: the emitters encode jumps out of a block themselves");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dynasmrt::{VecAssembler, dynasm};

    /// Code with `n` labels of each kind, each reached by jumps before it and, the dynamic ones,
    /// after it, between other instructions; the next ones between a jump and its label.
    fn emit<A: DynasmLabelApi<Relocation = X64Relocation>>(ops: &mut A, n: i32, label: fn(&mut A) -> DynamicLabel) {
        let labels: Vec<_> = (0..n).map(|_| label(ops)).collect();
        for (i, &label) in labels.iter().enumerate() {
            let other = labels[(i * 7 + 3) % labels.len()];
            dynasm!(ops
                ; .arch x64
                ; test eax, i as i32
                ; jz =>other
                ; jnz >first
                ; mov rax, QWORD 0x0123_4567_89AB_CDEF
                ; jz >first
                ; js >second
                ; jno BYTE >third
                ; =>label
                ; first:
                ; add ecx, BYTE 5
                ; jmp BYTE >third
                ; jmp =>label
                ; third:
                ; jo >first
                ; second:
                ; mov DWORD [rdi + 0x1234], i as i32
                ; first:
            );
        }
    }

    /// The code is dynasmrt's own assembler's, and the assembler starts anew after each.
    #[test]
    fn labels_are_reached_as_dynasmrt_has_them() {
        let (mut ops, mut code) = (Assembler::new(), vec![1, 2, 3]);
        for n in [1, 40, 3] {
            let mut theirs = VecAssembler::<X64Relocation>::new(0);
            emit(&mut theirs, n, VecAssembler::new_dynamic_label);
            emit(&mut ops, n, Assembler::new_dynamic_label);
            ops.finish(&mut code);
            assert_eq!(code, theirs.finalize().unwrap(), "{n} labels");
        }
    }

    /// Jumps of a byte reach over 127 bytes, by any condition, and over none.
    #[test]
    fn a_jump_of_a_byte_goes_where_one_of_four_does() {
        for cc in 0..16 {
            for n in [0, 1, 127] {
                let mut ops = Assembler::new();
                ops.jcc_short(cc, "done");
                ops.pad(2, n.min(MAX_PAD));
                ops.align(n + 2, 0x90);
                dynasm!(ops ; .arch x64 ; done: ; ret);
                let code = ops.finalize();
                let jump = iced_x86::Decoder::new(64, &code, iced_x86::DecoderOptions::NONE).decode();
                assert_eq!((jump.len(), jump.near_branch_target()), (2, n as u64 + 2));
                let long = [0x0F, 0x80 | cc, 0, 0, 0, 0];
                let long = iced_x86::Decoder::new(64, &long, iced_x86::DecoderOptions::NONE).decode();
                assert_eq!(jump.mnemonic(), long.mnemonic());
            }
        }
    }

    #[test]
    #[should_panic(expected = "over 127 bytes at most")]
    fn a_jump_of_a_byte_over_too_much_panics() {
        let mut ops = Assembler::new();
        dynasm!(ops ; .arch x64 ; jz BYTE >done);
        ops.align(130, 0x90);
        dynasm!(ops ; .arch x64 ; done:);
    }

    #[test]
    #[should_panic(expected = "a dynamic label is reached by a rel32")]
    fn a_jump_of_a_byte_to_a_dynamic_label_panics() {
        let mut ops = Assembler::new();
        let label = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; jz BYTE =>label);
    }

    #[test]
    fn code_is_dropped_from_an_offset_on() {
        let mut ops = Assembler::new();
        let label = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; jz >done ; jmp =>label ; =>label);
        let at = ops.offset().0;
        dynasm!(ops ; .arch x64 ; mov eax, 5);
        ops.truncate(at);
        dynasm!(ops ; .arch x64 ; done: ; ret);
        assert_eq!(ops.finalize(), [0x0F, 0x84, 5, 0, 0, 0, 0xE9, 0, 0, 0, 0, 0xC3]);
    }

    #[test]
    #[should_panic(expected = "was not placed")]
    fn a_jump_to_a_label_not_placed_panics() {
        let mut ops = Assembler::new();
        let label = ops.new_dynamic_label();
        dynasm!(ops ; .arch x64 ; jmp =>label);
        ops.finalize();
    }

    #[test]
    #[should_panic(expected = "did not come")]
    fn a_jump_to_a_local_label_that_does_not_come_panics() {
        let mut ops = Assembler::new();
        dynasm!(ops ; .arch x64 ; jz >done);
        ops.finalize();
    }

    /// The bytes of a padding are NOPs, as many as asked for, and the code after moves whole.
    #[test]
    fn padding_is_nops() {
        for n in 0..=MAX_PAD {
            let mut ops = Assembler::new();
            dynasm!(ops ; .arch x64 ; mov eax, 0x1234_5678);
            let at = ops.offset().0;
            dynasm!(ops ; .arch x64 ; cmp ecx, 0x1234);
            ops.pad(at, n);
            let code = ops.finalize();
            let mut decoder = iced_x86::Decoder::new(64, &code, iced_x86::DecoderOptions::NONE);
            let listing: Vec<_> = decoder.iter().map(|insn| insn.mnemonic()).collect();
            let nops = n.div_ceil(9);
            assert_eq!(code.len(), at + n + 6);
            assert_eq!(listing.len(), 2 + nops, "{n} bytes: {listing:?}");
            assert_eq!(listing[0], iced_x86::Mnemonic::Mov);
            assert!(listing[1..=nops].iter().all(|&m| m == iced_x86::Mnemonic::Nop), "{n} bytes: {listing:?}");
            assert_eq!(listing[1 + nops], iced_x86::Mnemonic::Cmp);
        }
    }
}
