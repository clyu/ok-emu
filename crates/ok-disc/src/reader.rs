//! Reads the data of a disc's images, ahead of who needs them: a thread loads what is expected to be read,
//! and keeps it until then.
//!
//! The one that emulates the console must have a sector at once, and would wait otherwise for a disk, which
//! takes 8 ms to wake up if it is an SSD that slept, or for what has to be decompressed: half of a frame's
//! time, and more. Whatever is not there in time is loaded by who reads it, so what is expected changes how
//! long a read takes, but never what it gives.
//!
//! Before the console runs, nothing else needs the host's cores: [`Reader::hurry`] has more threads load what
//! is expected then.

use std::fmt::Debug;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// Blocks that stay loaded besides those that are expected, the ones used last: a drive reads one after the
/// other, and two consoles that run side by side share the disc.
const KEPT: usize = 8;

/// What has data, in blocks that are loaded at once.
pub(crate) trait Source: Debug + Send + Sync {
    /// The bytes of a block.
    fn block_size(&self) -> usize;

    /// The data from `n` times that size on, with zeros after their end.
    fn load(&self, n: u64) -> io::Result<Vec<u8>>;
}

/// A file that has the data as they are.
impl Source for File {
    fn block_size(&self) -> usize {
        1 << 16
    }

    fn load(&self, n: u64) -> io::Result<Vec<u8>> {
        let mut block = vec![0; self.block_size()];
        let mut len = 0;
        while len < block.len() {
            match self.read_at(&mut block[len..], n * self.block_size() as u64 + len as u64) {
                Ok(0) => break,
                Ok(more) => len += more,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(block)
    }
}

/// How soon something is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    /// Next: it is where a drive reads.
    Next,
    /// After a while, all of it at once.
    Later,
}

/// A block: its source, and its number there.
type Block = (usize, u64);

/// The sources of a disc's data.
#[derive(Debug, Default)]
pub(crate) struct Reader(Arc<Shared>);

/// What those that read share with the thread.
#[derive(Debug, Default)]
struct Shared {
    sources: Vec<Box<dyn Source>>,
    state: Mutex<State>,
    /// Told of a change of [`State::expected`], for which the thread waits, and of [`State::loading`], for
    /// which readers do.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    /// The blocks that are loaded, the one that was loaded or read last first.
    kept: Vec<(Block, Vec<u8>)>,
    /// What is read [`When::Next`], and [`When::Later`].
    expected: [Expected; 2],
    /// What the thread and those that read are loading, each block by one of them.
    loading: Vec<Block>,
    /// Whether there is one.
    thread: Thread,
}

#[derive(Debug, Default)]
struct Expected {
    blocks: Vec<Block>,
    /// How many of them the thread has tried to load, or found loaded.
    done: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum Thread {
    /// Not yet: some discs are only looked at.
    #[default]
    None,
    Runs,
    /// The disc is no more, or no thread can be had.
    Ended,
}

impl Reader {
    pub fn new(sources: Vec<Box<dyn Source>>) -> Self {
        Self(Arc::new(Shared { sources, ..Shared::default() }))
    }

    /// Reads the data of `source` at `offset`. Those that cannot be loaded are zeros, which the log tells.
    pub fn read(&self, source: usize, offset: u64, out: &mut [u8]) {
        let shared = &*self.0;
        let size = shared.sources[source].block_size();
        let (mut offset, mut out) = (offset, out);
        let mut state = shared.lock();
        while !out.is_empty() {
            let (block, at) = ((source, offset / size as u64), (offset % size as u64) as usize);
            while state.loading.contains(&block) {
                state = shared.wait(state);
            }
            match state.kept.iter().position(|k| k.0 == block) {
                Some(i) => state.kept[..=i].rotate_right(1),
                None => {
                    let (after, data) = shared.load(state, block);
                    state = after;
                    let data = data.unwrap_or_else(|panic| resume_unwind(panic)).unwrap_or_else(|e| {
                        tracing::warn!("block {} of the disc image cannot be read, its data are zeros: {e}", block.1);
                        vec![0; size]
                    });
                    state.keep(block, data);
                }
            }
            let part = out.len().min(size - at);
            let (now, rest) = out.split_at_mut(part);
            now.copy_from_slice(&state.kept[0].1[at..at + part]);
            (out, offset) = (rest, offset + part as u64);
        }
    }

    /// `parts`, of the sources with these numbers, are read as soon as `when` says, in place of what was
    /// expected then before: the thread loads their blocks, which stay until others are expected.
    pub fn expect(&self, when: When, parts: impl Iterator<Item = (usize, Range<u64>)>) {
        let shared = &self.0;
        let blocks = parts.flat_map(|(source, bytes)| {
            let size = shared.sources[source].block_size() as u64;
            (bytes.start / size..bytes.end.div_ceil(size)).map(move |n| (source, n))
        });
        let blocks: Vec<Block> = blocks.collect();
        let mut state = shared.lock();
        let are_loaded = blocks.iter().all(|&b| state.loading.contains(&b) || state.has(b));
        state.expected[when as usize] = Expected { blocks, done: 0 };
        state.make_room(0);
        if are_loaded {
            return;
        }
        if state.thread == Thread::None {
            let shared = shared.clone();
            let thread = std::thread::Builder::new().name("disc".into()).spawn(move || shared.load_expected(false));
            // Without it, reads load what they need.
            state.thread = if thread.is_ok() { Thread::Runs } else { Thread::Ended };
        }
        shared.changed.notify_all();
    }

    /// Loads what is expected with `threads` threads, among them the one that is there anyway and the caller,
    /// who is about to read what comes [`When::Next`]. The others end once nothing is left to load.
    pub fn hurry(&self, threads: usize) {
        let left: usize = self.0.lock().expected.iter().map(|e| e.blocks.len() - e.done).sum();
        for _ in 0..threads.saturating_sub(2).min(left) {
            let shared = self.0.clone();
            let thread = std::thread::Builder::new().name("disc helper".into());
            if thread.spawn(move || shared.load_expected(true)).is_err() {
                // It takes longer without them.
                break;
            }
        }
    }

    /// Waits until the thread has nothing to load.
    #[cfg(test)]
    pub fn settle(&self) {
        let mut state = self.0.lock();
        while !state.loading.is_empty()
            || state.expected.iter().any(|e| e.blocks[e.done..].iter().any(|b| !state.has(*b)))
        {
            let waited = self.0.changed.wait_timeout(state, std::time::Duration::from_secs(60)).unwrap();
            assert!(!waited.1.timed_out(), "{:?} expected, {:?} being loaded", waited.0.expected, waited.0.loading);
            state = waited.0;
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // A reader that panicked may be why the disc is no more: another panic would end the program.
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner).thread = Thread::Ended;
        self.0.changed.notify_all();
    }
}

impl State {
    fn has(&self, block: Block) -> bool {
        self.kept.iter().any(|k| k.0 == block)
    }

    /// `block` was loaded, and is the latest one.
    fn keep(&mut self, block: Block, data: Vec<u8>) {
        self.make_room(1);
        self.kept.insert(0, (block, data));
    }

    /// Of the blocks that are not expected, the oldest ones go, until this many more can be kept.
    fn make_room(&mut self, more: usize) {
        let most = KEPT + self.expected.iter().map(|e| e.blocks.len()).sum::<usize>();
        while self.kept.len() + more > most {
            let is_expected = |b: &Block| self.expected.iter().any(|e| e.blocks.contains(b));
            let oldest = self.kept.iter().rposition(|k| !is_expected(&k.0)).expect("more than are expected");
            self.kept.remove(oldest);
        }
    }

    /// The block that a thread is to load now, if any: of what is expected `first`, or else of the rest.
    fn next(&mut self, first: When) -> Option<Block> {
        let Self { kept, expected: [next, later], loading, .. } = self;
        let order = if first == When::Next { [next, later] } else { [later, next] };
        order.into_iter().find_map(|e| {
            let left = &e.blocks[e.done..];
            let i = left.iter().position(|b| !loading.contains(b) && kept.iter().all(|k| k.0 != *b));
            e.done += i.map_or(left.len(), |i| i + 1);
            i.map(|i| left[i])
        })
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no reader panicked")
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(state).expect("no reader panicked")
    }

    /// Loads `block`, which nobody else is loading. The state is free meanwhile, for the others to load and
    /// to read. A panic is returned, as those that wait for the block would wait forever after it.
    fn load<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        block: Block,
    ) -> (MutexGuard<'a, State>, std::thread::Result<io::Result<Vec<u8>>>) {
        state.loading.push(block);
        drop(state);
        let data = catch_unwind(AssertUnwindSafe(|| self.sources[block.0].load(block.1)));
        state = self.lock();
        state.loading.retain(|b| *b != block);
        // They have the state once the caller has kept the data.
        self.changed.notify_all();
        (state, data)
    }

    /// What the thread does until the disc is no more, and one that `helps` until nothing is left to load.
    fn load_expected(&self, helps: bool) {
        // The thread, and who reads, see to what is read next. The rest would not be there in time if all did.
        let first = if helps { When::Later } else { When::Next };
        let mut state = self.lock();
        while state.thread != Thread::Ended {
            let Some(block) = state.next(first) else {
                if helps {
                    break;
                }
                state = self.wait(state);
                continue;
            };
            let (after, data) = self.load(state, block);
            state = after;
            // One that cannot be loaded is left to the read of it, if one comes, and so is a panic.
            if let Ok(Ok(data)) = data {
                state.keep(block, data);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::RangeInclusive;
    use std::time::{Duration, Instant};

    /// Data in blocks of four bytes that have its number and 0x55; loads of it wait while it is closed.
    #[derive(Debug, Default)]
    struct Fake {
        /// The blocks that were loaded, or tried to.
        loads: Mutex<Vec<u64>>,
        is_closed: Mutex<bool>,
        opened: Condvar,
    }

    /// Blocks that cannot be loaded the first time, by an error and by a panic, and one that never can.
    const FAILS: u64 = 1000;
    const PANICS: u64 = 1001;
    const DAMAGED: u64 = 1002;

    impl Source for Arc<Fake> {
        fn block_size(&self) -> usize {
            4
        }

        fn load(&self, n: u64) -> io::Result<Vec<u8>> {
            self.loads.lock().unwrap().push(n);
            drop(self.opened.wait_while(self.is_closed.lock().unwrap(), |is_closed| *is_closed).unwrap());
            let is_first = self.loads.lock().unwrap().iter().filter(|&&l| l == n).count() == 1;
            match n {
                PANICS if is_first => panic!("a source's"),
                FAILS if is_first => Err(io::ErrorKind::Other.into()),
                DAMAGED => Err(io::ErrorKind::InvalidData.into()),
                _ => Ok(data(n)),
            }
        }
    }

    impl Fake {
        fn loads(&self) -> Vec<u64> {
            self.loads.lock().unwrap().clone()
        }

        fn close(&self, is_closed: bool) {
            *self.is_closed.lock().unwrap() = is_closed;
            self.opened.notify_all();
        }
    }

    fn data(n: u64) -> Vec<u8> {
        vec![n as u8, (n >> 8) as u8, 0x55, 0x55]
    }

    fn reader() -> (Arc<Fake>, Reader) {
        let fake = Arc::new(Fake::default());
        (fake.clone(), Reader::new(vec![Box::new(fake)]))
    }

    impl Reader {
        fn expect_blocks(&self, when: When, blocks: RangeInclusive<u64>) {
            self.expect(when, std::iter::once((0, 4 * blocks.start()..4 * blocks.end() + 4)));
        }

        fn block(&self, n: u64) -> Vec<u8> {
            let mut out = vec![0xFF; 4];
            self.read(0, 4 * n, &mut out);
            out
        }

        fn kept(&self) -> Vec<u64> {
            let mut kept: Vec<u64> = self.0.lock().kept.iter().map(|k| k.0.1).collect();
            kept.sort_unstable();
            kept
        }
    }

    fn wait_until(is_so: impl Fn() -> bool) {
        let start = Instant::now();
        while !is_so() {
            assert!(start.elapsed() < Duration::from_secs(60), "it never comes");
            std::thread::yield_now();
        }
    }

    #[test]
    fn what_a_drive_reads_next_is_loaded_before_the_rest_and_nothing_twice() {
        let (fake, reader) = reader();
        reader.expect(When::Later, std::iter::empty());
        assert_eq!(reader.0.lock().thread, Thread::None, "nothing is expected");
        fake.close(true);
        reader.expect_blocks(When::Later, 1..=5);
        wait_until(|| fake.loads() == [1]);
        reader.expect_blocks(When::Next, 30..=31);
        reader.expect_blocks(When::Next, 20..=21);
        fake.close(false);
        reader.settle();
        assert_eq!(fake.loads(), [1, 20, 21, 2, 3, 4, 5]);
        reader.expect_blocks(When::Next, 21..=22);
        reader.settle();
        // Parts of blocks are blocks.
        reader.expect(When::Later, [(0, 23..25), (0, 27..29)].into_iter());
        reader.settle();
        assert_eq!(fake.loads()[7..], [22, 6, 7]);
        for n in [1, 2, 3, 4, 5, 6, 7, 20, 21, 22] {
            assert_eq!(reader.block(n), data(n));
        }
        assert_eq!(fake.loads().len(), 10, "reads find what was loaded");
    }

    #[test]
    fn a_read_waits_for_what_is_being_loaded_and_loads_the_rest() {
        let (fake, reader) = reader();
        fake.close(true);
        reader.expect_blocks(When::Next, 3..=3);
        wait_until(|| fake.loads() == [3]);
        std::thread::scope(|scope| {
            let read = scope.spawn(|| {
                let mut out = [0; 9];
                reader.read(0, 14, &mut out);
                out
            });
            std::thread::sleep(Duration::from_millis(30));
            fake.close(false);
            assert_eq!(read.join().unwrap(), [0x55, 0x55, 4, 0, 0x55, 0x55, 5, 0, 0x55]);
        });
        assert_eq!(fake.loads(), [3, 4, 5]);
    }

    /// Reads one after the other, each of which loads its block, would keep it from its own otherwise.
    #[test]
    fn the_thread_loads_while_a_read_does() {
        let (fake, reader) = reader();
        fake.close(true);
        std::thread::scope(|scope| {
            let read = scope.spawn(|| reader.block(9));
            wait_until(|| fake.loads() == [9]);
            scope.spawn(|| reader.expect_blocks(When::Next, 8..=10));
            let start = Instant::now();
            while fake.loads().len() < 2 && start.elapsed() < Duration::from_secs(10) {
                std::thread::yield_now();
            }
            let loads = fake.loads();
            // Before a failure too, which waits for the read.
            fake.close(false);
            assert_eq!(loads, [9, 8]);
            assert_eq!(read.join().unwrap(), data(9));
        });
        reader.settle();
        assert_eq!(fake.loads(), [9, 8, 10], "what a read is loading is not loaded twice");
        assert_eq!(reader.kept(), [8, 9, 10]);
    }

    /// Those that wait for the block of a read that panics panic too.
    #[test]
    fn nobody_waits_for_a_read_that_panicked() {
        let (fake, reader) = reader();
        fake.close(true);
        std::thread::scope(|scope| {
            let reads = [(); 2].map(|()| {
                let read = scope.spawn(|| catch_unwind(AssertUnwindSafe(|| reader.block(PANICS))).is_err());
                wait_until(|| fake.loads() == [PANICS]);
                read
            });
            std::thread::sleep(Duration::from_millis(30));
            fake.close(false);
            assert_eq!(reads.map(|read| read.join().unwrap()), [true; 2]);
        });
        assert_eq!(fake.loads(), [PANICS]);
    }

    #[test]
    fn what_the_thread_cannot_load_is_left_to_the_read_of_it() {
        let (fake, reader) = reader();
        reader.expect_blocks(When::Next, FAILS..=DAMAGED + 1);
        reader.settle();
        assert_eq!(reader.kept(), [DAMAGED + 1]);
        assert_eq!([FAILS, PANICS, DAMAGED + 1].map(|n| reader.block(n)), [FAILS, PANICS, DAMAGED + 1].map(data));
        assert_eq!(reader.block(DAMAGED), [0; 4]);
        assert_eq!(fake.loads(), [FAILS, PANICS, DAMAGED, DAMAGED + 1, FAILS, PANICS, DAMAGED]);
    }

    /// Whatever else is read, and no more than a few blocks besides.
    #[test]
    fn what_is_expected_stays_until_it_is_no_more() {
        let (fake, reader) = reader();
        (0..30).for_each(|n| _ = reader.block(n));
        assert_eq!(reader.kept(), (30 - KEPT as u64..30).collect::<Vec<_>>());
        reader.expect_blocks(When::Later, 100..=139);
        reader.settle();
        for n in 0..100 {
            reader.expect_blocks(When::Next, n..=n + 2);
            assert_eq!(reader.block(n), data(n));
            // One that is read again and again stays too.
            assert_eq!(reader.block(500), data(500));
            reader.settle();
            let kept = reader.kept();
            assert!([n, n + 1, n + 2, 500].iter().chain(&(100..140).collect::<Vec<_>>()).all(|n| kept.contains(n)));
            assert!(kept.len() <= 40 + 3 + KEPT, "{kept:?}");
        }
        assert_eq!(fake.loads().iter().filter(|&&n| n == 500).count(), 1);
        for when in [When::Next, When::Later] {
            reader.expect(when, std::iter::empty());
        }
        assert_eq!(reader.kept().len(), KEPT);
        reader.block(501);
        assert_eq!(reader.kept().len(), KEPT);
    }

    #[test]
    fn those_that_help_start_with_what_is_read_later_and_end() {
        let (fake, reader) = reader();
        let sorted_loads = || {
            let mut loads = fake.loads();
            loads.sort_unstable();
            loads
        };
        // Each thread has the state too.
        let threads = || Arc::strong_count(&reader.0) - 1;
        fake.close(true);
        reader.expect_blocks(When::Later, 1..=5);
        wait_until(|| fake.loads() == [1]);
        reader.expect_blocks(When::Next, 20..=22);
        (0..=2).for_each(|n| reader.hurry(n));
        assert_eq!(threads(), 1, "the thread and the caller are two");
        reader.hurry(5);
        assert_eq!(threads(), 4);
        wait_until(|| sorted_loads() == [1, 2, 3, 4]);
        // One for each block that is left at most.
        reader.hurry(100);
        assert_eq!(threads(), 8);
        wait_until(|| sorted_loads() == [1, 2, 3, 4, 5, 20, 21, 22]);
        fake.close(false);
        reader.settle();
        assert_eq!(fake.loads().len(), 8, "nothing is loaded twice");
        wait_until(|| threads() == 1);
        assert_eq!(reader.kept(), [1, 2, 3, 4, 5, 20, 21, 22]);
    }

    #[test]
    fn the_thread_ends_with_the_reader() {
        for panics in [false, true] {
            let (_, reader) = reader();
            reader.expect_blocks(When::Next, 0..=9);
            let shared = reader.0.clone();
            if panics {
                let panicked = catch_unwind(AssertUnwindSafe(|| {
                    let _state = reader.0.lock();
                    panic!("a reader's");
                }));
                assert!(panicked.is_err() && shared.state.is_poisoned());
            }
            drop(reader);
            wait_until(|| Arc::strong_count(&shared) == 1);
        }
    }
}
