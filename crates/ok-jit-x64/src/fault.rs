//! SIGSEGV handling for fastmem accesses (Linux, x86-64).
//!
//! Every access that may hit a protected guest page is emitted as a 5-byte instruction (a
//! "site") with a matching thunk in the block's cold section. When a site faults, the handler
//! finds it in the owning code cache's [`FaultTable`], rewrites it into `jmp thunk` through
//! the cache's RW view, and resumes execution at the thunk. The thunk re-checks the page
//! attributes and either performs the access or exits to the interpreter. Later executions of
//! the site jump to the thunk directly.
//!
//! The handler is async-signal-safe: no allocation, no locks. Code caches register their
//! executable range in a fixed-size, lock-free registry; faults outside every registered range
//! are forwarded to the previously installed handler (Rust's stack-overflow detection, a
//! debugger, or the default action).

use std::ffi::c_void;
use std::sync::Once;
use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};

/// A backpatchable fastmem access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// Offset of the 5-byte site from the cache base.
    pub site: u32,
    /// Offset of its thunk from the cache base.
    pub thunk: u32,
}

/// Fault sites of one code cache, by the part of the cache that they lie in, and sorted by offset
/// in each. A cache that is only ever emptied as a whole is one part.
#[derive(Debug)]
pub struct FaultTable {
    rx_base: usize,
    rw_base: usize,
    parts: Box<[Vec<Site>]>,
    /// Log2 of a part's size.
    shift: u32,
    faults: AtomicU64,
}

impl FaultTable {
    pub fn new(rx_base: usize, rw_base: usize) -> Self {
        Self::with_parts(rx_base, rw_base, 1, u32::BITS - 1)
    }

    /// For a cache of `parts` parts of `1 << shift` bytes each, which are emptied one at a time.
    pub fn with_parts(rx_base: usize, rw_base: usize, parts: usize, shift: u32) -> Self {
        Self { rx_base, rw_base, parts: vec![Vec::new(); parts].into(), shift, faults: AtomicU64::new(0) }
    }

    /// Record a site. The sites of a part must be added in increasing offset order (code is
    /// appended to it, so this holds naturally).
    pub fn push(&mut self, site: Site) {
        let part = &mut self.parts[(site.site >> self.shift) as usize];
        debug_assert!(part.last().is_none_or(|s| s.site < site.site));
        part.push(site);
    }

    /// Drop sites at or after `offset` (after a cache truncation) or all of them.
    pub fn truncate(&mut self, offset: u32) {
        let first = (offset >> self.shift) as usize;
        let keep = self.parts[first].partition_point(|s| s.site < offset);
        self.parts[first].truncate(keep);
        self.parts[first + 1..].iter_mut().for_each(Vec::clear);
    }

    /// Drop the sites of a part, which gets other code.
    pub fn clear(&mut self, part: usize) {
        self.parts[part].clear();
    }

    pub fn faults(&self) -> u64 {
        self.faults.load(Ordering::Relaxed)
    }

    /// Patch the site at `rip` and return the thunk address, if `rip` is a known site.
    fn handle(&self, rip: usize) -> Option<usize> {
        let off = u32::try_from(rip.checked_sub(self.rx_base)?).ok()?;
        let part = self.parts.get((off >> self.shift) as usize)?;
        let s = part[part.binary_search_by_key(&off, |s| s.site).ok()?];
        let rel = (i64::from(s.thunk) - (i64::from(s.site) + 5)) as i32;
        let mut jmp = [0xE9u8, 0, 0, 0, 0];
        jmp[1..].copy_from_slice(&rel.to_le_bytes());
        // SAFETY: the site lies inside the cache's RW view; the faulting thread is the only one
        // executing this cache and it is suspended in this handler.
        unsafe { std::ptr::copy_nonoverlapping(jmp.as_ptr(), (self.rw_base + s.site as usize) as *mut u8, 5) };
        self.faults.fetch_add(1, Ordering::Relaxed);
        Some(self.rx_base + s.thunk as usize)
    }
}

// ---------------------------------------------------------------------------- registry

const SLOTS: usize = 64;

struct Slot {
    start: AtomicUsize,
    end: AtomicUsize,
    table: AtomicPtr<FaultTable>,
}

#[allow(clippy::declare_interior_mutable_const)]
const EMPTY_SLOT: Slot =
    Slot { start: AtomicUsize::new(0), end: AtomicUsize::new(0), table: AtomicPtr::new(std::ptr::null_mut()) };
static REGISTRY: [Slot; SLOTS] = [EMPTY_SLOT; SLOTS];

/// Keeps a code cache registered with the fault handler; unregisters on drop.
#[derive(Debug)]
pub struct Registration {
    slot: usize,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let s = &REGISTRY[self.slot];
        s.end.store(0, Ordering::Release);
        s.table.store(std::ptr::null_mut(), Ordering::Release);
        s.start.store(0, Ordering::Release);
    }
}

/// Register the executable range `[start, end)` whose faults `table` resolves.
///
/// The range must stay mapped, and the table at the same address, until the registration is
/// dropped: the handler takes every fault in the range for the table's.
pub fn register(start: usize, end: usize, table: *const FaultTable) -> Option<Registration> {
    install();
    for (i, s) in REGISTRY.iter().enumerate() {
        // Claim a free slot by setting `start` first; publish `end`/`table` before readers can
        // match (they require `start <= rip < end`, and `end` is still 0).
        if s.start.compare_exchange(0, start, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            s.table.store(table.cast_mut(), Ordering::Release);
            s.end.store(end, Ordering::Release);
            return Some(Registration { slot: i });
        }
    }
    None
}

// ---------------------------------------------------------------------------- handler

static INSTALL: Once = Once::new();
static OLD_ACTION: AtomicPtr<libc::sigaction> = AtomicPtr::new(std::ptr::null_mut());

fn install() {
    INSTALL.call_once(|| {
        // SAFETY: plain sigaction setup; the previous action is leaked so the handler can
        // chain to it for the lifetime of the process.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_segv as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            let old = Box::into_raw(Box::new(std::mem::zeroed::<libc::sigaction>()));
            if libc::sigaction(libc::SIGSEGV, &sa, old) == 0 {
                OLD_ACTION.store(old, Ordering::Release);
            }
        }
    });
}

unsafe extern "C" fn on_segv(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut c_void) {
    // SAFETY: the kernel passes a valid ucontext for SA_SIGINFO handlers.
    let uc = unsafe { &mut *(uctx as *mut libc::ucontext_t) };
    let rip = uc.uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
    for s in REGISTRY.iter() {
        let start = s.start.load(Ordering::Acquire);
        if start == 0 || rip < start || rip >= s.end.load(Ordering::Acquire) {
            continue;
        }
        let table = s.table.load(Ordering::Acquire);
        if table.is_null() {
            break;
        }
        // SAFETY: the range matched, so this is the cache of the faulting thread, which cannot
        // be dropped or mutated while that thread is inside generated code.
        if let Some(thunk) = unsafe { (*table).handle(rip) } {
            uc.uc_mcontext.gregs[libc::REG_RIP as usize] = thunk as libc::greg_t;
            return;
        }
        break;
    }
    // SAFETY: forwarding to the previous handler with the original arguments.
    unsafe { chain(sig, info, uctx) };
}

unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut c_void) {
    let old = OLD_ACTION.load(Ordering::Acquire);
    // SAFETY: `old` was written by `install` and is never freed.
    unsafe {
        if old.is_null() || (*old).sa_sigaction == libc::SIG_DFL || (*old).sa_sigaction == libc::SIG_IGN {
            // Restore the default action and return: the faulting instruction re-executes and
            // the process terminates with the usual SIGSEGV.
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigaction(sig, &dfl, std::ptr::null_mut());
        } else if (*old).sa_flags & libc::SA_SIGINFO != 0 {
            let f: unsafe extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut c_void) =
                std::mem::transmute((*old).sa_sigaction);
            f(sig, info, uctx);
        } else {
            let f: unsafe extern "C" fn(libc::c_int) = std::mem::transmute((*old).sa_sigaction);
            f(sig);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sites that a fault there finds, by their thunks.
    fn found(table: &FaultTable, sites: &[u32]) -> Vec<Option<usize>> {
        sites.iter().map(|&site| table.handle(table.rx_base + site as usize)).collect()
    }

    #[test]
    fn sites_are_found_in_the_part_that_has_them() {
        let mut code = vec![0u8; 0x400];
        let (rx, rw) = (0x10_0000, code.as_mut_ptr() as usize);
        let mut table = FaultTable::with_parts(rx, rw, 4, 8);
        // The last part gets its code before the second.
        for site in [0x10, 0xF0, 0x200, 0x300, 0x3F0, 0x100, 0x180] {
            table.push(Site { site, thunk: site + 8 });
        }
        let sites = [0x10, 0xF0, 0x100, 0x180, 0x200, 0x300, 0x3F0];
        let thunk = |site: u32| Some(rx + site as usize + 8);
        assert_eq!(found(&table, &sites), sites.map(thunk));
        assert_eq!(code[0x300..0x305], [0xE9, 3, 0, 0, 0], "it jumps to its thunk from then on");
        assert_eq!(found(&table, &[0x11, 0x2FF, 0x400]), [None; 3]);
        assert_eq!(table.handle(rx - 1), None);
        // A part gets other code, with sites before those that it had.
        table.clear(1);
        table.push(Site { site: 0x108, thunk: 0x110 });
        assert_eq!(
            found(&table, &[0xF0, 0x100, 0x108, 0x180, 0x200]),
            [thunk(0xF0), None, thunk(0x108), None, thunk(0x200)]
        );
        table.truncate(0xF0);
        assert_eq!(found(&table, &sites), [thunk(0x10), None, None, None, None, None, None]);
        assert_eq!(table.faults(), 7 + 3 + 1);
    }

    #[test]
    fn a_cache_that_is_emptied_as_a_whole_is_one_part() {
        let mut code = vec![0u8; 0x100];
        let mut table = FaultTable::new(0x10_0000, code.as_mut_ptr() as usize);
        [0x10, 0x20, 0x30].iter().for_each(|&site| table.push(Site { site, thunk: site + 8 }));
        table.truncate(0x20);
        assert_eq!(found(&table, &[0x10, 0x20, 0x30]), [Some(0x10_0018), None, None]);
    }
}
