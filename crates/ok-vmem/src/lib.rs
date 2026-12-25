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
pub use linux::{Mapping, Reservation, SharedMemory, page_size};

#[cfg(not(target_os = "linux"))]
mod unsupported;
#[cfg(not(target_os = "linux"))]
pub use unsupported::{Mapping, Reservation, SharedMemory, page_size};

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

    #[test]
    fn misaligned_requests_are_rejected() {
        let ps = page_size();
        let mem = SharedMemory::new("ok-vmem-test", ps).unwrap();
        let res = Reservation::new(2 * ps).unwrap();
        assert!(res.map_shared(1, &mem, 0, ps, Prot::Read).is_err());
        assert!(res.map_shared(0, &mem, 0, 3 * ps, Prot::Read).is_err());
    }
}
