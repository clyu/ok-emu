//! OK-SFC as the machine that ok-emu's shared code runs ([`machine`]): [`Emulator`] owns a
//! console and the engine that runs its S-CPU, and powers it on again with its cartridge.

pub mod engine;
pub mod machine;
pub mod movie;
pub mod work;

use oksfc_core::Snes;
use oksfc_core::arena::Region as Memory;
use oksfc_core::cart::{Cartridge, Region};
use thiserror::Error;

pub use engine::{Engine, EngineKind};
pub use machine::{SnesShared, Stop};

/// What goes wrong.
#[derive(Debug, Error)]
pub enum EmuError {
    #[error(transparent)]
    Snes(#[from] oksfc_core::SnesError),
    #[error(transparent)]
    State(#[from] oksfc_core::savestate::SaveStateError),
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// How to build a console, besides its cartridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Config {
    pub engine: EngineKind,
    /// The console's region; by default the one the cartridge's header names.
    pub region: Option<Region>,
}

/// A console with its engine.
#[derive(Debug)]
pub struct Emulator {
    pub snes: Snes,
    engine: Engine,
    /// What a power cycle builds the console from again.
    cart: Cartridge,
    region: Option<Region>,
}

impl Emulator {
    pub fn new(cart: Cartridge, config: Config) -> Result<Self, EmuError> {
        Ok(Self {
            snes: Snes::new(&cart, config.region)?,
            engine: Engine::new(config.engine),
            cart,
            region: config.region,
        })
    }

    pub fn cartridge(&self) -> &Cartridge {
        &self.cart
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Run until the picture of a frame is done.
    pub fn run_frame(&mut self) {
        self.engine.run_frame(&mut self.snes);
    }

    /// Press the reset button.
    pub fn reset(&mut self) {
        self.snes.reset();
    }

    /// Switch the console off and on: everything starts over but what the battery keeps.
    pub fn power_cycle(&mut self) -> Result<(), EmuError> {
        let battery = self.battery();
        self.snes = Snes::new(&self.cart, self.region)?;
        self.load_battery(&battery);
        self.engine.flush();
        Ok(())
    }

    pub fn save_state(&self) -> Vec<u8> {
        self.snes.save_state()
    }

    pub fn load_state(&mut self, data: &[u8]) -> Result<(), EmuError> {
        self.snes.load_state(data)?;
        self.engine.flush();
        Ok(())
    }

    /// The SRAM, if a battery keeps it.
    pub fn battery(&self) -> Vec<u8> {
        if self.cart.header.battery { self.snes.bus.arena.region(Memory::Sram).to_vec() } else { Vec::new() }
    }

    /// Restore the SRAM that a battery keeps, as far as `data` fits it.
    pub fn load_battery(&mut self, data: &[u8]) {
        if !self.cart.header.battery {
            return;
        }
        let sram = self.snes.bus.arena.region_mut(Memory::Sram);
        let n = sram.len().min(data.len());
        sram[..n].copy_from_slice(&data[..n]);
    }
}
