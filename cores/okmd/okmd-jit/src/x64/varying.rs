//! Which displacements in code in RAM the program changes: compiled code reads them as it runs, and
//! compares the rest of the block. A game that scales a picture writes a routine for each size, which
//! differs in where the pixels are taken from and in nothing else. Compiled anew for each, its blocks
//! soon were the interpreter's ([`super::MAX_RECOMPILES`]), 6000 instructions a frame.

use okmd_core::arena::{Arena, RAM_SIZE};

use crate::frontend::{Block, code_word, displacements};

/// A word that a block was compiled from, and whether it is a displacement ([`displacements`]).
pub type Word = (u16, bool);

/// The words of `block`.
pub fn words(block: &Block) -> impl Iterator<Item = Word> {
    block.insns.iter().flat_map(|insn| {
        let displacements = displacements(insn);
        (0..insn.count as usize).map(move |i| (insn.words[i], displacements >> i & 1 != 0))
    })
}

/// A bit for each word of RAM.
#[derive(Debug)]
pub struct Varying(Box<[u64; RAM_SIZE / 2 / 64]>);

impl Default for Varying {
    fn default() -> Self {
        Self(Box::new([0; RAM_SIZE / 2 / 64]))
    }
}

impl Varying {
    /// Where the bit is of the word at `addr`.
    fn at(addr: u32) -> (usize, u32) {
        let word = addr as usize % RAM_SIZE / 2;
        (word / 64, word as u32 % 64)
    }

    /// Has the code of `block` read the displacements that vary, if it is in RAM.
    pub fn mark(&self, block: &mut Block) {
        if !block.in_ram {
            return;
        }
        for insn in &mut block.insns {
            let varies = |i: u32| {
                let (at, bit) = Self::at(insn.pc.wrapping_add(2 * i));
                self.0[at] >> bit & 1 != 0
            };
            let varying = (0..insn.count).filter(|&i| varies(i)).fold(0, |all, i| all | 1 << i);
            insn.varying = displacements(insn) & varying;
        }
    }

    /// The block at `pc`, compiled from `words`, is no longer what it was. If only displacements are
    /// others, all that it has vary from now on: what changes one mostly changes the rest in time.
    pub fn changed(&mut self, arena: &Arena, pc: u32, words: &[Word]) {
        let addrs = || (0..).step_by(2).map(|i| pc.wrapping_add(i));
        let same = |(addr, &(word, displacement)): (u32, &Word)| displacement || code_word(arena, addr) == Some(word);
        if addrs().zip(words).all(same) {
            for (addr, _) in addrs().zip(words).filter(|(_, w)| w.1) {
                let (at, bit) = Self::at(addr);
                self.0[at] |= 1 << bit;
            }
        }
    }

    pub fn clear(&mut self) {
        self.0.fill(0);
    }
}
