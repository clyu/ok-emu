//! `disasm`: the instructions of a program in a file, or on a disc.

use std::path::Path;

use okps_core::cpu;
use okps_core::exe::Exe;
use okps_emu::{Bios, Config, loading};

use crate::cli::program_on;

/// Where to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// The program's first instruction.
    Entry,
    Addr(u32),
}

/// `entry` or an address in hex.
pub fn parse_start(s: &str) -> Result<Start, String> {
    if s.eq_ignore_ascii_case("entry") {
        return Ok(Start::Entry);
    }
    match u32::from_str_radix(s.trim_start_matches("0x").trim_start_matches('$'), 16) {
        Ok(a) if a & 3 != 0 => Err(format!("{s} is no multiple of 4, where instructions are")),
        Ok(a) => Ok(Start::Addr(a)),
        Err(e) => Err(format!("invalid address '{s}': {e}")),
    }
}

/// The disassembly of `count` instructions from `start`, which may lie in any of the segments.
pub fn lines(program: &Exe, start: Start, count: u32) -> Result<Vec<String>, String> {
    let h = &program.header;
    let start = match start {
        Start::Entry => h.pc,
        Start::Addr(a) => a,
    };
    let word = |addr: u32| {
        let offset = (addr & 0x1FFF_FFFF).checked_sub(h.address & 0x1FFF_FFFF)? as usize;
        Some(u32::from_le_bytes(program.code.get(offset..offset + 4)?.try_into().expect("four bytes")))
    };
    let addrs = (0..count).map(|i| start.wrapping_add(4 * i));
    let out: Vec<String> = addrs
        .map_while(|addr| word(addr).map(|op| format!("{addr:08X}  {op:08X}  {}", cpu::disassemble(addr, op))))
        .collect();
    if out.is_empty() { Err(format!("${start:08X} is not in the program")) } else { Ok(out) }
}

pub fn run(rom: &Path, file: Option<&str>, start: Start, count: u32) -> anyhow::Result<()> {
    let setup = loading::setup(rom, &Config { bios: Bios::Replacement, ..Config::default() })?;
    let on_disc;
    let program = match (&setup.program, setup.discs.first()) {
        (Some(program), _) if file.is_none() => &**program,
        (None, Some(disc)) => {
            on_disc = program_on(disc, file).map_err(anyhow::Error::msg)?.1;
            &on_disc
        }
        (None, None) => anyhow::bail!("there is no program: it is a BIOS"),
        _ => anyhow::bail!("--file is for a disc"),
    };
    for line in lines(program, start, count).map_err(anyhow::Error::msg)? {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use okps_core::exe::Header;

    use super::*;

    #[test]
    fn code_is_found_in_every_segment() {
        let header = Header { pc: 0x8001_0004, address: 0x8001_0000, size: 8, ..Header::default() };
        let code = [0x0000_0000_u32, 0x03E0_0008].iter().flat_map(|w| w.to_le_bytes()).collect();
        let program = Exe { header, code };
        assert_eq!(lines(&program, parse_start("entry").unwrap(), 5).unwrap(), ["80010004  03E00008  jr      ra"]);
        assert_eq!(lines(&program, Start::Addr(0xA001_0000), 9).unwrap().len(), 2);
        assert!(lines(&program, Start::Addr(0x8001_0008), 1).is_err());
        assert_eq!(parse_start("$80010000"), Ok(Start::Addr(0x8001_0000)));
        assert!(parse_start("80010002").is_err());
    }
}
