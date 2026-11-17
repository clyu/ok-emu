//! Virtual-memory primitives for the cores' fastmem arenas and JIT code caches.
//!
//! * [`SharedMemory`]: an anonymous shared memory object (Linux: `memfd`) that can be mapped
//!   at several places at once, so mirrors and dual RW/RX views are coherent by construction.
//! * [`Mapping`]: an owned view of a range of a [`SharedMemory`].
//! * [`Reservation`]: a reserved, initially inaccessible range of address space into which
//!   views can be placed at fixed offsets.
//!
//! Only Linux is implemented today; other targets get a stub whose constructors return
//! [`std::io::ErrorKind::Unsupported`]. A Windows port would use `CreateFileMapping` plus
//! `VirtualAlloc2`/`MapViewOfFile3` placeholders.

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

    #[test]
    fn misaligned_requests_are_rejected() {
        let ps = page_size();
        let mem = SharedMemory::new("ok-vmem-test", ps).unwrap();
        let res = Reservation::new(2 * ps).unwrap();
        assert!(res.map_shared(1, &mem, 0, ps, Prot::Read).is_err());
        assert!(res.map_shared(0, &mem, 0, 3 * ps, Prot::Read).is_err());
    }
}
