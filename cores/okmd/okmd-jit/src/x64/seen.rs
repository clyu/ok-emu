//! Which code is new, for the interpreter to run: it is compiled once it has run [`RUNS`] times.

/// The times that the interpreter runs code before it is compiled, which takes longer than a few
/// runs. Much of the code that a game runs to start a scene runs once.
const RUNS: u8 = 4;

/// Log2 of the counts in [`Seen`], and of those in a cache line of the host.
const BITS: u32 = 18;
const LINE_BITS: u32 = 6;

/// How often the interpreter has run code from each address on, up to [`RUNS`]: some share a count,
/// whose code is then compiled sooner.
#[derive(Debug)]
pub struct Seen(Box<[u8]>);

impl Default for Seen {
    fn default() -> Self {
        Self(vec![0; 1 << BITS].into_boxed_slice())
    }
}

impl Seen {
    /// Whether the interpreter is to run the code from `pc` on now, which counts.
    pub fn is_new(&mut self, pc: u32) -> bool {
        let key = pc >> 1;
        let line = (key >> LINE_BITS).wrapping_mul(0x9E37_79B1) >> (32 - (BITS - LINE_BITS));
        let count = &mut self.0[(line << LINE_BITS | key & ((1 << LINE_BITS) - 1)) as usize];
        let new = *count < RUNS;
        *count += u8::from(new);
        new
    }

    pub fn clear(&mut self) {
        self.0.fill(0);
    }
}
