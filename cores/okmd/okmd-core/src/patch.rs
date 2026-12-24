//! Words of ROM that cheats change: a page of the 68000's space with one maps a copy of its ROM
//! with the changed words in it.

use std::io;

use crate::arena::{PAGE_SHIFT, PAGE_SIZE, PATCH_PAGES, Region};
use crate::bus::Bus;

/// A word of ROM at the even address `addr` that reads as `value` in the bits of `mask`, where it
/// holds `compare` in them, if that is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RomPatch {
    pub addr: u32,
    pub value: u16,
    pub mask: u16,
    pub compare: Option<u16>,
}

impl RomPatch {
    /// What is read instead of `word`.
    fn apply(&self, word: u16) -> u16 {
        if self.compare.is_some_and(|compare| (word ^ compare) & self.mask != 0) {
            return word;
        }
        word & !self.mask | self.value & self.mask
    }
}

impl Bus {
    /// Show `patches`, and no other, in ROM. Patches at addresses that are not ROM are left
    /// out; they may change words of at most [`PATCH_PAGES`] pages.
    pub fn set_rom_patches(&mut self, patches: &[RomPatch]) -> io::Result<()> {
        // Kept for when the cartridge maps ROM otherwise.
        self.rom_patches = patches.to_vec();
        self.map_rom()
    }

    /// Maps copies of the patched pages, whose ROM is mapped.
    pub(crate) fn map_patches(&mut self) -> io::Result<()> {
        let page_of = |p: &RomPatch| (p.addr as usize & 0xFF_FFFF) >> PAGE_SHIFT;
        let mut pages: Vec<usize> = self
            .rom_patches
            .iter()
            .map(page_of)
            .filter(|&page| self.arena.page(page).target.is_some_and(|(r, _)| r == Region::Rom))
            .collect();
        pages.sort_unstable();
        pages.dedup();
        if pages.len() > PATCH_PAGES {
            return Err(io::Error::other(format!(
                "the cheats change ROM in {} pages of 4 KiB, more than the {PATCH_PAGES} that can be",
                pages.len()
            )));
        }
        for (i, &page) in pages.iter().enumerate() {
            let (_, offset) = self.arena.page(page).target.expect("a ROM page");
            let mut copy = self.arena.region(Region::Rom)[offset..offset + PAGE_SIZE].to_vec();
            for p in self.rom_patches.iter().filter(|p| page_of(p) == page) {
                let at = p.addr as usize & (PAGE_SIZE - 2);
                let word = u16::from_be_bytes([copy[at], copy[at + 1]]);
                copy[at..at + 2].copy_from_slice(&p.apply(word).to_be_bytes());
            }
            let at = i * PAGE_SIZE;
            self.arena.region_mut(Region::Patch)[at..at + PAGE_SIZE].copy_from_slice(&copy);
            self.arena.map(page, Some((Region::Patch, at)), false)?;
        }
        Ok(())
    }
}
