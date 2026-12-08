//! Save states.
//!
//! Layout: an 8-byte magic, the format version as a little-endian `u32`, then a postcard
//! record of the whole console but what the cartridge gives (its ROM, the board, the arena's
//! mappings, the DSP-n's firmware), and on a cartridge with a coprocessor a second record of
//! its state, the SA-1's, the DSP-n's µPD77C25's, the SPC7110's, the S-DD1's or the GSU's: the states of consoles without one are
//! what they were before coprocessors were emulated, and the movies that start from them
//! still play. Memories are byte strings, which postcard copies as they are: as sequences of
//! integers it would encode them one by one, making a save slower than a frame.

use serde::de::{Error as _, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::apu::Apu;
use crate::arena::Region;
use crate::bus::BusState;
use crate::cart::Region as VideoRegion;
use crate::cpu::Cpu;
use crate::gsu::GsuState;
use crate::ppu::Ppu;
use crate::ppu::render::{LINE_STRIDE, MAX_ROWS};
use crate::sa1::Sa1State;
use crate::sdd1::Sdd1;
use crate::spc7110::Spc7110;
use crate::system::Snes;
use crate::upd77c25::Regs as Upd77c25State;

const MAGIC: &[u8; 8] = b"OKSFCSAV";
/// The format's version. States of version 5 load too: the rows of the PPU's picture follow
/// each other in them, where they are now 512 dots apart.
pub const VERSION: u32 = 6;

/// What keeps a state from loading.
#[derive(Debug, Error)]
pub enum SaveStateError {
    #[error("not an OK-SFC save state")]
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
}

/// Not `#[from]`, which would also make the postcard error the source: printers of the error
/// chain end with the last source, whose bare message names no cause.
impl From<postcard::Error> for SaveStateError {
    fn from(e: postcard::Error) -> Self {
        Self::Decode(e)
    }
}

/// The console's state.
#[derive(Debug, Serialize, Deserialize)]
struct State {
    rom_sha1: [u8; 20],
    region: VideoRegion,
    cpu: Cpu,
    bus: BusState,
    #[serde(with = "bytes")]
    wram: Vec<u8>,
    #[serde(with = "bytes")]
    sram: Vec<u8>,
    apu: Apu,
    ppu: Ppu,
}

/// What [`Snes::state_contents`] gives: the state and the coprocessor's.
#[derive(Debug, Serialize)]
struct Contents {
    #[serde(flatten)]
    state: State,
    sa1: Option<Sa1State>,
    upd77c25: Option<Upd77c25State>,
    spc7110: Option<Spc7110>,
    sdd1: Option<Sdd1>,
    gsu: Option<GsuState>,
}

impl Snes {
    /// The whole console's state.
    pub fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512 * 1024);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        let mut out = postcard::to_extend(&self.machine_state(), out).expect("serializing into a Vec cannot fail");
        if let Some(sa1) = self.bus.sa1_state() {
            out = postcard::to_extend(&sa1, out).expect("serializing into a Vec cannot fail");
        }
        if let Some(dsp) = self.bus.upd77c25_state() {
            out = postcard::to_extend(&dsp, out).expect("serializing into a Vec cannot fail");
        }
        if let Some(chip) = self.bus.spc7110_state() {
            out = postcard::to_extend(&chip, out).expect("serializing into a Vec cannot fail");
        }
        if let Some(chip) = self.bus.sdd1_state() {
            out = postcard::to_extend(&chip, out).expect("serializing into a Vec cannot fail");
        }
        if let Some(gsu) = self.bus.gsu_state() {
            out = postcard::to_extend(&gsu, out).expect("serializing into a Vec cannot fail");
        }
        out
    }

    /// The state that [`Snes::save_state`] stores. Serialized in a self-describing format such
    /// as JSON, it names the fields in which two consoles differ, where the save states only
    /// show that they do.
    pub fn state_contents(&self) -> impl Serialize + use<> {
        Contents {
            state: self.machine_state(),
            sa1: self.bus.sa1_state(),
            upd77c25: self.bus.upd77c25_state(),
            spc7110: self.bus.spc7110_state(),
            sdd1: self.bus.sdd1_state(),
            gsu: self.bus.gsu_state(),
        }
    }

    fn machine_state(&self) -> State {
        let b = &self.bus;
        State {
            rom_sha1: self.rom_sha1,
            region: b.timing.region,
            cpu: self.cpu.clone(),
            bus: b.state(),
            wram: b.arena.region(Region::Wram).to_vec(),
            sram: b.sram_state(),
            apu: b.apu.clone(),
            ppu: b.ppu.clone(),
        }
    }

    /// Go back to a state that [`Snes::save_state`] made with the same ROM.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), SaveStateError> {
        let rest = data.strip_prefix(MAGIC.as_slice()).ok_or(SaveStateError::BadMagic)?;
        let (version, payload) = rest.split_first_chunk::<4>().ok_or(SaveStateError::BadMagic)?;
        let found = u32::from_le_bytes(*version);
        if found != VERSION && found != 5 {
            return Err(SaveStateError::Version { found, expected: VERSION });
        }
        let (mut state, rest): (State, &[u8]) = postcard::take_from_bytes(payload)?;
        if state.rom_sha1 != self.rom_sha1 {
            return Err(SaveStateError::RomMismatch);
        }
        let b = &mut self.bus;
        // The ROM's cartridge has one coprocessor at most, whose state follows.
        let (mut sa1, mut dsp, mut spc): (Option<Sa1State>, Option<Upd77c25State>, Option<Spc7110>) =
            (None, None, None);
        let mut sdd1: Option<Sdd1> = None;
        let mut gsu: Option<GsuState> = None;
        if !rest.is_empty() {
            if b.sa1.is_some() {
                sa1 = Some(postcard::from_bytes(rest)?);
            } else if b.upd77c25.is_some() {
                dsp = Some(postcard::from_bytes(rest)?);
            } else if b.spc7110.is_some() {
                spc = Some(postcard::from_bytes(rest)?);
            } else if b.sdd1.is_some() {
                sdd1 = Some(postcard::from_bytes(rest)?);
            } else if b.gsu.is_some() {
                gsu = Some(postcard::from_bytes(rest)?);
            } else {
                return Err(SaveStateError::Layout("it has a coprocessor, the console not"));
            }
        }
        if state.region != b.timing.region {
            return Err(SaveStateError::Layout("it is of a console of the other region"));
        }
        if state.wram.len() != b.arena.region_len(Region::Wram) || state.sram.len() != b.arena.region_len(Region::Sram)
        {
            return Err(SaveStateError::Layout("RAM sizes differ"));
        }
        let p = &state.ppu;
        if p.frame.len() != b.ppu.frame.len()
            || !(1..=LINE_STRIDE).contains(&p.frame_width)
            || !(1..=MAX_ROWS).contains(&p.frame_height)
        {
            return Err(SaveStateError::Layout("picture sizes differ"));
        }
        if found == 5 {
            state.ppu.spread_picture_rows();
        }
        if sa1.is_some() != b.sa1.is_some() {
            return Err(SaveStateError::Layout("one has an SA-1, the other not"));
        }
        if dsp.is_some() != b.upd77c25.is_some() {
            return Err(SaveStateError::Layout("one has a µPD77C25, the other not"));
        }
        if spc.is_some() != b.spc7110.is_some() {
            return Err(SaveStateError::Layout("one has an SPC7110, the other not"));
        }
        if sdd1.is_some() != b.sdd1.is_some() {
            return Err(SaveStateError::Layout("one has an S-DD1, the other not"));
        }
        if gsu.is_some() != b.gsu.is_some() {
            return Err(SaveStateError::Layout("one has a Super FX, the other not"));
        }
        self.cpu = state.cpu;
        b.restore(state.bus);
        b.arena.region_mut(Region::Wram).copy_from_slice(&state.wram);
        b.arena.region_mut(Region::Sram).copy_from_slice(&state.sram);
        b.apu = state.apu;
        crate::count!(let counters = b.ppu.counters);
        b.ppu = state.ppu;
        crate::count!(b.ppu.counters = counters);
        if let Some(sa1) = sa1 {
            b.restore_sa1(sa1).map_err(|_| SaveStateError::Layout("the SA-1's ROM cannot be mapped"))?;
        }
        if let (Some(r), Some(chip)) = (dsp, b.upd77c25.as_deref_mut()) {
            chip.r = r;
        }
        if let Some(chip) = spc {
            b.restore_spc7110(chip).map_err(|_| SaveStateError::Layout("the SPC7110's ROM cannot be mapped"))?;
        }
        if let Some(chip) = sdd1 {
            b.restore_sdd1(chip).map_err(|_| SaveStateError::Layout("the S-DD1's ROM cannot be mapped"))?;
        }
        if let Some(state) = gsu {
            b.restore_gsu(state);
        }
        Ok(())
    }
}

/// A memory of a fixed or any size, which a state stores whole.
pub trait Memory<E>: Sized {
    fn items(&self) -> &[E];
    /// The memory holding `items`, unless they are too many or too few.
    fn from_items(items: Vec<E>) -> Option<Self>;
}

impl<E, const N: usize> Memory<E> for Box<[E; N]> {
    fn items(&self) -> &[E] {
        &self[..]
    }

    fn from_items(items: Vec<E>) -> Option<Self> {
        items.into_boxed_slice().try_into().ok()
    }
}

impl<E, const N: usize> Memory<E> for [E; N] {
    fn items(&self) -> &[E] {
        self
    }

    fn from_items(items: Vec<E>) -> Option<Self> {
        items.try_into().ok()
    }
}

impl<E> Memory<E> for Box<[E]> {
    fn items(&self) -> &[E] {
        self
    }

    fn from_items(items: Vec<E>) -> Option<Self> {
        Some(items.into_boxed_slice())
    }
}

impl<E> Memory<E> for Vec<E> {
    fn items(&self) -> &[E] {
        self
    }

    fn from_items(items: Vec<E>) -> Option<Self> {
        Some(items)
    }
}

/// A byte string, whatever the deserializer hands it as.
fn byte_string<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    struct Bytes;
    impl Visitor<'_> for Bytes {
        type Value = Vec<u8>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a byte string")
        }

        fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
            Ok(v.to_vec())
        }

        fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
            Ok(v)
        }
    }
    d.deserialize_byte_buf(Bytes)
}

/// `#[serde(with = "bytes")]`: a memory of bytes as a byte string.
pub mod bytes {
    use super::*;

    pub fn serialize<S: Serializer, M: Memory<u8>>(m: &M, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(m.items())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, M: Memory<u8>>(d: D) -> Result<M, D::Error> {
        M::from_items(byte_string(d)?).ok_or_else(|| D::Error::custom("a memory of another size"))
    }
}

/// `#[serde(with = "words")]`: a memory of 16-bit words as a byte string, little-endian.
pub mod words {
    use super::*;

    pub fn serialize<S: Serializer, M: Memory<u16>>(m: &M, s: S) -> Result<S::Ok, S::Error> {
        let bytes: Vec<u8> = m.items().iter().flat_map(|w| w.to_le_bytes()).collect();
        s.serialize_bytes(&bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>, M: Memory<u16>>(d: D) -> Result<M, D::Error> {
        let bytes = byte_string(d)?;
        let (words, rest) = bytes.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(D::Error::custom("an odd number of bytes for words"));
        }
        M::from_items(words.iter().map(|&w| u16::from_le_bytes(w)).collect())
            .ok_or_else(|| D::Error::custom("a memory of another size"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::Cartridge;

    /// Turns the picture on and changes the backdrop's colour as fast as it can, so that each
    /// line of the picture has colours of its own.
    fn console() -> Snes {
        let code = [
            0x78, 0x18, 0xFB, // SEI, CLC, XCE
            0xE2, 0x30, // SEP #$30
            0xA9, 0x0F, // LDA #$0F
            0x8D, 0x00, 0x21, // STA $2100
            0x9C, 0x21, 0x21, // STZ $2121
            0xE8, // INX
            0x8E, 0x22, 0x21, // STX $2122
            0x8E, 0x22, 0x21, // STX $2122
            0x80, 0xF4, // BRA -12
        ];
        let mut rom = vec![0u8; 0x2_0000];
        rom[..code.len()].copy_from_slice(&code);
        let h = 0x7FC0;
        rom[h..h + 21].copy_from_slice(b"OKSFC TEST           ");
        rom[h + 0x15] = 0x20;
        rom[h + 0x17] = 0x07;
        rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
        rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
        Snes::new(&Cartridge::from_bytes(&rom).unwrap(), None).unwrap()
    }

    fn picture(snes: &Snes) -> Vec<Vec<u16>> {
        let (pixels, width, height) = snes.bus.ppu.picture();
        (0..height).map(|r| pixels[r * LINE_STRIDE..][..width].to_vec()).collect()
    }

    /// A state of version 5, whose picture has its rows one after another, loads with the
    /// picture that it holds, and goes on as the console that saved it.
    #[test]
    fn states_of_version_5_load_with_their_picture() {
        let mut snes = console();
        for _ in 0..3 {
            snes.run_frame();
        }
        let before = picture(&snes);
        assert!(before[1..225].windows(2).all(|l| l[0] != l[1]), "each line has colours of its own");
        let mut state = snes.machine_state();
        let (width, height) = (state.ppu.frame_width, state.ppu.frame_height);
        for r in 1..height {
            state.ppu.frame.copy_within(r * LINE_STRIDE..r * LINE_STRIDE + width, r * width);
        }
        let old = postcard::to_extend(&state, [MAGIC.as_slice(), &5u32.to_le_bytes()].concat()).unwrap();
        let mut other = console();
        other.load_state(&old).unwrap();
        assert!(picture(&other) == before, "the picture as it was saved");
        snes.run_frame();
        other.run_frame();
        assert!(picture(&other) == picture(&snes), "the next picture");
    }
}
