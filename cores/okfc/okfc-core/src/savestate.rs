//! Versioned save states.
//!
//! Layout: 8-byte magic, little-endian `u32` format version, then a postcard-encoded
//! `StateV3` record. Derived state (JIT code, arena page tables) is never stored: it is rebuilt
//! from the mapper state after loading.
//!
//! Version 3 is the version 2 record followed by the PPU's frame buffers, so that a state
//! loaded while paused shows its picture. Version 2 states still load; they keep the picture
//! that was on screen.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::apu::Apu;
use crate::arena::Region;
use crate::cpu::Cpu;
use crate::input::Controllers;
use crate::mapper::{MapperError, MapperSnapshot};
use crate::ppu::{FrameBuffer, HEIGHT, Ppu, WIDTH};
use crate::sched::Scheduler;
use crate::system::Nes;

const MAGIC: &[u8; 8] = b"OKFCSAVE";
/// Current save state format version.
pub const VERSION: u32 = 3;
/// Oldest format version that still loads.
const VERSION_V2: u32 = 2;

/// Save state errors.
#[derive(Debug, Error)]
pub enum SaveStateError {
    #[error("not an OK-FC save state")]
    BadMagic,
    #[error("unsupported save state version {found} (expected {expected})")]
    Version { found: u32, expected: u32 },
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
    #[error(transparent)]
    Mapper(#[from] MapperError),
    #[error("failed to rebuild memory mappings: {0}")]
    Io(#[from] std::io::Error),
}

/// Not `#[from]`, which would also make the postcard error the source: printers of the error
/// chain end with the last source, whose bare message names no cause.
impl From<postcard::Error> for SaveStateError {
    fn from(e: postcard::Error) -> Self {
        Self::Decode(e)
    }
}

/// The machine state: the whole record of version 2, the start of version 3.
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

/// Version 3: the machine state and the PPU output. Postcard encodes a struct as its fields
/// in order, so `machine` is encoded exactly as a version 2 payload.
#[derive(Debug, Serialize, Deserialize)]
struct StateV3 {
    machine: StateV2,
    /// The most recently completed frame (what a paused frontend shows).
    front: PackedFrame,
    /// The frame being drawn if the state was saved in the middle of one (see
    /// [`Ppu::drawing`]); between frames the back buffer is not worth storing.
    back: Option<PackedFrame>,
}

const PIXELS: usize = WIDTH * HEIGHT;

/// A frame of 9-bit pixels as stored in version 3: the low byte of every pixel, then bit 8
/// of eight pixels per byte. It is written as one byte string, which postcard copies as is;
/// a sequence of 61,440 integers would be encoded one by one, making a save slower than
/// emulating a frame (tests compare save states after every frame).
#[derive(Debug)]
struct PackedFrame(Vec<u8>);

impl PackedFrame {
    const LEN: usize = PIXELS + PIXELS / 8;

    fn pack(frame: &FrameBuffer) -> Self {
        let mut bytes = vec![0; Self::LEN];
        let (low, high) = bytes.split_at_mut(PIXELS);
        for (b, &p) in low.iter_mut().zip(&frame.0) {
            *b = p as u8;
        }
        for (b, c) in high.iter_mut().zip(frame.0.as_chunks::<8>().0) {
            *b = bit8_of_four(&c[..4]) | bit8_of_four(&c[4..]) << 4;
        }
        Self(bytes)
    }

    /// The frame, or `None` if the data has the wrong size.
    fn unpack(&self) -> Option<FrameBuffer> {
        let (low, high) = self.0.split_at_checked(PIXELS)?;
        if high.len() != PIXELS / 8 {
            return None;
        }
        let pixel = |(i, &l): (usize, &u8)| u16::from(l) | u16::from(high[i / 8] >> (i % 8) & 1) << 8;
        Some(FrameBuffer(low.iter().enumerate().map(pixel).collect()))
    }
}

/// Bit 8 of four pixels as bits 0-3, without a shift and a mask per pixel.
#[inline(always)]
fn bit8_of_four(p: &[u16]) -> u8 {
    let lanes = u64::from(p[0]) | u64::from(p[1]) << 16 | u64::from(p[2]) << 32 | u64::from(p[3]) << 48;
    let bits = lanes >> 8 & 0x0001_0001_0001_0001;
    // The product moves bit 16k to bit 45 + k. The other partial products land on distinct
    // bits outside 45-48, so nothing carries into the result.
    (bits.wrapping_mul(1 << 45 | 1 << 30 | 1 << 15 | 1) >> 45) as u8 & 0xF
}

impl Serialize for PackedFrame {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for PackedFrame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Bytes;
        impl serde::de::Visitor<'_> for Bytes {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a byte string")
            }
            fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }
        }
        deserializer.deserialize_bytes(Bytes).map(Self)
    }
}

impl Nes {
    /// Serialize the complete machine state.
    pub fn save_state(&self) -> Vec<u8> {
        let ppu = &self.bus.ppu;
        let (front, back) = ppu.frames();
        let back = ppu.drawing().then(|| PackedFrame::pack(back));
        let frames = 1 + usize::from(back.is_some());
        let state = StateV3 { machine: self.machine_state(), front: PackedFrame::pack(front), back };
        let mut out = Vec::with_capacity(16 * 1024 + frames * PackedFrame::LEN);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        postcard::to_extend(&state, out).expect("serializing into a Vec cannot fail")
    }

    /// The machine state that [`Nes::save_state`] stores, without the pictures. Serialized in
    /// a self-describing format such as JSON, it names the fields in which two consoles differ,
    /// where the save states only show that they do.
    pub fn state_contents(&self) -> impl Serialize + use<> {
        self.machine_state()
    }

    fn machine_state(&self) -> StateV2 {
        let b = &self.bus;
        StateV2 {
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
        }
    }

    /// Restore a state produced by [`Nes::save_state`] for the same ROM.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), SaveStateError> {
        let rest = data.strip_prefix(MAGIC.as_slice()).ok_or(SaveStateError::BadMagic)?;
        let (ver, payload) = rest.split_first_chunk::<4>().ok_or(SaveStateError::BadMagic)?;
        let found = u32::from_le_bytes(*ver);
        let (state, frames) = match found {
            VERSION => {
                let v3: StateV3 = postcard::from_bytes(payload)?;
                let unpack = |p: &PackedFrame| p.unpack().ok_or(SaveStateError::Layout("frame buffer sizes differ"));
                let front = unpack(&v3.front)?;
                let back = match &v3.back {
                    Some(back) => unpack(back)?,
                    None => front.clone(),
                };
                (v3.machine, Some((front, back)))
            }
            VERSION_V2 => (postcard::from_bytes(payload)?, None),
            _ => return Err(SaveStateError::Version { found, expected: VERSION }),
        };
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
        // Without frames (version 2), keep showing the current picture, also as the start
        // of the frame being drawn, rather than the blank frames of the deserialized PPU.
        let (front, back) = frames.unwrap_or_else(|| {
            let shown = b.ppu.frames().0.clone();
            (shown.clone(), shown)
        });
        crate::count!(let counters = b.ppu.counters);
        b.ppu = state.ppu;
        crate::count!(b.ppu.counters = counters);
        b.ppu.rebuild_after_load();
        b.ppu.set_frames(front, back);
        b.apu = state.apu;
        b.apu.rebuild_audio();
        b.pads = state.pads;
        b.invalidate_irq_forecast();
        // States do not store the mapper event (see `Scheduler`).
        b.schedule_mapper();
        b.refresh_deadline();
        self.cpu = state.cpu;
        self.apply_mappings()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::Cartridge;

    /// NROM console whose program is all zeros (BRK loops); enough to save and load.
    fn nes() -> Nes {
        let mut img = b"NES\x1A\x01\x01\x00\x00".to_vec();
        img.resize(16 + 0x4000 + 0x2000, 0);
        Nes::new(&Cartridge::from_bytes(&img).unwrap()).unwrap()
    }

    /// A frame of 9-bit pixels (all values occur) that differs per `seed`.
    fn frame(seed: u16) -> FrameBuffer {
        FrameBuffer((0..PIXELS).map(|i| (i as u16).wrapping_mul(seed) & 0x1FF).collect())
    }

    fn frames(nes: &Nes) -> (FrameBuffer, FrameBuffer) {
        let (front, back) = nes.bus.ppu.frames();
        (front.clone(), back.clone())
    }

    #[test]
    fn frames_survive_a_round_trip() {
        // Power-on is at line 0: the back buffer is the frame being drawn.
        let mut nes = nes();
        assert!(nes.bus.ppu.drawing());
        nes.bus.ppu.set_frames(frame(3), frame(5));
        let state = nes.save_state();
        assert_eq!(state[8..12], VERSION.to_le_bytes());

        let mut fresh = self::nes();
        fresh.load_state(&state).unwrap();
        assert!(frames(&fresh) == (frame(3), frame(5)), "frames differ after loading");
        assert_eq!(fresh.save_state(), state);
    }

    #[test]
    fn between_frames_only_the_completed_frame_is_stored() {
        let mut nes = nes();
        nes.run_frame();
        assert!(!nes.bus.ppu.drawing(), "a frame ends after the buffers swap");
        nes.bus.ppu.set_frames(frame(3), frame(5));
        let state = nes.save_state();
        assert!(state.len() < 16 * 1024 + PackedFrame::LEN, "{} bytes", state.len());

        let mut fresh = self::nes();
        fresh.load_state(&state).unwrap();
        assert!(frames(&fresh) == (frame(3), frame(3)), "frames differ after loading");
        assert_eq!(fresh.save_state(), state);
    }

    #[test]
    fn version_2_states_keep_the_shown_picture() {
        let mut nes = nes();
        for _ in 0..1000 {
            nes.step();
        }
        nes.bus.ppu.set_frames(frame(3), frame(5));
        let mut state = MAGIC.to_vec();
        state.extend_from_slice(&VERSION_V2.to_le_bytes());
        let state = postcard::to_extend(&nes.machine_state(), state).unwrap();

        let mut other = self::nes();
        other.bus.ppu.set_frames(frame(7), frame(9));
        other.load_state(&state).unwrap();
        assert!(frames(&other) == (frame(7), frame(7)), "the shown picture must stay");
        assert_eq!(other.cycles(), nes.cycles());
    }

    #[test]
    fn a_state_that_does_not_decode_names_the_likely_cause() {
        let mut state = nes().save_state();
        state.truncate(20);
        let e = nes().load_state(&state).unwrap_err();
        assert!(matches!(e, SaveStateError::Decode(_)), "{e:?}");
        assert!(e.to_string().contains("saved by a build whose state has other fields"), "{e}");
        // Printers of the error chain end with its last error (`ok-emu run` with anyhow,
        // check-regression.py keeping the last line of that): this one, not postcard's.
        assert!(std::error::Error::source(&e).is_none());
    }

    #[test]
    fn frames_of_the_wrong_size_are_rejected() {
        let nes = nes();
        let packed = PackedFrame::pack(&frame(3));
        for len in [0, PIXELS, PackedFrame::LEN - 1] {
            let short = PackedFrame(packed.0[..len].to_vec());
            let state =
                StateV3 { machine: nes.machine_state(), front: PackedFrame(packed.0.clone()), back: Some(short) };
            let mut bytes = MAGIC.to_vec();
            bytes.extend_from_slice(&VERSION.to_le_bytes());
            let bytes = postcard::to_extend(&state, bytes).unwrap();
            assert!(matches!(self::nes().load_state(&bytes), Err(SaveStateError::Layout(_))), "{len} bytes");
        }
    }
}
