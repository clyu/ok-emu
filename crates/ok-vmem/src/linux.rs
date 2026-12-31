//! Linux implementation: `memfd_create` + `mmap(MAP_FIXED)` + `mprotect`.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::OnceLock;

use super::Prot;

fn prot_bits(p: Prot) -> libc::c_int {
    match p {
        Prot::None => libc::PROT_NONE,
        Prot::Read => libc::PROT_READ,
        Prot::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
        Prot::ReadExec => libc::PROT_READ | libc::PROT_EXEC,
    }
}

/// Host page size in bytes.
pub fn page_size() -> usize {
    static PAGE: OnceLock<usize> = OnceLock::new();
    *PAGE.get_or_init(|| {
        // SAFETY: sysconf has no preconditions.
        let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(v).ok().filter(|&p| p.is_power_of_two()).unwrap_or(4096)
    })
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn check_range(offset: usize, len: usize, total: usize) -> io::Result<()> {
    let ps = page_size();
    if !offset.is_multiple_of(ps) || !len.is_multiple_of(ps) || len == 0 {
        return Err(invalid("offset/length must be non-zero multiples of the page size"));
    }
    if offset.checked_add(len).is_none_or(|end| end > total) {
        return Err(invalid("range exceeds the object"));
    }
    Ok(())
}

/// [`Mapping::populate`] for the `len` bytes from `ptr` on, which are whole pages.
fn populate_pages(ptr: *mut u8, len: usize, write: bool) -> io::Result<()> {
    let advice = if write { libc::MADV_POPULATE_WRITE } else { libc::MADV_POPULATE_READ };
    // SAFETY: the bytes of the pages stay as they are, and the kernel checks that they are mapped.
    let r = unsafe { libc::madvise(ptr.cast(), len, advice) };
    if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// [`Mapping::populate`] for the pages of `memory`, to write: the allocator gives large ones as the kernel does,
/// which has a page ready once it is written to.
pub fn populate<T>(memory: &mut [T]) -> io::Result<()> {
    let len = size_of_val(memory);
    if len == 0 {
        // It is nowhere.
        return Ok(());
    }
    let start = memory.as_mut_ptr().cast::<u8>();
    let before = start.addr() % page_size();
    populate_pages(start.wrapping_sub(before), (before + len).next_multiple_of(page_size()), true)
}

/// Anonymous shared memory object backed by a memfd.
#[derive(Debug)]
pub struct SharedMemory {
    fd: OwnedFd,
    len: usize,
}

impl SharedMemory {
    /// Create a zero-filled object of `len` bytes (must be a multiple of the page size).
    pub fn new(name: &str, len: usize) -> io::Result<Self> {
        if len == 0 || !len.is_multiple_of(page_size()) {
            return Err(invalid("shared memory size must be a non-zero multiple of the page size"));
        }
        let cname = CString::new(name).map_err(|_| invalid("name contains NUL"))?;
        // SAFETY: cname is a valid NUL-terminated string.
        let raw = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw is a freshly created, owned file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let size = libc::off_t::try_from(len).map_err(|_| invalid("size too large"))?;
        // SAFETY: fd is a valid memfd.
        if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, len })
    }

    /// Size in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Always false (zero-sized objects cannot be created).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Map `len` bytes starting at `offset` anywhere in the address space.
    pub fn map(&self, offset: usize, len: usize, prot: Prot) -> io::Result<Mapping> {
        self.map_at(None, offset, len, prot)
    }

    /// [`SharedMemory::map`] to addresses whose upper 32 bits are those of `near`, an address in the program, or
    /// anywhere if there is no room.
    pub fn map_near(&self, near: usize, offset: usize, len: usize, prot: Prot) -> io::Result<Mapping> {
        const GB: usize = 1 << 30;
        check_range(offset, len, self.len)?;
        // The quarter of these 4 GB that is far from the program and from its heap, which grows after it.
        let within = near % (4 * GB);
        let quarter = near - within + if within < 2 * GB { 3 * GB } else { 0 };
        let step = len.next_multiple_of(2 << 20);
        (0..GB / step)
            .find_map(|n| self.map_at(Some(quarter + n * step), offset, len, prot).ok())
            .map_or_else(|| self.map(offset, len, prot), Ok)
    }

    /// Maps to `address`, a multiple of the page size, unless something is there. Before Linux 4.17, the kernel
    /// may choose another one then, as it does without an address.
    fn map_at(&self, address: Option<usize>, offset: usize, len: usize, prot: Prot) -> io::Result<Mapping> {
        check_range(offset, len, self.len)?;
        let fixed = if address.is_some() { libc::MAP_FIXED_NOREPLACE } else { 0 };
        // SAFETY: arguments were validated, and nothing that is mapped is replaced.
        let p = unsafe {
            libc::mmap(
                std::ptr::without_provenance_mut(address.unwrap_or(0)),
                len,
                prot_bits(prot),
                libc::MAP_SHARED | fixed,
                self.fd.as_raw_fd(),
                offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mapping { ptr: NonNull::new(p.cast()).expect("mmap returned null"), len })
    }
}

/// An owned view of a shared memory object; unmapped on drop.
#[derive(Debug)]
pub struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: a Mapping exclusively owns its address range; the raw pointer is only an address.
unsafe impl Send for Mapping {}

impl Mapping {
    /// Start of the view.
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Length of the view in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Always false.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Change the protection of a page-aligned sub-range.
    pub fn protect(&self, offset: usize, len: usize, prot: Prot) -> io::Result<()> {
        check_range(offset, len, self.len)?;
        // SAFETY: the range lies inside this mapping.
        let r = unsafe { libc::mprotect(self.ptr.as_ptr().add(offset).cast(), len, prot_bits(prot)) };
        if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Have the pages of a page-aligned sub-range ready to read, or to write too, which the first
    /// access to each would otherwise fault in. Fails before Linux 5.14, which has no call for it.
    pub fn populate(&self, offset: usize, len: usize, write: bool) -> io::Result<()> {
        check_range(offset, len, self.len)?;
        // SAFETY: the range lies inside this mapping.
        populate_pages(unsafe { self.ptr.as_ptr().add(offset) }, len, write)
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: ptr/len describe a mapping created by mmap and owned by self.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

/// A reserved range of address space (initially `PROT_NONE`) into which shared memory
/// views can be placed at fixed offsets.
#[derive(Debug)]
pub struct Reservation {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: a Reservation exclusively owns its address range.
unsafe impl Send for Reservation {}

impl Reservation {
    /// Reserve `len` bytes (multiple of the page size) of inaccessible address space.
    pub fn new(len: usize) -> io::Result<Self> {
        if len == 0 || !len.is_multiple_of(page_size()) {
            return Err(invalid("reservation size must be a non-zero multiple of the page size"));
        }
        // SAFETY: anonymous PROT_NONE mapping at a kernel-chosen address.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { ptr: NonNull::new(p.cast()).expect("mmap returned null"), len })
    }

    /// Start of the reservation.
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Always false.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Place a view of `mem[mem_offset..mem_offset+len]` at `offset`, replacing whatever was
    /// mapped there.
    pub fn map_shared(
        &self,
        offset: usize,
        mem: &SharedMemory,
        mem_offset: usize,
        len: usize,
        prot: Prot,
    ) -> io::Result<()> {
        check_range(offset, len, self.len)?;
        check_range(mem_offset, len, mem.len)?;
        // SAFETY: the target range lies inside this reservation, which we own; MAP_FIXED
        // atomically replaces the previous mapping of that range.
        let p = unsafe {
            libc::mmap(
                self.ptr.as_ptr().add(offset).cast(),
                len,
                prot_bits(prot),
                libc::MAP_SHARED | libc::MAP_FIXED,
                mem.fd.as_raw_fd(),
                mem_offset as libc::off_t,
            )
        };
        if p == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Replace a range with inaccessible anonymous memory.
    pub fn map_inaccessible(&self, offset: usize, len: usize) -> io::Result<()> {
        check_range(offset, len, self.len)?;
        // SAFETY: as in `map_shared`.
        let p = unsafe {
            libc::mmap(
                self.ptr.as_ptr().add(offset).cast(),
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Change the protection of a range without changing what is mapped there.
    pub fn protect(&self, offset: usize, len: usize, prot: Prot) -> io::Result<()> {
        check_range(offset, len, self.len)?;
        // SAFETY: the range lies inside this reservation.
        let r = unsafe { libc::mprotect(self.ptr.as_ptr().add(offset).cast(), len, prot_bits(prot)) };
        if r != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// [`Mapping::populate`] for a view that is mapped there.
    pub fn populate(&self, offset: usize, len: usize, write: bool) -> io::Result<()> {
        check_range(offset, len, self.len)?;
        // SAFETY: the range lies inside this reservation.
        populate_pages(unsafe { self.ptr.as_ptr().add(offset) }, len, write)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // SAFETY: ptr/len describe the reservation created in `new`; all views inside it are
        // released together with it.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}
