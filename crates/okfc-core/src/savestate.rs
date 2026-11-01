//! Versioned save states.
//!
//! Layout: 8-byte magic, little-endian `u32` format version, then a postcard-encoded
//! `StateV2` record. Derived state (JIT code, arena page tables) is never stored: it is rebuilt
//! from the mapper state after loading.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::apu::Apu;
use crate::arena::Region;
use crate::cpu::Cpu;
use crate::input::Controllers;
use crate::mapper::{MapperError, MapperSnapshot};
use crate::ppu::Ppu;
use crate::sched::Scheduler;
use crate::system::Nes;

const MAGIC: &[u8; 8] = b"OKFCSAVE";
/// Current save state format version.
pub const VERSION: u32 = 2;

/// Save state errors.
#[derive(Debug, Error)]
pub enum SaveStateError {
    #[error("not an OK-FC save state")]
    BadMagic,
    #[error("unsupported save state version {found} (expected {expected})")]
    Version { found: u32, expected: u32 },
    #[error("save state belongs to a different ROM")]
    RomMismatch,
    #[error("corrupt save state: {0}")]
    Decode(#[from] postcard::Error),
    #[error("save state does not fit this console: {0}")]
    Layout(&'static str),
    #[error(transparent)]
    Mapper(#[from] MapperError),
    #[error("failed to rebuild memory mappings: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Serialize, Deserialize)]
struct StateV2 {
    rom_sha1: [u8; 20],
    cpu: Cpu,
    cpu_cycles: u64,
    sched: Scheduler,
    open_bus: u8,
    ram: Vec<u8>,
    prg_ram: Vec<u8>,
    mapper: MapperSnapshot,
    ppu: Ppu,
    apu: Apu,
    pads: Controllers,
}

impl Nes {
    /// Serialize the complete machine state.
    pub fn save_state(&self) -> Vec<u8> {
        let b = &self.bus;
        let state = StateV2 {
            rom_sha1: b.cart_sha1,
            cpu: self.cpu,
            cpu_cycles: b.clock.cpu_cycles,
            sched: b.sched.clone(),
            open_bus: b.open_bus,
            ram: b.arena.region_dump(Region::Ram),
            prg_ram: b.arena.region_dump(Region::PrgRam),
            mapper: b.mapper.snapshot(),
            ppu: b.ppu.clone(),
            apu: b.apu.clone(),
            pads: b.pads.clone(),
        };
        let mut out = Vec::with_capacity(16 * 1024);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        postcard::to_io(&state, &mut out).expect("serializing into a Vec cannot fail");
        out
    }

    /// Restore a state produced by [`Nes::save_state`] for the same ROM.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), SaveStateError> {
        let rest = data.strip_prefix(MAGIC.as_slice()).ok_or(SaveStateError::BadMagic)?;
        let (ver, payload) = rest.split_first_chunk::<4>().ok_or(SaveStateError::BadMagic)?;
        let found = u32::from_le_bytes(*ver);
        if found != VERSION {
            return Err(SaveStateError::Version { found, expected: VERSION });
        }
        let state: StateV2 = postcard::from_bytes(payload)?;
        if state.rom_sha1 != self.bus.cart_sha1 {
            return Err(SaveStateError::RomMismatch);
        }
        let arena = &self.bus.arena;
        if state.ram.len() != arena.region_len(Region::Ram) || state.prg_ram.len() != arena.region_len(Region::PrgRam) {
            return Err(SaveStateError::Layout("RAM sizes differ"));
        }
        if !state.ppu.is_consistent() {
            return Err(SaveStateError::Layout("PPU memory sizes differ"));
        }

        self.bus.mapper.restore(&state.mapper)?;
        let b = &mut self.bus;
        b.arena.region_load(Region::Ram, &state.ram);
        b.arena.region_load(Region::PrgRam, &state.prg_ram);
        b.clock.cpu_cycles = state.cpu_cycles;
        b.sched = state.sched;
        b.open_bus = state.open_bus;
        b.frame_done = false;
        b.ppu = state.ppu;
        b.apu = state.apu;
        b.apu.rebuild_audio();
        b.pads = state.pads;
        b.invalidate_irq_forecast();
        b.refresh_deadline();
        self.cpu = state.cpu;
        self.apply_mappings()?;
        Ok(())
    }
}
