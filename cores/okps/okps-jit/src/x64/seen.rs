//! Which code is new, for the interpreter to run: it is compiled once it has run [`RUNS`] times, or, in a
//! frame that has had [`BLOCKS`] compiled, [`MANY_RUNS`] for each time that it has had so many. Until then,
//! [`Runs`] has it decoded.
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

use super::runs::LONGEST;
#[cfg(doc)]
use super::runs::Runs;

/// The times that the interpreter runs code before it is compiled, which takes longer than a few
/// runs. Much of the code that a game runs to start a scene runs once.
const RUNS: u32 = 4;

/// The blocks compiled in a frame after which others wait for a later one, unless they run
/// [`MANY_RUNS`] times. What a new scene of a game runs once a frame has all run [`RUNS`] times in the
/// same frame, where compiling it, 180 blocks in one game, took half a millisecond. The first frame of
/// another has code for 50, which would take it longer to compile than to run decoded.
const BLOCKS: u32 = 8;

/// Runs of decoded code after which it is worth compiling in any frame. Twice as many took 4% off the
/// first frame of a scene, but 0.7% more instructions of the host over the whole of a recording.
///
/// What a scene runs a few times a frame, and has waited since it began, comes to them all in the same
/// frame, where compiling 90 blocks took half a millisecond in one game: so each [`BLOCKS`] compiled in a
/// frame take so many runs more, up to as many as are counted.
const MANY_RUNS: u32 = 128;

/// The runs that one counts for that led back to where it began, once the code has run [`RUNS`] times:
/// a loop that goes on so long mostly does for long. One program copies each letter that it writes with
/// a loop of five instructions, of which it has 160: waiting for 64 runs of each took a quarter of its
/// first frame.
const LOOP_RUNS: u32 = 16;

/// The runs of code within a block, in [`PERIOD`] frames, before it is compiled: some less than one a
/// frame. The fewer they are, the more such blocks there are, and the sooner the code cache is full: 24
/// left no room in the game above, and took 2% fewer instructions of the host than these.
const WITHIN_RUNS: u32 = 48;
/// After so many frames they are counted anew.
const PERIOD: u32 = 64;

/// What [`Seen::words`] has of a word: how often the interpreter has run code from there on, up to
/// this;
const COUNT: u32 = (1 << 14) - 1;
/// whether a block starts there,
const START: u32 = 1 << 14;
/// or has it further on;
const WITHIN: u32 = 1 << 15;
/// and from this bit on, where the run of [`Runs`] from there on starts, or 0.
const RUN: u32 = 16;

/// The words of RAM.
const WORDS: usize = RAM_SIZE / 4;

/// The number of the word at `pc`.
fn word(pc: u32) -> usize {
    pc as usize / 4 % WORDS
}

#[derive(Debug)]
pub struct Seen {
    /// [`COUNT`] and the others of each word of RAM. They lie as the code does: spread, those of
    /// a small program took a page of the host each.
    words: Box<[u32; WORDS]>,
    /// The words within blocks that have been counted in this period,
    within: Vec<u32>,
    /// and its frames so far.
    frames: u32,
    /// How often code runs before it is compiled: [`RUNS`], or without end ([`crate::JitConfig::compiles`]).
    few: u32,
    /// The blocks compiled in this frame,
    compiled: u32,
    /// and how often code runs for that before it is compiled.
    runs: u32,
}

impl Seen {
    pub fn new(compiles: bool) -> Self {
        let words = vec![0; WORDS].into_boxed_slice().try_into().expect("it has that length");
        let few = if compiles { RUNS } else { u32::MAX };
        Self { words, within: Vec::new(), frames: 0, few, compiled: 0, runs: few }
    }

    /// Whether a compiled block has the instruction at `pc`, but does not start there.
    pub fn is_within(&self, pc: u32) -> bool {
        self.words[word(pc)] & WITHIN != 0
    }

    /// Whether the interpreter is to run the code from `pc` on now, which is in RAM, and that counts.
    /// `within`: it goes on there within a block, to which nothing else leads.
    pub fn is_new(&mut self, pc: u32, within: bool) -> bool {
        let n = word(pc);
        let count = self.words[n] & COUNT;
        let new = count < if within { WITHIN_RUNS } else { self.runs };
        if within && count == 0 {
            self.within.push(n as u32);
        }
        self.words[n] += u32::from(new && count != COUNT);
        new
    }

    /// Whether the interpreter is to go on with the code from `pc` on, which counts: where its run starts then.
    /// 0 leaves that to [`Seen::is_new`], also where no run starts, `pc` is not in RAM, or it is the first time.
    #[inline(always)]
    pub fn follow(&mut self, pc: u32) -> usize {
        let word = &mut self.words[word(pc)];
        let count = *word & COUNT;
        let runs = if *word & WITHIN != 0 { self.runs.min(WITHIN_RUNS) } else { self.runs };
        if *word >> RUN == 0 || count == 0 || count >= runs {
            return 0;
        }
        *word += u32::from(count != COUNT);
        (*word >> RUN) as usize
    }

    /// Where the run from `pc` on starts, or 0.
    pub fn run(&self, pc: u32) -> usize {
        (self.words[word(pc)] >> RUN) as usize
    }

    pub fn set_run(&mut self, pc: u32, start: usize) {
        let word = &mut self.words[word(pc)];
        *word = *word & !(u32::MAX << RUN) | (start as u32) << RUN;
    }

    /// The code in the 16 bytes at `offset` of RAM changed: no run that has it is left.
    pub fn drop_runs(&mut self, offset: u32) {
        let n = word(offset);
        self.words[n.saturating_sub(LONGEST - 1)..n + 4].iter_mut().for_each(|w| *w &= !(u32::MAX << RUN));
    }

    /// Whether a block starts at `pc`, which the interpreter leaves the code from there on to.
    #[inline]
    pub fn starts(&self, pc: u32) -> bool {
        self.words[word(pc)] & START != 0
    }

    /// The code from `pc` on ran, which was counted, and led back there.
    pub fn looped(&mut self, pc: u32) {
        let word = &mut self.words[word(pc)];
        let count = *word & COUNT;
        if count >= RUNS {
            *word += (LOOP_RUNS - 1).min(COUNT - count);
        }
    }

    /// A block of `len` instructions from `pc` on was compiled. `within`: as for [`Seen::is_new`], which
    /// leaves the code to the block that has it.
    pub fn compiled(&mut self, pc: u32, len: usize, within: bool) {
        self.compiled += 1;
        if self.compiled >= BLOCKS {
            self.runs = (MANY_RUNS * (self.compiled / BLOCKS)).min(COUNT);
        }
        self.set_run(pc, 0);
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
        (self.compiled, self.runs) = (0, self.few);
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
        let mut seen = Seen::new(true);
        let runs = |seen: &mut Seen, pc: u32| (0..1000).take_while(|_| seen.is_new(pc, false)).count();
        assert_eq!(runs(&mut seen, 0x1000), RUNS as usize);
        (0..BLOCKS).for_each(|_| seen.compiled(0, 1, false));
        assert_eq!(runs(&mut seen, 0x2000), MANY_RUNS as usize);
        assert!((0..RUNS + 1).all(|_| seen.is_new(0x3000, false)));
        seen.frame();
        assert!(!seen.is_new(0x3000, false));
        assert_eq!(runs(&mut seen, 0x4000), RUNS as usize);
        // However many are compiled, others wait no longer than their runs are counted.
        (0..BLOCKS * COUNT).for_each(|_| seen.compiled(0, 1, false));
        assert!((0..COUNT).all(|_| seen.is_new(0x5000, false)) && !seen.is_new(0x5000, false));
    }

    /// A scene that began runs 400 blocks, four times a frame each.
    #[test]
    fn code_that_has_waited_as_long_is_not_all_compiled_in_one_frame() {
        let mut seen = Seen::new(true);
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
        assert!(frames.len() <= 400 / BLOCKS as usize + 5, "nor does it take longer than so many a frame: {frames:?}");
    }

    #[test]
    fn a_loop_waits_for_fewer_runs() {
        let mut seen = Seen::new(true);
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
        // The last of the first four counts for 16, and seven more fill up the 128.
        assert_eq!(runs(0x2000, true), 11);
    }

    #[test]
    fn code_within_a_block_waits_until_it_runs_often() {
        let mut seen = Seen::new(true);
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
        assert_eq!(runs(&mut seen, 0x1010), WITHIN_RUNS as usize);
        assert_eq!((0..1000).take_while(|_| seen.is_new(0x1014, true)).count(), WITHIN_RUNS as usize);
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

    #[test]
    fn one_run_follows_another_as_often_as_code_is_to_run_so() {
        let mut seen = Seen::new(true);
        let runs = |seen: &mut Seen, pc| (0..1000).take_while(|_| seen.follow(pc) == 7).count() as u32;
        // Code that has not run yet is for `is_new` to count, and so is that without a run.
        seen.set_run(0x1000, 7);
        assert_eq!(seen.follow(0x1000), 0);
        assert!(seen.is_new(0x1000, false) && seen.is_new(0x2000, false));
        assert_eq!(seen.follow(0x2000), 0);
        assert_eq!(runs(&mut seen, 0x1000), RUNS - 1);
        assert!(!seen.is_new(0x1000, false));
        // Many blocks compiled have it wait for longer, but code within one no longer than it does then.
        (0..BLOCKS).for_each(|_| seen.compiled(0, 1, false));
        assert_eq!(runs(&mut seen, 0x1000), MANY_RUNS - RUNS);
        seen.compiled(0x3000, 8, false);
        seen.set_run(0x3010, 7);
        assert!(seen.is_new(0x3010, true));
        assert_eq!(runs(&mut seen, 0x3010), WITHIN_RUNS - 1);
        // A block takes the place of the run that starts with it.
        seen.frame();
        seen.set_run(0x4000, 7);
        assert!(seen.is_new(0x4000, false));
        seen.compiled(0x4000, 8, false);
        assert_eq!((seen.run(0x4000), seen.follow(0x4000)), (0, 0));
        // Without any compiled there is no end.
        let mut seen = Seen::new(false);
        seen.set_run(0x1000, 7);
        assert!(seen.is_new(0x1000, false));
        (0..100_000).for_each(|_| {
            assert_eq!(seen.follow(0x1000), 7);
            seen.looped(0x1000);
        });
        seen.frame();
        assert!(seen.follow(0x1000) == 7 && seen.is_new(0x1000, false) && !seen.starts(0x1000));
    }

    #[test]
    fn runs_with_changed_code_are_dropped() {
        let mut seen = Seen::new(true);
        let all = || (0x1000..0x1400).step_by(4);
        for offset in [0x1200, 0x1300] {
            all().for_each(|pc| seen.set_run(pc, 7));
            seen.drop_runs(offset);
            // The longest that end before it stay, and those that start after it.
            let gone: Vec<u32> = all().filter(|&pc| seen.run(pc) == 0).collect();
            assert_eq!(gone, (offset - 4 * (LONGEST as u32 - 1)..offset + 16).step_by(4).collect::<Vec<_>>());
        }
        seen.set_run(0, 7);
        seen.drop_runs(0x10);
        assert_eq!(seen.run(0), 0);
    }
}
