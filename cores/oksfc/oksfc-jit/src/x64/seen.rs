//! Which code is new, for the S-CPU's and the SA-1's engines to leave to the interpreter: they
//! compile it once it has run [`RUNS`] times.

use crate::ctx::TARGET_HASH;
use crate::frontend::BlockKey;

/// The times that the interpreter runs code before it is compiled, which takes a few times as
/// long. A frame in which a game starts a scene runs much code for the first time, and
/// most of it no more than a few times: one of Super Mario RPG's compiled 705 blocks and took
/// 2.7 ms while code was compiled the first time it ran. After one run it took 2.0 ms, after four
/// 1.6 ms, with 226 blocks; after more, games took no less time in all.
const RUNS: u8 = 4;

/// Log2 of the counts in [`Seen`], and of those in a cache line of the host.
const BITS: u32 = 18;
const LINE_BITS: u32 = 6;

/// How often the interpreter has run code from each instruction on, up to [`RUNS`], not counting
/// where it came to one from the instruction before: a count each by their keys, some of which
/// share one, whose code is then compiled sooner. Instructions that follow each other mostly have
/// theirs in the same cache line.
#[derive(Debug)]
pub struct Seen(Box<[u8]>);

impl Default for Seen {
    fn default() -> Self {
        Self(vec![0; 1 << BITS].into_boxed_slice())
    }
}

impl Seen {
    /// Whether the interpreter is to run the code from `key` on now, up to a jump, which counts.
    pub fn is_new(&mut self, key: BlockKey) -> bool {
        let key = key.packed();
        let line = (key >> LINE_BITS).wrapping_mul(TARGET_HASH) >> (32 - (BITS - LINE_BITS));
        let count = &mut self.0[(line << LINE_BITS | key & ((1 << LINE_BITS) - 1)) as usize];
        let new = *count < RUNS;
        *count += u8::from(new);
        new
    }

    /// Forget all. The first time, it has the counts' memory there too, which the kernel gives
    /// as it is written to.
    pub fn clear(&mut self) {
        self.0.fill(0);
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
}
