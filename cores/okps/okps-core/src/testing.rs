//! What the tests share: discs for those of all crates, and random numbers.

/// An image of a disc with these files, at most one directory deep, in sectors of 2048 bytes.
pub fn iso(files: &[(&str, &[u8])]) -> Vec<u8> {
    const SECTOR: usize = 2048;
    let record = |name: &[u8], sector: usize, size: usize, is_directory: bool| {
        let len = (33 + name.len()).next_multiple_of(2);
        let mut r = vec![0; len];
        r[0] = len as u8;
        r[2..6].copy_from_slice(&(sector as u32).to_le_bytes());
        r[6..10].copy_from_slice(&(sector as u32).to_be_bytes());
        r[10..14].copy_from_slice(&(size as u32).to_le_bytes());
        r[14..18].copy_from_slice(&(size as u32).to_be_bytes());
        r[25] = if is_directory { 2 } else { 0 };
        r[32] = name.len() as u8;
        r[33..33 + name.len()].copy_from_slice(name);
        r
    };
    let mut directories: Vec<&str> = files.iter().filter_map(|(name, _)| Some(name.split_once('/')?.0)).collect();
    directories.dedup();
    let mut next = 20 + directories.len();
    let mut root = [record(&[0], 18, SECTOR, true), record(&[1], 18, SECTOR, true)].concat();
    let mut inner = vec![Vec::new(); directories.len()];
    let mut contents = Vec::new();
    for (name, data) in files {
        let (dir, base) = name.split_once('/').map_or((None, *name), |(d, b)| (Some(d), b));
        let entry = record(format!("{base};1").as_bytes(), next, data.len(), false);
        match dir.and_then(|d| directories.iter().position(|&x| x == d)) {
            Some(i) => inner[i].extend(entry),
            None => root.extend(entry),
        }
        contents.push((next, *data));
        next += data.len().div_ceil(SECTOR);
    }
    for (i, name) in directories.iter().enumerate() {
        root.extend(record(name.as_bytes(), 20 + i, SECTOR, true));
    }
    let mut image = vec![0; next * SECTOR];
    let mut put = |sector: usize, data: &[u8]| image[sector * SECTOR..][..data.len()].copy_from_slice(data);
    put(16, b"\x01CD001\x01");
    put(17, b"\xFFCD001\x01");
    put(18, &root);
    for (i, data) in inner.iter().enumerate() {
        put(20 + i, data);
    }
    for (sector, data) in contents {
        put(sector, data);
    }
    let root = record(&[0], 18, SECTOR, true);
    image[16 * SECTOR + 156..][..root.len()].copy_from_slice(&root);
    image
}

/// Random numbers: xorshift64*.
#[cfg(test)]
pub(crate) struct Rng(pub u64);

#[cfg(test)]
impl Rng {
    pub fn next(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
    }
}
