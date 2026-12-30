//! Programs in files of their own (PS-X EXE).

use thiserror::Error;

/// Bytes of the header, which is a sector.
pub const HEADER: usize = 0x800;
const MAGIC: &[u8] = b"PS-X EXE";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ExeError {
    #[error("not a PS-X EXE")]
    Magic,
    #[error("the program is cut short: {there} of {size} bytes")]
    Short { there: usize, size: usize },
}

/// Where a program goes and how it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
    pub pc: u32,
    pub gp: u32,
    /// Where the file goes, and its bytes.
    pub address: u32,
    pub size: u32,
    /// What is filled with zeros, and how much.
    pub clear: (u32, u32),
    /// The stack; 0 for the one that is there.
    pub stack: u32,
}

impl Header {
    /// Reads the first sector of a file.
    pub fn parse(file: &[u8]) -> Result<Self, ExeError> {
        if !file.starts_with(MAGIC) {
            return Err(ExeError::Magic);
        }
        Self::of_sector(file)
    }

    /// [`Header::parse`] without a look at whether it is a program, which the kernel does not take.
    pub fn of_sector(file: &[u8]) -> Result<Self, ExeError> {
        if file.len() < HEADER {
            return Err(ExeError::Magic);
        }
        Ok(Self::from_words(|n| u32::from_le_bytes(file[0x10 + 4 * n..][..4].try_into().expect("four bytes"))))
    }

    /// The bytes that are loaded of the program if its file has `there` of them after the header.
    pub fn loaded(&self, there: usize) -> Result<usize, ExeError> {
        let size = self.size as usize;
        // Some files lack the zeros that fill the last sector.
        if there.next_multiple_of(HEADER) < size {
            return Err(ExeError::Short { there, size });
        }
        Ok(size.min(there))
    }

    /// The header by its words from the entry point on, as programs have it in memory.
    pub fn from_words(mut word: impl FnMut(usize) -> u32) -> Self {
        Self {
            pc: word(0),
            gp: word(1),
            address: word(2),
            size: word(3),
            clear: (word(6), word(7)),
            stack: word(8).wrapping_add(word(9)),
        }
    }
}

/// A program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exe {
    pub header: Header,
    pub code: Vec<u8>,
}

impl Exe {
    pub fn parse(file: &[u8]) -> Result<Self, ExeError> {
        let header = Header::parse(file)?;
        let loaded = header.loaded(file.len() - HEADER)?;
        Ok(Self { header, code: file[HEADER..][..loaded].to_vec() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_says_where_a_program_goes() {
        let mut file = vec![0; HEADER + 0x800];
        file[..8].copy_from_slice(MAGIC);
        let words = [0x8001_0004u32, 0, 0x8001_0000, 0x800, 0, 0, 0x8002_0000, 16, 0x801F_FF00, 0xF0];
        for (n, w) in words.iter().enumerate() {
            file[0x10 + 4 * n..][..4].copy_from_slice(&w.to_le_bytes());
        }
        let exe = Exe::parse(&file).unwrap();
        assert_eq!((exe.header.pc, exe.header.clear), (0x8001_0004, (0x8002_0000, 16)));
        assert_eq!((exe.header.stack, exe.code.len()), (0x801F_FFF0, 0x800));
        file.truncate(HEADER + 0x400);
        assert_eq!(Exe::parse(&file).unwrap().code.len(), 0x400);
        file.truncate(HEADER);
        assert_eq!(Exe::parse(&file), Err(ExeError::Short { there: 0, size: 0x800 }));
        assert_eq!(Exe::parse(&[0; 4096]), Err(ExeError::Magic));
    }
}
