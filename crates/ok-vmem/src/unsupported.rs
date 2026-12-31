//! Placeholder for platforms without a vmem implementation yet (e.g. Windows).
//!
//! Constructors fail with `Unsupported`; the types are uninhabited so the remaining
//! methods can never be reached.

use std::convert::Infallible;
use std::io;

use super::Prot;

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "host-mapped memory is not implemented on this platform")
}

/// Host page size in bytes.
pub fn page_size() -> usize {
    4096
}

pub fn populate<T>(_memory: &mut [T]) -> io::Result<()> {
    Err(unsupported())
}

#[derive(Debug)]
pub struct SharedMemory {
    never: Infallible,
}

impl SharedMemory {
    pub fn new(_name: &str, _len: usize) -> io::Result<Self> {
        Err(unsupported())
    }
    pub fn len(&self) -> usize {
        match self.never {}
    }
    pub fn is_empty(&self) -> bool {
        match self.never {}
    }
    pub fn map(&self, _offset: usize, _len: usize, _prot: Prot) -> io::Result<Mapping> {
        match self.never {}
    }
    pub fn map_near(&self, _near: usize, _offset: usize, _len: usize, _prot: Prot) -> io::Result<Mapping> {
        match self.never {}
    }
}

#[derive(Debug)]
pub struct Mapping {
    never: Infallible,
}

impl Mapping {
    pub fn as_ptr(&self) -> *mut u8 {
        match self.never {}
    }
    pub fn len(&self) -> usize {
        match self.never {}
    }
    pub fn is_empty(&self) -> bool {
        match self.never {}
    }
    pub fn protect(&self, _offset: usize, _len: usize, _prot: Prot) -> io::Result<()> {
        match self.never {}
    }
    pub fn populate(&self, _offset: usize, _len: usize, _write: bool) -> io::Result<()> {
        match self.never {}
    }
}

#[derive(Debug)]
pub struct Reservation {
    never: Infallible,
}

impl Reservation {
    pub fn new(_len: usize) -> io::Result<Self> {
        Err(unsupported())
    }
    pub fn as_ptr(&self) -> *mut u8 {
        match self.never {}
    }
    pub fn len(&self) -> usize {
        match self.never {}
    }
    pub fn is_empty(&self) -> bool {
        match self.never {}
    }
    pub fn map_shared(
        &self,
        _offset: usize,
        _mem: &SharedMemory,
        _mem_offset: usize,
        _len: usize,
        _prot: Prot,
    ) -> io::Result<()> {
        match self.never {}
    }
    pub fn map_inaccessible(&self, _offset: usize, _len: usize) -> io::Result<()> {
        match self.never {}
    }
    pub fn protect(&self, _offset: usize, _len: usize, _prot: Prot) -> io::Result<()> {
        match self.never {}
    }
    pub fn populate(&self, _offset: usize, _len: usize, _write: bool) -> io::Result<()> {
        match self.never {}
    }
}
