//! The console: the S-CPU's processor and everything on its bus.

use thiserror::Error;

use crate::bus::SysBus;
use crate::cart::{Cartridge, Region};
use crate::cpu::Cpu;
use crate::cpu::disasm::Decoded;

/// What keeps a console from being built.
#[derive(Debug, Error)]
pub enum SnesError {
    #[error("cannot map the console's memory: {0}")]
    Memory(#[from] std::io::Error),
}

/// A SNES with a cartridge in it.
#[derive(Debug)]
pub struct Snes {
    pub cpu: Cpu,
    pub bus: SysBus,
    /// The SHA-1 of the cartridge's ROM, which save states name.
    pub rom_sha1: [u8; 20],
}

impl Snes {
    /// Power the console on with `cart`, with the timing of `region` (by default the one the
    /// cartridge's header asks for).
    pub fn new(cart: &Cartridge, region: Option<Region>) -> Result<Self, SnesError> {
        let bus = SysBus::new(cart, region.unwrap_or_else(|| cart.region()))?;
        let mut snes = Self { cpu: Cpu::default(), bus, rom_sha1: cart.sha1 };
        snes.cpu.reset(&mut snes.bus);
        Ok(snes)
    }

    /// Press the reset button.
    pub fn reset(&mut self) {
        self.bus.reset();
        self.cpu.reset(&mut self.bus);
    }

    /// What the controllers in the two ports hold (see [`crate::io::buttons`]).
    pub fn set_pads(&mut self, pads: [u16; 2]) {
        self.bus.pads = pads;
    }

    /// Run one instruction (or take an interrupt). A processor that waits for an interrupt
    /// (WAI) or has stopped (STP) idles up to the cycle in which the next event comes.
    pub fn step(&mut self) {
        let c = &self.cpu;
        if c.stopped || c.waiting && c.pending.is_none() {
            self.bus.skip_idle(c.stopped);
        }
        self.cpu.step(&mut self.bus);
    }

    /// A line of a trace: the next instruction, the registers and where the picture is (the
    /// line and the master cycle in it).
    ///
    /// `00:8000  A9 12     LDA #$12        A:0000 X:0000 Y:0000 S:01FF D:0000 DB:00 P:nvMXdIzc E V:  0 H:  186`
    pub fn trace_line(&self) -> String {
        let c = &self.cpu;
        let pc = c.pc24();
        let d = Decoded::decode(pc, c.m8(), c.x8(), |a| self.bus.peek(a));
        let bytes: Vec<String> = d.bytes[..usize::from(d.len)].iter().map(|b| format!("{b:02X}")).collect();
        let flags: String = "nvmxdizc"
            .chars()
            .enumerate()
            .map(|(i, f)| if c.p & 0x80 >> i != 0 { f.to_ascii_uppercase() } else { f })
            .collect();
        format!(
            "{:02X}:{:04X}  {:<12}{:<16}A:{:04X} X:{:04X} Y:{:04X} S:{:04X} D:{:04X} DB:{:02X} P:{flags} {} V:{:>3} H:{:>4}",
            c.pb,
            c.pc,
            bytes.join(" "),
            d.text(pc),
            c.a,
            c.x,
            c.y,
            c.s,
            c.d,
            c.db,
            if c.e { 'E' } else { 'N' },
            self.bus.v,
            self.bus.hcycle()
        )
    }

    /// Run until the picture of a frame is done.
    pub fn run_frame(&mut self) {
        self.bus.frame_done = false;
        while !self.bus.frame_done {
            self.step();
        }
        self.bus.sync_apu();
    }
}
