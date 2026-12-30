//! Which code is new, for the S-CPU's and the SA-1's engines to leave to the interpreter: they
//! compile it once it has run [`RUNS`] times, or [`MANY_RUNS`] in a frame that has had [`BLOCKS`]
//! compiled.

use crate::ctx::TARGET_HASH;
use crate::frontend::BlockKey;

/// The times that the interpreter runs code before it is compiled, which takes a few times as
/// long. A frame in which a game starts a scene runs much code for the first time, and
/// most of it no more than a few times: one of Super Mario RPG's compiled 705 blocks and took
/// 2.7 ms while code was compiled the first time it ran. After one run it took 2.0 ms, after four
/// 1.6 ms, with 226 blocks; after more, games took no less time in all.
const RUNS: u8 = 4;

/// The blocks compiled in a frame after which others wait for a later one, unless they run
/// [`MANY_RUNS`] times: much of a new scene's code runs a few times in the same frame, and then once
/// in each of the next. The slowest frame of a movie of Metal Combat took 1.8 times as long without
/// it and that of Pilotwings 1.3 times, while all frames of 46 runs together took as long as with it.
const BLOCKS: u32 = 16;

/// Runs in the interpreter that take longer than compiling the code does.
const MANY_RUNS: u8 = 32;

/// Log2 of the counts in [`Seen`], and of those in a cache line of the host.
const BITS: u32 = 18;
const LINE_BITS: u32 = 6;

#[derive(Debug)]
pub struct Seen {
    /// How often the interpreter has run code from each instruction on, up to [`MANY_RUNS`], not
    /// counting where it came to one from the instruction before: a count each by their keys, some
    /// of which share one, whose code is then compiled sooner. Instructions that follow each other
    /// mostly have theirs in the same cache line.
    counts: Box<[u8]>,
    /// The blocks compiled in this frame.
    blocks: u32,
}

impl Default for Seen {
    fn default() -> Self {
        Self { counts: vec![0; 1 << BITS].into_boxed_slice(), blocks: 0 }
    }
}

impl Seen {
    /// Whether the interpreter is to run the code from `key` on now, up to a jump, which counts.
    pub fn is_new(&mut self, key: BlockKey) -> bool {
        let key = key.packed();
        let line = (key >> LINE_BITS).wrapping_mul(TARGET_HASH) >> (32 - (BITS - LINE_BITS));
        let count = &mut self.counts[(line << LINE_BITS | key & ((1 << LINE_BITS) - 1)) as usize];
        let new = *count < if self.blocks < BLOCKS { RUNS } else { MANY_RUNS };
        *count += u8::from(new);
        new
    }

    /// A block was compiled.
    pub fn compiled(&mut self) {
        self.blocks += 1;
    }

    /// A frame begins.
    pub fn frame(&mut self) {
        self.blocks = 0;
    }

    /// Forget all. The first time, it has the counts' memory there too, which the kernel gives
    /// as it is written to.
    pub fn clear(&mut self) {
        self.counts.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instruction_is_new_for_some_runs_in_each_of_its_widths() {
        let mut seen = Seen::default();
        let mut keys = Vec::new();
        for pc in [0x00_0000, 0x00_8000, 0x00_8001, 0x7E_2000, 0x80_8000, 0xFF_FFFF] {
            for widths in 0..8 {
                let (m8, x8, memsel) = (widths & 1 != 0, widths & 2 != 0, widths & 4 != 0);
                keys.push(BlockKey { pc, m8, x8, memsel });
            }
        }
        for _ in 0..2 {
            // None of these share a count.
            for _ in 0..RUNS {
                assert!(keys.iter().all(|&key| seen.is_new(key)));
            }
            assert!(!keys.iter().any(|&key| seen.is_new(key)));
            seen.clear();
        }
    }

    #[test]
    fn code_waits_for_a_later_frame_once_many_blocks_are_compiled() {
        let mut seen = Seen::default();
        let key = |pc| BlockKey { pc, m8: false, x8: false, memsel: false };
        let runs = |seen: &mut Seen, pc| (0..1000).take_while(|_| seen.is_new(key(pc))).count();
        assert_eq!(runs(&mut seen, 0x8000), RUNS.into());
        (0..BLOCKS).for_each(|_| seen.compiled());
        assert_eq!(runs(&mut seen, 0x9000), MANY_RUNS.into());
        assert!((0..RUNS + 1).all(|_| seen.is_new(key(0xA000))));
        seen.frame();
        assert!(!seen.is_new(key(0xA000)));
        assert_eq!(runs(&mut seen, 0xB000), RUNS.into());
    }
}
