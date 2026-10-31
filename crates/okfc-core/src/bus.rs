//! Minimal reference bus: 2 KiB RAM, 8 KiB PRG-RAM and NROM-style PRG-ROM, no PPU/APU.
//!
//! Used for CPU validation (nestest) and as a simple reference in differential tests.
//! The full system bus with the host-mapped fastmem arena lives elsewhere.

use crate::cart::Cartridge;
use crate::cpu::CpuBus;

/// A flat, side-effect-free bus with a cycle counter.
#[derive(Debug, Clone)]
pub struct SimpleBus {
    ram: Box<[u8; 0x800]>,
    prg_ram: Box<[u8; 0x2000]>,
    prg_rom: Box<[u8]>,
    /// Last value seen on the data bus (returned for unmapped reads).
    open_bus: u8,
    /// Number of CPU cycles (bus accesses) performed so far.
    pub cycles: u64,
}

impl SimpleBus {
    /// Build a bus around a cartridge's PRG-ROM (mirrored across $8000–$FFFF).
    pub fn new(cart: &Cartridge) -> Self {
        Self::with_prg(cart.prg_rom.clone())
    }

    /// Build a bus around raw PRG-ROM bytes. `prg` must be a non-empty power-of-two size.
    pub fn with_prg(prg: Box<[u8]>) -> Self {
        assert!(!prg.is_empty() && prg.len().is_power_of_two() && prg.len() <= 0x8000);
        Self { ram: Box::new([0; 0x800]), prg_ram: Box::new([0; 0x2000]), prg_rom: prg, open_bus: 0, cycles: 0 }
    }

    /// PPU position `(scanline, dot)` derived from the cycle counter, assuming the PPU
    /// started at scanline 0, dot 0 together with the CPU and rendering is disabled.
    pub fn ppu_position(&self) -> (u32, u32) {
        let dots = self.cycles * 3;
        (((dots / 341) % 262) as u32, (dots % 341) as u32)
    }

    fn mapped(&self, addr: u16) -> Option<u8> {
        match addr {
            0x0000..=0x1FFF => Some(self.ram[usize::from(addr & 0x07FF)]),
            0x6000..=0x7FFF => Some(self.prg_ram[usize::from(addr & 0x1FFF)]),
            0x8000..=0xFFFF => Some(self.prg_rom[usize::from(addr & 0x7FFF) & (self.prg_rom.len() - 1)]),
            _ => None,
        }
    }
}

impl CpuBus for SimpleBus {
    fn read(&mut self, addr: u16) -> u8 {
        self.cycles += 1;
        let v = self.mapped(addr).unwrap_or(self.open_bus);
        self.open_bus = v;
        v
    }

    fn write(&mut self, addr: u16, value: u8) {
        self.cycles += 1;
        self.open_bus = value;
        match addr {
            0x0000..=0x1FFF => self.ram[usize::from(addr & 0x07FF)] = value,
            0x6000..=0x7FFF => self.prg_ram[usize::from(addr & 0x1FFF)] = value,
            _ => {}
        }
    }

    fn peek(&self, addr: u16) -> u8 {
        // Registers are shown as $FF, matching the Nintendulator log of nestest.
        self.mapped(addr).unwrap_or(0xFF)
    }
}
