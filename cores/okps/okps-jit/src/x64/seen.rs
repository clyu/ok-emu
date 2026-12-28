//! Which code is new, for the interpreter to run: it is compiled once it has run [`RUNS`] times, or
//! [`MANY_RUNS`] in a frame that has had [`BLOCKS`] compiled.

use okps_core::arena::RAM_SIZE;

/// The times that the interpreter runs code before it is compiled, which takes longer than a few
/// runs. Much of the code that a game runs to start a scene runs once.
const RUNS: u8 = 4;

/// The blocks compiled in a frame after which others wait for a later one, unless they run
/// [`MANY_RUNS`] times. What a new scene of a game runs once a frame has all run [`RUNS`] times in the
/// same frame, where compiling it, 180 blocks in one game, took half a millisecond.
const BLOCKS: u32 = 16;

/// Runs in the interpreter that take longer than compiling the code does.
const MANY_RUNS: u8 = 64;

/// The runs that one counts for that led back to where it began, once the code has run [`RUNS`] times:
/// a loop that goes on so long mostly does for long. One program copies each letter that it writes with
/// a loop of five instructions, of which it has 160: waiting for [`MANY_RUNS`] of each took a quarter
/// of its first frame.
const LOOP_RUNS: u8 = 16;

#[derive(Debug)]
pub struct Seen {
    /// How often the interpreter has run code from each word of RAM on, up to [`MANY_RUNS`]. They lie as
    /// the code does: spread, those of a small program took a page of the host each.
    counts: Box<[u8]>,
    /// The blocks compiled in this frame.
    blocks: u32,
}

impl Default for Seen {
    fn default() -> Self {
        Self { counts: vec![0; RAM_SIZE / 4].into_boxed_slice(), blocks: 0 }
    }
}

impl Seen {
    /// Whether the interpreter is to run the code from `pc` on now, which is in RAM, and that counts.
    pub fn is_new(&mut self, pc: u32) -> bool {
        let count = &mut self.counts[pc as usize / 4 % (RAM_SIZE / 4)];
        let new = *count < if self.blocks < BLOCKS { RUNS } else { MANY_RUNS };
        *count += u8::from(new);
        new
    }

    /// The run of the code from `pc` on that [`Seen::is_new`] counted led back there.
    pub fn looped(&mut self, pc: u32) {
        let count = &mut self.counts[pc as usize / 4 % (RAM_SIZE / 4)];
        if *count >= RUNS {
            *count = (*count + LOOP_RUNS - 1).min(MANY_RUNS);
        }
    }

    /// A block was compiled.
    pub fn compiled(&mut self) {
        self.blocks += 1;
    }

    /// A frame begins.
    pub fn frame(&mut self) {
        self.blocks = 0;
    }

    pub fn clear(&mut self) {
        self.counts.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_waits_for_a_later_frame_once_many_blocks_are_compiled() {
        let mut seen = Seen::default();
        let runs = |seen: &mut Seen, pc: u32| (0..1000).take_while(|_| seen.is_new(pc)).count();
        assert_eq!(runs(&mut seen, 0x1000), RUNS.into());
        (0..BLOCKS).for_each(|_| seen.compiled());
        assert_eq!(runs(&mut seen, 0x2000), MANY_RUNS.into());
        assert!((0..RUNS + 1).all(|_| seen.is_new(0x3000)));
        seen.frame();
        assert!(!seen.is_new(0x3000));
        assert_eq!(runs(&mut seen, 0x4000), RUNS.into());
    }

    #[test]
    fn a_loop_waits_for_fewer_runs() {
        let mut seen = Seen::default();
        let mut runs = |pc: u32, compiled: bool| {
            seen.frame();
            (0..BLOCKS * u32::from(compiled)).for_each(|_| seen.compiled());
            let mut runs = 0;
            while seen.is_new(pc) {
                seen.looped(pc);
                runs += 1;
            }
            assert!(seen.is_new(pc + 4));
            runs
        };
        assert_eq!(runs(0x1000, false), RUNS);
        // The last of the first four counts for 16, and three more fill up the 64.
        assert_eq!(runs(0x2000, true), 7);
    }
}
