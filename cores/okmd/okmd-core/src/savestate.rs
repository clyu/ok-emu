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
            vdp: bus.settled_vdp(),
            sound: bus.sound.settled(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::Cartridge;
    use crate::io::Pad;

    #[test]
    fn a_state_has_the_samples_that_the_sound_owes() {
        let cart = Cartridge::parse(&[0; 0x400]).unwrap();
        let console = || MegaDrive::new(&cart, None, [Pad::ThreeButtons; 2]).unwrap();
        let mut md = console();
        // A tone on channel 1, at once and at full volume, that the other operators are silent in.
        let tone = [(0x40, 0x7F), (0x44, 0x7F), (0x48, 0x7F), (0x4C, 0), (0x5C, 31), (0xB0, 7), (0xB4, 0xC0)];
        for (register, v) in tone.into_iter().chain([(0xA4, 0x22), (0xA0, 0x69), (0x28, 0xF0)]) {
            md.bus.sound.write_fm(0, 0, register);
            md.bus.sound.write_fm(0, 1, v);
        }
        md.bus.sound.read_fm(100 * 1008);
        let state = md.save_state();
        let mut loaded = console();
        loaded.load_state(&state).unwrap();
        assert!(loaded.save_state() == state);
        let [whole, rest] = [&mut md, &mut loaded].map(|md| {
            md.bus.sound.run(300 * 1008);
            md.bus.sound.take(false)
        });
        assert!(rest.iter().any(|&v| v != 0.0));
        assert_eq!(whole[2 * 100..], rest);
    }

    #[test]
    fn a_state_has_the_vdp_run_up_to_the_last_event() {
        let cart = Cartridge::parse(&[0; 0x400]).unwrap();
        let console = || MegaDrive::new(&cart, None, [Pad::ThreeButtons; 2]).unwrap();
        let mut md = console();
        // An event that is not the VDP's, in the first line's horizontal blanking.
        md.bus.clock = 60;
        md.bus.events();
        let mut loaded = console();
        loaded.load_state(&md.save_state()).unwrap();
        // The Z80 reads the status as it was at the last event.
        let status = [&mut md, &mut loaded].map(|md| md.bus.read16_for_sub(0xC0_0004));
        assert!(status[0] & 4 != 0 && status[0] == status[1], "{status:04X?}");
    }
}
