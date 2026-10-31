//! Versioned save states.
//!
//! Layout: 8-byte magic, little-endian `u32` format version, then a postcard-encoded
//! `StateV1` record. Derived state (JIT code, arena page tables) is never stored: it is rebuilt
//! from the mapper state after loading.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arena::Region;
use crate::cpu::Cpu;
use crate::mapper::{MapperError, MapperSnapshot};
use crate::sched::Scheduler;
use crate::system::Nes;

const MAGIC: &[u8; 8] = b"OKFCSAVE";
/// Current save state format version.
pub const VERSION: u32 = 1;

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
struct StateV1 {
    rom_sha1: [u8; 20],
    cpu: Cpu,
    cpu_cycles: u64,
    sched: Scheduler,
    open_bus: u8,
    frame: u64,
    ram: Vec<u8>,
    prg_ram: Vec<u8>,
    mapper: MapperSnapshot,
}

impl Nes {
    /// Serialize the complete machine state.
    pub fn save_state(&self) -> Vec<u8> {
        let b = &self.bus;
        let state = StateV1 {
            rom_sha1: b.cart_sha1,
            cpu: self.cpu,
            cpu_cycles: b.clock.cpu_cycles,
            sched: b.sched.clone(),
            open_bus: b.open_bus,
            frame: b.frame,
            ram: b.arena.region_dump(Region::Ram),
            prg_ram: b.arena.region_dump(Region::PrgRam),
            mapper: b.mapper.snapshot(),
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
        let state: StateV1 = postcard::from_bytes(payload)?;
        if state.rom_sha1 != self.bus.cart_sha1 {
            return Err(SaveStateError::RomMismatch);
        }
        let arena = &self.bus.arena;
        if state.ram.len() != arena.region_len(Region::Ram) || state.prg_ram.len() != arena.region_len(Region::PrgRam) {
            return Err(SaveStateError::Layout("RAM sizes differ"));
        }

        self.bus.mapper.restore(&state.mapper)?;
        let b = &mut self.bus;
        b.arena.region_load(Region::Ram, &state.ram);
        b.arena.region_load(Region::PrgRam, &state.prg_ram);
        b.clock.cpu_cycles = state.cpu_cycles;
        b.sched = state.sched;
        b.open_bus = state.open_bus;
        b.frame = state.frame;
        b.frame_done = false;
        b.refresh_deadline();
        self.cpu = state.cpu;
        self.apply_mappings()?;
        Ok(())
    }
}
