//! `disasm`: the instructions in a ROM file, read as the board maps it.

use std::path::Path;

use ok_api::Host;
use oksfc_core::cart::{CartTarget, Cartridge};
use oksfc_core::cpu::disasm::Decoded;
use oksfc_core::cpu::vectors;

use crate::load_cart;

/// Where to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Addr(u32),
    /// The address in a vector of bank $00.
    Vector(u16),
}

/// `--start`: `reset`, `nmi`, `irq` or a 24-bit address in hex.
pub fn parse_start(s: &str) -> Result<Start, String> {
    match s.to_ascii_lowercase().as_str() {
        "reset" => return Ok(Start::Vector(vectors::RESET)),
        "nmi" => return Ok(Start::Vector(vectors::NMI_NATIVE)),
        "irq" => return Ok(Start::Vector(vectors::IRQ_NATIVE)),
        _ => {}
    }
    let digits: String = s.trim_start_matches("0x").trim_start_matches('$').chars().filter(|&c| c != ':').collect();
    match u32::from_str_radix(&digits, 16) {
        Ok(a) if a <= 0xFF_FFFF => Ok(Start::Addr(a)),
        Ok(_) => Err(format!("{s} is not a 24-bit address")),
        Err(e) => Err(format!("invalid address '{s}': {e}")),
    }
}

/// The ROM byte at `addr` of the bus and its offset, if the board puts ROM there.
fn rom_byte(cart: &Cartridge, addr: u32) -> Option<(u8, usize)> {
    match cart.target(addr)? {
        CartTarget::Rom(o) => Some((cart.rom[o], o)),
        CartTarget::Sram(_) | CartTarget::Dsp(_) | CartTarget::Decompressed | CartTarget::Cx4 => None,
    }
}

/// The disassembly of `count` instructions from `start`, starting with the widths given.
pub fn lines(cart: &Cartridge, start: Start, count: usize, mut m8: bool, mut x8: bool) -> Result<Vec<String>, String> {
    let mut addr = match start {
        Start::Addr(a) => a,
        Start::Vector(v) => {
            let byte = |a: u16| rom_byte(cart, u32::from(a)).map(|(b, _)| b);
            match (byte(v), byte(v + 1)) {
                (Some(lo), Some(hi)) => u32::from(u16::from_le_bytes([lo, hi])),
                _ => return Err(format!("the vector at ${v:04X} is not in ROM")),
            }
        }
    };
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let Some((_, offset)) = rom_byte(cart, addr) else {
            if out.is_empty() {
                return Err(format!("${addr:06X} is not ROM"));
            }
            out.push(format!("{:02X}:{:04X}  (not ROM)", addr >> 16, addr & 0xFFFF));
            break;
        };
        let d = Decoded::decode(addr, m8, x8, |a| rom_byte(cart, a).map_or(0, |(b, _)| b));
        let bytes: Vec<String> = d.bytes[..usize::from(d.len)].iter().map(|b| format!("{b:02X}")).collect();
        out.push(format!(
            "{:02X}:{:04X} [{offset:06X}]  {:<12}{}",
            addr >> 16,
            addr & 0xFFFF,
            bytes.join(" "),
            d.text(addr)
        ));
        (m8, x8) = d.widths_after();
        addr = addr & 0xFF_0000 | (addr + u32::from(d.len)) & 0xFFFF;
    }
    Ok(out)
}

pub fn run(rom: &Path, host: &Host<'_>, start: Start, count: usize, m8: bool, x8: bool) -> anyhow::Result<()> {
    let cart = load_cart(rom, host)?;
    for line in lines(&cart, start, count, m8, x8).map_err(anyhow::Error::msg)? {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cart() -> Cartridge {
        let mut rom = vec![0u8; 0x2_0000];
        rom[..8].copy_from_slice(&[0x18, 0xFB, 0xC2, 0x20, 0xA9, 0x34, 0x12, 0x80]);
        let h = 0x7FC0;
        rom[h..h + 21].copy_from_slice(b"OKSFC DISASM TEST    ");
        rom[h + 0x15] = 0x20;
        rom[h + 0x17] = 0x07;
        rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
        rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
        Cartridge::from_bytes(&rom).unwrap()
    }

    #[test]
    fn widths_follow_rep_and_sep() {
        let lines = lines(&cart(), Start::Vector(vectors::RESET), 4, true, true).unwrap();
        assert_eq!(lines[0], "00:8000 [000000]  18          CLC");
        assert_eq!(lines[2], "00:8002 [000002]  C2 20       REP #$20");
        assert_eq!(lines[3], "00:8004 [000004]  A9 34 12    LDA #$1234");
        assert!(super::lines(&cart(), Start::Addr(0x7E_0000), 1, true, true).is_err());
        assert_eq!(parse_start("80:8000"), Ok(Start::Addr(0x80_8000)));
    }
}
