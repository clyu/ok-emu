//! `disasm`: the 68000's instructions in a ROM file.

use std::path::Path;

use okmd_core::cart::Cartridge;
use okmd_core::m68k;

use crate::load_cart;

/// Where to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Addr(u32),
    /// The address in the vector there.
    Vector(usize),
}

/// `--start`: `reset`, `hint`, `vint` or an address in hex.
pub fn parse_start(s: &str) -> Result<Start, String> {
    match s.to_ascii_lowercase().as_str() {
        "reset" => return Ok(Start::Vector(0x04)),
        "hint" => return Ok(Start::Vector(0x70)),
        "vint" => return Ok(Start::Vector(0x78)),
        _ => {}
    }
    match u32::from_str_radix(s.trim_start_matches("0x").trim_start_matches('$'), 16) {
        Ok(a) if a > 0xFF_FFFF => Err(format!("{s} is not a 24-bit address")),
        Ok(a) if a & 1 != 0 => Err(format!("{s} is odd, where no instruction is")),
        Ok(a) => Ok(Start::Addr(a)),
        Err(e) => Err(format!("invalid address '{s}': {e}")),
    }
}

/// The disassembly of `count` instructions from `start`.
pub fn lines(cart: &Cartridge, start: Start, count: usize) -> Result<Vec<String>, String> {
    let word = |a: u32| {
        let bytes = cart.rom.get(a as usize..a as usize + 2)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    };
    let mut addr = match start {
        Start::Addr(a) => a,
        Start::Vector(v) => u32::from_be_bytes(cart.rom[v..v + 4].try_into().expect("four bytes")) & 0xFF_FFFE,
    };
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        if word(addr).is_none() {
            if out.is_empty() {
                return Err(format!("${addr:06X} is not in the ROM"));
            }
            break;
        }
        let (text, length) = m68k::disassemble(addr, &mut |a| word(a).unwrap_or(0));
        let words: Vec<String> = (0..length / 2).map(|i| format!("{:04X}", word(addr + 2 * i).unwrap_or(0))).collect();
        out.push(format!("{addr:06X}  {:<26}{text}", words.join(" ")));
        addr += length;
    }
    Ok(out)
}

pub fn run(rom: &Path, start: Start, count: usize) -> anyhow::Result<()> {
    let cart = load_cart(rom)?;
    for line in lines(&cart, start, count).map_err(anyhow::Error::msg)? {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vector_leads_to_code() {
        let mut rom = vec![0; 0x208];
        rom[4..8].copy_from_slice(&[0, 0, 2, 0]);
        rom[0x200..].copy_from_slice(&[0x33, 0xFC, 0x81, 0x74, 0x00, 0xC0, 0x00, 0x04]);
        let cart = Cartridge::parse(&rom).unwrap();
        let lines = lines(&cart, parse_start("reset").unwrap(), 5).unwrap();
        assert_eq!(lines, ["000200  33FC 8174 00C0 0004       move.w #$8174,($C00004).l"]);
        assert!(super::lines(&cart, Start::Addr(0x400), 1).is_err());
        assert_eq!(parse_start("$FF0000"), Ok(Start::Addr(0xFF_0000)));
    }
}
