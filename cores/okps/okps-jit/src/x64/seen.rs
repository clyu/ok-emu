//! Which code is new, for the interpreter to run: it is compiled once it has run [`RUNS`] times, or, in a
//! frame that has had [`BLOCKS`] compiled, [`MANY_RUNS`] for each time that it has had so many.
//!
//! An event may stop a block before any of its instructions, and the program goes on from there. A
//! block compiled from each such place has the rest of the first one once more, and goes on past its
//! end, within the next. In a game with long stretches of code without jumps, these were four of five
//! blocks: they had each instruction compiled eight times, and filled the code cache every 270 frames,
//! after which all of a frame's code was new. So the interpreter runs the code from within a block on,
//! up to where the next one starts, unless it does so [`WITHIN_RUNS`] times in [`PERIOD`] frames: after
//! a store to a device's register that brings an event nearer, a program goes on at the same place each
//! time.

use okps_core::arena::RAM_SIZE;

/// The times that the interpreter runs code before it is compiled, which takes longer than a few
/// runs. Much of the code that a game runs to start a scene runs once.
const RUNS: u16 = 4;

/// The blocks compiled in a frame after which others wait for a later one, unless they run
/// [`MANY_RUNS`] times. What a new scene of a game runs once a frame has all run [`RUNS`] times in the
/// same frame, where compiling it, 180 blocks in one game, took half a millisecond.
const BLOCKS: u32 = 16;

/// Runs in the interpreter that take longer than compiling the code does. What a scene runs a few times a
/// frame, and has waited since it began, comes to them all in the same frame, 16 frames later in one game,
/// where compiling these 90 blocks took half a millisecond: so each [`BLOCKS`] compiled in a frame take so
/// many runs more, up to [`MOST_RUNS`].
const MANY_RUNS: u16 = 64;
const MOST_RUNS: u16 = COUNT;

/// The runs that one counts for that led back to where it began, once the code has run [`RUNS`] times:
/// a loop that goes on so long mostly does for long. One program copies each letter that it writes with
/// a loop of five instructions, of which it has 160: waiting for [`MANY_RUNS`] of each took a quarter
/// of its first frame.
const LOOP_RUNS: u16 = 16;

/// The runs of code within a block, in [`PERIOD`] frames, before it is compiled: some less than one a
/// frame. The fewer they are, the more such blocks there are, and the sooner the code cache is full: 24
/// left no room in the game above, and took 2% fewer instructions of the host than these.
const WITHIN_RUNS: u16 = 48;
/// After so many frames they are counted anew.
const PERIOD: u32 = 64;

/// What [`Seen::words`] has of a word: how often the interpreter has run code from there on, up to
/// [`MOST_RUNS`];
const COUNT: u16 = 0xFF;
/// whether a block starts there,
const START: u16 = 1 << 8;
/// or has it further on.
const WITHIN: u16 = 1 << 9;

/// The words of RAM.
const WORDS: usize = RAM_SIZE / 4;

/// The number of the word at `pc`.
fn word(pc: u32) -> usize {
    pc as usize / 4 % WORDS
}

#[derive(Debug)]
pub struct Seen {
    /// [`COUNT`], [`START`] and [`WITHIN`] of each word of RAM. They lie as the code does: spread, those of
    /// a small program took a page of the host each.
    words: Box<[u16; WORDS]>,
    /// The words within blocks that have been counted in this period,
    within: Vec<u32>,
    /// and its frames so far.
    frames: u32,
    /// The blocks compiled in this frame.
    compiled: u32,
}

impl Default for Seen {
    fn default() -> Self {
        let words = vec![0; WORDS].into_boxed_slice().try_into().expect("it has that length");
        Self { words, within: Vec::new(), frames: 0, compiled: 0 }
    }
}

impl Seen {
    /// Whether a compiled block has the instruction at `pc`, but does not start there.
    pub fn is_within(&self, pc: u32) -> bool {
        self.words[word(pc)] & WITHIN != 0
    }

    /// Whether the interpreter is to run the code from `pc` on now, which is in RAM, and that counts.
    /// `within`: it goes on there within a block, to which nothing else leads.
    pub fn is_new(&mut self, pc: u32, within: bool) -> bool {
        let n = word(pc);
        let count = self.words[n] & COUNT;
        let runs = match within {
            true => WITHIN_RUNS,
            false if self.compiled < BLOCKS => RUNS,
            false => (u32::from(MANY_RUNS) * (self.compiled / BLOCKS)).min(MOST_RUNS.into()) as u16,
        };
        let new = count < runs;
        if within && count == 0 {
            self.within.push(n as u32);
        }
        self.words[n] += u16::from(new);
        new
    }

    /// Whether a block starts at `pc`, which the interpreter leaves the code from there on to.
    #[inline]
    pub fn starts(&self, pc: u32) -> bool {
        self.words[word(pc)] & START != 0
    }

    /// The run of the code from `pc` on that [`Seen::is_new`] counted led back there.
    pub fn looped(&mut self, pc: u32) {
        let word = &mut self.words[word(pc)];
        let count = *word & COUNT;
        if count >= RUNS {
            *word += (LOOP_RUNS - 1).min(MOST_RUNS - count);
        }
    }

    /// A block of `len` instructions from `pc` on was compiled. `within`: as for [`Seen::is_new`], which
    /// leaves the code to the block that has it.
    pub fn compiled(&mut self, pc: u32, len: usize, within: bool) {
        self.compiled += 1;
        if !within {
            let n = word(pc);
            self.words[n] |= START;
            self.words[n + 1..n + len].iter_mut().for_each(|w| *w |= WITHIN);
        }
    }

    /// The block of `len` instructions from `pc` on was dropped, as the program changed its code.
    pub fn dropped(&mut self, pc: u32, len: usize) {
        self.words[word(pc)..][..len].iter_mut().for_each(|w| *w &= !(START | WITHIN));
    }

    /// The block of `len` instructions from `pc` on was dropped, though its code is as it was: other blocks may
    /// have that too, one that it lies within or one that starts there.
    pub fn evicted(&mut self, pc: u32, len: usize) {
        let n = word(pc);
        // One within another left no mark.
        if self.words[n] & START != 0 {
            self.words[n] &= !START;
            self.words[n + 1..n + len].iter_mut().for_each(|w| *w &= !WITHIN);
        }
    }

    /// The code from `pc` on, which is compiled, is to run anew as often as new code before it is compiled
    /// once more.
    pub fn recount(&mut self, pc: u32) {
        self.words[word(pc)] &= !COUNT;
    }

    /// A frame begins.
    pub fn frame(&mut self) {
        self.compiled = 0;
        self.frames += 1;
        if self.frames == PERIOD {
            self.frames = 0;
            for n in self.within.drain(..) {
                self.words[n as usize] &= !COUNT;
            }
        }
    }

    pub fn clear(&mut self) {
        self.words.fill(0);
        self.within.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_waits_for_a_later_frame_once_many_blocks_are_compiled() {
        let mut seen = Seen::default();
        let runs = |seen: &mut Seen, pc: u32| (0..1000).take_while(|_| seen.is_new(pc, false)).count();
        assert_eq!(runs(&mut seen, 0x1000), RUNS.into());
        (0..BLOCKS).for_each(|_| seen.compiled(0, 1, false));
        assert_eq!(runs(&mut seen, 0x2000), MANY_RUNS.into());
        assert!((0..RUNS + 1).all(|_| seen.is_new(0x3000, false)));
        seen.frame();
        assert!(!seen.is_new(0x3000, false));
        assert_eq!(runs(&mut seen, 0x4000), RUNS.into());
    }

    /// A scene that began runs 400 blocks, four times a frame each.
    #[test]
    fn code_that_has_waited_as_long_is_not_all_compiled_in_one_frame() {
        let mut seen = Seen::default();
        let mut left: Vec<u32> = (0..400).map(|n| 0x1_0000 + 0x40 * n).collect();
        let mut frames = Vec::new();
        while !left.is_empty() {
            seen.frame();
            let before = left.len();
            for _ in 0..4 {
                left.retain(|&pc| {
                    let new = seen.is_new(pc, false);
                    if !new {
                        seen.compiled(pc, 1, false);
                    }
                    new
                });
            }
            frames.push(before - left.len());
            assert!(frames.len() < 100, "{frames:?}");
        }
        assert!(frames.iter().all(|&n| n <= 3 * BLOCKS as usize), "{frames:?}");
        assert!(frames.len() <= 25, "nor does it take longer than so many a frame: {frames:?}");
    }

    #[test]
    fn a_loop_waits_for_fewer_runs() {
        let mut seen = Seen::default();
        let mut runs = |pc: u32, compiled: bool| {
            seen.frame();
            (0..BLOCKS * u32::from(compiled)).for_each(|_| seen.compiled(0, 1, false));
            let mut runs = 0;
            while seen.is_new(pc, false) {
                seen.looped(pc);
                runs += 1;
            }
            assert!(seen.is_new(pc + 4, false));
            runs
        };
        assert_eq!(runs(0x1000, false), RUNS);
        // The last of the first four counts for 16, and three more fill up the 64.
        assert_eq!(runs(0x2000, true), 7);
    }

    #[test]
    fn code_within_a_block_waits_until_it_runs_often() {
        let mut seen = Seen::default();
        seen.compiled(0x1000, 10, false);
        let flags = |seen: &Seen, pc| (seen.starts(pc), seen.is_within(pc));
        assert_eq!(
            [0xFFC, 0x1000, 0x1024, 0x1028].map(|pc| flags(&seen, pc)),
            [(false, false), (true, false), (false, true), (false, false)]
        );
        // One in every other frame is not enough, however long that goes on,
        for frame in 0..10 * PERIOD {
            seen.frame();
            assert!(frame % 2 != 0 || seen.is_new(0x1010, true));
        }
        // but one in each is, and so are many in one frame.
        let runs = |seen: &mut Seen, pc| (0..PERIOD).take_while(|_| (seen.frame(), seen.is_new(pc, true)).1).count();
        assert_eq!(runs(&mut seen, 0x1010), WITHIN_RUNS.into());
        assert_eq!((0..1000).take_while(|_| seen.is_new(0x1014, true)).count(), WITHIN_RUNS.into());
        // A block within it is none that others leave code to.
        seen.compiled(0x1010, 8, true);
        assert_eq!([0x1010, 0x1028].map(|pc| flags(&seen, pc)), [(false, true), (false, false)]);
        // That is dropped to make room without a trace, and the one around it but for what others left there.
        seen.evicted(0x1010, 8);
        assert_eq!([0x1000, 0x1010, 0x1024].map(|pc| flags(&seen, pc)), [(true, false), (false, true), (false, true)]);
        seen.compiled(0x1018, 8, false);
        seen.evicted(0x1000, 10);
        assert_eq!(
            [0x1000, 0x1014, 0x1018, 0x1034].map(|pc| flags(&seen, pc)),
            [(false, false), (false, false), (true, false), (false, true)]
        );
        seen.compiled(0x1000, 10, false);
        // Nothing is left of one that was dropped as its code changed.
        seen.dropped(0x1000, 10);
        assert_eq!([0x1000, 0x1024].map(|pc| flags(&seen, pc)), [(false, false); 2]);
    }
}
