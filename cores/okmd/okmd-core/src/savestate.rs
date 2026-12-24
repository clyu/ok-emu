//! Save states.
//!
//! Layout: an 8-byte magic, the format's version as a little-endian `u32`, then the console's
//! state as postcard encodes it, without what the cartridge gives.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arena::Region;
use crate::bus::Board;
use crate::cart;
use crate::io::Io;
use crate::m68k;
use crate::sound::Sound;
use crate::sub::Sub;
use crate::system::MegaDrive;
use crate::vdp::Vdp;

const MAGIC: &[u8; 8] = b"OKMDSAVE";
/// The format's version.
pub const VERSION: u32 = 1;

/// What keeps a state from loading.
#[derive(Debug, Error)]
pub enum SaveStateError {
    #[error("not an OK-MD save state")]
    BadMagic,
    #[error("unsupported save state version {found} (expected {VERSION})")]
    Version { found: u32 },
    #[error("save state belongs to a different ROM")]
    RomMismatch,
    /// The fields of a state are stored in order without their names, so a state saved by a
    /// build whose state has other fields fails here too, not only a damaged one.
    #[error(
        "cannot decode the save state ({0}): it holds the state's fields in order without their \
         names, so a state saved by a build whose state has other fields fails like this, as \
         does a damaged file"
    )]
    Decode(postcard::Error),
    #[error("save state does not fit this console: {0}")]
    Layout(&'static str),
    #[error("cannot map the cartridge's ROM: {0}")]
    Memory(#[from] std::io::Error),
}

#[derive(Debug, Serialize, Deserialize)]
struct State {
    rom_sha1: [u8; 20],
    region: cart::Region,
    cpu: m68k::Cpu,
    clock: u64,
    deadline: u64,
    irq: u8,
    open: u16,
    steal: u64,
    held: (u64, u64),
    #[serde(with = "crate::arrays::bytes")]
    ram: Box<[u8; crate::arena::RAM_SIZE]>,
    board: Board,
    vdp: Vdp,
    sound: Sound,
    sub: Sub,
    io: Io,
}

impl MegaDrive {
    /// What a save state holds, for a tool that names the fields in which two consoles differ.
    pub fn state_contents(&self) -> impl Serialize {
        self.state()
    }

    fn state(&self) -> State {
        let bus = &self.bus;
        State {
            rom_sha1: self.rom_sha1,
            region: bus.region,
            cpu: self.cpu.clone(),
            clock: bus.clock,
            deadline: bus.deadline,
            irq: bus.irq,
            open: bus.open,
            steal: bus.steal,
            held: bus.held,
            ram: bus.arena.region(Region::Ram).to_vec().into_boxed_slice().try_into().expect("its size"),
            board: bus.board.clone(),
            vdp: bus.vdp.clone(),
            sound: bus.sound.clone(),
            sub: bus.sub.clone(),
            io: bus.io.clone(),
        }
    }

    pub fn save_state(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend(VERSION.to_le_bytes());
        postcard::to_extend(&self.state(), out).expect("a state in memory can be encoded")
    }

    /// Goes on from a state that [`MegaDrive::save_state`] gave, with what is held now. A state
    /// that does not load changes nothing.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), SaveStateError> {
        let body = data.strip_prefix(MAGIC).ok_or(SaveStateError::BadMagic)?;
        let (version, body) = body.split_first_chunk::<4>().ok_or(SaveStateError::BadMagic)?;
        let found = u32::from_le_bytes(*version);
        if found != VERSION {
            return Err(SaveStateError::Version { found });
        }
        let state: State = postcard::from_bytes(body).map_err(SaveStateError::Decode)?;
        if state.rom_sha1 != self.rom_sha1 {
            return Err(SaveStateError::RomMismatch);
        }
        let bus = &mut self.bus;
        if state.region != bus.region {
            return Err(SaveStateError::Layout("it is of a console of another region"));
        }
        if state.board.sram_bytes.len() != bus.board.sram_bytes.len() {
            return Err(SaveStateError::Layout("the cartridge's SRAM has another size"));
        }
        self.cpu = state.cpu;
        bus.clock = state.clock;
        bus.deadline = state.deadline;
        bus.irq = state.irq;
        bus.open = state.open;
        bus.steal = state.steal;
        bus.held = state.held;
        bus.arena.region_mut(Region::Ram).copy_from_slice(&state.ram[..]);
        bus.board = Board { sram: bus.board.sram, ..state.board };
        let renderer = std::mem::take(&mut bus.vdp.renderer);
        bus.vdp = state.vdp;
        bus.vdp.resume(renderer);
        let muted = (bus.sound.fm.muted, bus.sound.psg.muted);
        bus.sound = state.sound;
        (bus.sound.fm.muted, bus.sound.psg.muted) = muted;
        bus.sub = state.sub;
        let (pads, held) = (bus.io.pads(), bus.io.held);
        bus.io = state.io;
        bus.io.set_pads(pads);
        bus.io.held = held;
        bus.map_rom()?;
        Ok(())
    }
}
