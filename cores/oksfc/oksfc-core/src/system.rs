//! The console: the S-CPU's processor and everything on its bus.

use thiserror::Error;

use crate::bus::SysBus;
use crate::cart::{Cartridge, Region};
use crate::cpu::Cpu;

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

    /// Run one instruction (or take an interrupt, or a cycle while the processor waits).
    pub fn step(&mut self) {
        self.cpu.step(&mut self.bus);
    }

    /// Run until the picture of a frame is done.
    pub fn run_frame(&mut self) {
        self.bus.frame_done = false;
        while !self.bus.frame_done {
            self.cpu.step(&mut self.bus);
        }
        self.bus.sync_apu();
    }
}
