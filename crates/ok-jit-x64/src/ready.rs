//! Room for what a JIT knows of blocks, in memory that is there before a game needs it.
//!
//! The kernel gives a page once it is written to, which takes it longer than writing hundreds of entries.
//! A table that is full moves all that it holds to one twice as large, all of whose pages are new. Both come
//! in the frames that take longest anyway: those that begin a scene, and compile the most.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hash};

/// Has room for `room` entries in `map`, and its memory there if the map is empty, by filling it with those that
/// `entry` gives, each with a key of its own, and emptying it again: entries go all over a map's memory, so that
/// the first few hundred are mostly the first in their page.
pub fn map_ready<K: Eq + Hash, V, S: BuildHasher>(
    map: &mut HashMap<K, V, S>,
    room: usize,
    entry: impl Fn(u32) -> (K, V),
) {
    if map.is_empty() {
        map.reserve(room);
        map.extend((0..room as u32).map(entry));
        map.clear();
    }
}

/// Has room for `room` elements in `vec`, and the memory of those that it does not hold yet there.
pub fn vec_ready<T>(vec: &mut Vec<T>, room: usize) {
    vec.reserve(room.saturating_sub(vec.len()));
    // Without it, the kernel gives each page at the first write, as it would have.
    let _ = ok_vmem::populate(vec.spare_capacity_mut());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pages that this thread waited for so far.
    fn faults() -> i64 {
        // SAFETY: zeros are a value of the structure, which the call fills.
        let usage = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            assert_eq!(libc::getrusage(libc::RUSAGE_THREAD, &mut usage), 0);
            usage
        };
        usage.ru_minflt
    }

    #[test]
    fn a_map_does_not_wait_for_its_memory() {
        const ROOM: usize = 7 << 11;
        // 1 MB.
        let mut map = HashMap::<u32, [u64; 7]>::new();
        map_ready(&mut map, ROOM, |n| (n, [0; 7]));
        assert!(map.is_empty());
        let before = (faults(), map.capacity());
        map.extend((0..ROOM as u32).map(|n| (n.wrapping_mul(0x9E37_79B1), [1; 7])));
        assert!(faults() - before.0 < 20, "{} pages", faults() - before.0);
        assert_eq!((map.len(), map.capacity()), (ROOM, before.1));
        // One in use stays as it is.
        map_ready(&mut map, 2 * ROOM, |n| (n, [0; 7]));
        assert_eq!((map.len(), map[&0]), (ROOM, [1; 7]));
    }

    #[test]
    fn a_vector_does_not_wait_for_its_memory() {
        const ROOM: usize = 1 << 14;
        // 1 MB.
        let mut vec = vec![[1u64; 8]; 3];
        vec_ready(&mut vec, ROOM);
        assert_eq!(vec, [[1; 8]; 3]);
        let before = (faults(), vec.capacity());
        vec.resize(ROOM, [2; 8]);
        assert!(faults() - before.0 < 20, "{} pages", faults() - before.0);
        assert_eq!(vec.capacity(), before.1);
        // One with enough room keeps it.
        vec_ready(&mut vec, 8);
        assert_eq!((vec.len(), vec.capacity()), (ROOM, before.1));
    }
}
