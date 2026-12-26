//! Cartridge mappers.
//!
//! Mappers use enum dispatch: [`Mapper`] has one variant per supported board and forwards
//! every call with a `match`, which keeps calls static (and inlinable) and makes save states
//! trivial to serialize. What adding a board takes is listed at the end.
//!
//! Division of labour with the arena: the system maps RAM ($0000–$1FFF) and leaves the
//! register areas ($2000–$5FFF) unmapped; the mapper owns $6000–$FFFF and the PPU pattern
//! tables. CPU writes that the page protection rejects in the mapper's area (register writes
//! into ROM, writes to disabled PRG-RAM) arrive at [`Mapper::cpu_write`]. Memory that the
//! board holds itself is read through [`Mapper::cpu_read`], unless the board keeps what the
//! CPU reads from it in [`Region::BoardView`](crate::arena::Region::BoardView) (the MMC6).
//!
//! Some boards care about the CPU write timing: the MMC1 ignores serial writes on the cycle
//! after another write, so [`Mapper::cpu_write`] says whether the previous CPU bus cycle was a
//! write.
//!
//! Boards with a scanline counter clocked by PPU address line A12 (MMC3, Taito TC0690) also
//! see every A12 change ([`Mapper::ppu_a12`]) and tell the console how many counted rises it
//! takes to raise their IRQ ([`Mapper::a12_forecast`]), so the lazily run PPU can be caught
//! up in time; the MC-ACC variant of the MMC3 counts falls instead. The TC0690 asserts its
//! IRQ some dots after the rise that raises it: it learns that the PPU has got there from
//! [`Mapper::ppu_caught_up`].
//!
//! The Bandai FCG, FME-7, Irem H3001, Jaleco SS88006, Namco 163, NES-EVENT, Sunsoft-3, VRC3,
//! VRC4, VRC6 and VRC7 boards count CPU cycles instead: the console clocks their counter lazily
//! ([`Mapper::run_cpu`]) and schedules their IRQ ([`Mapper::cpu_irq_cycle`]). The Sunsoft-4 of
//! Nantettatte!! Baseball has a licensing timer instead of an IRQ, which decides whether its
//! option ROM answers: the console reports the cycle of the accesses that it matters to the
//! same way. So it does for the Datach's barcode reader, whose output depends on the cycle of
//! the read ([`Mapper::run_cpu_for_read`]).
//!
//! The MMC5 goes further: it watches every PPU read, supplies nametables of its own
//! ([`Mapper::nametable`]), substitutes background tiles, counts lines from the reads, and
//! has audio channels. The PPU renders through its fetch functions directly (see
//! [`mmc5::Mmc5`]); the console forwards the CPU accesses it listens to and runs its audio.
//!
//! The Namco 163 maps each 1 KiB page of PPU $0000-$2FFF to CHR or CIRAM on its own, so CIRAM
//! can show up in the pattern tables and CHR in the nametables ([`PagedView`]). It also has
//! audio channels. The VRC6 and the Sunsoft-4 can show CHR in the nametables too, and the VRC6
//! has audio channels, as do the VRC7 and the Sunsoft 5B.
//!
//! The MMC2 and MMC4 switch CHR banks on pattern reads themselves ([`Mmc2::ppu_read`]), so the
//! PPU reads their pattern tables through the board, fetch by fetch.
//!
//! Mapper 185 images without a submapper turn their CHR-ROM on after the first reads of
//! $2007, which the PPU reports ([`Mapper::ppu_data_read`]).
//!
//! # Adding a board
//!
//! Besides its module, and a variant at the end of [`Mapper`] and of [`MapperSnapshot`] (see
//! their documentation), a board takes:
//!
//! * In this module: [`Mapper::new`], `dispatch!`, and the arms of the hooks above that the
//!   board needs. The compiler points out a missing arm of `dispatch!`, but not one of the
//!   hooks whose `match` ends in `_`, which silently give a board without an arm their default:
//!   without one in [`Mapper::write_reaches_ppu`], writes that switch CHR banks or the
//!   mirroring reach the PPU before it has drawn the dots preceding them.
//! * The PPU, the console or the APU, for what no hook covers yet, as for the MMC2's latches,
//!   the MMC5, the Namco 163 and expansion audio.
//! * `okfc-mcp`: the board's registers in `mapper_json` (`get_status`), `mirroring_text` if its
//!   nametables can leave the standard arrangements, and the `load_rom` description.
//! * The list of supported mappers in `scripts/fetch-test-roms.sh`, which keeps the test ROMs
//!   of those mappers only.
//! * `okfc-core/tests/<board>.rs`: the registers on synthetic cartridges, and register writes
//!   while the PPU renders, with the pictures of the batched PPU, the PPU stepped dot by dot
//!   and one caught up at every dot (`set_ppu_lockstep`) compared: a missing
//!   `write_reaches_ppu` shows there.
//! * `okfc-core/tests/savestate_format.rs`: the encoding of the board's state, which that
//!   test prints.
//! * `okfc-jit/tests/differential.rs`: a cartridge builder, bank switches under the running
//!   code (or an IRQ that interrupts compiled code), and random programs, each compared with
//!   the interpreter, as compiled code holds on to the banks it was compiled from.
//!
//! Where the documentation of a board leaves a choice open (the power-on state, a corner of
//! its IRQ counter), the board's games show which choices matter: `ok-emu disasm` lists their
//! code from the ROM before the board runs, such as their writes to the registers
//! (`--writes`) and the IRQ handler (`--start irq`).
//!
//! Synthetic cartridges only test what their author expected, and catch a wrong bank or
//! mirroring only where the banks or CIRAM pages they choose between hold different data; a
//! game on the board checks the rest: its pictures, and `ok-emu lockstep` from power-on and
//! with a recorded movie of play. A new variant can also change how the compiler lays out
//! the hot `match`es of the other boards (see [`Mapper`]): `scripts/check-regression.py`
//! compares their `--hash` output and speed with the base.

pub mod axrom;
pub mod bandai;
pub mod bandai74161;
pub mod barcode;
pub mod bnrom;
pub mod cnrom;
pub mod common;
pub mod cprom;
pub mod eeprom;
pub mod fme7;
pub mod g101;
pub mod gxrom;
pub mod h3001;
pub mod irem74161;
pub mod j87;
pub mod jf17;
pub mod lrog017;
pub mod mmc1;
pub mod mmc2;
pub mod mmc3;
pub mod mmc5;
pub mod namco108;
pub mod namco163;
pub mod namco175;
pub mod nes_event;
pub mod nrom;
pub mod ss88006;
pub mod sunsoft1;
pub mod sunsoft2;
pub mod sunsoft3;
pub mod sunsoft4;
pub mod tam_s1;
pub mod tc0190;
pub mod uxrom;
pub mod vrc1;
pub mod vrc3;
pub mod vrc4;
pub mod vrc6;
pub mod vrc7;
pub mod vrc_irq;
pub mod x1005;
pub mod x1017;

use std::io;
use std::ops::Range;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::apu::ExpansionAudio;
use crate::arena::Arena;
use crate::cart::{Cartridge, Mirroring};
use crate::ppu::A12Line;

pub use axrom::Axrom;
pub use bandai::Bandai;
pub use bandai74161::Bandai74161;
pub use bnrom::Bnrom;
pub use cnrom::Cnrom;
pub use cprom::Cprom;
pub use fme7::Fme7;
pub use g101::G101;
pub use gxrom::Gxrom;
pub use h3001::H3001;
pub use irem74161::Irem74161;
pub use j87::J87;
pub use jf17::Jf17;
pub use lrog017::Lrog017;
pub use mmc1::Mmc1;
pub use mmc2::Mmc2;
pub use mmc3::Mmc3;
pub use mmc5::Mmc5;
pub use namco108::Namco108;
pub use namco163::Namco163;
pub use namco175::Namco175;
pub use nes_event::NesEvent;
pub use nrom::Nrom;
pub use ss88006::Ss88006;
pub use sunsoft1::Sunsoft1;
pub use sunsoft2::Sunsoft2;
pub use sunsoft3::Sunsoft3;
pub use sunsoft4::Sunsoft4;
pub use tam_s1::TamS1;
pub use tc0190::Tc0190;
pub use uxrom::Uxrom;
pub use vrc1::Vrc1;
pub use vrc3::Vrc3;
pub use vrc4::Vrc4;
pub use vrc6::Vrc6;
pub use vrc7::Vrc7;
pub use x1005::X1005;
pub use x1017::X1017;

/// Mapper construction / restore errors.
#[derive(Debug, Error)]
pub enum MapperError {
    #[error("mapper {0} is not supported")]
    Unsupported(u16),
    /// A number the NESdev wiki lists as bad (see [`deprecation`]); the text says why and
    /// what the image should use instead.
    #[error("mapper {0} is deprecated: {1}")]
    Deprecated(u16, &'static str),
    #[error("invalid cartridge for this mapper: {0}")]
    Invalid(&'static str),
    #[error("save state does not match this mapper")]
    StateMismatch,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Why a mapper number names no board to emulate, for the numbers the NESdev wiki marks as
/// bad in its list of mappers and on their own pages: duplicates given by mistake to boards
/// that have another number, numbers given to misdumps, and numbers emulators and tools kept
/// for their own use. [`Mapper::new`] refuses them with the reason, which tells an image with a
/// wrong header from one whose board okfc lacks.
///
/// Not here: 122, 146 and 224, still marked bad in the list, whose pages now describe real
/// boards, and 98, reserved for a board in development.
fn deprecation(mapper: u16) -> Option<&'static str> {
    Some(match mapper {
        20 => "reserved for the Famicom Disk System, whose disks are .fds images",
        39 => "a duplicate of mapper 241 (oversize BNROM)",
        84 => "allocated twice, to an emulator's own use and to an undocumented pirate board",
        100 => "used by emulators for mapper hacks and their own purposes, not by a board",
        101 => "a misdump of the JF-10 board with its CHR banks in latch-bit order; a good dump is mapper 87",
        102 => "an alternative number for the Drip board, which is NES 2.0 mapper 284",
        109 => "a duplicate of mapper 137 (Sachen 8259D)",
        110 => "a duplicate of mapper 243 (Sachen 020A)",
        129 => "a duplicate of mapper 58",
        130 => "an alternative number for NES 2.0 mapper 331",
        131 => "an alternative number for mapper 205",
        135 => "an early number for the Sachen 8259A with CHR-ROM, which is mapper 141",
        151 => "the VRC1 on the Vs. System, which is mapper 75 with the header's Vs. System flag set",
        160 => "a variant of mapper 90, which covers it",
        161 => "given to Hanjuku Hero before the MMC1 was understood; it is mapper 1",
        179 => "a duplicate of mapper 176",
        181 => "a number from a list of checksums, for Seicross v2, a board of mapper 185",
        182 => "a duplicate of mapper 114",
        186 => "given to the BIOS of the Fukutake Study Box, which is used without a header",
        213 => "a duplicate of mapper 58",
        220 => "an emulator's debugging number; images that carry it are other boards (NES 2.0 302, 263)",
        223 => "a duplicate of mapper 199",
        248 => "given by mistake to games of mapper 115",
        251 => "a duplicate of mapper 45",
        311 => "a bad dump of the Super Mario Bros. 2 pirate cartridge of mapper 43",
        431 => "a duplicate of NES 2.0 mapper 396",
        _ => return None,
    })
}

/// Serializable mapper state (everything not derivable from the ROM image).
///
/// Save states store the variant index, then the fields of its state in order without their
/// names; `tests/savestate_format.rs` pins that encoding.
///
/// `Cnrom185` is mapper 185 on [`Cnrom`], which has CHR-ROM only; `Mmc6` the MMC6 on [`Mmc3`],
/// with the chip's RAM; `Namco3453` mapper 154 on [`Namco108`], with the one-screen page; `Qj`
/// mapper 47 and `Zz` mapper 37 on [`Mmc3`], with the block register; `BandaiWram` mapper 153
/// on [`Bandai`], with the WRAM enable and without an EEPROM; `Datach` mapper 157 on
/// [`Bandai`], with the base unit's 24C02, the cartridge's X24C01 and the card being swiped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MapperSnapshot {
    Nrom { chr_ram: Option<Vec<u8>> },
    Uxrom { bank: u32, chr_ram: Option<Vec<u8>> },
    Mmc3 { state: mmc3::Mmc3State, chr_ram: Option<Vec<u8>> },
    Mmc1 { state: mmc1::Mmc1State, chr_ram: Option<Vec<u8>> },
    Cnrom { bank: u32, chr_ram: Option<Vec<u8>> },
    Mmc5 { state: Box<mmc5::Mmc5State>, chr_ram: Option<Vec<u8>> },
    Bandai { state: bandai::BandaiState, eeprom: Option<eeprom::Eeprom>, chr_ram: Option<Vec<u8>> },
    Namco163 { state: Box<namco163::Namco163State>, chr_ram: Option<Vec<u8>> },
    Axrom { bank: u32, nametable: u8, chr_ram: Option<Vec<u8>> },
    Gxrom { prg_bank: u32, chr_bank: u32, chr_ram: Option<Vec<u8>> },
    Vrc6 { state: Box<vrc6::Vrc6State>, chr_ram: Option<Vec<u8>> },
    Vrc7 { state: Box<vrc7::Vrc7State>, chr_ram: Option<Vec<u8>> },
    Vrc4 { state: vrc4::Vrc4State, chr_ram: Option<Vec<u8>> },
    Mmc2 { state: mmc2::Mmc2State, chr_ram: Option<Vec<u8>> },
    Fme7 { state: fme7::Fme7State, chr_ram: Option<Vec<u8>> },
    Vrc3 { state: vrc3::Vrc3State, chr_ram: Option<Vec<u8>> },
    Vrc1 { state: vrc1::Vrc1State, chr_ram: Option<Vec<u8>> },
    H3001 { state: h3001::H3001State, chr_ram: Option<Vec<u8>> },
    Irem74161 { state: irem74161::Irem74161State, chr_ram: Option<Vec<u8>> },
    Tc0190 { state: tc0190::Tc0190State, chr_ram: Option<Vec<u8>> },
    Tc0690 { state: tc0190::Tc0190State, irq: tc0190::Tc0690Irq, chr_ram: Option<Vec<u8>> },
    Sunsoft4 { state: sunsoft4::Sunsoft4State, chr_ram: Option<Vec<u8>> },
    Namco108 { state: namco108::Namco108State, chr_ram: Option<Vec<u8>> },
    McAcc { state: mmc3::Mmc3State, prescaler: u8, chr_ram: Option<Vec<u8>> },
    Namco175 { state: namco175::Namco175State, chr_ram: Option<Vec<u8>> },
    J87 { bank: u32, chr_ram: Option<Vec<u8>> },
    Ss88006 { state: ss88006::Ss88006State, chr_ram: Option<Vec<u8>> },
    Cnrom185 { chip_select: u8, masked_reads: u8 },
    G101 { state: g101::G101State, chr_ram: Option<Vec<u8>> },
    X1005 { state: x1005::X1005State, chr_ram: Option<Vec<u8>> },
    Bandai74161 { state: bandai74161::Bandai74161State, chr_ram: Option<Vec<u8>> },
    Mmc6 { state: mmc3::Mmc3State, ram: Vec<u8>, chr_ram: Option<Vec<u8>> },
    Sunsoft1 { latch: u8, chr_ram: Option<Vec<u8>> },
    Sunsoft2 { latch: u8, chr_ram: Option<Vec<u8>> },
    Bnrom { prg_bank: u32, chr_banks: [u32; 2], chr_ram: Option<Vec<u8>> },
    Namco3453 { state: namco108::Namco108State, page: u8, chr_ram: Option<Vec<u8>> },
    Sunsoft3 { state: sunsoft3::Sunsoft3State, chr_ram: Option<Vec<u8>> },
    NesEvent { state: nes_event::NesEventState, chr_ram: Option<Vec<u8>> },
    Qj { state: mmc3::Mmc3State, block: u8, chr_ram: Option<Vec<u8>> },
    Zz { state: mmc3::Mmc3State, block: u8, chr_ram: Option<Vec<u8>> },
    BandaiWram { state: bandai::BandaiState, wram_enabled: bool, chr_ram: Option<Vec<u8>> },
    Jf17 { state: jf17::Jf17State, chr_ram: Option<Vec<u8>> },
    Lrog017 { state: lrog017::Lrog017State, chr_ram: Option<Vec<u8>> },
    Datach { state: bandai::BandaiState, datach: bandai::DatachState, chr_ram: Option<Vec<u8>> },
    TamS1 { state: tam_s1::TamS1State, chr_ram: Option<Vec<u8>> },
    Cprom { page: u8, chr_ram: Option<Vec<u8>> },
    X1017 { state: x1017::X1017State, chr_ram: Option<Vec<u8>> },
}

/// What the console needs to predict the IRQ of an A12-clocked scanline counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct A12Forecast {
    /// A12 level as the board last saw it.
    pub high: bool,
    /// PPU dot at which A12 last went low.
    pub fall: u64,
    /// A rise clocks the counter only if A12 was low for at least this many dots.
    pub min_low: u64,
    /// Every fall of A12 is counted instead, and no rise (MC-ACC); `min_low` does not matter.
    pub falls: bool,
    /// Counted edges until the IRQ is raised (at least 1). The MMC3 asserts it at once, the
    /// TC0690 some dots later ([`IrqForecast::Due`]).
    pub clocks: u32,
}

/// What the PPU needs to predict the IRQ of a board that counts rendered lines (MMC5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanlineForecast {
    /// The board's "in frame" flag, valid only if the PPU has not been idle since `last_read`.
    pub in_frame: bool,
    /// PPU dot of the board's last PPU read.
    pub last_read: u64,
    /// A gap of this many dots without reads leaves the frame.
    pub idle_dots: u64,
    /// Lines counted in this frame.
    pub count: u8,
    /// The IRQ is raised when the count reaches this value (never 0).
    pub target: u8,
}

/// How a board's IRQ depends on the PPU, for the console to predict it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqForecast {
    /// Counter clocked by PPU address line A12 (MMC3, TC0690).
    A12(A12Forecast),
    /// Counter of rendered lines (MMC5).
    Scanline(ScanlineForecast),
    /// Raised IRQ that asserts once the PPU has run up to this dot, counted from power-on
    /// (TC0690; see [`Mapper::ppu_caught_up`]).
    Due(u64),
}

/// Where one of the four nametables ($2000, $2400, $2800, $2C00) lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nametable {
    /// A 1 KiB page of the PPU's nametable RAM: CIRAM page 0 or 1, or pages 2-3 that
    /// four-screen boards add.
    Ciram(u8),
    /// Memory of the board ([`Mapper::nt_read`], [`Mapper::nt_write`]), or on mapper 77 none:
    /// $3000-$3FFF reads as open bus there.
    Board,
}

/// The pattern tables as the PPU currently sees them: the CHR memory and the offset of each
/// 1 KiB window of $0000-$1FFF in it. See [`Mapper::chr_view`].
#[derive(Debug, Clone, Copy)]
pub struct ChrView<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) windows: [usize; 8],
}

impl ChrView<'_> {
    /// Pattern-table read ($0000-$1FFF), the same as [`Mapper::ppu_read`].
    #[inline(always)]
    pub fn read(&self, addr: u16) -> u8 {
        self.data[self.windows[usize::from(addr >> 10) & 7] + usize::from(addr & 0x3FF)]
    }
}

/// Where a 1 KiB page of PPU $0000-$2FFF lives on a board that maps them freely (Namco 163,
/// VRC6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PpuPage {
    /// Byte offset of the page in the board's CHR memory.
    Chr(u32),
    /// CIRAM page 0 or 1 (the PPU's nametable RAM).
    Ciram(u8),
}

/// PPU $0000-$2FFF on a board that maps each 1 KiB page to CHR or CIRAM on its own: the
/// counterpart of [`ChrView`] and [`Mapper::nametable`] together, for the Namco 163 and the
/// VRC6.
#[derive(Debug, Clone, Copy)]
pub struct PagedView<'a> {
    pub(crate) chr: &'a [u8],
    pub(crate) pages: &'a [PpuPage; 12],
}

impl PagedView<'_> {
    /// Read of PPU `addr` ($0000-$2FFF); `ciram` is the PPU's nametable RAM.
    #[inline(always)]
    pub fn read(&self, ciram: &[u8], addr: u16) -> u8 {
        let off = usize::from(addr & 0x3FF);
        match self.pages[usize::from(addr >> 10)] {
            PpuPage::Chr(base) => self.chr[base as usize + off],
            PpuPage::Ciram(page) => ciram[usize::from(page) * 0x400 + off],
        }
    }
}

/// Where nametable `table` (0-3) lives in CIRAM under a standard arrangement.
#[inline]
fn ciram_nametable(mirroring: Mirroring, table: u16) -> Nametable {
    let table = table & 3;
    Nametable::Ciram(match mirroring {
        Mirroring::Horizontal => (table >> 1) as u8,
        Mirroring::Vertical => (table & 1) as u8,
        Mirroring::SingleScreenLow => 0,
        Mirroring::SingleScreenHigh => 1,
        Mirroring::FourScreen => table as u8,
    })
}

/// A supported cartridge board.
///
/// Inserting a board before others renumbers them, which changes how the compiler lays out
/// the matches on hot paths for those boards: the VRC3 inserted before the VRC4 cost VRC2
/// and VRC4 games 0.25% more instructions.
#[derive(Debug, Clone)]
pub enum Mapper {
    Nrom(Nrom),
    /// The MMC1A (mapper 155) too.
    Mmc1(Mmc1),
    /// The MMC4 too.
    Mmc2(Mmc2),
    /// UN1ROM (mapper 94) and mapper 180 too.
    Uxrom(Uxrom),
    /// Mapper 185 too.
    Cnrom(Cnrom),
    Axrom(Axrom),
    /// Mappers 86 and 140 too.
    Gxrom(Gxrom),
    /// The MC-ACC, the MMC6, the TxSROM boards, TQROM, NES-QJ and PAL-ZZ too.
    Mmc3(Mmc3),
    /// Boxed: its ExRAM, audio and bus tracking would more than double the size of the enum.
    Mmc5(Box<Mmc5>),
    /// Mappers 153, 157 and 159 too.
    Bandai(Bandai),
    /// The Sunsoft 5A and 5B too.
    Fme7(Fme7),
    Namco163(Namco163),
    /// The VRC2 too.
    Vrc4(Vrc4),
    Vrc6(Vrc6),
    Vrc7(Vrc7),
    Vrc3(Vrc3),
    Vrc1(Vrc1),
    H3001(H3001),
    /// The Jaleco JF-16 too.
    Irem74161(Irem74161),
    /// The TC0350 and TC0690 too.
    Tc0190(Tc0190),
    Sunsoft4(Sunsoft4),
    /// Mappers 76, 88, 95 and 154 too.
    Namco108(Namco108),
    /// The Namco 340 too.
    Namco175(Namco175),
    J87(J87),
    Ss88006(Ss88006),
    /// Major League's board (submapper 1) too.
    G101(G101),
    /// Mapper 207 too.
    X1005(X1005),
    /// Mapper 152 too.
    Bandai74161(Bandai74161),
    Sunsoft1(Sunsoft1),
    /// Mapper 89 too.
    Sunsoft2(Sunsoft2),
    /// The NINA-001 too.
    Bnrom(Bnrom),
    Sunsoft3(Sunsoft3),
    NesEvent(NesEvent),
    Jf17(Jf17),
    Lrog017(Lrog017),
    TamS1(TamS1),
    Cprom(Cprom),
    /// Mapper 552 too.
    X1017(X1017),
}

macro_rules! dispatch {
    ($self:expr, $m:ident => $body:expr) => {
        match $self {
            Mapper::Nrom($m) => $body,
            Mapper::Mmc1($m) => $body,
            Mapper::Mmc2($m) => $body,
            Mapper::Uxrom($m) => $body,
            Mapper::Cnrom($m) => $body,
            Mapper::Axrom($m) => $body,
            Mapper::Gxrom($m) => $body,
            Mapper::Mmc3($m) => $body,
            Mapper::Mmc5($m) => $body,
            Mapper::Bandai($m) => $body,
            Mapper::Fme7($m) => $body,
            Mapper::Namco163($m) => $body,
            Mapper::Vrc4($m) => $body,
            Mapper::Vrc6($m) => $body,
            Mapper::Vrc7($m) => $body,
            Mapper::Vrc3($m) => $body,
            Mapper::Vrc1($m) => $body,
            Mapper::H3001($m) => $body,
            Mapper::Irem74161($m) => $body,
            Mapper::Tc0190($m) => $body,
            Mapper::Sunsoft4($m) => $body,
            Mapper::Namco108($m) => $body,
            Mapper::Namco175($m) => $body,
            Mapper::J87($m) => $body,
            Mapper::Ss88006($m) => $body,
            Mapper::G101($m) => $body,
            Mapper::X1005($m) => $body,
            Mapper::Bandai74161($m) => $body,
            Mapper::Sunsoft1($m) => $body,
            Mapper::Sunsoft2($m) => $body,
            Mapper::Bnrom($m) => $body,
            Mapper::Sunsoft3($m) => $body,
            Mapper::NesEvent($m) => $body,
            Mapper::Jf17($m) => $body,
            Mapper::Lrog017($m) => $body,
            Mapper::TamS1($m) => $body,
            Mapper::Cprom($m) => $body,
            Mapper::X1017($m) => $body,
        }
    };
}

impl Mapper {
    /// Build the mapper for a cartridge.
    pub fn new(cart: &Cartridge) -> Result<Self, MapperError> {
        match cart.header.mapper {
            0 => Ok(Mapper::Nrom(Nrom::new(cart)?)),
            1 | 155 => Ok(Mapper::Mmc1(Mmc1::new(cart)?)),
            2 | 94 | 180 => Ok(Mapper::Uxrom(Uxrom::new(cart)?)),
            3 | 185 => Ok(Mapper::Cnrom(Cnrom::new(cart)?)),
            4 => Ok(Mapper::Mmc3(Mmc3::new(cart)?)),
            5 => Ok(Mapper::Mmc5(Box::new(Mmc5::new(cart)?))),
            7 => Ok(Mapper::Axrom(Axrom::new(cart)?)),
            9 | 10 => Ok(Mapper::Mmc2(Mmc2::new(cart)?)),
            13 => Ok(Mapper::Cprom(Cprom::new(cart)?)),
            16 | 153 | 157 | 159 => Ok(Mapper::Bandai(Bandai::new(cart)?)),
            18 => Ok(Mapper::Ss88006(Ss88006::new(cart)?)),
            19 => Ok(Mapper::Namco163(Namco163::new(cart)?)),
            21 | 22 | 23 | 25 => Ok(Mapper::Vrc4(Vrc4::new(cart)?)),
            24 | 26 => Ok(Mapper::Vrc6(Vrc6::new(cart)?)),
            32 => Ok(Mapper::G101(G101::new(cart)?)),
            33 | 48 => Ok(Mapper::Tc0190(Tc0190::new(cart)?)),
            34 => Ok(Mapper::Bnrom(Bnrom::new(cart)?)),
            37 | 47 => Ok(Mapper::Mmc3(Mmc3::new(cart)?)),
            65 => Ok(Mapper::H3001(H3001::new(cart)?)),
            66 | 86 | 140 => Ok(Mapper::Gxrom(Gxrom::new(cart)?)),
            67 => Ok(Mapper::Sunsoft3(Sunsoft3::new(cart)?)),
            68 => Ok(Mapper::Sunsoft4(Sunsoft4::new(cart)?)),
            69 => Ok(Mapper::Fme7(Fme7::new(cart)?)),
            70 | 152 => Ok(Mapper::Bandai74161(Bandai74161::new(cart)?)),
            72 | 92 => Ok(Mapper::Jf17(Jf17::new(cart)?)),
            73 => Ok(Mapper::Vrc3(Vrc3::new(cart)?)),
            75 => Ok(Mapper::Vrc1(Vrc1::new(cart)?)),
            77 => Ok(Mapper::Lrog017(Lrog017::new(cart)?)),
            78 => Ok(Mapper::Irem74161(Irem74161::new(cart)?)),
            80 | 207 => Ok(Mapper::X1005(X1005::new(cart)?)),
            82 | 552 => Ok(Mapper::X1017(X1017::new(cart)?)),
            85 => Ok(Mapper::Vrc7(Vrc7::new(cart)?)),
            87 => Ok(Mapper::J87(J87::new(cart)?)),
            76 | 88 | 95 | 154 | 206 => Ok(Mapper::Namco108(Namco108::new(cart)?)),
            89 | 93 => Ok(Mapper::Sunsoft2(Sunsoft2::new(cart)?)),
            97 => Ok(Mapper::TamS1(TamS1::new(cart)?)),
            105 => Ok(Mapper::NesEvent(NesEvent::new(cart)?)),
            118 | 119 => Ok(Mapper::Mmc3(Mmc3::new(cart)?)),
            184 => Ok(Mapper::Sunsoft1(Sunsoft1::new(cart)?)),
            210 => Ok(Mapper::Namco175(Namco175::new(cart)?)),
            n => Err(deprecation(n).map_or(MapperError::Unsupported(n), |why| MapperError::Deprecated(n, why))),
        }
    }

    /// iNES mapper number.
    pub fn number(&self) -> u16 {
        dispatch!(self, m => m.number())
    }

    /// Human-readable board name.
    pub fn name(&self) -> &'static str {
        dispatch!(self, m => m.name())
    }

    /// Reset the registers to their power-on state and clear the CHR-RAM; the caller re-applies
    /// the mappings.
    pub fn power_on(&mut self) {
        // Every board keeps its pattern memory in a `pub(super) chr: Chr`, so none can miss this.
        dispatch!(self, m => {
            m.chr.clear_ram();
            m.power_on()
        })
    }

    /// The console's reset button. Only boards that notice it reset registers (MMC5, the
    /// NES-EVENT's PRG lock, the block register of NES-QJ and PAL-ZZ), or what stands for them
    /// (mapper 185 without a submapper); the caller re-applies the mappings.
    pub fn reset(&mut self) {
        match self {
            Mapper::Mmc3(m) => m.reset(),
            Mapper::Mmc5(m) => m.reset(),
            Mapper::Cnrom(m) => m.reset(),
            Mapper::NesEvent(m) => m.reset(),
            _ => {}
        }
    }

    /// Size of the PRG-RAM region in bytes, given the header's total. Boards whose RAM the
    /// header cannot describe (MMC5 with an iNES 1.0 header) choose their own; on Bandai FCG
    /// boards the header's PRG-NVRAM is the EEPROM, and on the Taito X1-005 and X1-017 and the
    /// MMC6 the RAM inside the chip, and there is no PRG-RAM. The Namco 340, NES-QJ, PAL-ZZ and
    /// mappers 77, 86, 87, 140 and 184 have none either, whatever the header says (iNES 1.0
    /// headers give 8 KiB).
    /// Mapper 153 always has its 8 KiB of WRAM.
    pub fn prg_ram_size(&self, header_total: usize) -> usize {
        match self {
            Mapper::Mmc5(m) => m.prg_ram_size(),
            Mapper::Bandai(m) => m.prg_ram_size(),
            Mapper::X1005(_) | Mapper::X1017(_) => 0,
            Mapper::Mmc3(m) if m.is_mmc6() || m.is_multicart() => 0,
            Mapper::Namco175(m) => m.prg_ram_size(),
            Mapper::J87(m) => m.prg_ram_size(),
            Mapper::Gxrom(m) => m.prg_ram_size(),
            Mapper::Sunsoft1(m) => m.prg_ram_size(),
            Mapper::Lrog017(m) => m.prg_ram_size(),
            _ => header_total,
        }
    }

    /// Size of the [`BoardView`](crate::arena::Region::BoardView) region in bytes: the MMC6's
    /// RAM as $7000-$7FFF shows it; 0 on the other boards.
    pub fn board_view_size(&self) -> usize {
        match self {
            Mapper::Mmc3(m) if m.is_mmc6() => mmc3::MMC6_VIEW_LEN,
            _ => 0,
        }
    }

    /// (Re)apply the CPU-side memory mappings for $6000–$FFFF to the arena. A board that
    /// shows memory of its own through [`BoardView`](crate::arena::Region::BoardView) (the
    /// MMC6) also fills it again, so the console calls this after whatever changes that memory
    /// or the registers other than CPU accesses: power-on, reset, loading a state or battery
    /// data.
    pub fn apply_mappings(&self, arena: &mut Arena) -> io::Result<()> {
        dispatch!(self, m => m.apply_mappings(arena))
    }

    /// CPU write to $4020–$FFFF that the fast path rejected. `follows_write`: the CPU's
    /// previous bus cycle was also a write (the second write of a read-modify-write
    /// instruction).
    pub fn cpu_write(&mut self, arena: &mut Arena, addr: u16, value: u8, follows_write: bool) {
        dispatch!(self, m => m.cpu_write(arena, addr, value, follows_write))
    }

    /// CPU read from an unbacked address in $4020–$FFFF (expansion area). `None` = open bus;
    /// boards that drive only some data lines take the others from `open_bus`, the value
    /// left on the bus.
    pub fn cpu_read(&mut self, addr: u16, open_bus: u8) -> Option<u8> {
        dispatch!(self, m => m.cpu_read(addr, open_bus))
    }

    /// Side-effect-free variant of [`Mapper::cpu_read`].
    pub fn cpu_peek(&self, addr: u16, open_bus: u8) -> Option<u8> {
        dispatch!(self, m => m.cpu_peek(addr, open_bus))
    }

    /// PPU pattern-table read ($0000–$1FFF). The Namco 163 can show CIRAM there, which only
    /// the PPU can read ([`Namco163::pattern_read`]); these read CHR. On the MMC2 and MMC4 the
    /// read switches CHR banks ([`Mmc2::ppu_read`]).
    pub fn ppu_read(&mut self, addr: u16) -> u8 {
        dispatch!(self, m => m.ppu_read(addr))
    }

    /// The pattern tables as currently banked, for reading without a dispatch per fetch.
    ///
    /// It stays valid until the CPU next writes to the board, or reads $2007 on mapper 185
    /// without a submapper ([`Mapper::ppu_data_read`]): pattern reads of these boards have no
    /// side effects, and their CHR banks only change on CPU writes (A12 only clocks the MMC3's
    /// IRQ counter). The batched scanline renderer, during which the CPU does not run, relies
    /// on this. The MMC5, whose banks depend on what is fetched, renders through
    /// its own fetch functions instead; for it this is the view of $2007 accesses. So do the
    /// MMC2 and MMC4, whose pattern reads switch banks; for them it is only valid until the
    /// next one. The Namco 163 renders through [`Mapper::paged_view`] while CIRAM shows in its
    /// pattern tables.
    #[inline]
    pub fn chr_view(&self) -> ChrView<'_> {
        dispatch!(self, m => m.chr_view())
    }

    /// PPU $0000-$2FFF as currently mapped, while the board shows CIRAM in its pattern tables
    /// or CHR in its nametables (the Namco 163 and the VRC6); `None` while they hold CHR and
    /// CIRAM as on other boards, which [`Mapper::chr_view`] and [`Mapper::nametable`] then
    /// describe. The batched scanline renderer reads such lines through this view; it stays
    /// valid as long as [`Mapper::chr_view`] does. The MMC5 renders through fetch functions of
    /// its own.
    #[inline]
    pub fn paged_view(&self) -> Option<PagedView<'_>> {
        match self {
            Mapper::Namco163(m) if !m.is_plain() => Some(m.paged_view()),
            Mapper::Vrc6(m) if !m.is_plain() => Some(m.paged_view()),
            Mapper::Sunsoft4(m) if !m.is_plain() => Some(m.paged_view()),
            _ => None,
        }
    }

    /// Side-effect-free pattern-table read.
    pub fn ppu_peek(&self, addr: u16) -> u8 {
        dispatch!(self, m => m.ppu_peek(addr))
    }

    /// PPU pattern-table write ($0000–$1FFF; ignored for CHR-ROM).
    pub fn ppu_write(&mut self, addr: u16, value: u8) {
        dispatch!(self, m => m.ppu_write(addr, value))
    }

    /// Byte of the pattern memory (CHR-ROM or CHR-RAM; on TQROM both, the RAM after the ROM) at
    /// `offset`, regardless of banking.
    pub fn chr_peek(&self, offset: usize) -> u8 {
        dispatch!(self, m => m.chr_peek(offset))
    }

    /// Debugger write to the pattern memory at `offset`, even if it is CHR-ROM.
    pub fn chr_poke(&mut self, offset: usize, value: u8) {
        dispatch!(self, m => m.chr_poke(offset, value))
    }

    /// Size of the pattern memory (CHR-ROM or CHR-RAM, or both on TQROM) in bytes.
    pub fn chr_len(&self) -> usize {
        dispatch!(self, m => m.chr_len())
    }

    /// Current nametable mirroring (for the MMC5, the closest standard arrangement; see
    /// [`Mapper::nametable`]).
    pub fn mirroring(&self) -> Mirroring {
        dispatch!(self, m => m.mirroring())
    }

    /// Where nametable `table` lives: `table` is 0-3, or the PPU address shifted right by 10,
    /// of which most boards decode only bits 0-1. TxSROM boards (mapper 118) and mappers 95 and
    /// 207 also decode bit 2, PPU A12, which sets $3000-$3EFF apart from $2000-$2EFF; so does
    /// mapper 77, where nothing answers there ([`Nametable::Board`]).
    #[inline]
    pub fn nametable(&self, table: u16) -> Nametable {
        match self {
            Mapper::Mmc3(m) => m.nametable(table),
            Mapper::Mmc5(m) => m.nametable(table),
            Mapper::Namco163(m) => m.nametable(table),
            Mapper::Vrc6(m) => m.nametable(table),
            Mapper::Sunsoft4(m) => m.nametable(table),
            Mapper::X1005(m) => m.nametable(table),
            Mapper::Namco108(m) => m.nametable(table),
            Mapper::Lrog017(m) => m.nametable(table),
            _ => ciram_nametable(self.mirroring(), table),
        }
    }

    /// Where each of the four nametables starts in CIRAM, as [`Mapper::nametable`] says, for the
    /// batched renderer, which needs them for every line. It asks the board for its mirroring
    /// once: four calls of [`Mapper::nametable`] each ask, and the compiler does not always merge
    /// those calls. Called out of line, or returning [`Nametable`]s for the renderer to convert,
    /// it cost games up to 2% more instructions. The MMC3 keeps them ready ([`Mmc3::ciram_offsets`])
    /// instead of sharing the arm of the boards that only give their mirroring: 50 games of
    /// various boards then took 1.3% fewer instructions on average, Super Mario Bros. 3 2%.
    ///
    /// Panics if the board holds one of them: boards that can (MMC5, Namco 163, VRC6, Sunsoft-4)
    /// then render through fetch functions of their own or [`Mapper::paged_view`].
    #[inline(always)]
    pub fn ciram_offsets(&self) -> [usize; 4] {
        let offset = |nametable| match nametable {
            Nametable::Ciram(page) => usize::from(page) * 0x400,
            Nametable::Board => unreachable!("board nametables render through ExromFetch or PagedFetch"),
        };
        match self {
            Mapper::Mmc3(m) => m.ciram_offsets(),
            Mapper::Mmc5(m) => std::array::from_fn(|t| offset(m.nametable(t as u16))),
            Mapper::Namco163(m) => std::array::from_fn(|t| offset(m.nametable(t as u16))),
            Mapper::Vrc6(m) => std::array::from_fn(|t| offset(m.nametable(t as u16))),
            Mapper::Sunsoft4(m) => std::array::from_fn(|t| offset(m.nametable(t as u16))),
            Mapper::X1005(m) => m.ciram_offsets(),
            Mapper::Namco108(m) => m.ciram_offsets(),
            _ => {
                let mirroring = self.mirroring();
                std::array::from_fn(|t| offset(ciram_nametable(mirroring, t as u16)))
            }
        }
    }

    /// Read of a nametable byte ($2000-$3FFF) that [`Mapper::nametable`] says the board holds.
    pub fn nt_read(&self, addr: u16) -> u8 {
        match self {
            Mapper::Mmc5(m) => m.nt_read(addr),
            Mapper::Namco163(m) => m.nt_read(addr),
            Mapper::Vrc6(m) => m.nt_read(addr),
            Mapper::Sunsoft4(m) => m.nt_read(addr),
            Mapper::Lrog017(m) => m.nt_read(addr),
            _ => 0,
        }
    }

    /// PPU write to a nametable that [`Mapper::nametable`] says the board holds.
    pub fn nt_write(&mut self, addr: u16, value: u8) {
        match self {
            Mapper::Mmc5(m) => m.nt_write(addr, value),
            Mapper::Namco163(m) => m.nt_write(addr, value),
            Mapper::Vrc6(m) => m.nt_write(addr, value),
            Mapper::Sunsoft4(m) => m.nt_write(addr, value),
            _ => {}
        }
    }

    /// Mapper IRQ output level.
    pub fn irq_line(&self) -> bool {
        dispatch!(self, m => m.irq_line())
    }

    /// Does a CPU write to `addr` in the board's area change what the PPU sees (CHR banks,
    /// mirroring, an A12-clocked IRQ counter)? The PPU is caught up before such writes, so
    /// the pixels and A12 clocks before the write still use the old values. Writes that only
    /// switch PRG banks or protect PRG-RAM skip that.
    #[inline]
    pub fn write_reaches_ppu(&self, addr: u16, value: u8) -> bool {
        match self {
            Mapper::Mmc1(m) => m.write_reaches_ppu(addr, value),
            Mapper::Mmc2(m) => m.write_reaches_ppu(addr),
            Mapper::Cnrom(m) => m.write_reaches_ppu(addr),
            Mapper::Axrom(m) => m.write_reaches_ppu(addr, value),
            Mapper::Gxrom(m) => m.write_reaches_ppu(addr),
            Mapper::Mmc3(m) => m.write_reaches_ppu(addr, value),
            Mapper::Mmc5(m) => m.write_reaches_ppu(addr),
            Mapper::Bandai(m) => m.write_reaches_ppu(addr),
            Mapper::Fme7(m) => m.write_reaches_ppu(addr),
            Mapper::Namco163(m) => m.write_reaches_ppu(addr),
            Mapper::Vrc4(m) => m.write_reaches_ppu(addr),
            Mapper::Vrc6(m) => m.write_reaches_ppu(addr),
            Mapper::Vrc7(m) => m.write_reaches_ppu(addr),
            Mapper::Vrc1(m) => m.write_reaches_ppu(addr),
            Mapper::H3001(m) => m.write_reaches_ppu(addr),
            Mapper::Irem74161(m) => m.write_reaches_ppu(addr),
            Mapper::Tc0190(m) => m.write_reaches_ppu(addr, value),
            Mapper::Sunsoft4(m) => m.write_reaches_ppu(addr),
            Mapper::Namco108(m) => m.write_reaches_ppu(addr, value),
            Mapper::Namco175(m) => m.write_reaches_ppu(addr, value),
            Mapper::J87(m) => m.write_reaches_ppu(addr),
            Mapper::Ss88006(m) => m.write_reaches_ppu(addr),
            Mapper::G101(m) => m.write_reaches_ppu(addr),
            Mapper::X1005(m) => m.write_reaches_ppu(addr),
            Mapper::Bandai74161(m) => m.write_reaches_ppu(addr),
            Mapper::Sunsoft1(m) => m.write_reaches_ppu(addr),
            Mapper::Sunsoft2(m) => m.write_reaches_ppu(addr),
            Mapper::Bnrom(m) => m.write_reaches_ppu(addr),
            Mapper::Sunsoft3(m) => m.write_reaches_ppu(addr),
            Mapper::NesEvent(m) => m.write_reaches_ppu(addr, value),
            Mapper::Jf17(m) => m.write_reaches_ppu(addr, value),
            Mapper::Lrog017(m) => m.write_reaches_ppu(addr),
            Mapper::TamS1(m) => m.write_reaches_ppu(addr, value),
            Mapper::Cprom(m) => m.write_reaches_ppu(addr),
            Mapper::X1017(m) => m.write_reaches_ppu(addr),
            _ => false,
        }
    }

    /// Does a CPU read of `addr` in the board's area depend on the PPU's progress (the MMC5's
    /// IRQ status)? The PPU is caught up before such reads.
    #[inline]
    pub fn read_reaches_ppu(&self, addr: u16) -> bool {
        match self {
            Mapper::Mmc5(m) => m.read_reaches_ppu(addr),
            _ => false,
        }
    }

    /// The PPU has been caught up to dot `dot` for a CPU access to the board.
    pub fn sync_ppu_bus(&mut self, dot: u64) {
        if let Mapper::Mmc5(m) = self {
            m.sync_ppu_bus(dot);
        }
    }

    /// A CPU write to a PPU register, which boards that listen on the CPU bus hear (the PPU
    /// has been caught up to it).
    #[inline]
    pub fn ppu_register_write(&mut self, addr: u16, value: u8) {
        if let Mapper::Mmc5(m) = self {
            m.ppu_register_write(addr, value);
        }
    }

    /// The CPU reads $2007, and the PPU has read its memory for it. Mapper 185 images without
    /// a submapper count these reads ([`Cnrom::ppu_data_read`]).
    #[inline]
    pub fn ppu_data_read(&mut self) {
        if let Mapper::Cnrom(m) = self {
            m.ppu_data_read();
        }
    }

    /// Does the board want to know when the CPU fetches the NMI vector?
    #[inline(always)]
    pub fn watches_nmi_vector(&self) -> bool {
        matches!(self, Mapper::Mmc5(_))
    }

    /// The CPU fetches the NMI vector (the PPU has been caught up to it).
    pub fn nmi_vector_read(&mut self) {
        if let Mapper::Mmc5(m) = self {
            m.nmi_vector_read();
        }
    }

    /// The board's audio channels, if it has any. The Namco 163 has them even where the board
    /// does not mix them into the sound: games see them run.
    #[inline]
    pub fn audio(&mut self) -> Option<&mut dyn ExpansionAudio> {
        match self {
            Mapper::Mmc5(m) => Some(m.audio()),
            Mapper::Fme7(m) => Some(m),
            Mapper::Namco163(m) => Some(m),
            Mapper::Vrc6(m) => Some(m),
            Mapper::Vrc7(m) => Some(m),
            _ => None,
        }
    }

    /// The board's audio channels, read-only.
    pub fn audio_ref(&self) -> Option<&dyn ExpansionAudio> {
        match self {
            Mapper::Mmc5(m) => Some(m.audio_ref()),
            Mapper::Fme7(m) => Some(m),
            Mapper::Namco163(m) => Some(m),
            Mapper::Vrc6(m) => Some(m),
            Mapper::Vrc7(m) => Some(m),
            _ => None,
        }
    }

    /// Does the board watch PPU address line A12? The PPU only reports A12 changes to boards
    /// that do.
    #[inline(always)]
    pub fn watches_a12(&self) -> bool {
        match self {
            Mapper::Mmc3(_) => true,
            Mapper::Tc0190(m) => m.is_tc0690(),
            _ => false,
        }
    }

    /// PPU address line A12 is now `high`, at PPU dot `dot` (counted from power-on).
    #[inline]
    pub fn ppu_a12(&mut self, high: bool, dot: u64) {
        match self {
            Mapper::Mmc3(m) => m.ppu_a12(high, dot),
            Mapper::Tc0190(m) => m.ppu_a12(high, dot),
            _ => {}
        }
    }

    /// Would the board take no notice of A12 being `high`, as it does not watch it, or as that is
    /// what it saw last?
    #[inline]
    pub fn a12_stays(&self, high: bool) -> bool {
        match self {
            Mapper::Mmc3(m) => m.state().a12_high == high,
            Mapper::Tc0190(m) if m.is_tc0690() => m.a12_high() == high,
            _ => !self.watches_a12(),
        }
    }

    /// A fully rendered scanline that starts at PPU dot `start` drives A12 as `line` says:
    /// the same as reporting each of its changes to [`Mapper::ppu_a12`].
    #[inline]
    pub fn ppu_a12_line(&mut self, line: A12Line, start: u64) {
        match self {
            Mapper::Mmc3(m) => m.ppu_a12_line(line, start),
            Mapper::Tc0190(m) => m.ppu_a12_line(line, start),
            _ => {}
        }
    }

    /// The PPU has run up to the start of dot `dot` (counted from power-on). A raised IRQ
    /// that is due by then asserts (TC0690). The console says so at its PPU events, one of
    /// which it schedules at the time of an [`IrqForecast::Due`]; catching the PPU up for a
    /// CPU access can pass that time only in the cycle at whose end the event comes.
    #[inline]
    pub fn ppu_caught_up(&mut self, dot: u64) {
        if let Mapper::Tc0190(m) = self {
            m.ppu_caught_up(dot);
        }
    }

    /// How the board's IRQ depends on future A12 rises; `None` if no rise can raise it.
    pub fn a12_forecast(&self) -> Option<A12Forecast> {
        match self {
            Mapper::Mmc3(m) => m.a12_forecast(),
            Mapper::Tc0190(m) => m.a12_forecast(),
            _ => None,
        }
    }

    /// Does the board have an IRQ that the PPU's progress raises?
    #[inline(always)]
    pub fn forecasts_irq(&self) -> bool {
        match self {
            Mapper::Mmc3(_) | Mapper::Mmc5(_) => true,
            Mapper::Tc0190(m) => m.is_tc0690(),
            _ => false,
        }
    }

    /// How the board's IRQ depends on the PPU; `None` if the PPU cannot raise it now.
    pub fn irq_forecast(&self) -> Option<IrqForecast> {
        match self {
            Mapper::Mmc3(m) => m.a12_forecast().map(IrqForecast::A12),
            Mapper::Mmc5(m) => m.scanline_forecast().map(IrqForecast::Scanline),
            Mapper::Tc0190(m) => m.irq_forecast(),
            _ => None,
        }
    }

    /// Does the board have a counter clocked by every CPU cycle (Bandai FCG, FME-7, Irem H3001,
    /// Jaleco SS88006, Namco 163, NES-EVENT, Sunsoft-3, VRC3, VRC4, VRC6, VRC7, and the
    /// Sunsoft-4's licensing timer)?
    #[inline(always)]
    pub fn counts_cpu_cycles(&self) -> bool {
        match self {
            Mapper::Bandai(_)
            | Mapper::Fme7(_)
            | Mapper::Namco163(_)
            | Mapper::Vrc3(_)
            | Mapper::Vrc6(_)
            | Mapper::Vrc7(_)
            | Mapper::H3001(_)
            | Mapper::Ss88006(_)
            | Mapper::Sunsoft3(_)
            | Mapper::NesEvent(_) => true,
            Mapper::Vrc4(m) => !m.is_vrc2(),
            Mapper::Sunsoft4(m) => m.has_option_rom(),
            _ => false,
        }
    }

    /// Does a CPU read of `addr` return the board's CPU-cycle counter (the Namco 163's IRQ
    /// counter registers)? The counter is clocked up to the read's cycle first.
    ///
    /// Other reads must leave the counter alone, even though clocking it early changes no
    /// result: compiled code skips dummy reads outside $2000-$5FFF, such as the $7Fxx read of
    /// an indexed read from ROM that crosses a page. If those clocked the counter, the JIT and
    /// the interpreter would hold it at different sync points and save different states.
    ///
    /// The Sunsoft-4 takes the cycle of every read of its option ROM, whose answer depends on
    /// the licensing timer, dummy reads included: it only notes the cycle, without saving it.
    /// So does the Datach for reads of $6000-$7FFF, where its barcode reader answers.
    #[inline]
    pub fn read_sees_cpu_counter(&self, addr: u16) -> bool {
        match self {
            Mapper::Namco163(_) => Namco163::reads_counter(addr),
            Mapper::Sunsoft4(m) => m.reads_option_rom(addr),
            Mapper::Bandai(m) => m.reads_barcode(addr),
            _ => false,
        }
    }

    /// Does a CPU read of `addr` see the board's CPU-cycle counter and nothing else, and do
    /// nothing but clock it ([`Mapper::read_sees_cpu_counter`])? Then the time alone changes
    /// what it sees, and [`Mapper::counter_steady_until`] tells when: the Namco 163's counter
    /// registers. Not the Sunsoft-4's option ROM or the Datach's barcode reader, whose answers
    /// depend on more.
    #[inline]
    pub fn reads_counter_alone(&self, addr: u16) -> bool {
        matches!(self, Mapper::Namco163(_)) && Namco163::reads_counter(addr)
    }

    /// The first CPU cycle after `read` in which a read of `addr`, one that
    /// [`Mapper::reads_counter_alone`] selects, may see another value than a read in cycle
    /// `read`, if no write reaches the board in between; the counter must not have been
    /// clocked past that read. `None` for other reads.
    #[inline]
    pub fn counter_steady_until(&self, addr: u16, read: u64) -> Option<u64> {
        match self {
            Mapper::Namco163(m) if Namco163::reads_counter(addr) => Some(m.counter_steady_until(addr, read)),
            _ => None,
        }
    }

    /// Bring the board to the cycle of a read that [`Mapper::read_sees_cpu_counter`] selects,
    /// `cycles` being the count after it: [`Mapper::run_cpu`], except on the Datach, which
    /// only notes the cycle and leaves its IRQ counter alone.
    #[inline]
    pub fn run_cpu_for_read(&mut self, cycles: u64) {
        match self {
            Mapper::Bandai(m) => m.note_read_cycle(cycles),
            _ => self.run_cpu(cycles),
        }
    }

    /// Clock the board's CPU-cycle counter for every CPU cycle before `cycles`. The console
    /// does it lazily: before register writes and reads of the counter, and when the IRQ is
    /// due.
    #[inline]
    pub fn run_cpu(&mut self, cycles: u64) {
        match self {
            Mapper::Bandai(m) => m.run_cpu(cycles),
            Mapper::Fme7(m) => m.run_cpu(cycles),
            Mapper::Namco163(m) => m.run_cpu(cycles),
            Mapper::Vrc3(m) => m.run_cpu(cycles),
            Mapper::Vrc4(m) => m.run_cpu(cycles),
            Mapper::Vrc6(m) => m.run_cpu(cycles),
            Mapper::Vrc7(m) => m.run_cpu(cycles),
            Mapper::H3001(m) => m.run_cpu(cycles),
            Mapper::Sunsoft4(m) => m.run_cpu(cycles),
            Mapper::Ss88006(m) => m.run_cpu(cycles),
            Mapper::Sunsoft3(m) => m.run_cpu(cycles),
            Mapper::NesEvent(m) => m.run_cpu(cycles),
            _ => {}
        }
    }

    /// CPU cycle count at which the CPU sees the IRQ of the board's CPU-cycle counter, i.e.
    /// the count after the cycle in which it asserts; `None` if it cannot assert now.
    pub fn cpu_irq_cycle(&self) -> Option<u64> {
        match self {
            Mapper::Bandai(m) => m.irq_cycle(),
            Mapper::Fme7(m) => m.irq_cycle(),
            Mapper::Namco163(m) => m.irq_cycle(),
            Mapper::Vrc3(m) => m.irq_cycle(),
            Mapper::Vrc4(m) => m.irq_cycle(),
            Mapper::Vrc6(m) => m.irq_cycle(),
            Mapper::Vrc7(m) => m.irq_cycle(),
            Mapper::H3001(m) => m.irq_cycle(),
            Mapper::Ss88006(m) => m.irq_cycle(),
            Mapper::Sunsoft3(m) => m.irq_cycle(),
            Mapper::NesEvent(m) => m.irq_cycle(),
            _ => None,
        }
    }

    /// Non-volatile memory of the board outside the PRG-RAM region (the serial EEPROMs of
    /// Bandai FCG boards, the battery-backed chip RAM of the Namco 163, the Taito X1-005 and
    /// X1-017 and the MMC6): battery data like battery-backed PRG-RAM, in two parts that follow
    /// each other in the save file, as the Datach has two EEPROMs; the second is empty on the
    /// other boards.
    pub fn board_nvram(&self) -> [&[u8]; 2] {
        match self {
            Mapper::Mmc3(m) => [m.nvram(), &[]],
            Mapper::Bandai(m) => m.nvram(),
            Mapper::Namco163(m) => [m.nvram(), &[]],
            Mapper::X1005(m) => [m.nvram(), &[]],
            Mapper::X1017(m) => [m.nvram(), &[]],
            _ => [&[], &[]],
        }
    }

    /// Mutable [`Mapper::board_nvram`].
    pub fn board_nvram_mut(&mut self) -> [&mut [u8]; 2] {
        match self {
            Mapper::Mmc3(m) => [m.nvram_mut(), &mut []],
            Mapper::Bandai(m) => m.nvram_mut(),
            Mapper::Namco163(m) => [m.nvram_mut(), &mut []],
            Mapper::X1005(m) => [m.nvram_mut(), &mut []],
            Mapper::X1017(m) => [m.nvram_mut(), &mut []],
            _ => [&mut [], &mut []],
        }
    }

    /// The Datach's barcode reader (mapper 157); `None` on the other boards.
    pub fn barcode_reader(&self) -> Option<&barcode::BarcodeReader> {
        match self {
            Mapper::Bandai(m) => m.barcode_reader(),
            _ => None,
        }
    }

    /// Swipe a card past the Datach's barcode reader, starting at CPU cycle count `cycles`
    /// (see [`barcode::BarcodeReader::swipe`]).
    pub fn swipe_barcode(&mut self, code: &str, cycles: u64) -> Result<&barcode::Swipe, barcode::BarcodeError> {
        match self {
            Mapper::Bandai(m) => m.swipe_barcode(code, cycles),
            _ => Err(barcode::BarcodeError::NoReader),
        }
    }

    /// Bytes of the PRG-RAM region that the cartridge battery keeps while the console is off,
    /// given the header's PRG-NVRAM size. NES 2.0 only gives the sizes; which RAM the battery
    /// backs on boards with both is a property of the board.
    pub fn battery_prg_ram(&self, nvram: usize) -> Range<usize> {
        match self {
            Mapper::Mmc1(m) => m.battery_prg_ram(nvram),
            Mapper::Mmc5(m) => m.battery_prg_ram(),
            // The WRAM of mapper 153, whose size an iNES 1.0 header does not give.
            Mapper::Bandai(m) if m.has_wram() => 0..nvram.min(m.prg_ram_size()),
            // The header's PRG-NVRAM is the EEPROM or the chip's RAM ([`Mapper::board_nvram`]).
            Mapper::Bandai(_) | Mapper::X1005(_) | Mapper::X1017(_) => 0..0,
            Mapper::Mmc3(m) if m.is_mmc6() => 0..0,
            // These have no PRG-RAM ([`Mapper::prg_ram_size`]).
            Mapper::Namco175(m) if m.is_340() => 0..0,
            Mapper::J87(_) | Mapper::Sunsoft1(_) | Mapper::Lrog017(_) => 0..0,
            Mapper::Mmc3(m) if m.is_multicart() => 0..0,
            Mapper::Gxrom(m) if m.prg_ram_size() == 0 => 0..0,
            // These boards have a single RAM chip (at most 8 KiB).
            _ => 0..nvram,
        }
    }

    /// What each byte of the battery-backed PRG-RAM ([`Mapper::battery_prg_ram`]) of a new
    /// cartridge holds until a save file replaces it: $FF for the WRAM of mapper 153 (see
    /// [`bandai`]), 0 on the other boards.
    pub fn new_battery_prg_ram_fill(&self) -> u8 {
        match self {
            Mapper::Bandai(m) if m.has_wram() => 0xFF,
            _ => 0,
        }
    }

    /// Capture the mutable mapper state.
    pub fn snapshot(&self) -> MapperSnapshot {
        dispatch!(self, m => m.snapshot())
    }

    /// Restore a snapshot; the caller re-applies the mappings afterwards.
    pub fn restore(&mut self, snap: &MapperSnapshot) -> Result<(), MapperError> {
        dispatch!(self, m => m.restore(snap))
    }
}
