//! Which code is new, for the interpreter to run: it is compiled once it has run [`RUNS`] times, or
//! [`MANY_RUNS`] in a frame that has had [`BLOCKS`] compiled.

/// The times that the interpreter runs code before it is compiled, which takes longer than a few
/// runs. Much of the code that a game runs to start a scene runs once.
const RUNS: u8 = 4;

/// The same for code inside a compiled block, for which an entry takes less to compile. Events stop blocks
/// anywhere, and as a scene begins mostly somewhere else each time: a frame of a game had 79 entries
/// compiled for that, has 14 with this, and takes a tenth less. With 4, the slowest frames of seven games
/// took no less, and those of a demo 2% longer.
const ENTRY_RUNS: u8 = 2;

/// The blocks compiled in a frame after which others wait for a later one, unless they run
/// [`MANY_RUNS`] times. What a new scene of a game runs once a frame has all run [`RUNS`] times in the
/// same frame, where compiling it, 180 blocks in one game, took half a millisecond.
const BLOCKS: u32 = 16;

/// Runs in the interpreter that take longer than compiling the code does.
const MANY_RUNS: u8 = 64;

/// The bit in a count that says that the dispatcher may have something at an address with it.
const KNOWN: u8 = 0x80;

/// Log2 of the counts in [`Seen`], and of those in a cache line of the host.
const BITS: u32 = 18;
const LINE_BITS: u32 = 6;

#[derive(Debug)]
pub struct Seen {
    /// How often the interpreter has run code from each address on, up to [`MANY_RUNS`], and [`KNOWN`]:
    /// some share a count, whose code is then compiled sooner.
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
    /// Where the count of `pc` is.
    fn at(pc: u32) -> usize {
        let key = pc >> 1;
        let line = (key >> LINE_BITS).wrapping_mul(0x9E37_79B1) >> (32 - (BITS - LINE_BITS));
        (line << LINE_BITS | key & ((1 << LINE_BITS) - 1)) as usize
    }

    /// The dispatcher has something at `pc`, or a block that has an instruction there.
    pub fn know(&mut self, pc: u32) {
        self.counts[Self::at(pc)] |= KNOWN;
    }

    /// [`Seen::is_new`] for an address at which the dispatcher has not looked for anything: gives false
    /// if it may have something there.
    pub fn is_new_and_unknown(&mut self, pc: u32) -> bool {
        self.counts[Self::at(pc)] & KNOWN == 0 && self.is_new(pc)
    }

    /// Whether the interpreter is to run the code from `pc` on now, which counts.
    pub fn is_new(&mut self, pc: u32) -> bool {
        self.count(pc, if self.blocks < BLOCKS { RUNS } else { MANY_RUNS })
    }

    /// The same for code inside a compiled block.
    pub fn is_new_inside(&mut self, pc: u32) -> bool {
        self.count(pc, ENTRY_RUNS)
    }

    /// Counts a run of the code from `pc` on if it has had fewer than `runs`, and gives whether it has.
    fn count(&mut self, pc: u32, runs: u8) -> bool {
        let count = &mut self.counts[Self::at(pc)];
        let new = *count & !KNOWN < runs;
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
    fn code_that_the_dispatcher_knows_counts_as_before() {
        let mut seen = Seen::default();
        assert!(seen.is_new_and_unknown(0x1000));
        seen.know(0x1000);
        assert!(!seen.is_new_and_unknown(0x1000));
        assert_eq!((0..1000).take_while(|_| seen.is_new(0x1000)).count(), usize::from(RUNS) - 1);
        assert!(!seen.is_new_and_unknown(0x1000));
        assert!(seen.is_new_and_unknown(0x1002));
        seen.clear();
        assert!(seen.is_new_and_unknown(0x1000));
    }

    #[test]
    fn code_inside_a_block_waits_for_fewer_runs() {
        let mut seen = Seen::default();
        seen.know(0x1000);
        assert_eq!((0..1000).take_while(|_| seen.is_new_inside(0x1000)).count(), ENTRY_RUNS.into());
        (0..BLOCKS).for_each(|_| seen.compiled());
        assert!(!seen.is_new_inside(0x1000));
    }
}
