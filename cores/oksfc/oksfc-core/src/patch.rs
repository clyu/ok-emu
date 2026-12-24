//! Bytes of ROM that cheats change: a page of the S-CPU's space with one maps a copy of its
//! ROM with the changed bytes in it, so that only reads at that address see them, as only
//! those reach the cheat device (a mirror of the same ROM elsewhere keeps the original).

use std::io;

use crate::arena::{PAGE_SHIFT, PAGE_SIZE, PATCH_PAGES, Region};
use crate::bus::SysBus;

/// A byte of ROM that reads as `value` at the 24-bit address `addr`; with `compare`, only if
/// the ROM holds that there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RomPatch {
    pub addr: u32,
    pub value: u8,
    pub compare: Option<u8>,
}

impl SysBus {
    /// Show `patches`, and no other, in ROM. Patches at addresses that are not ROM are left
    /// out; they may change bytes of at most [`PATCH_PAGES`] pages.
    pub fn set_rom_patches(&mut self, patches: &[RomPatch]) -> io::Result<()> {
        self.map_rom()?;
        for (page, target) in std::mem::take(&mut self.patched) {
            self.arena.map(page, Some(target), false)?;
        }
        // Kept for when the SA-1's Super MMC maps ROM otherwise.
        self.rom_patches = patches.to_vec();
        let mut pages: Vec<usize> = patches
            .iter()
            .map(|p| (p.addr as usize & 0xFF_FFFF) >> PAGE_SHIFT)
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
            let target @ (_, offset) = self.arena.page(page).target.expect("a ROM page");
            let mut copy = self.arena.region(Region::Rom)[offset..offset + PAGE_SIZE].to_vec();
            for p in patches.iter().filter(|p| (p.addr as usize & 0xFF_FFFF) >> PAGE_SHIFT == page) {
                let b = &mut copy[p.addr as usize & (PAGE_SIZE - 1)];
                if p.compare.is_none_or(|c| c == *b) {
                    *b = p.value;
                }
            }
            let at = i * PAGE_SIZE;
            self.arena.region_mut(Region::Patch)[at..at + PAGE_SIZE].copy_from_slice(&copy);
            self.arena.map(page, Some((Region::Patch, at)), false)?;
            self.patched.push((page, target));
        }
        Ok(())
    }
}
