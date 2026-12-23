//! Save states.
//!
//! Layout: an 8-byte magic, the format version as a little-endian `u32`, then postcard records: one
//! of the whole console but what the cartridge gives (its ROM, the board, the arena's mappings, the
//! DSP-n's firmware), one of what versions 9 and 11 to 23 added to it ([`Added`]), and on a
//! cartridge with a coprocessor one of its state, the SA-1's, the DSP-n's µPD77C25's, the
//! SPC7110's, the S-DD1's, the GSU's, the Cx4's or the S-RTC's. States of versions 8 to 22 still
//! load, and the movies that start from one still play: version 8 lacks the second record, versions
//! 9 and 10 have what version 9 added to it, version 11 what versions 9 and 11 added, version 12
//! what versions 9, 11 and 12 added, version 13 what versions 9, 11, 12 and 13 added, version 14
//! what versions 9 and 11 to 14 added, version 15 keeps in place of what version 13 added a record
//! that holds it, version 16 in place of that one a record that holds it too, neither has what
//! versions 17 to 23 added, version 17 lacks what versions 18 to 23 added, version 18 what versions
//! 19 to 23 added, version 19 what versions 20 to 23 added, version 20 what versions 21 to 23
//! added, version 21 what versions 22 and 23 added, version 22 what version 23 added, and versions
//! 8 and 9 keep 16 decoded samples for each voice where version 10 keeps 12
//! ([`crate::dsp::Dsp::loaded`]). Memories are byte strings, which postcard copies as they are: as
//! sequences of integers it would encode them one by one, making a save slower than a frame.

use serde::de::{Error as _, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::apu::Apu;
use crate::arena::Region;
use crate::bus::BusState;
use crate::cart::Region as VideoRegion;
use crate::cpu::Cpu;
use crate::cx4::Regs as Cx4State;
use crate::dsp::{
    BrrPeriod, DirLatch, DirReads, EchoReads, EndxWrites, MainOut, PeriodReads, Readouts, Steps, VoiceReads,
    VolumeReads,
};
use crate::gsu::GsuState;
use crate::ppu::Ppu;
use crate::ppu::render::{LINE_STRIDE, MAX_ROWS};
use crate::sa1::Sa1State;
use crate::scope::SuperScope;
use crate::sdd1::Sdd1;
use crate::spc7110::Spc7110;
use crate::srtc::Srtc;
use crate::system::Snes;
use crate::upd77c25::Regs as Upd77c25State;

const MAGIC: &[u8; 8] = b"OKSFCSAV";
/// The format's version.
pub const VERSION: u32 = 23;

/// The oldest version that loads.
const OLDEST: u32 = 8;

/// What keeps a state from loading.
#[derive(Debug, Error)]
pub enum SaveStateError {
    #[error("not an OK-SFC save state")]
    BadMagic,
    #[error("unsupported save state version {found} (expected {OLDEST} to {expected})")]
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

/// What versions 9 and 11 to 23 added to the console's state. A state of version 8 loads without
/// it, as one in which the S-DSP has no echo write left to make: it made its writes with the
/// sample. One of version 9 or 10 has `dsp_echo_out` alone, and loads as one in which the S-DSP has
/// made its BRR reads with the samples, one of version 11 lacks `dsp_readouts`, one of version 12
/// the rest, one of version 13 or 14 has SRCN as the voices read it ([`SrcnRecord`]) after
/// `dsp_readouts`, and `dsp_dir` with version 14, and one of version 15 has the voices' registers
/// but FLG as they read them ([`VoicesRecord`]) in place of `dsp_reads`, one of version 15 or 16
/// lacks `dsp_volumes`, one of version 15 to 17 `dsp_main`, one of version 15 to 18 `dsp_endx`, one
/// of version 15 to 19 `dsp_period`, one of version 15 to 20 `dsp_echo_reads`, and one of version
/// 15 to 21 `dsp_dir_latch`, and one of version 15 to 22 `scope`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Added {
    /// [`crate::dsp::Dsp::echo_out`].
    dsp_echo_out: [Option<i16>; 2],
    /// [`crate::dsp::Dsp::brr`], from version 11.
    dsp_brr: Option<BrrPeriod>,
    /// [`crate::dsp::Dsp::readouts`], from version 12.
    dsp_readouts: Option<Readouts>,
    /// [`crate::dsp::Dsp::dir`], from version 14.
    dsp_dir: Option<DirReads>,
    /// [`crate::dsp::Dsp::reads`], from version 16.
    dsp_reads: Option<VoiceReads>,
    /// [`crate::dsp::Dsp::steps`], from version 15.
    dsp_steps: Option<Steps>,
    /// [`crate::dsp::Dsp::volumes`], from version 17.
    dsp_volumes: Option<VolumeReads>,
    /// [`crate::dsp::Dsp::main`], from version 18.
    dsp_main: Option<MainOut>,
    /// [`crate::dsp::Dsp::endx`], from version 19.
    dsp_endx: Option<EndxWrites>,
    /// [`crate::dsp::Dsp::period`], from version 20.
    dsp_period: Option<PeriodReads>,
    /// [`crate::dsp::Dsp::echo_reads`], from version 21.
    dsp_echo_reads: Option<EchoReads>,
    /// [`crate::dsp::Dsp::dir_latch`], from version 22.
    dsp_dir_latch: Option<DirLatch>,
    /// [`crate::bus::SysBus::scope`], from version 23: a state of a version before it has a
    /// controller in port 2.
    scope: Option<SuperScope>,
}

/// What versions 13 and 14 added in place of [`Added::dsp_reads`]: SRCN as the voices read it,
/// what each read in the sample period under way and in the one before, then the voices whose
/// SRCN the S-SMP wrote in each ([`VoiceReads::of_srcn`]).
type SrcnRecord = Option<([u8; 8], [u8; 8], [u8; 2])>;

/// What version 15 added in place of [`Added::dsp_reads`]: the voices' registers but FLG as they
/// read them, what each read in the sample period under way and in the one before, then the
/// voices whose registers the S-SMP wrote in each ([`VoiceReads::of_voices`]).
type VoicesRecord = Option<([[u8; 8]; 8], [[u8; 8]; 8], [u8; 2])>;

/// What [`Snes::state_contents`] gives: the state, what versions 9 and 11 to 23 added and the
/// coprocessor's.
#[derive(Debug, Serialize)]
struct Contents {
    #[serde(flatten)]
    state: State,
    added: Added,
    sa1: Option<Sa1State>,
    upd77c25: Option<Upd77c25State>,
    spc7110: Option<Spc7110>,
    sdd1: Option<Sdd1>,
    gsu: Option<GsuState>,
    cx4: Option<Cx4State>,
    srtc: Option<Srtc>,
}

impl Snes {
    /// The whole console's state.
    pub fn save_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512 * 1024);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        let (state, added) = self.machine_state();
        let out = postcard::to_extend(&state, out).expect("serializing into a Vec cannot fail");
        let mut out = postcard::to_extend(&added, out).expect("serializing into a Vec cannot fail");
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
        if let Some(chip) = self.bus.cx4_state() {
            out = postcard::to_extend(&chip, out).expect("serializing into a Vec cannot fail");
        }
        if let Some(chip) = self.bus.srtc_state() {
            out = postcard::to_extend(&chip, out).expect("serializing into a Vec cannot fail");
        }
        out
    }

    /// The state that [`Snes::save_state`] stores. Serialized in a self-describing format such
    /// as JSON, it names the fields in which two consoles differ, where the save states only
    /// show that they do.
    pub fn state_contents(&self) -> impl Serialize + use<> {
        let (state, added) = self.machine_state();
        Contents {
            state,
            added,
            sa1: self.bus.sa1_state(),
            upd77c25: self.bus.upd77c25_state(),
            spc7110: self.bus.spc7110_state(),
            sdd1: self.bus.sdd1_state(),
            gsu: self.bus.gsu_state(),
            cx4: self.bus.cx4_state(),
            srtc: self.bus.srtc_state(),
        }
    }

    /// The state and what versions 9 and 11 to 23 added to it. The S-DSP has caught up with the
    /// S-SMP in them ([`Apu::settle`]), and its BRR reads due are made, which leaves it as however
    /// the S-SMP has run ([`crate::apu::SmpMemory::read_brr_due`]).
    fn machine_state(&self) -> (State, Added) {
        let b = &self.bus;
        let mut apu = b.apu.clone();
        apu.settle();
        apu.mem.read_brr_due();
        let dsp = &apu.mem.dsp;
        let added = Added {
            dsp_echo_out: dsp.echo_out,
            dsp_brr: Some(dsp.brr),
            dsp_readouts: Some(dsp.readouts),
            dsp_dir: Some(dsp.dir),
            dsp_reads: Some(dsp.reads),
            dsp_steps: Some(dsp.steps),
            dsp_volumes: Some(dsp.volumes),
            dsp_main: Some(dsp.main),
            dsp_endx: Some(dsp.endx),
            dsp_period: Some(dsp.period),
            dsp_echo_reads: Some(dsp.echo_reads),
            dsp_dir_latch: Some(dsp.dir_latch),
            scope: b.scope.clone(),
        };
        let state = State {
            rom_sha1: self.rom_sha1,
            region: b.timing.region,
            cpu: self.cpu.clone(),
            bus: b.state(),
            wram: b.arena.region(Region::Wram).to_vec(),
            sram: b.sram_state(),
            apu,
            ppu: b.ppu.clone(),
        };
        (state, added)
    }

    /// Go back to a state that [`Snes::save_state`] made with the same ROM.
    pub fn load_state(&mut self, data: &[u8]) -> Result<(), SaveStateError> {
        let rest = data.strip_prefix(MAGIC.as_slice()).ok_or(SaveStateError::BadMagic)?;
        let (version, payload) = rest.split_first_chunk::<4>().ok_or(SaveStateError::BadMagic)?;
        let found = u32::from_le_bytes(*version);
        if !(OLDEST..=VERSION).contains(&found) {
            return Err(SaveStateError::Version { found, expected: VERSION });
        }
        let (state, rest): (State, &[u8]) = postcard::take_from_bytes(payload)?;
        let (added, rest): (Added, &[u8]) = match found {
            23.. => postcard::take_from_bytes(rest)?,
            22 => {
                let (
                    (
                        dsp_echo_out,
                        dsp_brr,
                        dsp_readouts,
                        dsp_dir,
                        dsp_reads,
                        dsp_steps,
                        dsp_volumes,
                        dsp_main,
                        dsp_endx,
                        dsp_period,
                        dsp_echo_reads,
                        dsp_dir_latch,
                    ),
                    rest,
                ) = postcard::take_from_bytes(rest)?;
                let added = Added {
                    dsp_echo_out,
                    dsp_brr,
                    dsp_readouts,
                    dsp_dir,
                    dsp_reads,
                    dsp_steps,
                    dsp_volumes,
                    dsp_main,
                    dsp_endx,
                    dsp_period,
                    dsp_echo_reads,
                    dsp_dir_latch,
                    scope: None,
                };
                (added, rest)
            }
            21 => {
                let (
                    (
                        dsp_echo_out,
                        dsp_brr,
                        dsp_readouts,
                        dsp_dir,
                        dsp_reads,
                        dsp_steps,
                        dsp_volumes,
                        dsp_main,
                        dsp_endx,
                        dsp_period,
                        dsp_echo_reads,
                    ),
                    rest,
                ) = postcard::take_from_bytes(rest)?;
                let added = Added {
                    dsp_echo_out,
                    dsp_brr,
                    dsp_readouts,
                    dsp_dir,
                    dsp_reads,
                    dsp_steps,
                    dsp_volumes,
                    dsp_main,
                    dsp_endx,
                    dsp_period,
                    dsp_echo_reads,
                    ..Added::default()
                };
                (added, rest)
            }
            20 => {
                let (
                    (
                        dsp_echo_out,
                        dsp_brr,
                        dsp_readouts,
                        dsp_dir,
                        dsp_reads,
                        dsp_steps,
                        dsp_volumes,
                        dsp_main,
                        dsp_endx,
                        dsp_period,
                    ),
                    rest,
                ) = postcard::take_from_bytes(rest)?;
                let added = Added {
                    dsp_echo_out,
                    dsp_brr,
                    dsp_readouts,
                    dsp_dir,
                    dsp_reads,
                    dsp_steps,
                    dsp_volumes,
                    dsp_main,
                    dsp_endx,
                    dsp_period,
                    ..Added::default()
                };
                (added, rest)
            }
            19 => {
                let (
                    (
                        dsp_echo_out,
                        dsp_brr,
                        dsp_readouts,
                        dsp_dir,
                        dsp_reads,
                        dsp_steps,
                        dsp_volumes,
                        dsp_main,
                        dsp_endx,
                    ),
                    rest,
                ) = postcard::take_from_bytes(rest)?;
                let added = Added {
                    dsp_echo_out,
                    dsp_brr,
                    dsp_readouts,
                    dsp_dir,
                    dsp_reads,
                    dsp_steps,
                    dsp_volumes,
                    dsp_main,
                    dsp_endx,
                    ..Added::default()
                };
                (added, rest)
            }
            18 => {
                let ((dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, dsp_reads, dsp_steps, dsp_volumes, dsp_main), rest) =
                    postcard::take_from_bytes(rest)?;
                let added = Added {
                    dsp_echo_out,
                    dsp_brr,
                    dsp_readouts,
                    dsp_dir,
                    dsp_reads,
                    dsp_steps,
                    dsp_volumes,
                    dsp_main,
                    ..Added::default()
                };
                (added, rest)
            }
            17 => {
                let ((dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, dsp_reads, dsp_steps, dsp_volumes), rest) =
                    postcard::take_from_bytes(rest)?;
                let added = Added {
                    dsp_echo_out,
                    dsp_brr,
                    dsp_readouts,
                    dsp_dir,
                    dsp_reads,
                    dsp_steps,
                    dsp_volumes,
                    ..Added::default()
                };
                (added, rest)
            }
            16 => {
                let ((dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, dsp_reads, dsp_steps), rest) =
                    postcard::take_from_bytes(rest)?;
                (Added { dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, dsp_reads, dsp_steps, ..Added::default() }, rest)
            }
            15 => {
                let ((dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, voices, dsp_steps), rest): (_, &[u8]) =
                    postcard::take_from_bytes(rest)?;
                let voices: VoicesRecord = voices;
                let dsp_reads = voices.map(VoiceReads::of_voices);
                (Added { dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, dsp_reads, dsp_steps, ..Added::default() }, rest)
            }
            13 | 14 => {
                let ((dsp_echo_out, dsp_brr, dsp_readouts, srcn), rest): (_, &[u8]) = postcard::take_from_bytes(rest)?;
                let srcn: SrcnRecord = srcn;
                let (dsp_dir, rest) = if found == 14 { postcard::take_from_bytes(rest)? } else { (None, rest) };
                let dsp_reads = srcn.map(|srcn| VoiceReads::of_srcn(&state.apu.mem.dsp.regs, srcn));
                (Added { dsp_echo_out, dsp_brr, dsp_readouts, dsp_dir, dsp_reads, ..Added::default() }, rest)
            }
            12 => {
                let ((dsp_echo_out, dsp_brr, dsp_readouts), rest) = postcard::take_from_bytes(rest)?;
                (Added { dsp_echo_out, dsp_brr, dsp_readouts, ..Added::default() }, rest)
            }
            11 => {
                let ((dsp_echo_out, dsp_brr), rest) = postcard::take_from_bytes(rest)?;
                (Added { dsp_echo_out, dsp_brr, ..Added::default() }, rest)
            }
            9 | 10 => {
                let (dsp_echo_out, rest) = postcard::take_from_bytes(rest)?;
                (Added { dsp_echo_out, ..Added::default() }, rest)
            }
            _ => (Added::default(), rest),
        };
        if state.rom_sha1 != self.rom_sha1 {
            return Err(SaveStateError::RomMismatch);
        }
        let b = &mut self.bus;
        // The ROM's cartridge has one coprocessor at most, whose state follows.
        let (mut sa1, mut dsp, mut spc): (Option<Sa1State>, Option<Upd77c25State>, Option<Spc7110>) =
            (None, None, None);
        let mut sdd1: Option<Sdd1> = None;
        let mut gsu: Option<GsuState> = None;
        let mut cx4: Option<Cx4State> = None;
        let mut srtc: Option<Srtc> = None;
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
            } else if b.cx4.is_some() {
                cx4 = Some(postcard::from_bytes(rest)?);
            } else if b.srtc.is_some() {
                srtc = Some(postcard::from_bytes(rest)?);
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
        if cx4.is_some() != b.cx4.is_some() {
            return Err(SaveStateError::Layout("one has a Cx4, the other not"));
        }
        if srtc.is_some() != b.srtc.is_some() {
            return Err(SaveStateError::Layout("one has an S-RTC, the other not"));
        }
        self.cpu = state.cpu;
        b.restore(state.bus);
        b.arena.region_mut(Region::Wram).copy_from_slice(&state.wram);
        b.arena.region_mut(Region::Sram).copy_from_slice(&state.sram);
        b.apu = state.apu;
        b.apu.mem.dsp.loaded(
            added.dsp_echo_out,
            added.dsp_brr,
            added.dsp_readouts,
            added.dsp_dir,
            added.dsp_reads,
            added.dsp_steps,
            added.dsp_volumes,
            added.dsp_main,
            added.dsp_endx,
            added.dsp_period,
            added.dsp_echo_reads,
            added.dsp_dir_latch,
            found < 10,
        );
        b.scope = added.scope;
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
        if let Some(r) = cx4 {
            b.restore_cx4(r);
        }
        if let Some(chip) = srtc {
            b.srtc = Some(Box::new(chip));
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
