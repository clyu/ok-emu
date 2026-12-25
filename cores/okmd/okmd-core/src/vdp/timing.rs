//! Where the picture is within a line, and what the chip uses its accesses to VRAM for.
//!
//! A line here starts as the V counter goes on, a little after the right edge of the picture:
//! with it come the horizontal interrupt, the sprites' patterns and then the tiles, a line's
//! picture and the few accesses left to the processor among them. Dots are counted from there.
//!
//! Reference: "H/V counter values" and "Memory access pattern" in Kabuto's notes on the hardware
//! (<https://plutiedev.com/mirror/kabuto-hardware-notes>)

/// Master clocks of a line.
pub const LINE: u64 = 3420;

/// The slots of a line, each an access to VRAM in two dots: by what they are for from the
/// fetch of the scroll values on.
/// - `H` scroll values, `A` and `B` two entries of a plane's map, `a` and `b` tiles of them
/// - `S` a sprite's position and tile, `s` a tile of a sprite
/// - `~` free: for the FIFO, DMA and reads
/// - `r` refresh
fn accesses(h40: bool) -> Vec<u8> {
    let mut slots = b"HssssAsaaBsbb".to_vec();
    for _ in 0..if h40 { 5 } else { 4 } {
        for _ in 0..3 {
            slots.extend(b"A~aaBSbb");
        }
        slots.extend(b"AraaBSbb");
    }
    slots.extend(b"~~");
    if h40 {
        slots.extend([b's'; 23]);
        slots.push(b'~');
        slots.extend([b's'; 11]);
    } else {
        slots.extend([b's'; 13]);
        slots.push(b'~');
        slots.extend([b's'; 13]);
        slots.push(b'~');
    }
    slots
}

/// The timing of a line with 40 or 32 cells.
#[derive(Debug)]
pub struct Timing {
    pub h40: bool,
    pub width: u32,
    pub slots: u16,
    dots: u32,
    /// The dot of the picture's left edge.
    pub left: u32,
    /// The slot in which the scroll values are fetched.
    pub scroll_slot: u32,
    /// The first slot in which a sprite's position and tile are fetched, of one in every 8.
    pub sprite_slot: u16,
    /// Tiles of sprites that are fetched before each slot. Those from the middle of the line on
    /// are for the next one.
    sprite_tiles: [u8; 211],
    /// For each slot, whether it is free while the picture is drawn, and while it is not.
    free: [[bool; 210]; 2],
    /// How many free ones lie before each slot, likewise.
    frees: [[u8; 211]; 2],
    /// The first free one from each slot on, or the end of the line, likewise.
    next_free: [[u8; 211]; 2],
    /// The free ones in their order, and then the end of the line, likewise.
    free_slots: [[u8; 211]; 2],
    /// Whether DMA cannot fetch a word from the processor's memory in it.
    stalls: [bool; 210],
    /// Master clocks from the start of the line to each slot.
    times: [u16; 211],
    /// The H counter, 9 bits, at the start of the line, and where it jumps.
    counter: u16,
    jump: (u32, u16),
    /// The dots at which the horizontal blanking flag goes on and off.
    pub blank: (u32, u32),
    /// The dot at which the vertical interrupt comes in its line, and the master clocks to it.
    interrupt: u32,
    pub interrupt_time: u64,
}

impl Timing {
    fn new(h40: bool) -> Self {
        let accesses = accesses(h40);
        let slots = accesses.len();
        // The V counter goes on 28 slots before the scroll values are fetched, or 21.
        let scroll_slot = if h40 { 28 } else { 21 };
        let mut timing = Timing {
            h40,
            width: if h40 { 320 } else { 256 },
            slots: slots as u16,
            dots: 2 * slots as u32,
            left: if h40 { 103 } else { 89 },
            scroll_slot: scroll_slot as u32,
            sprite_slot: (scroll_slot + 18) as u16,
            sprite_tiles: [0; 211],
            free: [[false; 210]; 2],
            frees: [[0; 211]; 2],
            next_free: [[slots as u8; 211]; 2],
            free_slots: [[slots as u8; 211]; 2],
            stalls: [false; 210],
            times: [LINE as u16; 211],
            counter: if h40 { 0x14A } else { 0x10A },
            jump: if h40 { (35, 0x1C9) } else { (30, 0x1D2) },
            blank: if h40 { (28, 102) } else { (28, 86) },
            interrupt: if h40 { 91 } else { 77 },
            interrupt_time: 0,
        };
        timing.interrupt_time = timing.dot_time(timing.interrupt);
        for (i, &access) in accesses.iter().enumerate() {
            let slot = (i + scroll_slot) % slots;
            timing.free[0][slot] = access == b'~';
            timing.sprite_tiles[slot + 1] = u8::from(access == b's');
            timing.free[1][slot] = access != b'r';
            // The slot of a refresh and the one after it. Two more are lost in a line, as DMA to
            // CRAM moves 198 words in one with 40 cells. That they are those around the free
            // slot among the sprites' is a guess: they lie where no picture shows them.
            if access == b'r' || access == b'~' && accesses[i - 1] == b's' && i < slots - 1 {
                timing.stalls[slot] = true;
                timing.stalls[(slot + 1) % slots] = true;
            }
        }
        for slot in 0..slots {
            timing.sprite_tiles[slot + 1] += timing.sprite_tiles[slot];
            timing.times[slot] = timing.dot_time(2 * slot as u32) as u16;
            for ((free, frees), all) in timing.free.iter().zip(&mut timing.frees).zip(&mut timing.free_slots) {
                frees[slot + 1] = frees[slot] + u8::from(free[slot]);
                if free[slot] {
                    all[usize::from(frees[slot])] = slot as u8;
                }
            }
        }
        for slot in (0..slots).rev() {
            for (free, next) in timing.free.iter().zip(&mut timing.next_free) {
                next[slot] = if free[slot] { slot as u8 } else { next[slot + 1] };
            }
        }
        timing
    }

    /// Master clocks from the start of the line to a dot. A dot takes 10 with 32 cells; with
    /// 40 it takes 8, and 10 for 30 dots around the synchronization pulse.
    pub fn dot_time(&self, dot: u32) -> u64 {
        u64::from(if self.h40 { 8 * dot + 2 * dot.saturating_sub(27).min(30) } else { 10 * dot })
    }

    /// The dot that is drawn at a time in the line.
    pub fn dot_at(&self, time: u64) -> u32 {
        let time = time as u32;
        if !self.h40 {
            time / 10
        } else if time < 216 {
            time / 8
        } else if time < 516 {
            27 + (time - 216) / 10
        } else {
            57 + (time - 516) / 8
        }
    }

    pub fn slot_time(&self, slot: u16) -> u64 {
        u64::from(self.times[usize::from(slot)])
    }

    /// The first slot that starts at a time in the line or after it.
    pub fn slot_from(&self, time: u64) -> u16 {
        let dot = self.dot_at(time);
        let slot = (dot / 2) as u16;
        if self.slot_time(slot) < time { slot + 1 } else { slot }
    }

    /// The first slot that starts after a time in the line, or the line's end if none does.
    pub fn slot_after(&self, time: u64) -> u16 {
        self.slot_from(time.min(LINE - 1) + 1)
    }

    /// Whether a slot is free for the processor's accesses.
    pub fn free(&self, blank: bool, slot: u16) -> bool {
        self.free[usize::from(blank)][usize::from(slot)]
    }

    /// The first free slot from `slot` on, or the end of the line if there is none.
    pub fn next_free(&self, blank: bool, slot: u16) -> u16 {
        u16::from(self.next_free[usize::from(blank)][usize::from(slot)])
    }

    /// How many of the slots from `from` up to `to` are free.
    pub fn free_slots(&self, blank: bool, from: u16, to: u16) -> u32 {
        let frees = &self.frees[usize::from(blank)];
        u32::from(frees[usize::from(to)] - frees[usize::from(from)])
    }

    /// Which slot of the line is the `n`th free one, counted from 1, among those from `from` on.
    pub fn free_slot(&self, blank: bool, from: u16, n: u32) -> Option<u16> {
        let blank = usize::from(blank);
        let index = u32::from(self.frees[blank][usize::from(from)]) + n - 1;
        let slot = u16::from(*self.free_slots[blank].get(index as usize)?);
        (slot < self.slots).then_some(slot)
    }

    /// Whether DMA cannot fetch a word in a slot.
    pub fn stalls_dma(&self, slot: u16) -> bool {
        self.stalls[usize::from(slot)]
    }

    /// The first slot from `slot` on in which DMA can fetch a word, or the end of the line if
    /// there is none.
    pub fn next_fetch(&self, slot: u16) -> u16 {
        (slot..self.slots).find(|&slot| !self.stalls_dma(slot)).unwrap_or(self.slots)
    }

    /// The H counter, 9 bits, at a dot.
    pub fn h_counter(&self, dot: u32) -> u16 {
        let (from, value) = self.jump;
        let counter = if dot < from { self.counter + dot as u16 } else { value + (dot - from) as u16 };
        debug_assert!(dot < self.dots);
        counter & 0x1FF
    }

    /// How many tiles of sprites are fetched from slot `from` to `to`: for this line, and for the
    /// next.
    pub fn sprite_tiles(&self, from: u16, to: u16) -> (u8, u8) {
        let count = |from: u16, to: u16| {
            self.sprite_tiles[usize::from(to)].saturating_sub(self.sprite_tiles[usize::from(from)])
        };
        let middle = self.slots / 2;
        (count(from, to.min(middle)), count(from.max(middle), to))
    }

    /// Columns of two cells whose tiles are fetched by a dot, with the one that is only partly
    /// seen left of the picture.
    pub fn columns_at(&self, dot: u32) -> u32 {
        let columns = self.width / 16 + 1;
        ((dot / 2).saturating_sub(self.scroll_slot + 1) / 8).min(columns)
    }
}

pub static H40: std::sync::LazyLock<Timing> = std::sync::LazyLock::new(|| Timing::new(true));
pub static H32: std::sync::LazyLock<Timing> = std::sync::LazyLock::new(|| Timing::new(false));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_the_slots_that_were_measured() {
        for (timing, slots, active, blank, fetches) in [(&*H40, 210, 18, 205, 198), (&*H32, 171, 16, 167, 161)] {
            assert_eq!(timing.slots, slots);
            assert_eq!((0..slots).filter(|&s| timing.free(false, s)).count(), active);
            assert_eq!((0..slots).filter(|&s| timing.free(true, s)).count(), blank);
            assert_eq!((0..slots).filter(|&s| !timing.stalls_dma(s)).count(), fetches);
            for (blank, from) in [false, true].into_iter().flat_map(|blank| (0..=slots).map(move |s| (blank, s))) {
                let mut free = (from..slots).filter(|&s| timing.free(blank, s));
                assert_eq!(timing.free_slots(blank, from, slots), free.clone().count() as u32);
                assert_eq!(timing.next_free(blank, from), free.clone().next().unwrap_or(slots));
                for n in 1..=210 {
                    assert_eq!(timing.free_slot(blank, from, n), free.next());
                }
            }
            assert_eq!(timing.dot_time(timing.dots), LINE);
            for dot in 0..timing.dots {
                assert_eq!(timing.dot_at(timing.dot_time(dot)), dot);
            }
        }
    }

    #[test]
    fn the_h_counter_reaches_the_picture_at_13() {
        assert_eq!(H40.h_counter(H40.left), 0x00D);
        assert_eq!(H32.h_counter(H32.left), 0x00D);
        assert_eq!(H40.h_counter(H40.interrupt), 1);
        assert_eq!(H32.h_counter(H32.interrupt), 1);
        assert_eq!((H40.h_counter(28), H40.h_counter(102)), (0x166, 0x00C));
        assert_eq!((H32.h_counter(28), H32.h_counter(86)), (0x126, 0x00A));
        assert_eq!((H40.h_counter(34), H32.h_counter(29)), (0x16C, 0x127));
    }
}
