//! Virtual-memory primitives for the cores' fastmem arenas and JIT code caches.
//!
//! * [`SharedMemory`]: an anonymous shared memory object (Linux: `memfd`) that can be mapped
//!   at several places at once, so mirrors and dual RW/RX views are coherent by construction.
//! * [`Mapping`]: an owned view of a range of a [`SharedMemory`].
//! * [`Reservation`]: a reserved, initially inaccessible range of address space into which
//!   views can be placed at fixed offsets.
//! * [`arena`]: the memories of a guest with 24-bit addresses, laid out in host memory.
//!
//! Only Linux is implemented today; other targets get a stub whose constructors return
//! [`std::io::ErrorKind::Unsupported`]. A Windows port would use `CreateFileMapping` plus
//! `VirtualAlloc2`/`MapViewOfFile3` placeholders.

pub mod arena;

// Cargo looks for `.cargo/config.toml` from the directory it runs in, and says nothing when it
// finds none: a program elsewhere that uses the cores would build without the flags for the
// CPU and run slower than ok-emu does. The check is here as every core uses this crate.
const _: () = assert!(
    option_env!("OK_EMU_CARGO_CONFIG").is_some(),
    concat!(
        "cargo has not read ok-emu's .cargo/config.toml, whose flags its speed rests on: ",
        "run cargo in ok-emu's repository (`--manifest-path` names a package elsewhere), or as `cargo --config ",
        env!("CARGO_MANIFEST_DIR"),
        "/../../.cargo/config.toml`"
    )
);

/// Page protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Prot {
    None,
    Read,
    ReadWrite,
    ReadExec,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Mapping, Reservation, SharedMemory, page_size, populate};

#[cfg(not(target_os = "linux"))]
mod unsupported;
#[cfg(not(target_os = "linux"))]
pub use unsupported::{Mapping, Reservation, SharedMemory, page_size, populate};

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn double_mapping_is_coherent() {
        let ps = page_size();
        let mem = SharedMemory::new("ok-vmem-test", ps).unwrap();
        let res = Reservation::new(4 * ps).unwrap();
        res.map_shared(0, &mem, 0, ps, Prot::ReadWrite).unwrap();
        res.map_shared(2 * ps, &mem, 0, ps, Prot::Read).unwrap();
        let rw = mem.map(0, ps, Prot::ReadWrite).unwrap();
        // SAFETY: offsets are inside mapped, accessible pages of the reservation / mapping.
        unsafe {
            res.as_ptr().add(5).write(0xA5);
            assert_eq!(res.as_ptr().add(2 * ps + 5).read(), 0xA5);
            assert_eq!(rw.as_ptr().add(5).read(), 0xA5);
            rw.as_ptr().add(7).write(0x5A);
            assert_eq!(res.as_ptr().add(7).read(), 0x5A);
        }
        res.protect(0, ps, Prot::Read).unwrap();
        res.map_inaccessible(0, ps).unwrap();
    }

    #[test]
    fn mappings_near_the_program_are_in_its_4_gb() {
        let ps = page_size();
        let near = mappings_near_the_program_are_in_its_4_gb as fn() as usize;
        let mem = SharedMemory::new("ok-vmem-test", 2 * ps).unwrap();
        let anywhere = mem.map(ps, ps, Prot::Read).unwrap();
        let maps: Vec<_> = (0..20).map(|_| mem.map_near(near, ps, ps, Prot::ReadWrite).unwrap()).collect();
        for (n, map) in maps.iter().enumerate() {
            let at = map.as_ptr().addr();
            assert_eq!((at >> 32, map.len()), (near >> 32, ps), "{at:#x} is not near {near:#x}");
            // SAFETY: the bytes are inside the mappings.
            unsafe {
                map.as_ptr().add(n).write(n as u8 + 1);
                assert_eq!(anywhere.as_ptr().add(n).read(), n as u8 + 1);
            }
        }
        // Wherever the program lies in them.
        for within in [0, (2 << 30) - 1, 2 << 30, u32::MAX as usize] {
            // No program is here: the kernel gives addresses from the end of the 47 bits down.
            let near = (0x1234 << 32) + within;
            let at = mem.map_near(near, 0, ps, Prot::Read).unwrap().as_ptr().addr();
            assert_eq!(at >> 32, 0x1234, "{at:#x} is not near {near:#x}");
            assert!(at.abs_diff(near) >= 1 << 30, "{at:#x} is where the heap after {near:#x} grows");
        }
    }

    #[test]
    fn mappings_without_room_near_are_elsewhere() {
        let near = 0x2345 << 32;
        let mem = SharedMemory::new("ok-vmem-test", 2 << 30).unwrap();
        let maps = [(); 3].map(|()| mem.map_near(near, 0, 600 << 20, Prot::Read).unwrap().as_ptr().addr() >> 32);
        assert_eq!(maps, [0x2345; 3], "the first is unmapped before the next");
        let maps = [(); 3].map(|()| mem.map_near(near, 0, 600 << 20, Prot::Read).unwrap());
        assert_eq!(maps.each_ref().map(|m| m.as_ptr().addr() >> 32 == 0x2345), [true, false, false]);
        let large = mem.map_near(near, 0, 2 << 30, Prot::Read).unwrap();
        assert_ne!(large.as_ptr().addr() >> 32, 0x2345);
        assert!(mem.map_near(near, 0, 0, Prot::Read).is_err());
        assert!(mem.map_near(near, 0, 3 << 30, Prot::Read).is_err());
    }

    /// Whether each page of `map` is in memory.
    fn resident(map: &Mapping) -> Vec<bool> {
        let mut pages = vec![0u8; map.len() / page_size()];
        // SAFETY: `pages` has a byte for each page of the mapping.
        let r = unsafe { libc::mincore(map.as_ptr().cast(), map.len(), pages.as_mut_ptr()) };
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
        pages.iter().map(|p| p & 1 != 0).collect()
    }

    #[test]
    fn populated_pages_are_in_memory_and_keep_their_bytes() {
        let ps = page_size();
        let mem = SharedMemory::new("ok-vmem-test", 4 * ps).unwrap();
        let (rw, rx) = (mem.map(0, 4 * ps, Prot::ReadWrite).unwrap(), mem.map(0, 4 * ps, Prot::ReadExec).unwrap());
        // SAFETY: the byte is inside the mapping.
        unsafe { rw.as_ptr().write(0xA5) };
        if let Err(e) = rw.populate(0, 2 * ps, true) {
            eprintln!("skipping: the kernel does not populate pages ({e})");
            return;
        }
        rx.populate(0, 2 * ps, false).unwrap();
        assert_eq!(resident(&rx)[..2], [true, true]);
        // SAFETY: the bytes are inside the mapping.
        assert_eq!(unsafe { [rx.as_ptr().read(), rx.as_ptr().add(ps).read()] }, [0xA5, 0]);
        assert!(rw.populate(0, 5 * ps, true).is_err());
        assert!(rw.populate(1, ps, true).is_err());
    }

    /// The faults of this thread that pages were mapped for.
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
    fn populated_memory_does_not_fault() {
        const PAGES: usize = 1000;
        let ps = page_size();
        let mem = SharedMemory::new("ok-vmem-test", PAGES * ps).unwrap();
        let space = Reservation::new((PAGES + 2) * ps).unwrap();
        space.map_shared(ps, &mem, 0, PAGES * ps, Prot::ReadWrite).unwrap();
        // SAFETY: the view stays mapped, and nothing else uses it.
        let view = unsafe { std::slice::from_raw_parts_mut(space.as_ptr().add(ps), PAGES * ps) };
        let mut vec = vec![0u8; PAGES * ps];
        let write = |memory: &mut [u8]| {
            let before = faults();
            memory.iter_mut().step_by(ps).for_each(|byte| *byte = std::hint::black_box(1));
            faults() - before
        };
        if let Err(e) = space.populate(ps, PAGES * ps, true) {
            eprintln!("skipping: the kernel does not populate pages ({e})");
            return;
        }
        // Neither starts nor ends with a page.
        populate(&mut vec[1..PAGES * ps - 1]).unwrap();
        populate::<u64>(&mut []).unwrap();
        let faults = [write(view), write(&mut vec)];
        assert!(faults.iter().all(|&n| n < 100), "{faults:?}");
        // The last byte of a page and the first of the next, which not even a page of 2 MiB has both.
        let mut vec = vec![0u8; PAGES * ps];
        let start = vec.as_ptr().addr();
        let page = (start + ps).next_multiple_of(2 << 20) - start;
        populate(&mut vec[page - 1..=page]).unwrap();
        assert_eq!(write(&mut vec[page - ps..page + ps]), 0);
        assert!(space.populate(ps, (PAGES + 2) * ps, true).is_err());
        assert!(space.populate(ps, ps + 1, true).is_err());
        assert!(space.populate(0, ps, true).is_err(), "nothing is mapped there");
    }

    #[test]
    fn misaligned_requests_are_rejected() {
        let ps = page_size();
        let mem = SharedMemory::new("ok-vmem-test", ps).unwrap();
        let res = Reservation::new(2 * ps).unwrap();
        assert!(res.map_shared(1, &mem, 0, ps, Prot::Read).is_err());
        assert!(res.map_shared(0, &mem, 0, 3 * ps, Prot::Read).is_err());
    }
}
