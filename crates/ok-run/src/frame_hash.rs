//! Hashes of the picture and audio of every frame of a run (`ok-emu run --headless --hash`):
//! builds that give the same ones emulated the run alike, as the engines of a core must.

use ok_api::{Picture, Video};

/// The video and audio hashes of a run.
#[derive(Debug, Clone)]
pub struct FrameHashes {
    video: WordHash,
    audio: WordHash,
}

impl Default for FrameHashes {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameHashes {
    pub fn new() -> Self {
        Self { video: WordHash::new(), audio: WordHash::new() }
    }

    /// Add a frame's picture and audio. The number of samples goes in too, so samples that
    /// move to another frame change the hash; and the picture's size and kind, if they are not
    /// the usual ones of `video`, so that the same pixels in lines of another length do too.
    pub fn add_frame(&mut self, video: &Video, picture: Picture<'_>, samples: &[f32]) {
        if !video.is_usual(picture) {
            // Four words, which keep the pixels' groups on the lanes they have.
            self.video.add(&[u64::from(picture.width), u64::from(picture.height), u64::from(picture.deep), 0]);
        }
        // Four pixels to a word, the first in the low bits, from the start of each line: in
        // lines of a multiple of four pixels, the words of the pixels one after another.
        let word = |px: &[u16]| px.iter().rev().fold(0, |w, &px| w << 16 | u64::from(px));
        for line in picture.lines() {
            let (groups, rest) = line.as_chunks::<16>();
            self.video
                .add_groups(groups.iter().map(|g| [word(&g[..4]), word(&g[4..8]), word(&g[8..12]), word(&g[12..])]));
            self.video.add(&rest.chunks(4).map(word).collect::<Vec<_>>());
        }
        self.audio.add(&[samples.len() as u64]);
        self.audio.add(&samples.iter().map(|s| u64::from(s.to_bits())).collect::<Vec<_>>());
    }

    /// The video and audio hashes.
    pub fn finish(&self) -> (u64, u64) {
        (self.video.finish(), self.audio.finish())
    }
}

/// A 64-bit hash of a stream of words, which go to four lanes in turn: each lane waits for a
/// multiply per word, so four of them hash a frame buffer in a small part of the time that
/// emulating the frame takes. Each step is a bijection of the lane for a given word, so two
/// streams that differ once keep differing hashes unless a later difference cancels it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WordHash {
    lanes: [u64; 4],
    /// Lane of the next word.
    next: usize,
    words: u64,
}

const K: u64 = 0x9E37_79B9_7F4A_7C15;

#[inline(always)]
fn mix(lane: u64, word: u64) -> u64 {
    (lane ^ word).wrapping_mul(K).rotate_left(29)
}

impl WordHash {
    fn new() -> Self {
        Self { lanes: [1, 2, 3, 4].map(|i: u64| i.wrapping_mul(K)), next: 0, words: 0 }
    }

    /// Add one word to the next lane.
    #[inline(always)]
    fn add_word(&mut self, word: u64) {
        self.lanes[self.next] = mix(self.lanes[self.next], word);
        self.next = (self.next + 1) & 3;
        self.words += 1;
    }

    /// Add groups of four words. When the next word goes to the first lane, as it does for
    /// whole pictures, each word of a group has a lane of its own and the lanes stay in
    /// registers; going through memory, they made hashing take a fifth of the run.
    #[inline(always)]
    fn add_groups(&mut self, groups: impl Iterator<Item = [u64; 4]>) {
        if self.next != 0 {
            groups.flatten().for_each(|w| self.add_word(w));
            return;
        }
        let [mut a, mut b, mut c, mut d] = self.lanes;
        let mut words = 0;
        for g in groups {
            (a, b, c, d) = (mix(a, g[0]), mix(b, g[1]), mix(c, g[2]), mix(d, g[3]));
            words += 4;
        }
        self.lanes = [a, b, c, d];
        self.words += words;
    }

    fn add(&mut self, words: &[u64]) {
        // Up to the first lane one by one, then in groups.
        let (head, words) = words.split_at(((4 - self.next) & 3).min(words.len()));
        head.iter().for_each(|&w| self.add_word(w));
        let (groups, rest) = words.as_chunks::<4>();
        self.add_groups(groups.iter().copied());
        rest.iter().for_each(|&w| self.add_word(w));
    }

    fn finish(&self) -> u64 {
        self.lanes.iter().fold(mix(0, self.words), |h, &lane| mix(h, lane))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A difference anywhere in the stream, even in the top bit of one word, changes the hash,
    /// and so do words moving between lanes.
    #[test]
    fn hash_sees_any_difference() {
        let base: Vec<u64> = (0..1000).map(|i| i * 0x0101_0101).collect();
        let hash = |words: &[u64]| {
            let mut h = WordHash::new();
            h.add(words);
            h.finish()
        };
        let reference = hash(&base);
        for at in [0, 1, 2, 3, 500, 999] {
            for bit in [0, 31, 63] {
                let mut changed = base.clone();
                changed[at] ^= 1 << bit;
                assert_ne!(hash(&changed), reference, "word {at} bit {bit}");
            }
        }
        assert_ne!(hash(&base[1..]), reference);
        let mut swapped = base.clone();
        swapped.swap(10, 11);
        assert_ne!(hash(&swapped), reference);
    }

    /// The same pixels in lines of another length are another picture, and a picture of the
    /// usual size hashes as its pixels alone.
    #[test]
    fn a_picture_of_another_size_hashes_apart() {
        let video = Video { width: 8, height: 2, max_scale: [2, 2], ..Video::default() };
        let px: Vec<u16> = (0..32).collect();
        let hash = |w: u32, h: u32| {
            let mut f = FrameHashes::new();
            f.add_frame(&video, Picture::packed(&px[..(w * h) as usize], w, h), &[]);
            f.finish().0
        };
        assert_ne!(hash(16, 2), hash(8, 4));
        let mut words = WordHash::new();
        words.add(
            &px[..16].chunks(4).map(|c| c.iter().rev().fold(0, |w, &p| w << 16 | u64::from(p))).collect::<Vec<_>>(),
        );
        assert_eq!(hash(8, 2), words.finish());
        let mut deep = FrameHashes::new();
        deep.add_frame(&video, Picture { stride: 16, deep: true, ..Picture::packed(&px, 8, 2) }, &[]);
        assert!(deep.finish().0 != hash(16, 2) && deep.finish().0 != hash(8, 4));
    }

    /// A picture whose lines lie further apart in its buffer hashes as its lines would next
    /// to each other.
    #[test]
    fn a_picture_hashes_as_its_lines() {
        let video = Video { width: 16, height: 2, max_scale: [1, 1], ..Video::default() };
        let px: Vec<u16> = (0..48).collect();
        let packed: Vec<u16> = px[..16].iter().chain(&px[32..]).copied().collect();
        let hash = |picture| {
            let mut f = FrameHashes::new();
            f.add_frame(&video, picture, &[]);
            f.finish().0
        };
        let wider = Picture { pixels: &px, width: 16, height: 2, stride: 32, deep: false };
        assert_eq!(hash(wider), hash(Picture::packed(&packed, 16, 2)));
        assert_ne!(hash(wider), hash(Picture::packed(&px[..32], 16, 2)));
    }

    /// Adding the words in parts gives the hash of the whole.
    #[test]
    fn hash_does_not_depend_on_how_words_are_added() {
        let words: Vec<u64> = (0..37).collect();
        let mut whole = WordHash::new();
        whole.add(&words);
        for size in 1..=5 {
            let mut parts = WordHash::new();
            for part in words.chunks(size) {
                parts.add(part);
            }
            assert_eq!(parts.finish(), whole.finish(), "parts of {size}");
        }
    }
}
