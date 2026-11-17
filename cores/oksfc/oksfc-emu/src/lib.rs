//! OK-SFC as the machine that ok-emu's shared code runs ([`machine`]): [`Emulator`] owns a
//! console and the engine that runs its S-CPU, powers it on again with its cartridge, and
//! adds a debugger ([`debug`]). While breakpoints or a trace are on, frames run an
//! instruction at a time in the interpreter; otherwise on the engine at full speed.

pub mod debug;
pub mod engine;
pub mod machine;
pub mod movie;
pub mod work;

use oksfc_core::Snes;
use oksfc_core::arena::Region as Memory;
use oksfc_core::cart::{Cartridge, Region};
use serde::Serialize;
use thiserror::Error;

pub use debug::{BreakInfo, BreakKind, Breakpoint, Debugger};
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

/// How a run ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "stop", rename_all = "snake_case")]
pub enum RunOutcome {
    /// A frame's picture is done.
    Frame,
    /// The instructions asked for ran.
    Stepped,
    /// A breakpoint stopped it: before the instruction at an exec breakpoint, after the one
    /// that made the access of a read or write breakpoint.
    Break(BreakInfo),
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
    pub debugger: Debugger,
    /// What a power cycle builds the console from again.
    cart: Cartridge,
    region: Option<Region>,
}

impl Emulator {
    pub fn new(cart: Cartridge, config: Config) -> Result<Self, EmuError> {
        Ok(Self {
            snes: Snes::new(&cart, config.region)?,
            engine: Engine::new(config.engine),
            debugger: Debugger::default(),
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

    /// Run until the picture of a frame is done, or a breakpoint stops it.
    pub fn run_frame(&mut self) -> RunOutcome {
        if self.debugger.active() {
            return self.run_debug(None);
        }
        self.engine.run_frame(&mut self.snes);
        RunOutcome::Frame
    }

    /// Run `n` instructions in the interpreter (breakpoints stop them).
    pub fn step(&mut self, n: u64) -> RunOutcome {
        self.run_debug(Some(n))
    }

    /// Run until the next instruction is at `addr` (24 bits), a breakpoint stops it, or
    /// `max_frames` frames have passed.
    pub fn run_to(&mut self, addr: u32, max_frames: u64) -> RunOutcome {
        let id = self.debugger.add(BreakKind::Exec, addr, addr, None).expect("a valid breakpoint");
        let mut out = RunOutcome::Frame;
        for _ in 0..max_frames.max(1) {
            out = self.run_debug(None);
            if out != RunOutcome::Frame {
                break;
            }
        }
        self.debugger.remove(id);
        self.debugger.forget_resume();
        out
    }

    /// Run an instruction at a time, checking breakpoints, until the frame's picture is done
    /// or `limit` instructions have run.
    fn run_debug(&mut self, limit: Option<u64>) -> RunOutcome {
        self.snes.bus.frame_done = false;
        let mut done = 0u64;
        loop {
            if let Some(b) = self.debugger.check_exec(&self.snes) {
                return RunOutcome::Break(b);
            }
            if self.debugger.tracing() {
                let line = self.snes.trace_line();
                self.debugger.record(line);
            }
            self.snes.step();
            done += 1;
            if let Some(hit) = self.snes.bus.watch.as_mut().and_then(|w| w.hit.take())
                && let Some(b) = self.debugger.check_access(&self.snes, hit)
            {
                return RunOutcome::Break(b);
            }
            match limit {
                Some(n) if done >= n => return RunOutcome::Stepped,
                None if self.snes.bus.frame_done => {
                    self.snes.bus.sync_apu();
                    return RunOutcome::Frame;
                }
                _ => {}
            }
        }
    }

    /// Add a breakpoint on the 24-bit addresses `start` to `end`.
    pub fn add_breakpoint(
        &mut self,
        kind: BreakKind,
        start: u32,
        end: u32,
        condition: Option<&str>,
    ) -> Result<u32, EmuError> {
        let id = self.debugger.add(kind, start, end, condition).map_err(EmuError::Invalid)?;
        self.sync_watch()?;
        Ok(id)
    }

    pub fn remove_breakpoint(&mut self, id: u32) -> Result<bool, EmuError> {
        let removed = self.debugger.remove(id);
        self.sync_watch()?;
        Ok(removed)
    }

    pub fn set_breakpoint_enabled(&mut self, id: u32, enabled: bool) -> Result<bool, EmuError> {
        let found = self.debugger.set_enabled(id, enabled);
        self.sync_watch()?;
        Ok(found)
    }

    /// Have the bus watch what the read and write breakpoints need.
    fn sync_watch(&mut self) -> Result<(), EmuError> {
        self.snes.bus.set_watch(self.debugger.bus_watch())?;
        self.engine.flush();
        Ok(())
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
        self.sync_watch()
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
