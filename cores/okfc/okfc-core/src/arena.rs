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
//! # Windows
//!
//! An `mmap` is expensive: the system call, the TLB flush and a page fault for every page
//! touched afterwards cost microseconds, and games switch banks dozens of times per frame.
//! The arena therefore keeps [`WINDOWS`] complete copies of the address space and remembers
//! which page mappings each one holds. When a bank switch asks for a layout that one of them
//! already has, the arena only moves [`Arena::base`] to that window. Otherwise it rebuilds
//! the least recently used other window, which costs the same calls as remapping in place.
//! All windows map the same memfd, so a write through one is seen through every other.
//!
//! A window that was never used has nothing mapped, not even the RAM and the fixed banks, which
//! no switch changes: [`Arena::prepare`] maps them in all windows before the game starts.
//!
//! # Page attributes
//!
//! Each of the 32 guest pages has a mapping target (a region of the backing store, or none
//! for MMIO) and an access level. Accesses that the page protection forbids (MMIO, mapper
//! register writes into ROM, disabled PRG-RAM, writes to [`Region::BoardView`], cheat-patched
//! ROM pages) go through the slow path: the interpreter checks the attribute table, the JIT
//! relies on the hardware fault.

use std::io;
use std::marker::PhantomData;

use ok_vmem::{Mapping, Prot, Reservation, SharedMemory, page_size};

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

/// Number of address-space windows (see the module documentation); each costs 256 KiB of
/// address space and nothing else. Games that switch 16 KiB as two 8 KiB banks pass through a
/// layout between the two writes, which depends on the bank they leave: Teenage Mutant Ninja
/// Turtles and Wai Wai World 2 (VRC4) cycle through some 60 and 90 layouts. With 16 windows,
/// they remapped about 20 times a frame, which cost them 30% of their run time.
pub const WINDOWS: usize = 64;

/// Regions of the backing store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Region {
    /// 2 KiB internal work RAM.
    Ram = 0,
    /// Cartridge PRG-RAM (work RAM / battery-backed save RAM).
    PrgRam = 1,
    /// Cartridge PRG-ROM.
    PrgRom = 2,
    /// What the CPU reads from memory that the board holds itself, laid out as the CPU sees
    /// it, for memory the arena cannot map as it is: the MMC6's 1 KiB of RAM, repeated through
    /// $7000-$7FFF, with a half that cannot be read as zeros. The board writes it whenever
    /// what the CPU would read changes and maps it read-only, so reads take the fast path and
    /// writes reach the board through the slow one. Save states leave it out, and
    /// [`Arena::poke`] does not write it.
    BoardView = 3,
}

const REGION_COUNT: usize = 4;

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

/// Reads the bytes of one guest page ([`Arena::peek_page`]).
#[derive(Debug, Clone, Copy)]
pub struct PagePeek<'a> {
    /// The page's first byte in the backing view; the others follow `1 << shift` bytes apart.
    first: *const u8,
    shift: u32,
    arena: PhantomData<&'a Arena>,
}

impl PagePeek<'_> {
    /// The byte at the address of the page with the low bits of `addr`: the one at `addr`, if that
    /// lies in the page.
    #[inline]
    pub fn read(&self, addr: u16) -> u8 {
        // SAFETY: `peek_page` checked that the whole page lies in the backing view, which the
        // borrow of the arena keeps mapped.
        unsafe { self.first.add((usize::from(addr) & (GUEST_PAGE_SIZE - 1)) << self.shift).read() }
    }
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
    /// [`Region::BoardView`]: 0 on most boards.
    pub board_view: usize,
}

/// One copy of the guest address space and the mappings it holds.
#[derive(Debug, Clone)]
struct Window {
    pages: [PageMapping; GUEST_PAGES],
    tags: [u32; GUEST_PAGES],
    /// When the window was last made current (for least-recently-used replacement).
    used: u64,
}

/// The fastmem arena. See the module documentation.
#[derive(Debug)]
pub struct Arena {
    mem: SharedMemory,
    /// RW view of the whole backing store (host-side access that bypasses guest protection).
    backing: Mapping,
    /// [`WINDOWS`] guest address-space windows, each 64 KiB × stride followed by an equally
    /// sized guard.
    reservation: Reservation,
    windows: Box<[Window; WINDOWS]>,
    /// [`layout_key`] of each window's tags, to find a layout without comparing the tags of
    /// every window.
    keys: Box<[u64; WINDOWS]>,
    /// The window in use and its host address.
    current: usize,
    base: *mut u8,
    /// Counts window changes, for `Window::used`.
    clock: u64,
    shift: u32,
    /// (base, length) of every region in guest bytes.
    regions: [(usize, usize); REGION_COUNT],
    /// Mappings as requested by the system and the mapper.
    logical: [PageMapping; GUEST_PAGES],
    /// Mappings in effect (those of the current window): `logical` with `read_protect`
    /// applied.
    pages: [PageMapping; GUEST_PAGES],
    /// Pages forced inaccessible while keeping their logical mapping (Game Genie patches:
    /// every read must take the slow path). Survives bank switches.
    read_protect: u32,
    /// The fast-path attributes and the tags of `pages`, which the JIT reads. `apply` updates
    /// these three tables only for the pages it maps and takes the others as they are, so
    /// whatever else changes them must leave them those of the current window, as
    /// `set_force_slow` does. `tables_match_the_mappings_after_any_mix_of_calls` checks
    /// that after a mix of the calls that change them, and a new one belongs in it.
    attrs: Box<[u8; GUEST_PAGES]>,
    tags: Box<[u32; GUEST_PAGES]>,
    remaps: u64,
    /// Debugging: route every access through the slow path (attributes all clear).
    force_slow: bool,
}

// SAFETY: the arena exclusively owns its mappings; raw pointers are never shared outside it
// except as addresses handed to code running on the thread that owns the arena.
unsafe impl Send for Arena {}

/// A hash of a window's page tags: windows with different keys hold different layouts (equal
/// keys still need the tags compared). It is the sum of the tags, each times a factor of its
/// page ([`PAGE_FACTORS`]), which compiles to a few vector multiplies: a hash that took the
/// tags one after the other, a chain of 32 dependent multiplies, took some 15% of the time
/// Super Mario Bros. 3 spent switching banks.
fn layout_key(tags: &[u32; GUEST_PAGES]) -> u64 {
    tags.iter().zip(&PAGE_FACTORS).fold(0, |h, (&t, &k)| h.wrapping_add(u64::from(t).wrapping_mul(k)))
}

/// The factors of the pages' tags in [`layout_key`]: numbers from SplitMix64, so that the
/// differences between the tags of two layouts cannot cancel out through a pattern in the
/// factors, as they would with factors such as 1, 2, 3 and so on.
const PAGE_FACTORS: [u64; GUEST_PAGES] = {
    let mut factors = [0; GUEST_PAGES];
    let mut page = 0;
    while page < GUEST_PAGES {
        let mut x = (page as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        factors[page] = x ^ (x >> 31);
        page += 1;
    }
    factors
};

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
        let sizes = [layout.ram, layout.prg_ram, layout.prg_rom, layout.board_view].map(pad_to_page);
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
        let reservation = Reservation::new(WINDOWS * Self::window_span(shift))?;
        let unmapped = PageMapping::UNMAPPED;
        let window = Window { pages: [unmapped; GUEST_PAGES], tags: [unmapped.tag(); GUEST_PAGES], used: 0 };
        Ok(Self {
            mem,
            backing,
            base: reservation.as_ptr(),
            reservation,
            keys: Box::new([layout_key(&window.tags); WINDOWS]),
            windows: Box::new(std::array::from_fn(|_| window.clone())),
            current: 0,
            clock: 0,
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

    /// Host bytes from one window to the next: the window and its guard.
    fn window_span(shift: u32) -> usize {
        2 * (0x10000 << shift)
    }

    /// Host address of guest address 0 in the current window. It changes when the mappings
    /// change; every window stays valid for the lifetime of the arena.
    #[inline(always)]
    pub fn base(&self) -> *mut u8 {
        self.base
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
        self.apply(0, GUEST_PAGES, |page| logical[page])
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

    /// Index of the window in use (for tests and statistics).
    pub fn window(&self) -> usize {
        self.current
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
        self.apply(first_page, count, |i| PageMapping {
            target: Some((region, (offset + i * GUEST_PAGE_SIZE) as u32)),
            access,
        })
    }

    /// Unmap `count` guest pages (they become MMIO / open bus).
    pub fn unmap(&mut self, first_page: usize, count: usize) -> io::Result<()> {
        self.apply(first_page, count, |_| PageMapping::UNMAPPED)
    }

    /// Change the access level of mapped pages without changing their targets.
    pub fn set_access(&mut self, first_page: usize, count: usize, access: Access) -> io::Result<()> {
        let current = self.logical;
        self.apply(first_page, count, |i| {
            let target = current[first_page + i].target;
            PageMapping { target, access: if target.is_some() { access } else { Access::None } }
        })
    }

    /// Apply desired (logical) mappings to `count` pages from `first_page` (`logical(i)` for
    /// page `first_page + i`): switch to a window that holds the resulting layout, or rebuild
    /// one to hold it.
    fn apply(&mut self, first_page: usize, count: usize, logical: impl Fn(usize) -> PageMapping) -> io::Result<()> {
        let range = first_page..first_page + count;
        assert!(range.end <= GUEST_PAGES, "guest page range out of bounds");
        for (i, l) in self.logical[range.clone()].iter_mut().enumerate() {
            *l = logical(i);
        }
        let protect = self.read_protect;
        let effective = |page: usize, l: &PageMapping| {
            let protected = protect & (1 << page) != 0 && l.target.is_some();
            if protected { PageMapping { access: Access::None, ..*l } } else { *l }
        };
        // Usually nothing changes: boards map all their windows again when one bank register
        // is written, often with the bank it already holds. Only the pages in the range can
        // differ; comparing just those, without building a whole layout first, cut the cost
        // of bank switches to about a quarter in games that switch many times a frame (Metal
        // Slader Glory).
        if range.clone().all(|page| effective(page, &self.logical[page]) == self.pages[page]) {
            return Ok(());
        }
        // The layout asked for is the one in use with the pages of the range changed: only
        // their tags need computing here, and only their pages and attributes change below.
        // Building the whole layout and the tags and attributes of all 32 pages, hashed one
        // after the other, took Super Mario Bros. 3 some 400 cycles more per switch (1.3% of
        // its time).
        let mut tags = *self.tags;
        for page in range.clone() {
            tags[page] = effective(page, &self.logical[page]).tag();
        }
        let index = match self.find_window(layout_key(&tags), &tags) {
            Some(index) => index,
            None => {
                let mut desired = self.pages;
                for page in range.clone() {
                    desired[page] = effective(page, &self.logical[page]);
                }
                let victim = (0..WINDOWS)
                    .filter(|&w| w != self.current)
                    .min_by_key(|&w| self.windows[w].used)
                    .unwrap_or(self.current);
                self.rebuild(victim, &desired)?;
                victim
            }
        };
        self.clock += 1;
        self.windows[index].used = self.clock;
        self.current = index;
        // SAFETY: the window lies inside the reservation.
        self.base = unsafe { self.reservation.as_ptr().add(index * Self::window_span(self.shift)) };
        *self.tags = tags;
        for page in range {
            let mapping = effective(page, &self.logical[page]);
            self.pages[page] = mapping;
            self.attrs[page] = if self.force_slow { 0 } else { mapping.access.attr() };
        }
        Ok(())
    }

    /// Have every window hold the layout in use, for the first switches to other layouts to map
    /// only the pages that differ from it. Each would otherwise build a whole window. When Teenage
    /// Mutant Ninja Turtles (VRC4) starts its demo, a frame meets 14 new layouts: with the windows
    /// prepared it makes 24 calls instead of 92, and takes 28% less time. Preparing them takes
    /// about a millisecond.
    ///
    /// The layouts that the other windows held are forgotten, so this is for a console that has
    /// just been built.
    pub fn prepare(&mut self) -> io::Result<()> {
        let pages = self.pages;
        // The one in use holds them: rebuilding it does nothing.
        for index in 0..WINDOWS {
            self.rebuild(index, &pages)?;
        }
        Ok(())
    }

    /// The first window that holds the layout with these tags and their [`layout_key`].
    fn find_window(&self, key: u64, tags: &[u32; GUEST_PAGES]) -> Option<usize> {
        const { assert!(WINDOWS <= 64, "the windows with the key are a 64-bit mask") };
        // A mask of the windows with the key, which compiles to a few vector compares where
        // a search stopping at the first match compared the keys one by one.
        let mut matches = self.keys.iter().enumerate().fold(0u64, |m, (w, &k)| m | u64::from(k == key) << w);
        while matches != 0 {
            let w = matches.trailing_zeros() as usize;
            if self.windows[w].tags == *tags {
                return Some(w);
            }
            matches &= matches - 1;
        }
        None
    }

    /// Map the pages of window `index` that differ from `desired`, coalescing contiguous
    /// changes into single system calls.
    fn rebuild(&mut self, index: usize, desired: &[PageMapping; GUEST_PAGES]) -> io::Result<()> {
        let host_page = GUEST_PAGE_SIZE << self.shift;
        let window = index * Self::window_span(self.shift);
        let held = &mut self.windows[index];
        let mut i = 0;
        while i < GUEST_PAGES {
            if desired[i] == held.pages[i] {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < GUEST_PAGES && desired[j] != held.pages[j] && desired[j - 1].continues_with(&desired[j]) {
                j += 1;
            }
            let run = &desired[i..j];
            let offset = window + i * host_page;
            let len = run.len() * host_page;
            let same_targets = run.iter().zip(&held.pages[i..j]).all(|(d, h)| d.target == h.target);
            if same_targets && run[0].target.is_some() {
                self.reservation.protect(offset, len, run[0].access.prot())?;
            } else {
                match run[0].target {
                    Some((region, off)) => {
                        let mem_off = (self.regions[region as usize].0 + off as usize) << self.shift;
                        self.reservation.map_shared(offset, &self.mem, mem_off, len, run[0].access.prot())?;
                    }
                    None => self.reservation.map_inaccessible(offset, len)?,
                }
            }
            self.remaps += 1;
            held.pages[i..j].copy_from_slice(run);
            for (tag, d) in held.tags[i..j].iter_mut().zip(run) {
                *tag = d.tag();
            }
            i = j;
        }
        self.keys[index] = layout_key(&held.tags);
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
        unsafe { self.base.add(usize::from(addr) << self.shift).read() }
    }

    /// Write through the guest window without checking the page attributes.
    ///
    /// # Safety
    /// The page containing `addr` must be writable (`attr(addr) & ATTR_WRITE != 0`).
    #[inline(always)]
    pub unsafe fn write_unchecked(&mut self, addr: u16, value: u8) {
        // SAFETY: the caller guarantees the page is mapped writable.
        unsafe { self.base.add(usize::from(addr) << self.shift).write(value) }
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

    /// What [`Arena::peek`] gives for the addresses of the guest page that `addr` lies in, which is
    /// resolved once for all of them; `None` if nothing backs the page.
    pub fn peek_page(&self, addr: u16) -> Option<PagePeek<'_>> {
        let (region, first) = self.resolve(addr & !(GUEST_PAGE_SIZE as u16 - 1))?;
        // The last byte is checked to lie in the region, and so the others.
        self.backing_ptr(region, first + GUEST_PAGE_SIZE - 1);
        Some(PagePeek { first: self.backing_ptr(region, first), shift: self.shift, arena: PhantomData })
    }

    /// Write to any backed guest address, regardless of page protection (debugger poke).
    /// False for unbacked addresses, and for [`Region::BoardView`], which shows memory that
    /// the board holds and that a write there would not reach.
    pub fn poke(&mut self, addr: u16, value: u8) -> bool {
        match self.resolve(addr) {
            Some((r, off)) if r != Region::BoardView => {
                self.region_write(r, off, value);
                true
            }
            _ => false,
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

    /// The first byte of a region in the backing view; the others follow `1 << self.shift` bytes
    /// apart.
    fn region_start(&self, region: Region) -> *mut u8 {
        // SAFETY: a region starts inside the backing mapping, or at its end if it is empty.
        unsafe { self.backing.as_ptr().add(self.regions[region as usize].0 << self.shift) }
    }

    /// Copy compact bytes into a region starting at offset 0.
    pub fn region_load(&mut self, region: Region, data: &[u8]) {
        assert!(data.len() <= self.region_len(region), "data larger than {region:?}");
        let (start, shift) = (self.region_start(region), self.shift);
        for (i, &b) in data.iter().enumerate() {
            // SAFETY: i is less than the region's length; the backing view is RW.
            unsafe { start.add(i << shift).write(b) };
        }
    }

    /// Copy a whole region out as compact bytes.
    pub fn region_dump(&self, region: Region) -> Vec<u8> {
        let (start, shift) = (self.region_start(region), self.shift);
        // SAFETY: i is less than the region's length; the backing view is RW.
        (0..self.region_len(region)).map(|i| unsafe { start.add(i << shift).read() }).collect()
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
        let mut a = Arena::new(ArenaLayout { ram: 0x800, prg_ram: 0x2000, prg_rom, board_view: 0 }).unwrap();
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
        // Switching back restores the tag the page had with this mapping.
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        assert_eq!(a.tag(16), t0);
        assert_eq!(a.read(0x8000), Some(before));
    }

    #[test]
    fn returning_to_a_layout_a_window_holds_is_free() {
        let mut a = Arena::new(ArenaLayout { ram: 0x800, prg_ram: 0, prg_rom: 0x8000, board_view: 0 }).unwrap();
        let rom: Vec<u8> = (0..0x8000).map(|i| (i >> 8) as u8).collect();
        a.region_load(Region::PrgRom, &rom);
        // A new layout is built with one call: contiguous pages are coalesced.
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        assert_eq!(a.remap_count(), 1);
        let (first, base) = (a.window(), a.base());
        a.map(16, 8, Region::PrgRom, 0x4000, Access::Read).unwrap();
        assert_eq!(a.remap_count(), 2);
        assert_ne!(a.window(), first, "the layout in use is kept");
        assert_eq!(a.read(0x8000), Some(0x40));
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        assert_eq!(a.remap_count(), 2);
        assert_eq!((a.window(), a.base()), (first, base));
        assert_eq!(a.read(0x8000), Some(0x00));
        assert_eq!(a.read(0xBFFF), Some(0x3F));
    }

    #[test]
    fn prepared_windows_only_need_the_pages_that_differ() {
        // RAM mirrors, PRG-RAM and a fixed bank, which each take a call or more to map.
        let build = || {
            let mut a = arena((WINDOWS + 1) * 0x4000);
            a.map(12, 4, Region::PrgRam, 0, Access::ReadWrite).unwrap();
            a.map(24, 8, Region::PrgRom, WINDOWS * 0x4000, Access::Read).unwrap();
            a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
            a
        };
        let calls_of_a_new_bank = |a: &mut Arena, bank: usize| {
            let calls = a.remap_count();
            a.map(16, 8, Region::PrgRom, bank * 0x4000, Access::Read).unwrap();
            assert_eq!(a.read(0x8000), Some(a.region_read(Region::PrgRom, bank * 0x4000)));
            a.remap_count() - calls
        };
        assert!(calls_of_a_new_bank(&mut build(), 1) > 1, "an unused window has nothing mapped");

        let mut a = build();
        let (window, base) = (a.window(), a.base());
        a.prepare().unwrap();
        assert_eq!((a.window(), a.base()), (window, base), "the window in use stays");
        assert!(a.windows.iter().all(|w| w.pages == a.pages));
        // Every other window once, and the first of them again.
        for bank in 1..=WINDOWS {
            assert_eq!(calls_of_a_new_bank(&mut a, bank), 1, "bank {bank}");
            assert!(a.write(0x0001, bank as u8) && a.write(0x6001, bank as u8));
            assert_eq!((a.read(0x1801), a.read(0x6001)), (Some(bank as u8), Some(bank as u8)));
            assert_eq!(a.read(0xC000), Some(a.region_read(Region::PrgRom, WINDOWS * 0x4000)));
        }
    }

    #[test]
    fn layouts_beyond_the_window_count_stay_coherent() {
        let banks = WINDOWS + 3;
        let mut a = arena(banks * 0x4000);
        let expect = |bank: usize, addr: u16| {
            let off = bank * 0x4000 + usize::from(addr & 0x3FFF);
            (off >> 8) as u8 ^ off as u8
        };
        // Up to WINDOWS layouts in a cycle: the second round needs no calls.
        for round in 0..2 {
            let calls = a.remap_count();
            for bank in 0..WINDOWS {
                a.map(16, 8, Region::PrgRom, bank * 0x4000, Access::Read).unwrap();
                assert_eq!(a.read(0x8123), Some(expect(bank, 0x8123)));
            }
            if round == 1 {
                assert_eq!(a.remap_count(), calls);
            }
        }
        // More layouts than windows evict old ones; RAM written through any window is seen
        // through every other, and every bank reads back right.
        let mut tags = std::collections::HashMap::new();
        for step in 0..4 * banks {
            let bank = (step * 7) % banks;
            a.map(16, 8, Region::PrgRom, bank * 0x4000, Access::Read).unwrap();
            assert_eq!(a.read(0x8000), Some(expect(bank, 0x8000)));
            assert_eq!(a.read(0xBFFE), Some(expect(bank, 0xBFFE)));
            assert_eq!(*tags.entry(bank).or_insert(a.tag(16)), a.tag(16));
            if step > 0 {
                assert_eq!(a.read(0x1001), Some((step - 1) as u8), "RAM written in the previous window");
            }
            assert!(a.write(0x0001, step as u8));
        }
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
    fn a_page_is_peeked_as_its_addresses_are() {
        let mut a = arena(0x8000);
        a.map(12, 4, Region::PrgRam, 0, Access::None).unwrap();
        // The last page of the region, and one that the CPU cannot read.
        a.map(16, 1, Region::PrgRom, 0x7800, Access::Read).unwrap();
        for i in 0..0x800 {
            a.poke(0x6000 + i, (i * 7) as u8);
        }
        for page in 0..GUEST_PAGES as u16 {
            let first = page << GUEST_PAGE_SHIFT;
            for at in [first, first | 0x123, first | 0x7FF] {
                let Some(bytes) = a.peek_page(at) else {
                    assert_eq!(a.peek(at), None, "${at:04X}");
                    continue;
                };
                for i in 0..GUEST_PAGE_SIZE as u16 {
                    assert_eq!(Some(bytes.read(first + i)), a.peek(first + i), "${:04X}", first + i);
                }
                assert_eq!(bytes.read(first.wrapping_add(0x800)), bytes.read(first), "the page repeats");
            }
        }
        assert!(a.peek_page(0x2000).is_none() && a.peek_page(0x8000).is_some());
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

    /// What `apply` keeps up to date (the mappings in effect, their tags and attributes, the
    /// window in use and the keys of the windows), checked after every call of a long mix of
    /// them against what it is when computed afresh from the calls made. A bank switch
    /// recomputes only the pages it maps (see `Arena::attrs`).
    #[test]
    fn tables_match_the_mappings_after_any_mix_of_calls() {
        fn check(a: &Arena, logical: &[PageMapping; GUEST_PAGES], protect: u32, slow: bool, step: usize) {
            assert_eq!(a.logical, *logical, "step {step}: logical mappings");
            let window = &a.windows[a.current];
            for (page, &l) in logical.iter().enumerate() {
                let m = if protect & (1 << page) != 0 && l.target.is_some() {
                    PageMapping { access: Access::None, ..l }
                } else {
                    l
                };
                assert_eq!((a.pages[page], window.pages[page]), (m, m), "step {step}, page {page}: mapping");
                assert_eq!((a.tags[page], window.tags[page]), (m.tag(), m.tag()), "step {step}, page {page}: tag");
                let attr = if slow { 0 } else { m.access.attr() };
                assert_eq!(a.attrs[page], attr, "step {step}, page {page}: attributes");
                if let (Some((region, offset)), false) = (m.target, m.access == Access::None) {
                    let addr = ((page << GUEST_PAGE_SHIFT) | 0x123) as u16;
                    // SAFETY: the window maps the page readable if it holds the mapping it has
                    // just been checked to have.
                    let read = unsafe { a.read_unchecked(addr) };
                    assert_eq!(
                        read,
                        a.region_read(region, offset as usize | 0x123),
                        "step {step}, page {page}: memory"
                    );
                }
            }
            let base = a.reservation.as_ptr().wrapping_add(a.current * Arena::window_span(a.shift));
            assert_eq!(a.base, base, "step {step}: base");
            for (w, held) in a.windows.iter().enumerate() {
                assert!(
                    held.pages.iter().zip(&held.tags).all(|(p, &t)| p.tag() == t),
                    "step {step}: tags of window {w}"
                );
                assert_eq!(a.keys[w], layout_key(&held.tags), "step {step}: key of window {w}");
            }
        }

        let mut a = arena(2 * 0x2000);
        let mut logical = a.logical;
        let (mut protect, mut slow) = (0u32, false);
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        let accesses = [Access::None, Access::Read, Access::ReadWrite];
        let (mut hits, mut rebuilds) = (0, 0);
        for step in 0..5000 {
            if step % 500 == 250 {
                a.prepare().unwrap();
            }
            let (window, calls) = (a.window(), a.remap_count());
            match next(20) {
                // An 8 KiB PRG-ROM bank in one of the four slots at $8000-$FFFF.
                0..=13 => {
                    let (first, offset) = (16 + 4 * next(4), 0x2000 * next(2));
                    a.map(first, 4, Region::PrgRom, offset, Access::Read).unwrap();
                    for (i, l) in logical[first..first + 4].iter_mut().enumerate() {
                        let target = Some((Region::PrgRom, (offset + i * GUEST_PAGE_SIZE) as u32));
                        *l = PageMapping { target, access: Access::Read };
                    }
                }
                // PRG-RAM mapped at $6000-$7FFF with some access level or unmapped, or a few
                // pages from $6000 given another access level.
                14 | 15 => match next(3) {
                    0 => {
                        let access = accesses[next(3)];
                        a.map(12, 4, Region::PrgRam, 0, access).unwrap();
                        for (i, l) in logical[12..16].iter_mut().enumerate() {
                            *l = PageMapping { target: Some((Region::PrgRam, (i * GUEST_PAGE_SIZE) as u32)), access };
                        }
                    }
                    1 => {
                        a.unmap(12, 4).unwrap();
                        logical[12..16].fill(PageMapping::UNMAPPED);
                    }
                    _ => {
                        let (first, count, access) = (12 + next(17), 1 + next(4), accesses[next(3)]);
                        a.set_access(first, count, access).unwrap();
                        for l in &mut logical[first..first + count] {
                            l.access = if l.target.is_some() { access } else { Access::None };
                        }
                    }
                },
                // Game Genie patches on up to two of a few pages from $6000.
                16 => {
                    protect = (0..next(3)).fold(0, |m, _| m | (1 << (12 + 4 * next(5))));
                    a.set_read_protect(protect).unwrap();
                }
                _ => {
                    slow = !slow;
                    a.set_force_slow(slow);
                }
            }
            check(&a, &logical, protect, slow, step);
            if a.remap_count() != calls {
                rebuilds += 1;
            } else if a.window() != window {
                hits += 1;
            }
        }
        assert!(hits >= 500 && rebuilds >= 500, "{hits} switches to a window held, {rebuilds} rebuilds");
    }

    /// Different layouts can have equal keys: a window whose key matches the layout asked for
    /// but whose tags differ is passed over, both when no window holds the layout and when one
    /// after it does.
    #[test]
    fn a_window_with_the_key_but_another_layout_is_passed_over() {
        let mut a = arena(0x8000);
        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        let mut tags = *a.tags;
        for (i, tag) in tags[16..24].iter_mut().enumerate() {
            let target = Some((Region::PrgRom, (0x4000 + i * GUEST_PAGE_SIZE) as u32));
            *tag = PageMapping { target, access: Access::Read }.tag();
        }
        a.keys.fill(layout_key(&tags));
        let calls = a.remap_count();
        a.map(16, 8, Region::PrgRom, 0x4000, Access::Read).unwrap();
        assert!(a.remap_count() > calls, "no window holds the layout: one is rebuilt");
        assert_eq!(a.read(0x8000), Some(a.region_read(Region::PrgRom, 0x4000)));
        let held = a.window();
        assert_ne!(held, 0, "window 0, with the key and another layout, comes first");

        a.map(16, 8, Region::PrgRom, 0, Access::Read).unwrap();
        a.keys.fill(layout_key(&tags));
        let calls = a.remap_count();
        a.map(16, 8, Region::PrgRom, 0x4000, Access::Read).unwrap();
        assert_eq!((a.window(), a.remap_count()), (held, calls), "the window that holds the layout is taken");
        assert_eq!(a.read(0x8000), Some(a.region_read(Region::PrgRom, 0x4000)));
    }

    #[test]
    fn region_bounds_are_checked() {
        let mut a = arena(0x4000);
        assert!(a.map(16, 16, Region::PrgRom, 0, Access::Read).is_err());
        assert!(a.map(16, 1, Region::PrgRom, 0x100, Access::Read).is_err());
    }
}
