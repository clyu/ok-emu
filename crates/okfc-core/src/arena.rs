//! Host-mapped fastmem arena: the 64 KiB CPU address space laid out in host virtual memory.
//!
//! # Stride mapping
//!
//! The NES mirrors its 2 KiB of RAM four times across $0000–$1FFF, but host pages are at
//! least 4 KiB, so mirrors cannot be built with plain `mmap`. The arena therefore stores every
//! guest byte `STRIDE` host bytes apart:
//!
//! ```text
//! host_address = base + guest_address * STRIDE        STRIDE = host_page_size / 2 KiB
//! ```
//!
//! With 4 KiB pages (x86-64 Linux) `STRIDE` is 2 and every 2 KiB guest page occupies exactly
//! one host page, so each guest page can be (re)mapped independently. RAM mirrors, PRG-ROM
//! mirrors and bank switching are all `mmap(MAP_FIXED)` of the same backing memfd, which makes
//! them coherent in hardware. The odd host bytes are unused. JIT code accesses guest memory
//! with a single scaled-index instruction (`movzx eax, byte [base + addr*2]`).
//!
//! # Page attributes
//!
//! Each of the 32 guest pages has a mapping target (a region of the backing store, or none
//! for MMIO) and an access level. Accesses that the page protection forbids (MMIO, mapper
//! register writes into ROM, disabled PRG-RAM, cheat-patched ROM pages) go through the slow
//! path: the interpreter checks the attribute table, the JIT relies on the hardware fault.

use std::io;

use crate::host::vmem::{Mapping, Prot, Reservation, SharedMemory, page_size};

/// log2 of the guest page size.
pub const GUEST_PAGE_SHIFT: u32 = 11;
/// Guest page size (2 KiB): the granularity at which the arena can map memory.
pub const GUEST_PAGE_SIZE: usize = 1 << GUEST_PAGE_SHIFT;
/// Number of guest pages in the 64 KiB CPU address space.
pub const GUEST_PAGES: usize = 0x10000 >> GUEST_PAGE_SHIFT;

/// Attribute bit: the page can be read through the fast path.
pub const ATTR_READ: u8 = 1;
/// Attribute bit: the page can be written through the fast path.
pub const ATTR_WRITE: u8 = 2;

/// Regions of the backing store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    /// 2 KiB internal work RAM.
    Ram = 0,
    /// Cartridge PRG-RAM (work RAM / battery-backed save RAM).
    PrgRam = 1,
    /// Cartridge PRG-ROM.
    PrgRom = 2,
}

const REGION_COUNT: usize = 3;

/// Access level of a guest page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Access {
    None,
    Read,
    ReadWrite,
}

impl Access {
    fn prot(self) -> Prot {
        match self {
            Access::None => Prot::None,
            Access::Read => Prot::Read,
            Access::ReadWrite => Prot::ReadWrite,
        }
    }

    fn attr(self) -> u8 {
        match self {
            Access::None => 0,
            Access::Read => ATTR_READ,
            Access::ReadWrite => ATTR_READ | ATTR_WRITE,
        }
    }
}

/// What a guest page currently maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PageMapping {
    /// Backing region and byte offset inside it (a multiple of [`GUEST_PAGE_SIZE`]); `None`
    /// for pages with no backing memory (MMIO / open bus).
    pub target: Option<(Region, u32)>,
    pub access: Access,
}

impl PageMapping {
    /// An unbacked, inaccessible page.
    pub const UNMAPPED: Self = Self { target: None, access: Access::None };

    /// A value that identifies this mapping: equal tags mean the same target and access.
    /// Never `u32::MAX`, which the JIT uses for "matches no page".
    fn tag(&self) -> u32 {
        let access = self.access as u32;
        match self.target {
            None => access,
            // Offsets are page multiples below 4 GiB, so this stays below 2^26.
            Some((region, off)) => (((off >> GUEST_PAGE_SHIFT) + 1) << 4) | ((region as u32) << 2) | access,
        }
    }

    /// Is `next` the physical continuation of `self` with the same access?
    fn continues_with(&self, next: &Self) -> bool {
        self.access == next.access
            && match (self.target, next.target) {
                (Some((r0, o0)), Some((r1, o1))) => r0 == r1 && o1 == o0 + GUEST_PAGE_SIZE as u32,
                (None, None) => true,
                _ => false,
            }
    }
}

/// Sizes of the backing regions in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArenaLayout {
    pub ram: usize,
    pub prg_ram: usize,
    pub prg_rom: usize,
}

/// The fastmem arena. See the module documentation.
#[derive(Debug)]
pub struct Arena {
    mem: SharedMemory,
    /// RW view of the whole backing store (host-side access that bypasses guest protection).
    backing: Mapping,
    /// Guest address-space window (64 KiB × stride, followed by an equally sized guard).
    window: Reservation,
    shift: u32,
    /// (base, length) of every region in guest bytes.
    regions: [(usize, usize); REGION_COUNT],
    /// Mappings as requested by the system and the mapper.
    logical: [PageMapping; GUEST_PAGES],
    /// Mappings in effect: `logical` with `read_protect` applied.
    pages: [PageMapping; GUEST_PAGES],
    /// Pages forced inaccessible while keeping their logical mapping (Game Genie patches:
    /// every read must take the slow path). Survives bank switches.
    read_protect: u32,
    attrs: Box<[u8; GUEST_PAGES]>,
    tags: Box<[u32; GUEST_PAGES]>,
    remaps: u64,
    /// Debugging: route every access through the slow path (attributes all clear).
    force_slow: bool,
}

// SAFETY: the arena exclusively owns its mappings; raw pointers are never shared outside it
// except as addresses handed to code running on the thread that owns the arena.
unsafe impl Send for Arena {}

fn pad_to_page(len: usize) -> usize {
    len.div_ceil(GUEST_PAGE_SIZE) * GUEST_PAGE_SIZE
}

impl Arena {
    /// log2 of the stride for the current host page size.
    pub fn host_stride_shift() -> io::Result<u32> {
        let ps = page_size();
        if ps < GUEST_PAGE_SIZE || !ps.is_power_of_two() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported host page size"));
        }
        Ok((ps / GUEST_PAGE_SIZE).trailing_zeros())
    }

    /// Create an arena with every guest page unmapped.
    pub fn new(layout: ArenaLayout) -> io::Result<Self> {
        let shift = Self::host_stride_shift()?;
        let sizes = [pad_to_page(layout.ram), pad_to_page(layout.prg_ram), pad_to_page(layout.prg_rom)];
        let mut regions = [(0usize, 0usize); REGION_COUNT];
        let mut cursor = 0;
        for (slot, &len) in regions.iter_mut().zip(sizes.iter()) {
            *slot = (cursor, len);
            cursor += len;
        }
        // Keep at least one page so the memfd is never empty.
        let total_guest = cursor.max(GUEST_PAGE_SIZE);
        let mem = SharedMemory::new("okfc-fastmem", total_guest << shift)?;
        let backing = mem.map(0, total_guest << shift, Prot::ReadWrite)?;
        let window = Reservation::new(2 * (0x10000 << shift))?;
        Ok(Self {
            mem,
            backing,
            window,
            shift,
            regions,
            logical: [PageMapping::UNMAPPED; GUEST_PAGES],
            pages: [PageMapping::UNMAPPED; GUEST_PAGES],
            read_protect: 0,
            attrs: Box::new([0; GUEST_PAGES]),
            tags: Box::new([PageMapping::UNMAPPED.tag(); GUEST_PAGES]),
            remaps: 0,
            force_slow: false,
        })
    }

    /// Host address of guest address 0. Valid for the lifetime of the arena.
    pub fn base(&self) -> *mut u8 {
        self.window.as_ptr()
    }

    /// log2(stride): host offset = guest address << shift.
    pub fn stride_shift(&self) -> u32 {
        self.shift
    }

    /// Current (effective) mapping of a guest page.
    pub fn page(&self, page: usize) -> PageMapping {
        self.pages[page]
    }

    /// Make the backed pages in `mask` (bit n = guest page n) inaccessible, so every access
    /// takes the slow path, without changing their logical mappings. Later (re)mappings of
    /// these pages stay protected until the mask is changed.
    pub fn set_read_protect(&mut self, mask: u32) -> io::Result<()> {
        self.read_protect = mask;
        let logical = self.logical;
        self.apply(0, &logical)
    }

    /// Fast-path attribute bits of the page containing `addr`.
    #[inline(always)]
    pub fn attr(&self, addr: u16) -> u8 {
        self.attrs[usize::from(addr >> GUEST_PAGE_SHIFT)]
    }

    /// Attribute table (32 entries); its address is stable for the arena's lifetime.
    pub fn attrs_ptr(&self) -> *const u8 {
        self.attrs.as_ptr()
    }

    /// Tag of a page's current mapping (target and access level). Pages mapped the same way
    /// have equal tags, also over time: switching a bank away and back restores the tag, so
    /// code compiled for the page stays usable without being looked up again.
    pub fn tag(&self, page: usize) -> u32 {
        self.tags[page]
    }

    /// Tag table (32 entries); its address is stable for the arena's lifetime.
    pub fn tags_ptr(&self) -> *const u32 {
        self.tags.as_ptr()
    }

    /// Route every access through the slow path (memory watchpoints). Protection is unchanged.
    pub fn set_force_slow(&mut self, on: bool) {
        self.force_slow = on;
        for (attr, page) in self.attrs.iter_mut().zip(self.pages.iter()) {
            *attr = if on { 0 } else { page.access.attr() };
        }
    }

    /// Access level of the page containing `addr` (independent of `force_slow`).
    pub fn access(&self, addr: u16) -> Access {
        self.pages[usize::from(addr >> GUEST_PAGE_SHIFT)].access
    }

    /// Number of mmap/mprotect calls performed so far (for statistics).
    pub fn remap_count(&self) -> u64 {
        self.remaps
    }

    /// Length of a region in bytes (padded to the guest page size).
    pub fn region_len(&self, region: Region) -> usize {
        self.regions[region as usize].1
    }

    // ------------------------------------------------------------------ mapping

    /// Map `count` guest pages starting at `first_page` to consecutive pages of `region`
    /// starting at byte `offset`.
    pub fn map(
        &mut self,
        first_page: usize,
        count: usize,
        region: Region,
        offset: usize,
        access: Access,
    ) -> io::Result<()> {
        let (_, len) = self.regions[region as usize];
        if !offset.is_multiple_of(GUEST_PAGE_SIZE) || offset + count * GUEST_PAGE_SIZE > len {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "region range out of bounds or misaligned"));
        }
        let mut desired = [PageMapping::UNMAPPED; GUEST_PAGES];
        for (i, d) in desired[..count].iter_mut().enumerate() {
            *d = PageMapping { target: Some((region, (offset + i * GUEST_PAGE_SIZE) as u32)), access };
        }
        self.apply(first_page, &desired[..count])
    }

    /// Unmap `count` guest pages (they become MMIO / open bus).
    pub fn unmap(&mut self, first_page: usize, count: usize) -> io::Result<()> {
        let desired = [PageMapping::UNMAPPED; GUEST_PAGES];
        self.apply(first_page, &desired[..count])
    }

    /// Change the access level of mapped pages without changing their targets.
    pub fn set_access(&mut self, first_page: usize, count: usize, access: Access) -> io::Result<()> {
        let mut desired = [PageMapping::UNMAPPED; GUEST_PAGES];
        for (i, d) in desired[..count].iter_mut().enumerate() {
            let cur = self.logical[first_page + i];
            *d = PageMapping { target: cur.target, access: if cur.target.is_some() { access } else { Access::None } };
        }
        self.apply(first_page, &desired[..count])
    }

    /// Apply a run of desired (logical) page mappings, coalescing contiguous changes into
    /// single system calls and skipping pages that are already mapped as requested.
    fn apply(&mut self, first_page: usize, logical: &[PageMapping]) -> io::Result<()> {
        assert!(first_page + logical.len() <= GUEST_PAGES, "guest page range out of bounds");
        self.logical[first_page..first_page + logical.len()].copy_from_slice(logical);
        let mut effective = [PageMapping::UNMAPPED; GUEST_PAGES];
        for (i, (e, l)) in effective.iter_mut().zip(logical).enumerate() {
            let protected = self.read_protect & (1 << (first_page + i)) != 0 && l.target.is_some();
            *e = if protected { PageMapping { access: Access::None, ..*l } } else { *l };
        }
        let desired = &effective[..logical.len()];
        let host_page = GUEST_PAGE_SIZE << self.shift;
        let mut i = 0;
        while i < desired.len() {
            if desired[i] == self.pages[first_page + i] {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < desired.len()
                && desired[j] != self.pages[first_page + j]
                && desired[j - 1].continues_with(&desired[j])
            {
                j += 1;
            }
            let run = &desired[i..j];
            let window_off = (first_page + i) * host_page;
            let len = run.len() * host_page;
            let same_targets = run.iter().enumerate().all(|(k, d)| d.target == self.pages[first_page + i + k].target);
            if same_targets && run[0].target.is_some() {
                self.window.protect(window_off, len, run[0].access.prot())?;
            } else {
                match run[0].target {
                    Some((region, off)) => {
                        let mem_off = (self.regions[region as usize].0 + off as usize) << self.shift;
                        self.window.map_shared(window_off, &self.mem, mem_off, len, run[0].access.prot())?;
                    }
                    None => self.window.map_inaccessible(window_off, len)?,
                }
            }
            self.remaps += 1;
            for (k, d) in run.iter().enumerate() {
                let page = first_page + i + k;
                self.tags[page] = d.tag();
                self.pages[page] = *d;
                self.attrs[page] = if self.force_slow { 0 } else { d.access.attr() };
            }
            i = j;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ guest-side access

    /// Read through the guest window without checking the page attributes.
    ///
    /// # Safety
    /// The page containing `addr` must be readable (`attr(addr) & ATTR_READ != 0`).
    #[inline(always)]
    pub unsafe fn read_unchecked(&self, addr: u16) -> u8 {
        // SAFETY: the caller guarantees the page is mapped readable; the offset is inside the
        // 64 KiB × stride window.
        unsafe { self.window.as_ptr().add(usize::from(addr) << self.shift).read() }
    }

    /// Write through the guest window without checking the page attributes.
    ///
    /// # Safety
    /// The page containing `addr` must be writable (`attr(addr) & ATTR_WRITE != 0`).
    #[inline(always)]
    pub unsafe fn write_unchecked(&mut self, addr: u16, value: u8) {
        // SAFETY: the caller guarantees the page is mapped writable.
        unsafe { self.window.as_ptr().add(usize::from(addr) << self.shift).write(value) }
    }

    /// Fast-path read; `None` if the page is not readable.
    #[inline]
    pub fn read(&self, addr: u16) -> Option<u8> {
        if self.attr(addr) & ATTR_READ != 0 {
            // SAFETY: the attribute check guarantees the page is readable.
            Some(unsafe { self.read_unchecked(addr) })
        } else {
            None
        }
    }

    /// Fast-path write; returns false if the page is not writable.
    #[inline]
    pub fn write(&mut self, addr: u16, value: u8) -> bool {
        if self.attr(addr) & ATTR_WRITE != 0 {
            // SAFETY: the attribute check guarantees the page is writable.
            unsafe { self.write_unchecked(addr, value) };
            true
        } else {
            false
        }
    }

    /// Resolve a guest address to its backing region and offset, ignoring protection.
    pub fn resolve(&self, addr: u16) -> Option<(Region, usize)> {
        let page = &self.pages[usize::from(addr >> GUEST_PAGE_SHIFT)];
        page.target.map(|(r, off)| (r, off as usize + (usize::from(addr) & (GUEST_PAGE_SIZE - 1))))
    }

    /// Side-effect-free read of any backed guest address, regardless of page protection.
    pub fn peek(&self, addr: u16) -> Option<u8> {
        self.resolve(addr).map(|(r, off)| self.region_read(r, off))
    }

    /// Write to any backed guest address, regardless of page protection (debugger poke).
    pub fn poke(&mut self, addr: u16, value: u8) -> bool {
        match self.resolve(addr) {
            Some((r, off)) => {
                self.region_write(r, off, value);
                true
            }
            None => false,
        }
    }

    // ------------------------------------------------------------------ host-side access

    #[inline]
    fn backing_ptr(&self, region: Region, offset: usize) -> *mut u8 {
        let (base, len) = self.regions[region as usize];
        assert!(offset < len, "offset {offset:#x} out of bounds for {region:?} ({len:#x} bytes)");
        // SAFETY: offset < len, so the result lies inside the backing mapping.
        unsafe { self.backing.as_ptr().add((base + offset) << self.shift) }
    }

    /// Read one byte of a region through the backing view.
    pub fn region_read(&self, region: Region, offset: usize) -> u8 {
        // SAFETY: backing_ptr bounds-checks the offset; the backing view is RW.
        unsafe { self.backing_ptr(region, offset).read() }
    }

    /// Write one byte of a region through the backing view.
    pub fn region_write(&mut self, region: Region, offset: usize, value: u8) {
        // SAFETY: backing_ptr bounds-checks the offset; the backing view is RW.
        unsafe { self.backing_ptr(region, offset).write(value) }
    }

    /// Copy compact bytes into a region starting at offset 0.
    pub fn region_load(&mut self, region: Region, data: &[u8]) {
        assert!(data.len() <= self.region_len(region), "data larger than {region:?}");
        for (i, &b) in data.iter().enumerate() {
            self.region_write(region, i, b);
        }
    }

    /// Copy a whole region out as compact bytes.
    pub fn region_dump(&self, region: Region) -> Vec<u8> {
        (0..self.region_len(region)).map(|i| self.region_read(region, i)).collect()
    }

    /// Fill a whole region with one value.
    pub fn region_fill(&mut self, region: Region, value: u8) {
        for i in 0..self.region_len(region) {
            self.region_write(region, i, value);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn arena(prg_rom: usize) -> Arena {
        let mut a = Arena::new(ArenaLayout { ram: 0x800, prg_ram: 0x2000, prg_rom }).unwrap();
        let rom: Vec<u8> = (0..prg_rom).map(|i| (i >> 8) as u8 ^ i as u8).collect();
        a.region_load(Region::PrgRom, &rom);
        for p in 0..4 {
            a.map(p, 1, Region::Ram, 0, Access::ReadWrite).unwrap();
        }
        a
    }

    #[test]
    fn ram_mirrors_are_coherent() {
        let mut a = arena(0x8000);
        assert!(a.write(0x0000, 0x11));
        assert!(a.write(0x1FFF, 0x22));
        for mirror in [0x0000u16, 0x0800, 0x1000, 0x1800] {
            assert_eq!(a.read(mirror), Some(0x11));
            assert_eq!(a.read(mirror | 0x07FF), Some(0x22));
        }
        assert_eq!(a.region_read(Region::Ram, 0x7FF), 0x22);
        // Every mirror maps the same backing page, so each one is a separate mmap call.
        assert_eq!(a.remap_count(), 4);
    }

    #[test]
    fn prg_rom_mirror_and_protection() {
        let mut a = arena(0x4000);
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        a.map(24, 8, Region::PrgRom, 0, Access::Read).unwrap();
        for addr in [0x8000u16, 0x9234, 0xBFFF] {
            assert_eq!(a.read(addr), a.read(addr + 0x4000));
            assert_eq!(a.read(addr), Some(a.region_read(Region::PrgRom, usize::from(addr) & 0x3FFF)));
        }
        assert!(!a.write(0x8000, 0x55), "ROM must not be writable through the fast path");
        assert_eq!(a.attr(0x2000), 0, "unmapped MMIO page");
        assert_eq!(a.read(0x2002), None);
        assert_eq!(a.peek(0x2002), None);
    }

    #[test]
    fn bank_switch_remaps_and_changes_the_tag() {
        let mut a = arena(0x8000);
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        let t0 = a.tag(16);
        let before = a.read(0x8000).unwrap();
        a.map(16, 8, Region::PrgRom, 0x4000, Access::Read).unwrap();
        assert_eq!(a.read(0x8000), Some(a.region_read(Region::PrgRom, 0x4000)));
        assert_ne!(a.read(0x8000), Some(before));
        let t1 = a.tag(16);
        assert_ne!(t1, t0);
        assert_ne!(a.tag(17), t1, "each page of a bank has its own tag");

        // Re-applying the same mapping is a no-op.
        let calls = a.remap_count();
        a.map(16, 8, Region::PrgRom, 0x4000, Access::Read).unwrap();
        assert_eq!(a.remap_count(), calls);
        // Contiguous pages are coalesced into one call.
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        assert_eq!(a.remap_count(), calls + 1);
        // Switching back restores the tag the page had with this mapping.
        assert_eq!(a.tag(16), t0);
    }

    #[test]
    fn tags_tell_every_mapping_apart() {
        let mut a = arena(0x10000);
        let mut seen = std::collections::HashMap::new();
        let mut check = |a: &Arena, page: usize| {
            let tag = a.tag(page);
            assert_ne!(tag, u32::MAX);
            let mapping = a.page(page);
            assert_eq!(*seen.entry(tag).or_insert(mapping), mapping, "tag {tag:#x} reused");
        };
        check(&a, 31);
        for access in [Access::None, Access::Read, Access::ReadWrite] {
            for (region, len) in [(Region::Ram, 0x800), (Region::PrgRam, 0x2000), (Region::PrgRom, 0x10000)] {
                for off in (0..len).step_by(GUEST_PAGE_SIZE) {
                    a.map(31, 1, region, off, access).unwrap();
                    check(&a, 31);
                }
            }
            a.unmap(31, 1).unwrap();
            a.set_access(31, 1, access).unwrap();
            check(&a, 31);
        }
    }

    #[test]
    fn access_change_changes_the_tag_and_peek_still_works() {
        let mut a = arena(0x8000);
        a.map(12, 4, Region::PrgRam, 0, Access::ReadWrite).unwrap();
        assert!(a.write(0x6123, 0x77));
        let t = a.tag(12);
        a.set_access(12, 4, Access::None).unwrap();
        assert_ne!(a.tag(12), t);
        assert_eq!(a.read(0x6123), None);
        assert_eq!(a.peek(0x6123), Some(0x77));
        assert!(a.poke(0x6123, 0x78));
        a.set_access(12, 4, Access::Read).unwrap();
        assert_eq!(a.read(0x6123), Some(0x78));
        assert!(!a.write(0x6123, 0));
    }

    #[test]
    fn region_bounds_are_checked() {
        let mut a = arena(0x4000);
        assert!(a.map(16, 16, Region::PrgRom, 0, Access::Read).is_err());
        assert!(a.map(16, 1, Region::PrgRom, 0x100, Access::Read).is_err());
    }
}
