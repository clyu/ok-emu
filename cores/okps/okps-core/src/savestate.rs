//! Save states.
//!
//! Layout: an 8-byte magic, the format's version as a little-endian `u32`, then the console's
//! state as postcard encodes it, without the BIOS and the discs.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arena::{RAM_SIZE, SCRATCHPAD_SIZE};
use crate::bus::{InstructionCache, MemoryControl};
use crate::cdrom::{Cdrom, Region};
use crate::cpu::Cpu;
use crate::dma::Dma;
use crate::gpu::Gpu;
use crate::mdec::Mdec;
use crate::pad::Pad;
use crate::sched::{Irq, Scheduler};
use crate::sio::{Controllers, Link};
use crate::spu::Spu;
use crate::system::PlayStation;
use crate::timers::Timers;

const MAGIC: &[u8; 8] = b"OKPSSAVE";
/// The format's version.
pub const VERSION: u32 = 1;

/// What keeps a state from loading.
#[derive(Debug, Error)]
pub enum SaveStateError {
    #[error("not an OK-PS save state")]
    BadMagic,
    #[error("unsupported save state version {found} (expected {VERSION})")]
    Version { found: u32 },
    #[error("save state belongs to a different disc or program")]
    RomMismatch,
    #[error("save state is of a console with another BIOS")]
    BiosMismatch,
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
}

#[derive(Debug, Serialize, Deserialize)]
struct State {
    sha1: [u8; 20],
    bios_sha1: [u8; 20],
    region: Region,
    disc: Option<usize>,
    last_disc: usize,
    cpu: Cpu,
    clock: u64,
    stored: u64,
    sched: Scheduler,
    irq: Irq,
    #[serde(with = "crate::arrays::bytes")]
    ram: Box<[u8; RAM_SIZE]>,
    #[serde(with = "crate::arrays::bytes")]
    scratchpad: Box<[u8; SCRATCHPAD_SIZE]>,
    cache: InstructionCache,
    cache_control: u32,
    isolated: bool,
    memctrl: MemoryControl,
    gpu: Gpu,
    timers: Timers,
    dma: Dma,
    spu: Spu,
    cdrom: Cdrom,
    mdec: Mdec,
    controllers: Controllers,
    link: Link,
    post: u8,
    shell_awaited: bool,
}

/// A copy of a memory on the heap.
fn boxed<const N: usize>(bytes: &[u8; N]) -> Box<[u8; N]> {
    bytes.to_vec().into_boxed_slice().try_into().expect("its size")
}

impl PlayStation {
    /// What a save state holds, for a tool that names the fields in which two consoles differ.
    pub fn state_contents(&self) -> impl Serialize {
        self.state()
    }

    fn state(&self) -> State {
        let bus = &self.bus;
        State {
            sha1: self.sha1,
            bios_sha1: self.bios_sha1,
            region: self.region(),
            disc: self.disc,
            last_disc: self.last_disc,
            cpu: self.cpu.canonical(),
            clock: bus.clock,
            // A store that RAM has taken already is as good as none.
            stored: bus.stored.max(bus.clock),
            sched: bus.sched.clone(),
            irq: bus.irq.clone(),
            ram: boxed(bus.arena.ram()),
            scratchpad: boxed(bus.arena.scratchpad()),
            cache: bus.cache.clone(),
            cache_control: bus.cache_control,
            isolated: bus.isolated,
            memctrl: bus.memctrl.clone(),
            gpu: bus.gpu.clone(),
            timers: bus.timers.clone(),
            dma: bus.dma.clone(),
            spu: bus.spu.clone(),
            cdrom: bus.cdrom.clone(),
            mdec: bus.mdec.clone(),
            controllers: bus.controllers.clone(),
            link: bus.link.clone(),
            post: bus.post,
            shell_awaited: bus.shell_awaited,
        }
    }

    pub fn save_state(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend(VERSION.to_le_bytes());
        postcard::to_extend(&self.state(), out).expect("a state in memory can be encoded")
    }

    /// Goes on from a state that [`PlayStation::save_state`] gave, with the controllers that are
    /// plugged in and what is held now. A state that does not load changes nothing. Compiled code
    /// has to be thrown away after this.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), SaveStateError> {
        let body = data.strip_prefix(MAGIC).ok_or(SaveStateError::BadMagic)?;
        let (version, body) = body.split_first_chunk::<4>().ok_or(SaveStateError::BadMagic)?;
        let found = u32::from_le_bytes(*version);
        if found != VERSION {
            return Err(SaveStateError::Version { found });
        }
        let mut state: State = postcard::from_bytes(body).map_err(SaveStateError::Decode)?;
        if state.sha1 != self.sha1 {
            return Err(SaveStateError::RomMismatch);
        }
        if state.bios_sha1 != self.bios_sha1 {
            return Err(SaveStateError::BiosMismatch);
        }
        if state.region != self.region() {
            return Err(SaveStateError::Layout("it is of a console of another region"));
        }
        if state.disc.is_some_and(|n| n >= self.discs().0.len()) {
            return Err(SaveStateError::Layout("it has a disc in the drive that this console has not"));
        }
        (self.disc, self.last_disc) = (state.disc, state.last_disc);
        state.cdrom.set_disc(state.disc.map(|n| self.discs().0[n].clone()));
        self.cpu = state.cpu;
        let bus = &mut self.bus;
        bus.clock = state.clock;
        bus.stored = state.stored;
        bus.sched = state.sched;
        bus.irq = state.irq;
        bus.arena.ram_mut().copy_from_slice(&state.ram[..]);
        bus.arena.scratchpad_mut().copy_from_slice(&state.scratchpad[..]);
        bus.cache = state.cache;
        bus.cache_control = state.cache_control;
        bus.isolated = state.isolated;
        bus.memctrl = state.memctrl;
        state.gpu.keep_pictures(&mut bus.gpu);
        bus.gpu = state.gpu;
        bus.timers = state.timers;
        bus.dma = state.dma;
        state.spu.muted = bus.spu.muted;
        bus.spu = state.spu;
        bus.cdrom = state.cdrom;
        bus.mdec = state.mdec;
        for (new, old) in state.controllers.pads.iter_mut().zip(&bus.controllers.pads) {
            if new.kind != old.kind {
                *new = Pad::new(old.kind);
            }
            new.input = old.input;
        }
        for (new, old) in state.controllers.cards.iter_mut().zip(&bus.controllers.cards) {
            // What is on the cards goes back with the state, which is a change to be stored.
            if let (Some(new), Some(old)) = (new, old) {
                new.writes = old.writes + u64::from(new.data != old.data);
            }
        }
        bus.controllers = state.controllers;
        bus.link = state.link;
        bus.post = state.post;
        bus.shell_awaited = state.shell_awaited;
        bus.forget_compiled();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::asm::{Asm, reg::*};
    use crate::bios::Font;
    use crate::exe::{Exe, Header};
    use crate::memcard::MemoryCard;
    use crate::pad::{PadInput, PadKind};
    use crate::system::Setup;

    /// A program that keeps a timer, the GPU and RAM busy.
    fn console(value: u32) -> PlayStation {
        PlayStation::new(setup(value)).unwrap()
    }

    fn setup(value: u32) -> Setup {
        let mut a = Asm::new(0x8001_0000);
        a.lui(S0, 0x1F80).li(S1, 0x8010_0000).li(S2, value);
        a.label("loop").lw(T0, 0x1100, S0).nop().addu(S2, S2, T0).sw(S2, 0, S1).addiu(S1, S1, 4);
        a.andi(T1, S1, 0xFFFF).lui(T2, 0x8010).or(S1, T1, T2);
        a.lui(T3, 0x6800).andi(T4, S2, 0xFF).or(T3, T3, T4).sw(T3, 0x1810, S0).sw(S2, 0x1810, S0);
        a.b("loop").nop();
        let code: Vec<u8> = a.finish().0.into_iter().flat_map(u32::to_le_bytes).collect();
        let header = Header { pc: 0x8001_0000, address: 0x8001_0000, size: code.len() as u32, ..Header::default() };
        Setup {
            program: Some(Arc::new(Exe { header, code })),
            pads: [PadKind::Digital, PadKind::None],
            cards: [Some(MemoryCard::formatted()), None],
            ..Setup::default()
        }
    }

    #[test]
    fn a_state_goes_on_the_same() {
        let mut whole = console(1);
        (0..5).for_each(|_| whole.run_frame());
        (0..1000).for_each(|_| whole.step());
        let state = whole.save_state();
        let mut loaded = console(1);
        loaded.bus.controllers.pads[0].hold(PadInput { buttons: 8, ..Default::default() });
        loaded.load_state(&state).unwrap();
        assert_eq!(loaded.bus.controllers.pads[0].input.buttons, 8, "what is held stays");
        loaded.bus.controllers.pads[0].hold(PadInput::default());
        assert!(loaded.save_state() == state);
        whole.bus.spu.samples.clear();
        for _ in 0..3 {
            whole.run_frame();
            loaded.run_frame();
        }
        assert!(whole.save_state() == loaded.save_state());
        assert!(whole.bus.gpu.picture().0 == loaded.bus.gpu.picture().0);
        assert_eq!(whole.bus.spu.samples, loaded.bus.spu.samples);
    }

    #[test]
    fn a_state_goes_on_with_other_characters() {
        let mut file = vec![0xA5; Font::FILE_SIZE];
        file[..12].copy_from_slice(b"OKPSFONT\x01\0\0\0");
        let font = Font::parse(&file).unwrap();
        let mut other = PlayStation::new(Setup { font, ..setup(1) }).unwrap();
        assert_eq!(other.bus.rom()[0x6_6000], 0xA5);
        other.load_state(&console(1).save_state()).unwrap();
        assert_eq!(other.bus.rom()[0x6_6000], 0xA5);
        other.power_cycle().unwrap();
        assert_eq!(other.bus.rom()[0x6_6000], 0xA5);
    }

    #[test]
    fn a_state_of_something_else_does_not_load() {
        let mut console_1 = console(1);
        let state = console(2).save_state();
        assert!(matches!(console_1.load_state(&state), Err(SaveStateError::RomMismatch)));
        assert!(matches!(console_1.load_state(b"OKMDSAVE"), Err(SaveStateError::BadMagic)));
        let mut state = console_1.save_state();
        state[8] = 77;
        assert!(matches!(console_1.load_state(&state), Err(SaveStateError::Version { found: 77 })));
        let state = console_1.save_state();
        assert!(matches!(console_1.load_state(&state[..5000]), Err(SaveStateError::Decode(_))));
    }
}
