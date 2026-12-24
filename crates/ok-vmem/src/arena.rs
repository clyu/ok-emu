//! A fastmem arena: a 24-bit guest address space laid out in host memory, so that an
//! interpreter and code that a JIT compiles reach its memories with a plain load or store at
//! `base + address`.
//!
//! The memories, the regions `R` of a core, live in one shared memory object, which is mapped in
//! 4 KiB pages at their addresses (a memory that appears at several addresses is mapped at each
//! of them), read-only or read-write. Pages of anything else, such as registers and open bus, are
//! inaccessible: the interpreter sees them marked in [`Arena::attr`] and goes the slow way, and
//! compiled code faults on them. The first 64 KiB of the space are mapped again after its 16 MiB,
//! where an access that starts below the end and runs past it, or an indexed address past it,
//! wraps.
//!
//! A guest whose registers hold addresses of 32 bits, of which the upper 8 are not connected, takes
//! an arena made by [`Arena::wide`]: there the whole space appears a second time, where the upper
//! 8 are all 1, and with any others the addresses reach nothing. So do those that an access
//! computes as twice a register that has the address rotated right by 1 when that is odd, for a
//! guest that does not access words there: compiled code finds both out by faulting. A negative
//! displacement in the access would bring an odd address back below 4 GiB, so it has to be added
//! before the rotation.
//!
//! Pages may change as the core has them mapped otherwise ([`Arena::map`]) or sends their
//! accesses the slow way ([`Arena::set_slow`]); a page's tag ([`Arena::tag`]) changes with it, so
//! that code compiled from what it showed is no longer used.

use std::io;

use crate::{Mapping, Prot, Reservation, SharedMemory};

/// Bits of the page within the address.
pub const PAGE_SHIFT: u32 = 12;
pub const PAGE_SIZE: usize = 1 << PAGE_SHIFT;
/// Pages of the 24-bit address space.
pub const PAGES: usize = 1 << (24 - PAGE_SHIFT);
/// Pages mapped: the space and its first 64 KiB again.
const MAPPED_PAGES: usize = PAGES + 0x1_0000 / PAGE_SIZE;

/// Where the space starts a second time in an arena made by [`Arena::wide`].
const UPPER: usize = 0xFF00_0000;
/// How far below its base and beyond twice 4 GiB such an arena still reaches nothing, which is
/// more than a displacement of 16 bits adds.
const GUARD: usize = 0x1_0000;

/// The page can be read with a plain load.
pub const ATTR_READ: u8 = 1;
/// The page can be written with a plain store.
pub const ATTR_WRITE: u8 = 2;

/// A memory of the arena: the regions of a core are numbered from 0 on.
pub trait Region: Copy + std::fmt::Debug + PartialEq {
    /// Its number, below 15.
    fn index(self) -> usize;
}

/// What a page of the address space shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Page<R> {
    /// The memory and the offset in it of the page's first byte; none for the slow way.
    pub target: Option<(R, usize)>,
    pub writable: bool,
    /// Taken the slow way although it is memory (a watchpoint, a frozen value).
    pub slow: bool,
}

impl<R: Region> Page<R> {
    const SLOW: Self = Self { target: None, writable: false, slow: false };

    fn attr(self) -> u8 {
        match self.target {
            Some(_) if !self.slow => ATTR_READ | if self.writable { ATTR_WRITE } else { 0 },
            _ => 0,
        }
    }

    /// A number that differs for every mapping and access of a page.
    fn tag(self) -> u32 {
        let (region, offset) = self.target.map_or((0, 0), |(r, o)| (r.index() as u32 + 1, (o / PAGE_SIZE) as u32));
        // 4 bits of region, 20 of page, the rest of the access.
        region | offset << 4 | u32::from(self.attr()) << 28
    }
}

/// The memories, `N` of them, and their mapping.
#[derive(Debug)]
pub struct Arena<R, const N: usize> {
    _mem: SharedMemory,
    /// All the memories, mapped read-write, for the slow way and the debugger.
    backing: Mapping,
    space: Reservation,
    /// The offset of guest address 0 in `space`, and its host address.
    start: usize,
    base: usize,
    /// The space appears a second time at [`UPPER`].
    wide: bool,
    offsets: [usize; N],
    sizes: [usize; N],
    pages: Box<[Page<R>]>,
    attrs: Box<[u8]>,
    tags: Box<[u32]>,
}

impl<R: Region, const N: usize> Arena<R, N> {
    /// An arena of regions of `sizes` bytes, by their numbers, none of it mapped in the space.
    /// `name` names its memory object.
    pub fn new(name: &str, sizes: [usize; N]) -> io::Result<Self> {
        Self::with(name, sizes, false)
    }

    /// An arena as [`Arena::new`] makes it, for addresses in registers of 32 bits: the documentation
    /// of this module says how.
    pub fn wide(name: &str, sizes: [usize; N]) -> io::Result<Self> {
        Self::with(name, sizes, true)
    }

    fn with(name: &str, sizes: [usize; N], wide: bool) -> io::Result<Self> {
        assert!(N < 15, "a tag has 4 bits for the region");
        let mut offsets = [0; N];
        let mut total = 0;
        for (offset, size) in offsets.iter_mut().zip(sizes) {
            *offset = total;
            total += size.next_multiple_of(PAGE_SIZE);
        }
        let mem = SharedMemory::new(name, total)?;
        let backing = mem.map(0, total, Prot::ReadWrite)?;
        let (start, length) = if wide { (GUARD, (2 << 32) + 2 * GUARD) } else { (0, MAPPED_PAGES * PAGE_SIZE) };
        let space = Reservation::new(length)?;
        let mut arena = Self {
            _mem: mem,
            backing,
            base: space.as_ptr() as usize + start,
            space,
            start,
            wide,
            offsets,
            sizes,
            pages: vec![Page::SLOW; MAPPED_PAGES].into_boxed_slice(),
            attrs: vec![0; MAPPED_PAGES].into_boxed_slice(),
            tags: vec![0; MAPPED_PAGES].into_boxed_slice(),
        };
        for p in 0..MAPPED_PAGES {
            arena.tags[p] = Page::<R>::SLOW.tag();
        }
        Ok(arena)
    }

    /// Show `page` of the address space as `target`; `None` sends its accesses the slow way.
    pub fn map(&mut self, page: usize, target: Option<(R, usize)>, writable: bool) -> io::Result<()> {
        self.map_run(page, 1, target, writable)
    }

    /// Show the `count` pages from `first` on as the pages of `target` that follow each other
    /// from its offset on (`None` sends their accesses the slow way), a mapping for each run of
    /// pages that go the slow way or not: a mapping a page made a game that switches banks of
    /// ROM four times a frame (Star Ocean) spend half of its time in the kernel.
    pub fn map_run(
        &mut self,
        first: usize,
        count: usize,
        target: Option<(R, usize)>,
        writable: bool,
    ) -> io::Result<()> {
        if let Some((region, offset)) = target {
            assert!(
                offset.is_multiple_of(PAGE_SIZE)
                    && offset + count * PAGE_SIZE <= self.sizes[region.index()].next_multiple_of(PAGE_SIZE)
            );
        }
        let mut i = 0;
        while i < count {
            let slow = self.pages[first + i].slow;
            let n = (i..count).take_while(|&j| self.pages[first + j].slow == slow).count();
            let p = Page { target: target.map(|(r, o)| (r, o + i * PAGE_SIZE)), writable, slow };
            self.set(first + i, n, p)?;
            // The start again after the end.
            let mirrored = (MAPPED_PAGES - PAGES).saturating_sub(first + i).min(n);
            if mirrored > 0 {
                self.set(PAGES + first + i, mirrored, p)?;
            }
            i += n;
        }
        Ok(())
    }

    /// Send the accesses to `page` the slow way even if it is memory, or not.
    pub fn set_slow(&mut self, page: usize, slow: bool) -> io::Result<()> {
        let p = Page { slow, ..self.pages[page] };
        self.set(page, 1, p)?;
        if page < MAPPED_PAGES - PAGES {
            self.set(PAGES + page, 1, p)?;
        }
        Ok(())
    }

    /// Put aside the `count` pages from `first` on, which are to show other memory: until they
    /// are mapped to it, or taken back with `aside` false, their accesses go the slow way and
    /// [`Arena::resolve`] tells nothing of them. The host's mapping stays as it is, which costs
    /// no call to the kernel but leaves compiled code to reach what they showed: none may run
    /// meanwhile.
    pub fn put_aside(&mut self, first: usize, count: usize, aside: bool) {
        for page in first..first + count {
            self.attrs[page] = if aside { 0 } else { self.pages[page].attr() };
        }
    }

    /// Map the `n` pages from `page` on with one call to the kernel: the first as `p` shows,
    /// and each of the others as the page of its memory that follows the last one's.
    fn set(&mut self, page: usize, n: usize, p: Page<R>) -> io::Result<()> {
        let (at, len) = (self.start + page * PAGE_SIZE, n * PAGE_SIZE);
        let upper = (self.wide && page < PAGES).then_some(at + UPPER);
        for at in [Some(at), upper].into_iter().flatten() {
            match p.target {
                Some((region, offset)) if !p.slow => {
                    let prot = if p.writable { Prot::ReadWrite } else { Prot::Read };
                    self.space.map_shared(at, &self._mem, self.offsets[region.index()] + offset, len, prot)?;
                }
                _ => self.space.map_inaccessible(at, len)?,
            }
        }
        for i in 0..n {
            let q = Page { target: p.target.map(|(r, o)| (r, o + i * PAGE_SIZE)), ..p };
            self.pages[page + i] = q;
            self.attrs[page + i] = q.attr();
            self.tags[page + i] = q.tag();
        }
        Ok(())
    }

    /// What `page` shows, or showed last if it is put aside.
    pub fn page(&self, page: usize) -> Page<R> {
        self.pages[page]
    }

    /// Host address of guest address 0.
    #[inline(always)]
    pub fn base(&self) -> *mut u8 {
        self.base as *mut u8
    }

    /// [`ATTR_READ`] and [`ATTR_WRITE`] of the page of `addr`.
    #[inline(always)]
    pub fn attr(&self, addr: u32) -> u8 {
        self.attrs[(addr >> PAGE_SHIFT) as usize]
    }

    pub fn attrs_ptr(&self) -> *const u8 {
        self.attrs.as_ptr()
    }

    /// The tag of a page: it changes whenever what the page maps, or how, does.
    pub fn tag(&self, page: usize) -> u32 {
        self.tags[page]
    }

    pub fn tags_ptr(&self) -> *const u32 {
        self.tags.as_ptr()
    }

    /// Read `addr` if its page can be read with a plain load.
    #[inline(always)]
    pub fn read(&self, addr: u32) -> Option<u8> {
        // SAFETY: a page with ATTR_READ is mapped readable; `addr` is below 2^24.
        (self.attr(addr) & ATTR_READ != 0).then(|| unsafe { self.base().add(addr as usize).read() })
    }

    /// The bytes from `addr` to the end of its page, if that can be read with plain loads.
    pub fn read_page_from(&self, addr: u32) -> Option<&[u8]> {
        let len = PAGE_SIZE - (addr as usize & (PAGE_SIZE - 1));
        // SAFETY: a page with ATTR_READ is mapped readable, whole, and `addr` is below 2^24; the
        // guest's views of memory are only written through `&mut self`, which the slice keeps out.
        (self.attr(addr) & ATTR_READ != 0)
            .then(|| unsafe { std::slice::from_raw_parts(self.base().add(addr as usize), len) })
    }

    /// Write `addr` if its page can be written with a plain store.
    #[inline(always)]
    pub fn write(&mut self, addr: u32, value: u8) -> bool {
        let ok = self.attr(addr) & ATTR_WRITE != 0;
        if ok {
            // SAFETY: a page with ATTR_WRITE is mapped writable; `addr` is below 2^24.
            unsafe { self.base().add(addr as usize).write(value) };
        }
        ok
    }

    /// The memory and offset that `addr` shows, whichever way it goes; none if its page is put
    /// aside ([`Arena::put_aside`]).
    pub fn resolve(&self, addr: u32) -> Option<(R, usize)> {
        let page = (addr >> PAGE_SHIFT) as usize;
        let shown = self.pages[page];
        let (region, offset) = shown.target.filter(|_| self.attrs[page] == shown.attr())?;
        Some((region, offset + (addr as usize & (PAGE_SIZE - 1))))
    }

    pub fn region_len(&self, region: R) -> usize {
        self.sizes[region.index()]
    }

    pub fn region(&self, region: R) -> &[u8] {
        let i = region.index();
        // SAFETY: the backing mapping holds every region at its offset.
        unsafe { std::slice::from_raw_parts(self.backing.as_ptr().add(self.offsets[i]), self.sizes[i]) }
    }

    pub fn region_mut(&mut self, region: R) -> &mut [u8] {
        let i = region.index();
        // SAFETY: as above, and `&mut self` keeps others from the slice; the guest's views of
        // the same memory are only used through `self` too.
        unsafe { std::slice::from_raw_parts_mut(self.backing.as_ptr().add(self.offsets[i]), self.sizes[i]) }
    }

    /// The memory of `read` to read and that of `write`, another, to write at once.
    pub fn region_and_region_mut(&mut self, read: R, write: R) -> (&[u8], &mut [u8]) {
        let (read, write) = (read.index(), write.index());
        assert_ne!(read, write);
        let base = self.backing.as_ptr();
        // SAFETY: as in `region_mut`; two regions lie apart in the backing mapping.
        unsafe {
            (
                std::slice::from_raw_parts(base.add(self.offsets[read]), self.sizes[read]),
                std::slice::from_raw_parts_mut(base.add(self.offsets[write]), self.sizes[write]),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Mem {
        Wram,
        Rom,
    }

    impl Region for Mem {
        fn index(self) -> usize {
            self as usize
        }
    }

    /// 128 KiB of RAM and 32 KiB of ROM.
    fn arena() -> Arena<Mem, 2> {
        Arena::new("ok-vmem-test", [0x2_0000, 0x8000]).unwrap()
    }

    #[test]
    fn pages_show_their_memory_at_every_address() {
        let mut a = arena();
        a.region_mut(Mem::Rom)[0x1234] = 0x42;
        a.map(0x008, Some((Mem::Rom, 0x1000)), false).unwrap();
        a.map(0x7E0, Some((Mem::Wram, 0)), true).unwrap();
        a.map(0x000, Some((Mem::Wram, 0)), true).unwrap();
        assert_eq!(a.read(0x00_8234), Some(0x42));
        assert!(!a.write(0x00_8234, 1), "ROM is read-only");
        assert!(a.write(0x7E_0010, 0x99));
        assert_eq!(a.read(0x00_0010), Some(0x99), "a mirror shows the same memory");
        assert_eq!(a.region(Mem::Wram)[0x10], 0x99);
        assert_eq!(a.read(0x00_2100), None, "unmapped");
        assert_eq!(a.resolve(0x7E_0FFF), Some((Mem::Wram, 0xFFF)));
        // SAFETY: the start is mapped again past the end.
        assert_eq!(unsafe { a.base().add(0x100_0010).read() }, 0x99);
    }

    #[test]
    fn a_wide_arena_shows_the_space_again_at_its_upper_end() {
        let mut a = Arena::wide("ok-vmem-test", [0x2_0000, 0x8000]).unwrap();
        a.map(0xFF0, Some((Mem::Wram, 0)), true).unwrap();
        a.map(0x000, Some((Mem::Rom, 0)), false).unwrap();
        a.region_mut(Mem::Rom)[5] = 7;
        assert!(a.write(0xFF_0010, 0x99));
        // SAFETY: the pages are mapped at both places.
        unsafe {
            assert_eq!(a.base().add(0xFFFF_0010).read(), 0x99);
            assert_eq!((a.base().add(5).read(), a.base().add(0xFF00_0005).read()), (7, 7));
        }
    }

    #[test]
    fn tags_change_with_the_mapping_and_come_back() {
        let mut a = arena();
        a.map(0x7E0, Some((Mem::Wram, 0)), true).unwrap();
        let tag = a.tag(0x7E0);
        a.set_slow(0x7E0, true).unwrap();
        assert_ne!(a.tag(0x7E0), tag);
        assert_eq!(a.read(0x7E_0000), None);
        a.set_slow(0x7E0, false).unwrap();
        assert_eq!(a.tag(0x7E0), tag);
        a.map(0x7E0, Some((Mem::Wram, PAGE_SIZE)), true).unwrap();
        assert_ne!(a.tag(0x7E0), tag);
    }

    #[test]
    fn pages_put_aside_show_nothing_until_they_are_mapped_or_taken_back() {
        let mut a = arena();
        a.region_mut(Mem::Rom)[0x1234] = 0x42;
        a.map_run(0xC00, 2, Some((Mem::Rom, 0)), false).unwrap();
        let tag = a.tag(0xC01);
        a.put_aside(0xC00, 2, true);
        assert_eq!((a.read(0xC0_1234), a.resolve(0xC0_1234)), (None, None));
        a.put_aside(0xC00, 2, false);
        assert_eq!((a.read(0xC0_1234), a.resolve(0xC0_1234)), (Some(0x42), Some((Mem::Rom, 0x1234))));
        assert_eq!(a.tag(0xC01), tag, "as it was mapped");
        a.put_aside(0xC00, 2, true);
        a.map(0xC00, Some((Mem::Rom, PAGE_SIZE)), false).unwrap();
        assert_eq!(a.read(0xC0_0234), Some(0x42), "mapped to other memory");
        assert_eq!(a.read(0xC0_1234), None);
    }

    #[test]
    fn a_run_maps_the_pages_that_follow_and_keeps_slow_ones_slow() {
        let mut a = arena();
        for (i, b) in a.region_mut(Mem::Rom).chunks_mut(PAGE_SIZE).enumerate() {
            b.fill(i as u8);
        }
        a.map(0x00E, Some((Mem::Rom, 0)), false).unwrap();
        a.set_slow(0x00F, true).unwrap();
        let slow_tag = a.tag(0x00F);
        a.map_run(0x00E, 4, Some((Mem::Rom, 2 * PAGE_SIZE)), false).unwrap();
        assert_eq!(a.read(0x00_E010), Some(2));
        assert_eq!(a.read(0x00_F010), None, "a watched page stays slow");
        assert_eq!(a.resolve(0x00_F010), Some((Mem::Rom, 3 * PAGE_SIZE + 0x10)));
        assert_ne!(a.tag(0x00F), slow_tag, "its tag follows its new target");
        assert_eq!(a.read(0x01_0010), Some(4));
        assert_eq!(a.read(0x01_1010), Some(5));
        a.set_slow(0x00F, false).unwrap();
        assert_eq!(a.read(0x00_F010), Some(3));
        // SAFETY: the start is mapped again past the end.
        let again = unsafe { [a.base().add(0x100_E010).read(), a.base().add(0x100_F010).read()] };
        assert_eq!(again, [2, 3], "the first pages again");
        let mut b = arena();
        for p in 0..4 {
            b.map(0x00E + p, Some((Mem::Rom, (2 + p) * PAGE_SIZE)), false).unwrap();
        }
        assert!((0x00E..0x012).all(|p| b.tag(p) == a.tag(p)), "tags as if mapped a page at a time");
    }

    #[test]
    fn a_region_is_read_while_another_is_written() {
        let mut a = arena();
        a.region_mut(Mem::Rom)[3] = 7;
        let (rom, wram) = a.region_and_region_mut(Mem::Rom, Mem::Wram);
        wram[1] = rom[3];
        assert_eq!((a.region(Mem::Wram)[1], a.region(Mem::Wram).len(), a.region_len(Mem::Rom)), (7, 0x2_0000, 0x8000));
    }
}
