//! Executable memory: one memfd mapped twice (RW for writing and patching, RX for running),
//! so code can be patched — even from a signal handler — without `mprotect` and without ever
//! having a writable+executable mapping.

use std::io;
use std::ops::Range;

use ok_vmem::{Mapping, Prot, SharedMemory, page_size};

#[derive(Debug)]
pub struct CodeMemory {
    _mem: SharedMemory,
    rw: Mapping,
    rx: Mapping,
    len: usize,
    cursor: usize,
}

impl CodeMemory {
    /// `len` bytes, rounded up to whole pages, of shared memory named `name` (as `/proc` shows
    /// it).
    pub fn new(name: &str, len: usize) -> io::Result<Self> {
        let len = len.div_ceil(page_size()) * page_size();
        let mem = SharedMemory::new(name, len)?;
        let rw = mem.map(0, len, Prot::ReadWrite)?;
        // The code calls the program's functions, and these call it. Where the two were not in the same 4 GB, as
        // the kernel has it, the CPU (Comet Lake) predicted 6% more branches of a game wrong.
        let rx = mem.map_near(Self::new as fn(&str, usize) -> _ as usize, 0, len, Prot::ReadExec)?;
        Ok(Self { _mem: mem, rw, rx, len, cursor: 0 })
    }

    /// Have the pages of `range` ready, as far as there is memory: the first code written to each,
    /// and the first of it to run, would otherwise wait for the kernel to map the page, which takes
    /// it several times as long for one page as for each of many. Where the kernel cannot, they do.
    pub fn populate(&self, range: Range<usize>) {
        let page = |at: usize| at.min(self.len).next_multiple_of(page_size());
        let (from, len) = (page(range.start), page(range.end).saturating_sub(page(range.start)));
        let _ = self.rw.populate(from, len, true).and_then(|()| self.rx.populate(from, len, false));
    }

    /// Executable address of offset 0.
    pub fn rx_base(&self) -> usize {
        self.rx.as_ptr() as usize
    }

    /// Writable address of offset 0.
    pub fn rw_base(&self) -> usize {
        self.rw.as_ptr() as usize
    }

    /// Bytes of code it holds, used or not.
    pub fn size(&self) -> usize {
        self.len
    }

    /// Next free offset.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Executable address of the next free byte.
    pub fn next_rx(&self) -> usize {
        self.rx_base() + self.cursor
    }

    /// Bytes left.
    pub fn remaining(&self) -> usize {
        self.len - self.cursor
    }

    /// Append code assembled for address [`CodeMemory::next_rx`]; returns its offset.
    pub fn append(&mut self, code: &[u8]) -> Option<usize> {
        if code.len() > self.remaining() {
            return None;
        }
        let off = self.cursor;
        // SAFETY: the range was bounds-checked against the RW mapping.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), (self.rw_base() + off) as *mut u8, code.len()) };
        self.cursor = (off + code.len()).next_multiple_of(16);
        self.cursor = self.cursor.min(self.len);
        Some(off)
    }

    /// Discard everything after `offset`.
    pub fn truncate(&mut self, offset: usize) {
        self.cursor = offset;
    }

    /// Overwrite bytes at an offset (code patching).
    pub fn patch(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= self.len);
        // SAFETY: bounds-checked; writes go through the RW view of the same memory.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (self.rw_base() + offset) as *mut u8, bytes.len()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_near_the_program() {
        // As many as the consoles with the most processors have, twice.
        let codes = [(); 4].map(|()| CodeMemory::new("ok-jit-x64-test", 32 << 20).unwrap());
        let program = code_is_near_the_program as fn() as usize;
        assert_eq!(codes.each_ref().map(|code| code.rx_base() >> 32), [program >> 32; 4]);
    }
}
