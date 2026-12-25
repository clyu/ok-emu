//! The Super FX (GSU): a 16-bit RISC processor on the cartridge, with sixteen registers, a
//! cache of 512 bytes for its code, a buffer that reads a byte of ROM ahead, and a cache of
//! pixels that plots them into the board's RAM as the characters of the SNES's bitplanes. It
//! runs at the master clock (21.48 MHz) with CLSR set, at half of it without.
//!
//! # The S-CPU's side
//!
//! The S-CPU sees the chip's registers at $3000-$34FF of banks $00-$3F and $80-$BF (the cache
//! at $3100-$32FF, the rest mirrors of $3000-$303F), ROM in LoROM fashion at $8000-$FFFF of
//! those banks and whole in banks $40-$5F and $C0-$DF, and the board's RAM (the arena's SRAM)
//! in banks $70-$71 and $F0-$F1 and its first 8 KiB at $6000-$7FFF of the system banks
//! ([`crate::cart::Board::target`]). ROM is in fastmem; RAM goes the slow way, where the GSU
//! catches up first. The GSU sees ROM in banks $00-$5F ($0000-$7FFF of banks $00-$3F
//! repeating $8000-$FFFF) and RAM in banks $70-$71.
//!
//! While it runs with ROM (SCMR's RON) or RAM (RAN) given to it, the S-CPU's reads there see
//! fixed bytes on the console; here they see ROM and RAM all the same, which spares games
//! whose S-CPU would reach there just after the GSU stops on the console but just before here
//! (the cycles counted below are those that the speed test ROM measures, not every one of the
//! chip's). Only the interrupt vectors, which the S-CPU fetches when an interrupt comes while
//! the GSU runs, are the fixed ones ([`SysBus::gsu_vector`]). The GSU, for its part, waits
//! for RON or RAN before an instruction that needs ROM or RAM ([`Gsu::needs`]), and the ROM
//! buffer's read waits for RON.
//!
//! # Time
//!
//! The S-CPU sees the GSU as it would be had it run up to the S-CPU's moment, in whole
//! instructions, the last ending at most an instruction past it: the chip catches up
//! ([`SysBus::sync_gsu`]) before each access of the S-CPU to the chip, or to RAM while it may
//! reach RAM. While it runs with its IRQ enabled, it runs ahead of the S-CPU, looking for the
//! STOP that requests the IRQ, which then reaches the S-CPU at the master cycle after the STOP
//! starts, as on the console ([`SysBus::look_ahead_gsu`]): it records its writes to RAM, and
//! an access of the S-CPU before where it has got has it go back to a copy kept, undo them
//! and catch up from there ([`SysBus::catch_up_gsu`]). How far it runs ahead foresees the
//! S-CPU's next read of SFR ([`SysBus::gsu_span`]), so that it seldom goes back. The JIT,
//! going past the iterations of a loop of the S-CPU that waits for GO to clear, and through
//! the events that change nothing the loop sees, has it run ahead of them first
//! ([`SysBus::gsu_ahead`]). A save state keeps it as the S-CPU sees it ([`GsuState`]).
//!
//! Its cycles are those that the Super FX speed test ROM (paulb-nl/sfx_speed_test) measures
//! on a GSU-2 (Super Mario World 2: Yoshi's Island's board), in units of `A`: 5 cycles at
//! 21 MHz, 3 at 10 MHz. A byte of code takes a cycle from the cache, `A` from ROM or RAM
//! ([`Gsu::pay`]); a byte read from RAM `A` + 1, a word 2`A`; a write to RAM goes through a
//! buffer while the GSU goes on, as long as it reaches RAM for nothing else, a byte taking
//! `A` + 1, a word 2`A`; the ROM buffer reads [ROMBR:R14] in `A` + 2 cycles from the start of
//! the instruction after the one that changed R14; the multiplier takes 1 more cycle for MULT
//! and UMULT and 7 for FMULT and LMULT, or 0 and 3 with CFGR's MS0; a row of 8 pixels goes
//! to RAM in a cycle more than `A` for each of its bitplanes, twice that if not all its pixels
//! were plotted (the row is read first), and RPIX takes 3`A` for each bitplane and a cycle
//! more.
//!
//! At 10 MHz, a byte of code from ROM or RAM is fetched as the instruction before it starts
//! ([`Gsu::pay`]). An instruction that takes more than its cycle loses it, and fetches it again
//! once it ends, a cycle later unless it ended reading RAM; a read of RAM waits for the fetch
//! there. A write to RAM then starts after the fetch and holds up the next only 2 cycles a
//! byte (a row of pixels read first, the reads too), but a read all of its time; a full row
//! waiting to go lets code be fetched before it.
//!
//! The counts of the test ROM that this misses are listed in the test (`tests/superfx.rs`).
//!
//! # Versions
//!
//! The GSU-2, and the GSU-1, which reads the same version, run as described above; Star Fox's
//! boards have the MC1 ([`crate::cart::Cartridge::gsu_version`]), which does otherwise, by
//! the counts of the speed test on Star Fox's board and fullsnes: its VCR reads 1; clearing GO
//! keeps its cache and CBR; it multiplies at the standard speed whatever MS0; its cache fills
//! lines otherwise ([`Gsu::read_code_mc1`]); the S-CPU reads its registers at other addresses
//! ([`Gsu::read_reg`]).
//!
//! What is not emulated of the MC1: the hang of STOP after a write to RAM (on the console, the
//! test's GSU, stopping soon after a store or a plot, often never stops; with NOPs between,
//! it does); its slower data at 21 MHz, where reads of RAM, the multiplier and the ROM
//! buffer take more cycles than the GSU-2's, and a write to RAM never ends while code comes
//! from there (games run it at 10 MHz); its memory map, narrower than the GSU-2's in fullsnes
//! (ROM in banks $00-$1F, RAM in $60-$7D), at the addresses that games use the same.
//!
//! What is not emulated of any: the cartridge's backup RAM (none was built).
//!
//! Reference: fullsnes ("SNES Cart GSU-n"), for the registers, the instructions and the
//! caches. Beyond what it says: SBK writes to the address of the last load or store (LDB, LDW,
//! LM, LMS, STB, STW, SM, SMS, SBK); the GSU waits for RON and RAN for any access to ROM and
//! RAM, not only for its code. Guessed, as nothing tells: writes of the S-CPU to $3031 change
//! nothing; a write to R14 by the S-CPU has the ROM buffer read too.

use serde::{Deserialize, Serialize};

use crate::arena::Region;
use crate::bus::SysBus;
use crate::cart::{CartTarget, mirror};
use crate::savestate::bytes;

/// What the version register ($303B) reads of the MC1 (Star Fox's chip) and of the GSU-2.
pub const MC1: u8 = 1;
pub const GSU2: u8 = 4;
/// Bytes of the code cache: 32 lines of 16.
pub const CACHE_SIZE: usize = 0x200;
/// Master cycles that compiled code runs at most while the chip records its writes to RAM,
/// and entries of the journal kept free for them: it writes a byte in a master cycle at most.
const RECORDED_RUN: u64 = 8192;
const JOURNAL_ROOM: usize = RECORDED_RUN as usize + 64;

/// Lines of the code cache.
const LINES: usize = CACHE_SIZE / 16;
/// No byte read before: the GSU has just started.
const NO_ORIGIN: u32 = u32::MAX;
/// No line of the cache.
pub const NO_LINE: u8 = u8::MAX;

/// Bits of SFR ($3030-$3031).
pub mod sfr {
    pub const Z: u16 = 0x0002;
    pub const CY: u16 = 0x0004;
    pub const S: u16 = 0x0008;
    pub const OV: u16 = 0x0010;
    /// The GSU runs.
    pub const GO: u16 = 0x0020;
    /// The ROM buffer is being read.
    pub const R: u16 = 0x0040;
    pub const ALT1: u16 = 0x0100;
    pub const ALT2: u16 = 0x0200;
    /// WITH came before: the next TO or FROM is MOVE or MOVES.
    pub const B: u16 = 0x1000;
    /// STOP ran; reading $3031 clears it.
    pub const IRQ: u16 = 0x8000;
}

/// Bits of SCMR ($303A).
mod scmr {
    /// ROM is the GSU's.
    pub const RON: u8 = 0x10;
    /// RAM is the GSU's.
    pub const RAN: u8 = 0x08;
}

/// Bits of POR, which CMODE sets.
pub mod por {
    /// Colour 0 is plotted too.
    pub const OPAQUE: u8 = 0x01;
    pub const DITHER: u8 = 0x02;
    /// COLOR and GETC take the high nibble for the low one.
    pub const HIGH_NIBBLE: u8 = 0x04;
    /// COLOR and GETC leave the high nibble as it is.
    pub const FREEZE_HIGH: u8 = 0x08;
    /// Characters laid out as OBJ's, whatever SCMR's height.
    pub const OBJ: u8 = 0x10;
}

/// Where a byte of code comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum Source {
    #[default]
    Rom,
    Ram,
}

/// What the byte in the pipeline cost to fetch, paid as the GSU takes it: `loads` bytes from
/// ROM or RAM (the byte itself, or the bytes of cache lines loaded before it), and a cycle if
/// the byte itself came from the cache.
///
/// At 10 MHz, the loads start as the byte before is taken (master cycle `from`), and are there
/// at master cycle `ready` (0 at 21 MHz, or with nothing to load).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Fetch {
    src: Source,
    loads: u8,
    cached: bool,
    from: u64,
    ready: u64,
    /// The MC1 reads the byte again although its line has it ([`Gsu::read_code_mc1`]).
    refill: bool,
}

/// A row of 8 pixels of the pixel cache: its pixels' colours, which of them were plotted (bit
/// `i` for pixel `i`, from the left), and the row (the X coordinate of its first pixel, and Y).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
struct Row {
    colors: [u8; 8],
    flags: u8,
    x: u8,
    y: u8,
}

/// The chip: its registers, its caches and the time it has run to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gsu {
    /// The chip's version: [`MC1`] or [`GSU2`].
    pub version: u8,
    /// Master cycles since power-on that the GSU has run to.
    pub clock: u64,
    /// R0-R15; R15 is the address of the byte after the one in the pipeline.
    pub r: [u16; 16],
    pub sfr: u16,
    /// $3034 (PBR), $3036 (ROMBR), $303C (RAMBR): the banks of code, of the ROM buffer and of
    /// RAM's data.
    pub pbr: u8,
    pub rombr: u8,
    pub rambr: u8,
    /// $303E-$303F (CBR): the address of the code that the cache holds.
    pub cbr: u16,
    /// $3033 (BRAMR), $3037 (CFGR), $3038 (SCBR), $3039 (CLSR), $303A (SCMR).
    pub bramr: u8,
    pub cfgr: u8,
    pub scbr: u8,
    pub clsr: u8,
    pub scmr: u8,
    /// COLR and POR, which COLOR, GETC and CMODE set.
    pub colr: u8,
    pub por: u8,
    /// The registers that FROM and WITH chose as the source, TO and WITH as the destination.
    pub sreg: u8,
    pub dreg: u8,
    /// The low byte of a register written by the S-CPU, until it writes the high one.
    latch: u8,
    /// The next byte of code, fetched ahead, and what it cost.
    pub pipe: u8,
    fetch: Fetch,
    /// The address of the last byte of code fetched ([`NO_ORIGIN`] for none).
    origin: u32,
    /// The instruction wrote R15: it does not step on.
    jumped: bool,
    /// The ROM buffer: its byte, the master cycle at which it is there, and whether a write
    /// to R14 has it read with the next instruction that runs with ROM given to the GSU.
    rom_buffer: u8,
    rom_ready: u64,
    rom_due: bool,
    /// The address of the last load from RAM or store to it, to which SBK writes.
    ram_addr: u16,
    /// The master cycle at which RAM is free of the writes the GSU has sent it, and the one
    /// from which code fetched ahead at 10 MHz can be read there, which writes hold up for 2
    /// cycles a byte only.
    ram_free: u64,
    code_free: u64,
    /// The master cycle at which ROM is free of the MC1's reading a line's first byte again.
    rom_free: u64,
    /// The instruction read RAM, after which code is fetched without a cycle's pause.
    chained: bool,
    /// The pixel cache's row being plotted, and the master cycles that writing the last
    /// full row will take, from the next access to RAM (none if 0).
    primary: Row,
    row_due: u64,
    /// The code cache, and the bytes of each of its lines that are loaded (a bit for each).
    #[serde(with = "bytes")]
    pub cache: [u8; CACHE_SIZE],
    loaded: [u16; LINES],
    /// The MC1's line being filled ([`NO_LINE`] for none).
    filling: u8,
    /// The writes to RAM that the chip records while it runs ahead of the S-CPU.
    #[serde(skip)]
    journal: Journal,
}

/// The bytes that the chip writes to RAM while it records, to undo: for each, its offset in
/// RAM shifted left by 8, or'd with the byte that it held there. Compiled code records too,
/// into the entries at `at`, while fewer than `limit` are (0 while it records none). A copy of
/// the chip records nothing, and chips compare alike whatever they recorded.
#[derive(Default)]
pub struct Journal {
    at: u64,
    len: u64,
    limit: u64,
    entries: Box<[u32]>,
}

impl Journal {
    /// Record from now on, with room for `room` entries more at least.
    fn record(&mut self, room: usize) {
        let (len, need) = (self.len as usize, self.len as usize + room);
        if self.entries.len() < need {
            let mut entries = vec![0; need.next_power_of_two()].into_boxed_slice();
            entries[..len].copy_from_slice(&self.entries[..len]);
            self.entries = entries;
            self.at = self.entries.as_mut_ptr() as u64;
        }
        self.limit = self.entries.len() as u64;
    }

    /// Note that the byte at `offset` of RAM, which held `old`, is written, if it records.
    fn note(&mut self, offset: usize, old: u8) {
        if self.limit == 0 {
            return;
        }
        if self.len == self.limit {
            self.record(1);
        }
        self.entries[self.len as usize] = (offset as u32) << 8 | u32::from(old);
        self.len += 1;
    }

    /// Put the bytes recorded back into `ram`, the latest first.
    fn undo(&self, ram: &mut [u8]) {
        for &e in self.entries[..self.len as usize].iter().rev() {
            ram[(e >> 8) as usize] = e as u8;
        }
    }

    /// Stop recording, and forget what it recorded.
    fn clear(&mut self) {
        (self.len, self.limit) = (0, 0);
    }
}

impl Clone for Journal {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for Journal {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Journal {}

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Journal({} of {})", self.len, self.limit)
    }
}

/// How far [`Gsu::run`] goes, up to its target: in whole instructions, a stopped or waiting
/// chip idling there; not into a STOP; nor idling while it waits for ROM or RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    Target,
    BeforeStop,
    Ahead,
}

impl Default for Gsu {
    fn default() -> Self {
        Self::new(GSU2)
    }
}

/// The board's memories as the GSU sees them.
struct Mem<'a> {
    rom: &'a [u8],
    ram: &'a mut [u8],
}

impl Mem<'_> {
    /// The byte at `addr` of bank `bank`.
    fn read(&self, bank: u8, addr: u16) -> u8 {
        match place(bank) {
            Source::Rom => self.rom_byte(bank, addr),
            Source::Ram => self.ram_byte(bank, addr),
        }
    }

    fn rom_byte(&self, bank: u8, addr: u16) -> u8 {
        if self.rom.is_empty() {
            return 0;
        }
        let bank = usize::from(bank & 0x7F);
        let offset =
            if bank < 0x40 { bank << 15 | usize::from(addr & 0x7FFF) } else { (bank - 0x40) << 16 | usize::from(addr) };
        self.rom[mirror(offset, self.rom.len())]
    }

    /// The offset in RAM of `addr` of bank `bank`, `None` without RAM.
    fn ram_offset(&self, bank: u8, addr: u16) -> Option<usize> {
        (!self.ram.is_empty()).then(|| (usize::from(bank & 1) << 16 | usize::from(addr)) % self.ram.len())
    }

    fn ram_byte(&self, bank: u8, addr: u16) -> u8 {
        self.ram_offset(bank, addr).map_or(0, |o| self.ram[o])
    }

    /// The offset in RAM of the bitmap's byte at `offset`, the bitmap repeating over it;
    /// `None` without RAM.
    fn pixel_offset(&self, offset: u32) -> Option<usize> {
        (!self.ram.is_empty()).then(|| offset as usize % self.ram.len())
    }

    fn pixel_byte(&self, offset: u32) -> u8 {
        self.pixel_offset(offset).map_or(0, |o| self.ram[o])
    }
}

/// Whether the GSU's bank `bank` is ROM or RAM: ROM below $60 (and its mirrors at $80-$DF),
/// RAM above.
fn place(bank: u8) -> Source {
    if bank & 0x7F < 0x60 { Source::Rom } else { Source::Ram }
}

/// What runs the GSU's code compiled, where it can, in place of the interpreter
/// ([`Gsu::run_compiled`]). It must leave the chip, its clock and RAM as the interpreter would.
pub trait GsuEngine: std::any::Any + std::fmt::Debug + Send {
    /// Run instructions from the GSU's state between two of them, which
    /// [`Gsu::compiled_may_run`] allows, while the clock is before master cycle `target`.
    fn run(&mut self, gsu: &mut Gsu, target: u64, rom: &[u8], ram: &mut [u8]) -> Ran;

    /// The interpreter has run `count` instructions of new code ([`Ran::New`]), and will go on,
    /// if not after a jump, with the one at `next`.
    fn ran_new(&mut self, count: u64, next: Option<u16>);
}

/// What a [`GsuEngine`] ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ran {
    /// One instruction or more.
    Compiled,
    /// None: the interpreter runs the next.
    Nothing,
    /// None, the code being new: the interpreter runs it up to the next jump, for which the
    /// engine is not asked at each instruction.
    New,
}

impl Gsu {
    /// The chip of version `version` at power-on: stopped, with its registers clear.
    pub fn new(version: u8) -> Self {
        Self {
            version,
            clock: 0,
            r: [0; 16],
            sfr: 0,
            pbr: 0,
            rombr: 0,
            rambr: 0,
            cbr: 0,
            bramr: 0,
            cfgr: 0,
            scbr: 0,
            clsr: 0,
            scmr: 0,
            colr: 0,
            por: 0,
            sreg: 0,
            dreg: 0,
            latch: 0,
            pipe: 0,
            fetch: Fetch::default(),
            origin: NO_ORIGIN,
            jumped: false,
            rom_buffer: 0,
            rom_ready: 0,
            rom_due: false,
            ram_addr: 0,
            ram_free: 0,
            code_free: 0,
            rom_free: 0,
            chained: false,
            primary: Row::default(),
            row_due: 0,
            cache: [0; CACHE_SIZE],
            loaded: [0; LINES],
            filling: NO_LINE,
            journal: Journal::default(),
        }
    }

    /// The reset button: the chip stops and its registers go back to power-on's; the cache
    /// keeps its bytes.
    pub fn reset(&mut self) {
        let journal = std::mem::take(&mut self.journal);
        *self = Self { clock: self.clock, cache: self.cache, journal, ..Self::new(self.version) };
    }

    /// The GSU runs.
    pub fn running(&self) -> bool {
        self.sfr & sfr::GO != 0
    }

    /// What the S-CPU reads of SFR's low byte ($3030), which has no effects: R while the ROM
    /// buffer is being read.
    pub fn sfr_low(&self) -> u8 {
        let reading = self.clock < self.rom_ready;
        (self.sfr as u8 & !sfr::R as u8) | if reading { sfr::R as u8 } else { 0 }
    }

    /// What the S-CPU reads of SFR's high byte ($3031), before the read clears IRQ.
    pub fn sfr_high(&self) -> u8 {
        (self.sfr >> 8) as u8
    }

    /// The IRQ line to the S-CPU: STOP ran, and CFGR does not mask it.
    pub fn irq_line(&self) -> bool {
        self.sfr & sfr::IRQ != 0 && self.cfgr & 0x80 == 0
    }

    /// Whether the GSU has ROM (`rom`) or RAM given to it, which the S-CPU then cannot reach.
    pub fn owns(&self, rom: bool) -> bool {
        self.running() && self.scmr & if rom { scmr::RON } else { scmr::RAN } != 0
    }

    /// Run the GSU until its clock reaches master cycle `target`, in whole instructions. A
    /// stopped GSU, or one that waits for the S-CPU to give it ROM or RAM, idles up to there.
    pub fn run_until(&mut self, target: u64, rom: &[u8], ram: &mut [u8]) {
        self.run(target, rom, ram, None, Reach::Target);
    }

    /// [`Gsu::run_until`], with `engine` running the instructions that its compiled code can
    /// ([`Gsu::compiled_may_run`]) and the interpreter the others.
    pub fn run_compiled(&mut self, target: u64, rom: &[u8], ram: &mut [u8], engine: &mut dyn GsuEngine) {
        self.run(target, rom, ram, Some(engine), Reach::Target);
    }

    /// [`Gsu::run_compiled`] (with the interpreter alone without `engine`), but stopping before
    /// a STOP that it would run: the master cycle at which the STOP is next, if it stopped
    /// there. Runs up to that cycle leave it, runs up to a later one run it. (Compiled code
    /// leaves STOP to the interpreter's step.)
    pub fn run_before_stop(
        &mut self,
        target: u64,
        rom: &[u8],
        ram: &mut [u8],
        engine: Option<&mut dyn GsuEngine>,
    ) -> Option<u64> {
        self.run(target, rom, ram, engine, Reach::BeforeStop)
    }

    /// [`Gsu::run_before_stop`], but leaving the clock where the chip starts to wait for the
    /// S-CPU to give it ROM or RAM, if it does ([`Gsu::waits`]): it has run up to the target,
    /// to the STOP that is next, or to its wait.
    pub fn run_ahead(&mut self, target: u64, rom: &[u8], ram: &mut [u8], engine: Option<&mut dyn GsuEngine>) {
        self.run(target, rom, ram, engine, Reach::Ahead);
    }

    fn run(
        &mut self,
        target: u64,
        rom: &[u8],
        ram: &mut [u8],
        mut engine: Option<&mut dyn GsuEngine>,
        reach: Reach,
    ) -> Option<u64> {
        while self.clock < target {
            if !self.running() || !self.granted() {
                if reach != Reach::Ahead {
                    self.clock = target;
                }
                break;
            }
            if reach != Reach::Target && self.pipe == 0x00 {
                return Some(self.clock);
            }
            if let Some(e) = engine.as_deref_mut()
                && self.compiled_may_run(rom)
            {
                // Recording, compiled code runs no longer than the journal has room for.
                let to = if self.journal.limit == 0 {
                    target
                } else {
                    if self.journal.limit - self.journal.len < JOURNAL_ROOM as u64 {
                        self.journal.record(JOURNAL_ROOM);
                    }
                    target.min(self.clock + RECORDED_RUN)
                };
                match e.run(self, to, rom, ram) {
                    Ran::Compiled => continue,
                    Ran::Nothing => {}
                    Ran::New => {
                        let mut count = 0;
                        let goes_on = loop {
                            self.interpret(0, false, &mut Mem { rom, ram });
                            count += 1;
                            if self.jumped {
                                break false;
                            }
                            let stop = reach != Reach::Target && self.pipe == 0x00;
                            if self.clock >= target || !self.running() || !self.granted() || stop {
                                break true;
                            }
                        };
                        e.ran_new(count, goes_on.then(|| self.r[15].wrapping_sub(1)));
                        continue;
                    }
                }
            }
            // Only the S-CPU takes ROM and RAM back from the chip: given both, it runs on.
            let to = if engine.is_none() && self.given_both() { target } else { 0 };
            self.interpret(to, reach != Reach::Target, &mut Mem { rom, ram });
        }
        None
    }

    /// Run the instruction in the pipeline, which [`Gsu::granted`] lets run, and those after
    /// it while the clock is before master cycle `target`, up to a STOP that ran, or that is
    /// next with `before_stop`. With `target` after the clock, the chip has ROM and RAM both
    /// given to it.
    #[inline(never)]
    fn interpret(&mut self, target: u64, before_stop: bool, mem: &mut Mem) {
        loop {
            let op = self.pipe;
            self.pay();
            self.read_rom_buffer(mem);
            self.read_code(self.r[15], mem);
            self.finish(op, mem);
            if self.clock >= target || op == 0x00 || before_stop && self.pipe == 0x00 {
                return;
            }
        }
    }

    /// The chip runs, but waits for the S-CPU to give it ROM or RAM for the instruction in
    /// its pipeline.
    pub fn waits(&self) -> bool {
        self.running() && !self.granted()
    }

    /// Record the chip's writes to RAM from now on, after those recorded already, to go back
    /// to a copy of it as it was when it started ([`Gsu::go_back`]).
    pub fn record(&mut self) {
        self.journal.record(JOURNAL_ROOM);
    }

    /// Stop recording the chip's writes to RAM, keeping those recorded.
    pub fn pause(&mut self) {
        self.journal.limit = 0;
    }

    /// Stop recording the chip's writes to RAM, and forget those recorded.
    pub fn forget(&mut self) {
        self.journal.clear();
    }

    /// Go back to `back`, the chip as it was when it started recording its writes to RAM,
    /// undoing them in `ram`.
    pub fn go_back(&mut self, back: &Gsu, ram: &mut [u8]) {
        self.journal.undo(ram);
        let mut journal = std::mem::take(&mut self.journal);
        journal.clear();
        self.clone_from(back);
        self.journal = journal;
    }

    /// Undo in `ram`, a copy of RAM, the writes that the chip has recorded.
    pub fn unwrite(&self, ram: &mut [u8]) {
        self.journal.undo(ram);
    }

    /// Whether compiled code may run the instruction in the pipeline: ROM and RAM are both
    /// the GSU's, and the instruction was read right after the instruction before it, which
    /// did not jump (it is not the one after a jump, whose next byte comes from the jump's
    /// target), either from the cache at the cost of its cycle, loading nothing (on the MC1,
    /// maybe read again from ROM, [`Gsu::code_refilled`]), the cache still holding it (the
    /// S-CPU has not written another there since), or from ROM alone
    /// ([`Gsu::code_from_rom`]), fetched ahead if the GSU runs at 10 MHz and not at 21, ROM
    /// holding it in the code's bank (which the S-CPU has not changed since).
    pub fn compiled_may_run(&self, rom: &[u8]) -> bool {
        let both = scmr::RON | scmr::RAN;
        let pc = self.r[15].wrapping_sub(1);
        let f = self.fetch;
        let read = if f.cached {
            let refill = Fetch { src: Source::Rom, cached: true, refill: true, ..Fetch::default() };
            (f == Fetch { src: f.src, cached: true, ..Fetch::default() } || f == refill)
                && self.cache[usize::from(pc) % CACHE_SIZE] == self.pipe
        } else {
            f == Fetch { src: Source::Rom, loads: 1, from: f.from, ready: f.ready, ..Fetch::default() }
                && (f.ready != 0) == (self.clsr & 1 == 0)
                && place(self.pbr) == Source::Rom
                && self.rom_code_byte(pc, rom) == self.pipe
        };
        self.scmr & both == both && read && self.origin == u32::from(pc) && !self.jumped
    }

    /// Whether the instruction in the pipeline, which compiled code may run, was read from ROM
    /// rather than the cache.
    pub fn code_from_rom(&self) -> bool {
        !self.fetch.cached
    }

    /// Whether the MC1 read the instruction in the pipeline, which compiled code may run from
    /// the cache, again from ROM, the byte before having come from there: it costs a cycle
    /// more, and keeps ROM busy for an access.
    pub fn code_refilled(&self) -> bool {
        self.fetch.refill
    }

    /// Whether the MC1 fills the line of the cache that holds `addr` as it reads its bytes.
    pub fn fills_line_of(&self, addr: u16) -> bool {
        self.filling != NO_LINE && usize::from(self.filling) == usize::from(addr >> 4) % LINES
    }

    /// The byte of code at `addr` of the code's bank in ROM, which that bank holds.
    pub fn rom_code_byte(&self, addr: u16, rom: &[u8]) -> u8 {
        Mem { rom, ram: &mut [] }.rom_byte(self.pbr, addr)
    }

    /// The byte of code at `addr` of the code's bank as compiled code will find it: the
    /// cache's, if it holds `addr` (loaded already, or as it will be), `None` otherwise.
    pub fn code_byte(&self, addr: u16, rom: &[u8], ram: &mut [u8]) -> Option<u8> {
        if !self.cached(addr) {
            return None;
        }
        let i = usize::from(addr) % CACHE_SIZE;
        if self.loaded[i >> 4] & 1 << (addr & 15) != 0 {
            return Some(self.cache[i]);
        }
        Some(Mem { rom, ram }.read(self.pbr, addr))
    }

    /// Whether ROM and RAM are both given to the GSU.
    fn given_both(&self) -> bool {
        let both = scmr::RON | scmr::RAN;
        self.scmr & both == both
    }

    /// Whether the instruction in the pipeline can run: it needs no ROM or RAM that the S-CPU
    /// keeps. With both given to the GSU, as they mostly are while it runs, any can.
    fn granted(&self) -> bool {
        if self.given_both() {
            return true;
        }
        let (rom, ram) = self.needs();
        (!rom || self.scmr & scmr::RON != 0) && (!ram || self.scmr & scmr::RAN != 0)
    }

    /// Whether the instruction in the pipeline needs ROM, and RAM: to fetch it or the bytes of
    /// the cache's lines before it; to read the ROM buffer, whose read waits for ROM after a
    /// change of R14 (GETB, GETBH, GETBL, GETBS, GETC, ROMB); to read or write RAM (LDB, LDW,
    /// LM, LMS, STB, STW, SM, SMS, SBK, RPIX, and a PLOT that sends a row of pixels there).
    fn needs(&self) -> (bool, bool) {
        let (op, alt) = (self.pipe, (self.sfr >> 8) as u8 & 3);
        let code = (self.fetch.loads > 0).then_some(self.fetch.src);
        let rom = self.rom_due && (op == 0xEF || op == 0xDF && alt != 2);
        let ram = match op {
            0x30..=0x3B | 0x40..=0x4B | 0x90 => true,
            0x4C => alt & 1 != 0 || self.plot_reaches_ram(),
            0xA0..=0xAF | 0xF0..=0xFF => alt != 0,
            _ => false,
        };
        (rom || code == Some(Source::Rom), ram || code == Some(Source::Ram))
    }

    // ------------------------------------------------------------------ time

    /// Master cycles of `n` cycles of the GSU.
    fn cycles(&self, n: u64) -> u64 {
        if self.clsr & 1 != 0 { n } else { n * 2 }
    }

    /// Cycles of an access to ROM or RAM.
    fn access(&self) -> u64 {
        if self.clsr & 1 != 0 { 5 } else { 3 }
    }

    /// Master cycles that the multiplier takes beyond its instruction's cycle: for FMULT and
    /// LMULT (`long`), or MULT and UMULT. The MC1 multiplies at the standard speed whatever
    /// CFGR's MS0.
    pub fn multiply_wait(&self, long: bool) -> u64 {
        let n = match (long, self.cfgr & 0x20 != 0 && self.version != MC1) {
            (false, false) => 1,
            (false, true) => 0,
            (true, false) => 7,
            (true, true) => 3,
        };
        self.cycles(n)
    }

    /// Master cycles of a byte of code from the cache.
    pub fn cache_cycles(&self) -> u64 {
        self.cycles(1)
    }

    /// Master cycles that a load of a byte (`byte`) or a word takes once RAM is free, and for
    /// which a store holds it.
    pub fn ram_cycles(&self, byte: bool) -> u64 {
        self.cycles(if byte { self.access() + 1 } else { self.access() * 2 })
    }

    /// Master cycles from the ROM buffer's read until its byte is there, ROM being free.
    pub fn rom_buffer_cycles(&self) -> u64 {
        self.cycles(self.access() + 2)
    }

    /// Master cycles of a byte of code read from ROM or RAM.
    pub fn fetch_cycles(&self) -> u64 {
        self.cycles(self.access())
    }

    /// Let `n` cycles pass.
    fn wait(&mut self, n: u64) {
        self.clock += self.cycles(n);
    }

    /// Wait for RAM to be free, the row of pixels due to go there having gone first.
    fn wait_ram(&mut self) {
        self.write_row_due();
        self.clock = self.clock.max(self.ram_free);
    }

    /// Send a full row of pixels, plotted a while ago, to RAM from now on, or after the code
    /// being fetched ahead from there.
    fn write_row_due(&mut self) {
        if self.row_due != 0 {
            self.clock = self.clock.max(self.ram_free);
            let bytes = u64::from(self.planes());
            let n = std::mem::take(&mut self.row_due);
            self.hold_ram(n, bytes);
        }
    }

    /// Have RAM busy from now with a write of `bytes` that takes `n` master cycles. While code
    /// is fetched ahead from there at 10 MHz, the write starts after that fetch, and holds up
    /// the next for 2 cycles a byte.
    fn hold_ram(&mut self, n: u64, bytes: u64) {
        if self.fetching_ram() {
            let start = self.clock.max(self.fetch.ready);
            self.ram_free = start + n;
            self.code_free = start + self.cycles(2 * bytes);
        } else {
            self.ram_free = self.clock + n;
            self.code_free = self.ram_free;
        }
    }

    /// Wait for RAM to read from it: a byte of code being fetched ahead from there goes first.
    /// Code is then fetched again without a pause ([`Gsu::pay`]).
    fn wait_ram_read(&mut self) {
        self.wait_ram();
        if self.fetch.ready != 0 && self.fetch.src == Source::Ram {
            self.clock = self.clock.max(self.fetch.ready);
        }
        self.chained = true;
    }

    /// Whether code is being fetched ahead from RAM, at 10 MHz.
    fn fetching_ram(&self) -> bool {
        self.fetch.ready != 0 && self.fetch.src == Source::Ram
    }

    /// The master cycle from which `src` can be read for code fetched ahead, from `at`: RAM
    /// once its writes let it (a full row of pixels waiting to go waits for the next plot or
    /// read of RAM), ROM once the ROM buffer has its byte.
    fn code_bus(&self, src: Source, at: u64) -> u64 {
        match src {
            Source::Rom => at.max(self.rom_ready).max(self.rom_free),
            Source::Ram => at.max(self.code_free),
        }
    }

    /// At 10 MHz, start loading the byte of code in the pipeline from ROM or RAM.
    fn fetch_ahead(&mut self) {
        if self.clsr & 1 == 0 && self.fetch.loads > 0 {
            let start = self.code_bus(self.fetch.src, self.clock);
            self.fetch.from = self.clock;
            self.fetch.ready = start + self.cycles(self.access() * u64::from(self.fetch.loads));
        }
    }

    /// Pay for the byte of code in the pipeline. One fetched ahead at 10 MHz is there at its
    /// time, unless the instruction before took more than its cycle: then it is fetched again
    /// once that ends and the first fetch has, a cycle later unless the instruction ended
    /// reading RAM.
    #[inline]
    fn pay(&mut self) {
        // Most bytes come from the cache, and cost its cycle only. The fields are read where
        // they are: a copy of them all, which the instruction before has just written one by
        // one, would wait for those writes to reach the host's cache.
        let f = &self.fetch;
        if f.ready == 0 && f.loads == 0 && !f.refill {
            if f.cached {
                self.wait(1);
            }
            self.chained = false;
            return;
        }
        self.pay_loads();
    }

    /// [`Gsu::pay`] for a byte read from ROM or RAM, or after cache lines were loaded.
    #[inline(never)]
    fn pay_loads(&mut self) {
        let f = self.fetch;
        if f.ready != 0 {
            let mut ready = f.ready;
            if self.clock > f.from {
                let pause = if self.chained { 0 } else { self.cycles(1) };
                let start = self.code_bus(f.src, (self.clock + pause).max(f.ready));
                ready = start + self.cycles(self.access() * u64::from(f.loads));
            }
            self.clock = self.clock.max(ready);
        } else if f.loads > 0 {
            match f.src {
                Source::Rom => self.clock = self.clock.max(self.rom_ready).max(self.rom_free),
                Source::Ram => self.wait_ram(),
            }
            self.wait(self.access() * u64::from(f.loads));
        }
        if f.cached {
            let busy = self.clock + self.cycles(self.access());
            self.wait(1 + u64::from(f.refill));
            if f.refill {
                match f.src {
                    Source::Ram => {
                        self.ram_free = self.ram_free.max(busy);
                        self.code_free = self.code_free.max(busy);
                    }
                    Source::Rom => self.rom_free = self.rom_free.max(busy),
                }
            }
        }
        self.chained = false;
    }

    // ------------------------------------------------------------------ code

    /// Whether `addr` of the code's bank lies in what the cache holds.
    fn cached(&self, addr: u16) -> bool {
        usize::from(addr.wrapping_sub(self.cbr)) < CACHE_SIZE
    }

    /// Whether the line of the cache that holds `addr`, if the cache does, has all its bytes.
    fn line_loaded(&self, addr: u16) -> bool {
        self.loaded[usize::from(addr >> 4) % LINES] == 0xFFFF
    }

    /// Load the bytes `first..=last` of a line into the cache, those that are not there: how
    /// many were not.
    fn load(&mut self, first: u16, last: u16, mem: &Mem) -> u8 {
        let line = usize::from(first >> 4) % LINES;
        let run = (0xFFFF >> (15 - (last & 15))) & (0xFFFF << (first & 15));
        let mut missing = run & !self.loaded[line];
        let n = missing.count_ones() as u8;
        self.loaded[line] |= missing;
        while missing != 0 {
            let addr = first & !15 | missing.trailing_zeros() as u16;
            self.cache[usize::from(addr) % CACHE_SIZE] = mem.read(self.pbr, addr);
            missing &= missing - 1;
        }
        n
    }

    /// Read the byte of code at `addr` into the pipeline. After a jump, the cache loads the
    /// rest of the line it leaves and the bytes before `addr` of the line it enters, if those
    /// lines are the cache's and not all loaded: they cost a fetch each.
    #[inline]
    fn read_code(&mut self, addr: u16, mem: &Mem) {
        // Mostly, the byte after the last one, which the cache has: nothing to load. The MC1
        // reads it again after a byte from ROM or RAM, and fills the line it enters. On the
        // GSU-2, a jump to a byte that the cache has loads nothing either if the line it
        // leaves is all loaded, or not the cache's: most jumps of a loop, once it has run. The
        // bytes before the one it goes to are there, as lines load from their first byte on.
        let (i, bit) = (usize::from(addr) % CACHE_SIZE, 1u16 << (addr & 15));
        let next = self.origin == u32::from(addr.wrapping_sub(1));
        let there = self.cached(addr)
            && self.loaded[i >> 4] & bit != 0
            && if self.version == MC1 {
                let there = next && self.fetch.loads == 0;
                if there && bit == 1 {
                    self.filling = (i >> 4) as u8;
                }
                there
            } else {
                debug_assert_eq!(!self.loaded[i >> 4] & (bit - 1), 0, "a line loaded from its middle, at {addr:04X}");
                let from = self.origin as u16;
                next || !self.cached(from) || self.line_loaded(from)
            };
        if there {
            self.origin = u32::from(addr);
            self.pipe = self.cache[i];
            self.fetch = Fetch { src: place(self.pbr), cached: true, ..Fetch::default() };
            return;
        }
        self.read_code_loading(addr, mem);
    }

    /// [`Gsu::read_code`] after a jump that may load bytes, or for a byte that the cache does
    /// not have.
    #[inline(never)]
    fn read_code_loading(&mut self, addr: u16, mem: &Mem) {
        if self.version == MC1 {
            return self.read_code_mc1(addr, mem);
        }
        let mut loads = 0u8;
        if self.origin != u32::from(addr.wrapping_sub(1)) {
            if self.origin != NO_ORIGIN {
                let from = self.origin as u16;
                if self.cached(from) && from & 15 != 15 {
                    loads += self.load(from.wrapping_add(1), from | 15, mem);
                }
            }
            if self.cached(addr) && addr & 15 != 0 {
                loads += self.load(addr & !15, addr - 1, mem);
            }
        }
        self.origin = u32::from(addr);
        let src = place(self.pbr);
        if self.cached(addr) {
            let fresh = self.load(addr, addr, mem) != 0;
            self.pipe = self.cache[usize::from(addr) % CACHE_SIZE];
            self.fetch = Fetch { src, loads: loads + u8::from(fresh), cached: !fresh, ..Fetch::default() };
        } else {
            self.pipe = mem.read(self.pbr, addr);
            self.fetch = Fetch { src, loads: loads + 1, cached: false, ..Fetch::default() };
        }
        self.fetch_ahead();
    }

    /// Read the byte of code at `addr` into the pipeline, on the MC1. Its cache fills a line
    /// only from the line's first byte on, as the GSU runs into it or jumps there, and across
    /// jumps within the line; a line entered elsewhere (a jump to its middle, the start)
    /// keeps none of the bytes read from there, and no line is completed or loaded ahead. A
    /// byte that the cache has, right after one read from ROM or RAM (the first of a line,
    /// run into from a line that the cache does not have), is read from there again too: it
    /// takes a cycle more than from the cache, and keeps ROM or RAM busy for an access.
    fn read_code_mc1(&mut self, addr: u16, mem: &Mem) {
        let sequential = self.origin == u32::from(addr.wrapping_sub(1));
        self.origin = u32::from(addr);
        let src = place(self.pbr);
        if !self.cached(addr) {
            self.filling = NO_LINE;
            self.pipe = mem.read(self.pbr, addr);
            self.fetch = Fetch { src, loads: 1, ..Fetch::default() };
        } else {
            let (line, bit) = ((usize::from(addr >> 4) % LINES) as u8, 1 << (addr & 15));
            if addr & 15 == 0 {
                self.filling = line;
            } else if !sequential && self.filling != line {
                self.filling = NO_LINE;
            }
            let i = usize::from(addr) % CACHE_SIZE;
            if self.loaded[usize::from(line)] & bit != 0 {
                self.pipe = self.cache[i];
                let refill = sequential && self.fetch.loads > 0;
                self.fetch = Fetch { src, cached: true, refill, ..Fetch::default() };
            } else {
                self.pipe = mem.read(self.pbr, addr);
                if self.filling == line {
                    self.cache[i] = self.pipe;
                    self.loaded[usize::from(line)] |= bit;
                }
                self.fetch = Fetch { src, loads: 1, ..Fetch::default() };
            }
        }
        self.fetch_ahead();
    }

    /// Empty the cache, which now holds the code from `cbr`.
    fn flush_cache(&mut self, cbr: u16) {
        self.cbr = cbr;
        self.loaded = [0; LINES];
        self.filling = NO_LINE;
    }

    /// The next byte of code, as an operand of the instruction.
    #[inline(always)]
    fn operand(&mut self, mem: &Mem) -> u8 {
        self.r[15] = self.r[15].wrapping_add(1);
        let v = self.pipe;
        self.pay();
        self.read_code(self.r[15], mem);
        v
    }

    /// Start at R15, as the S-CPU writes it.
    fn start(&mut self, mem: &Mem) {
        self.sfr |= sfr::GO;
        self.origin = NO_ORIGIN;
        self.filling = NO_LINE;
        self.read_code(self.r[15], mem);
        self.r[15] = self.r[15].wrapping_add(1);
    }

    // ------------------------------------------------------------------ registers

    #[inline]
    fn write_reg(&mut self, n: u8, v: u16) {
        self.r[usize::from(n & 15)] = v;
        match n {
            14 => self.rom_due = true,
            15 => self.jumped = true,
            _ => {}
        }
    }

    fn src(&self) -> u16 {
        self.r[usize::from(self.sreg & 15)]
    }

    fn set_flag(&mut self, flag: u16, on: bool) {
        if on {
            self.sfr |= flag;
        } else {
            self.sfr &= !flag;
        }
    }

    fn flag(&self, flag: u16) -> bool {
        self.sfr & flag != 0
    }

    /// S and Z of a 16-bit result.
    #[inline]
    fn sz(&mut self, v: u16) {
        self.set_flag(sfr::S, v & 0x8000 != 0);
        self.set_flag(sfr::Z, v == 0);
    }

    /// Write a result to the destination register, with S and Z.
    #[inline]
    fn result(&mut self, v: u16) {
        self.sz(v);
        self.write_reg(self.dreg, v);
    }

    /// The colour register as COLOR or GETC set it to `v`, with POR's nibble options.
    fn set_color(&mut self, mut v: u8) {
        if self.por & por::HIGH_NIBBLE != 0 {
            v = (v & 0xF0) | (v >> 4);
        }
        self.colr = if self.por & por::FREEZE_HIGH != 0 { (self.colr & 0xF0) | (v & 0x0F) } else { v };
    }

    // ------------------------------------------------------------------ RAM and ROM

    /// Read a byte of RAM for the instruction.
    fn load_byte(&mut self, addr: u16, mem: &Mem) -> u8 {
        self.wait_ram_read();
        self.clock += self.ram_cycles(true);
        self.ram_addr = addr;
        mem.ram_byte(self.rambr, addr)
    }

    /// Read a word of RAM: at an odd address, the byte there is its low byte and the one
    /// before it the high one.
    fn load_word(&mut self, addr: u16, mem: &Mem) -> u16 {
        self.wait_ram_read();
        self.clock += self.ram_cycles(false);
        self.ram_addr = addr;
        u16::from(mem.ram_byte(self.rambr, addr)) | u16::from(mem.ram_byte(self.rambr, addr ^ 1)) << 8
    }

    /// Write `v` at `offset` of RAM, if there is RAM, recording the write if the chip records.
    fn poke(&mut self, mem: &mut Mem, offset: Option<usize>, v: u8) {
        if let Some(o) = offset {
            self.journal.note(o, mem.ram[o]);
            mem.ram[o] = v;
        }
    }

    /// Write a byte to RAM through the write buffer.
    fn store_byte(&mut self, addr: u16, v: u8, mem: &mut Mem) {
        self.ram_addr = addr;
        self.poke(mem, mem.ram_offset(self.rambr, addr), v);
        self.hold_ram(self.ram_cycles(true), 1);
    }

    fn store_word(&mut self, addr: u16, v: u16, mem: &mut Mem) {
        self.ram_addr = addr;
        self.poke(mem, mem.ram_offset(self.rambr, addr), v as u8);
        self.poke(mem, mem.ram_offset(self.rambr, addr ^ 1), (v >> 8) as u8);
        self.hold_ram(self.ram_cycles(false), 2);
    }

    /// The byte of the ROM buffer, once it is there.
    fn rom_byte(&mut self) -> u8 {
        self.clock = self.clock.max(self.rom_ready);
        self.rom_buffer
    }

    // ------------------------------------------------------------------ pixels

    /// Bitplanes of a pixel: 2, 4 or 8.
    fn planes(&self) -> u8 {
        match self.scmr & 3 {
            0 => 2,
            3 => 8,
            _ => 4,
        }
    }

    /// The offset in RAM of the row of 8 pixels whose first is at (`x`, `y`), in its first
    /// bitplane (SCBR gives the screen's in KiB); the others follow two by two, every 16
    /// bytes.
    fn row_addr(&self, x: u8, y: u8) -> u32 {
        let (x, y) = (u32::from(x), u32::from(y));
        let height = (self.scmr >> 2) & 1 | (self.scmr >> 4) & 2;
        let tile = if self.por & por::OBJ != 0 || height == 3 {
            (y >> 7) << 9 | (x >> 7) << 8 | ((y >> 3) & 15) << 4 | ((x >> 3) & 15)
        } else {
            let column = [16, 20, 24][usize::from(height)];
            (x >> 3) * column + (y >> 3)
        };
        (u32::from(self.scbr) << 10) + tile * 8 * u32::from(self.planes()) + (y & 7) * 2
    }

    /// Bitplane `p`'s byte of the row at `addr`.
    fn plane_addr(addr: u32, p: u8) -> u32 {
        addr + u32::from(p >> 1) * 16 + u32::from(p & 1)
    }

    /// Write `row`'s plotted pixels into RAM; whether all 8 were.
    fn write_row(&mut self, row: &Row, mem: &mut Mem) -> bool {
        let addr = self.row_addr(row.x, row.y);
        // Pixel i is bit 7 - i of a bitplane's byte.
        let plotted = row.flags.reverse_bits();
        let colors = u64::from_le_bytes(row.colors);
        for p in 0..self.planes() {
            // Bit p of each pixel's colour, gathered into a byte: the multiplier moves byte i's
            // bit 0 to bit 63 - i, with no two of the products overlapping.
            let bits = (((colors >> p) & 0x0101_0101_0101_0101).wrapping_mul(0x8040_2010_0804_0201) >> 56) as u8;
            let a = Self::plane_addr(addr, p);
            self.poke(mem, mem.pixel_offset(a), mem.pixel_byte(a) & !plotted | bits & plotted);
        }
        row.flags == 0xFF
    }

    /// Master cycles that writing a row to RAM takes: a write a bitplane, and a read before
    /// it if not all its pixels were plotted.
    fn row_cycles(&self, full: bool) -> u64 {
        let planes = u64::from(self.planes());
        self.cycles(planes * self.access() * if full { 1 } else { 2 } + 1)
    }

    /// Send the row being plotted to RAM: a full one when the next plot or other access to
    /// RAM comes, the others now, once RAM is free. Code fetched ahead from RAM at 10 MHz
    /// waits for the read of each bitplane of the latter and 2 cycles of its write.
    fn send_row(&mut self, mem: &mut Mem) {
        let row = std::mem::take(&mut self.primary);
        if self.write_row(&row, mem) {
            self.write_row_due();
            self.row_due = self.row_cycles(true);
        } else {
            self.wait_ram();
            let planes = u64::from(self.planes());
            self.hold_ram(self.row_cycles(false), planes);
            if self.fetching_ram() {
                self.code_free += self.cycles(planes * (self.access() + 1));
            }
        }
    }

    /// Whether PLOT would send a row of pixels to RAM: one due to go, the one being plotted if
    /// it leaves it, or if it fills it.
    fn plot_reaches_ram(&self) -> bool {
        let (x, y, row) = (self.r[1] as u8, self.r[2] as u8, &self.primary);
        let same = row.x == x & 0xF8 && row.y == y;
        self.row_due != 0 || row.flags != 0 && !same || (if same { row.flags } else { 0 }) | 1 << (x & 7) == 0xFF
    }

    fn plot(&mut self, mem: &mut Mem) {
        let (x, y) = (self.r[1] as u8, self.r[2] as u8);
        self.write_reg(1, self.r[1].wrapping_add(1));
        let planes = self.planes();
        let mut color = self.colr;
        if self.por & por::DITHER != 0 && planes != 8 && (x ^ y) & 1 != 0 {
            color >>= 4;
        }
        let mask = match planes {
            2 => 0x03,
            4 => 0x0F,
            _ if self.por & por::FREEZE_HIGH != 0 => 0x0F,
            _ => 0xFF,
        };
        if self.por & por::OPAQUE == 0 && color & mask == 0 {
            return;
        }
        if self.primary.flags != 0 && (self.primary.x != x & 0xF8 || self.primary.y != y) {
            self.send_row(mem);
        }
        self.write_row_due();
        let row = &mut self.primary;
        (row.x, row.y) = (x & 0xF8, y);
        row.colors[usize::from(x & 7)] = color;
        row.flags |= 1 << (x & 7);
        if row.flags == 0xFF {
            self.send_row(mem);
        }
    }

    /// RPIX: the colour of the pixel at (R1, R2), from RAM, the pixel cache having gone there
    /// first. A row being plotted goes in its time; a full row of 4 or 8 bitplanes waiting to
    /// go takes its own, one of 2 none.
    fn rpix(&mut self, mem: &mut Mem) -> u16 {
        if self.planes() == 2 {
            self.row_due = 0;
        }
        let row = std::mem::take(&mut self.primary);
        if row.flags != 0 {
            self.write_row(&row, mem);
        }
        self.wait_ram_read();
        let planes = self.planes();
        self.wait(u64::from(planes) * self.access() * 3 + 1);
        (self.ram_free, self.code_free) = (self.clock, self.clock);
        let (x, y) = (self.r[1] as u8, self.r[2] as u8);
        let addr = self.row_addr(x & 0xF8, y);
        let mut color = 0u16;
        for p in 0..planes {
            let byte = mem.pixel_byte(Self::plane_addr(addr, p));
            color |= u16::from(byte >> (7 - (x & 7)) & 1) << p;
        }
        color
    }

    // ------------------------------------------------------------------ instructions

    /// Have the ROM buffer read [ROMBR:R14], as an instruction starts after R14 changed, once
    /// ROM is the GSU's.
    fn read_rom_buffer(&mut self, mem: &Mem) {
        if self.rom_due && self.scmr & scmr::RON != 0 {
            self.rom_due = false;
            self.rom_buffer = mem.rom_byte(self.rombr, self.r[14]);
            self.rom_ready = self.clock.max(self.rom_free) + self.rom_buffer_cycles();
        }
    }

    /// Run instruction `op`, its next byte read: the prefixes before it end with it unless it
    /// is one or a branch, and R15 steps on unless it jumped.
    #[inline(always)]
    fn finish(&mut self, op: u8, mem: &mut Mem) {
        self.jumped = false;
        if self.execute(op, mem) {
            self.sfr &= !(sfr::ALT1 | sfr::ALT2 | sfr::B);
            (self.sreg, self.dreg) = (0, 0);
        }
        if !self.jumped {
            self.r[15] = self.r[15].wrapping_add(1);
        }
    }

    /// Run instruction `op`; whether it ends the prefixes before it.
    ///
    /// The opcodes are listed one by one for the compiler to jump to an instruction by a table:
    /// given ranges, it tests one after the other, a dozen before it gets to the last ones.
    #[expect(clippy::manual_range_patterns, reason = "ranges are tested one after the other")]
    #[inline(always)]
    fn execute(&mut self, op: u8, mem: &mut Mem) -> bool {
        // ALT3 is ALT1 where it has no meaning of its own.
        let alt = (self.sfr >> 8) as u8 & 3;
        let alt1 = alt & 1 != 0;
        let n = op & 15;
        let rn = self.r[usize::from(n)];
        let s = self.src();
        match op {
            0x00 => {
                // STOP.
                self.sfr = (self.sfr & !sfr::GO) | sfr::IRQ;
            }
            0x01 => {}
            0x02 => {
                // CACHE: from the line of the next byte, which is loaded with those before it.
                let cbr = self.r[15] & 0xFFF0;
                if self.cbr != cbr {
                    self.flush_cache(cbr);
                    self.origin = NO_ORIGIN;
                    self.read_code(self.r[15], mem);
                }
            }
            0x03 => {
                self.set_flag(sfr::CY, s & 1 != 0);
                self.result(s >> 1);
            }
            0x04 => {
                let v = s << 1 | u16::from(self.flag(sfr::CY));
                self.set_flag(sfr::CY, s & 0x8000 != 0);
                self.result(v);
            }
            0x05 | 0x06 | 0x07 | 0x08 | 0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x0E | 0x0F => {
                let offset = self.operand(mem) as i8;
                let (sign, over) = (self.flag(sfr::S), self.flag(sfr::OV));
                let taken = match op {
                    0x05 => true,
                    0x06 => sign == over,
                    0x07 => sign != over,
                    0x08 => !self.flag(sfr::Z),
                    0x09 => self.flag(sfr::Z),
                    0x0A => !sign,
                    0x0B => sign,
                    0x0C => !self.flag(sfr::CY),
                    0x0D => self.flag(sfr::CY),
                    0x0E => !over,
                    _ => over,
                };
                if taken {
                    self.write_reg(15, self.r[15].wrapping_add(offset as u16));
                }
                return false;
            }
            0x10 | 0x11 | 0x12 | 0x13 | 0x14 | 0x15 | 0x16 | 0x17 | 0x18 | 0x19 | 0x1A | 0x1B | 0x1C | 0x1D | 0x1E
            | 0x1F => {
                if !self.flag(sfr::B) {
                    // TO.
                    self.dreg = n;
                    return false;
                }
                // MOVE.
                self.write_reg(n, s);
            }
            0x20 | 0x21 | 0x22 | 0x23 | 0x24 | 0x25 | 0x26 | 0x27 | 0x28 | 0x29 | 0x2A | 0x2B | 0x2C | 0x2D | 0x2E
            | 0x2F => {
                // WITH.
                (self.sreg, self.dreg) = (n, n);
                self.sfr |= sfr::B;
                return false;
            }
            0x30 | 0x31 | 0x32 | 0x33 | 0x34 | 0x35 | 0x36 | 0x37 | 0x38 | 0x39 | 0x3A | 0x3B => {
                self.wait_ram();
                if alt1 {
                    self.store_byte(rn, s as u8, mem);
                } else {
                    self.store_word(rn, s, mem);
                }
            }
            0x3C => {
                // LOOP.
                let count = self.r[12].wrapping_sub(1);
                self.r[12] = count;
                self.sz(count);
                if count != 0 {
                    self.write_reg(15, self.r[13]);
                }
            }
            0x3D => {
                self.sfr |= sfr::ALT1;
                return false;
            }
            0x3E => {
                self.sfr |= sfr::ALT2;
                return false;
            }
            0x3F => {
                self.sfr |= sfr::ALT1 | sfr::ALT2;
                return false;
            }
            0x40 | 0x41 | 0x42 | 0x43 | 0x44 | 0x45 | 0x46 | 0x47 | 0x48 | 0x49 | 0x4A | 0x4B => {
                let v = if alt1 { u16::from(self.load_byte(rn, mem)) } else { self.load_word(rn, mem) };
                self.write_reg(self.dreg, v);
            }
            0x4C if alt1 => {
                let color = self.rpix(mem);
                self.result(color);
            }
            0x4C => self.plot(mem),
            0x4D => self.result(s.rotate_left(8)),
            0x4E if alt1 => self.por = s as u8 & 0x1F,
            0x4E => self.set_color(s as u8),
            0x4F => self.result(!s),
            0x50 | 0x51 | 0x52 | 0x53 | 0x54 | 0x55 | 0x56 | 0x57 | 0x58 | 0x59 | 0x5A | 0x5B | 0x5C | 0x5D | 0x5E
            | 0x5F => {
                let b = if alt & 2 != 0 { u16::from(n) } else { rn };
                let carry = u32::from(alt1 && self.flag(sfr::CY));
                let sum = u32::from(s) + u32::from(b) + carry;
                let v = sum as u16;
                self.set_flag(sfr::CY, sum > 0xFFFF);
                self.set_flag(sfr::OV, !(s ^ b) & (s ^ v) & 0x8000 != 0);
                self.result(v);
            }
            0x60 | 0x61 | 0x62 | 0x63 | 0x64 | 0x65 | 0x66 | 0x67 | 0x68 | 0x69 | 0x6A | 0x6B | 0x6C | 0x6D | 0x6E
            | 0x6F => {
                // SUB, SBC, SUB #n, CMP.
                let b = if alt == 2 { u16::from(n) } else { rn };
                let borrow = i32::from(alt == 1 && !self.flag(sfr::CY));
                let diff = i32::from(s) - i32::from(b) - borrow;
                let v = diff as u16;
                self.set_flag(sfr::CY, diff >= 0);
                self.set_flag(sfr::OV, (s ^ b) & (s ^ v) & 0x8000 != 0);
                if alt == 3 {
                    self.sz(v);
                } else {
                    self.result(v);
                }
            }
            0x70 => {
                // MERGE.
                let v = (self.r[7] & 0xFF00) | self.r[8] >> 8;
                self.set_flag(sfr::S, v & 0x8080 != 0);
                self.set_flag(sfr::OV, v & 0xC0C0 != 0);
                self.set_flag(sfr::CY, v & 0xE0E0 != 0);
                self.set_flag(sfr::Z, v & 0xF0F0 != 0);
                self.write_reg(self.dreg, v);
            }
            0x71 | 0x72 | 0x73 | 0x74 | 0x75 | 0x76 | 0x77 | 0x78 | 0x79 | 0x7A | 0x7B | 0x7C | 0x7D | 0x7E | 0x7F => {
                let b = if alt & 2 != 0 { u16::from(n) } else { rn };
                self.result(if alt1 { s & !b } else { s & b });
            }
            0x80 | 0x81 | 0x82 | 0x83 | 0x84 | 0x85 | 0x86 | 0x87 | 0x88 | 0x89 | 0x8A | 0x8B | 0x8C | 0x8D | 0x8E
            | 0x8F => {
                let b = if alt & 2 != 0 { u16::from(n) } else { rn };
                let v = if alt1 {
                    (s & 0xFF) * (b & 0xFF)
                } else {
                    (i16::from(s as u8 as i8) * i16::from(b as u8 as i8)) as u16
                };
                self.clock += self.multiply_wait(false);
                self.result(v);
            }
            0x90 => {
                // SBK.
                self.wait_ram();
                self.store_word(self.ram_addr, s, mem);
            }
            0x91 | 0x92 | 0x93 | 0x94 => self.write_reg(11, self.r[15].wrapping_add(u16::from(n))),
            0x95 => self.result(s as u8 as i8 as u16),
            0x96 => {
                self.set_flag(sfr::CY, s & 1 != 0);
                // DIV2 rounds -1 to 0.
                self.result(if alt1 && s == 0xFFFF { 0 } else { ((s as i16) >> 1) as u16 });
            }
            0x97 => {
                let v = s >> 1 | u16::from(self.flag(sfr::CY)) << 15;
                self.set_flag(sfr::CY, s & 1 != 0);
                self.result(v);
            }
            0x98 | 0x99 | 0x9A | 0x9B | 0x9C | 0x9D if alt1 => {
                // LJMP: the cache is emptied as the jump leaves, and the byte after it, in the
                // pipeline already, fetched again.
                self.pbr = rn as u8 & 0x7F;
                self.write_reg(15, s);
                self.flush_cache(s & 0xFFF0);
                self.fetch = Fetch { src: self.fetch.src, loads: 1, cached: false, ..Fetch::default() };
                self.fetch_ahead();
            }
            0x98 | 0x99 | 0x9A | 0x9B | 0x9C | 0x9D => self.write_reg(15, rn),
            0x9E => {
                let v = s & 0xFF;
                self.set_flag(sfr::S, v & 0x80 != 0);
                self.set_flag(sfr::Z, v == 0);
                self.write_reg(self.dreg, v);
            }
            0x9F => {
                let p = i32::from(s as i16) * i32::from(self.r[6] as i16);
                self.clock += self.multiply_wait(true);
                if alt1 {
                    self.write_reg(4, p as u16);
                }
                self.set_flag(sfr::CY, p & 0x8000 != 0);
                self.result((p >> 16) as u16);
            }
            0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5 | 0xA6 | 0xA7 | 0xA8 | 0xA9 | 0xAA | 0xAB | 0xAC | 0xAD | 0xAE
            | 0xAF => {
                if alt == 2 {
                    self.wait_ram();
                }
                let k = self.operand(mem);
                match alt {
                    0 => self.write_reg(n, k as i8 as u16),
                    2 => self.store_word(u16::from(k) << 1, rn, mem),
                    _ => {
                        let v = self.load_word(u16::from(k) << 1, mem);
                        self.write_reg(n, v);
                    }
                }
            }
            0xB0 | 0xB1 | 0xB2 | 0xB3 | 0xB4 | 0xB5 | 0xB6 | 0xB7 | 0xB8 | 0xB9 | 0xBA | 0xBB | 0xBC | 0xBD | 0xBE
            | 0xBF => {
                if !self.flag(sfr::B) {
                    // FROM.
                    self.sreg = n;
                    return false;
                }
                // MOVES.
                self.set_flag(sfr::OV, rn & 0x80 != 0);
                self.result(rn);
            }
            0xC0 => {
                let v = s >> 8;
                self.set_flag(sfr::S, v & 0x80 != 0);
                self.set_flag(sfr::Z, v == 0);
                self.write_reg(self.dreg, v);
            }
            0xC1 | 0xC2 | 0xC3 | 0xC4 | 0xC5 | 0xC6 | 0xC7 | 0xC8 | 0xC9 | 0xCA | 0xCB | 0xCC | 0xCD | 0xCE | 0xCF => {
                let b = if alt & 2 != 0 { u16::from(n) } else { rn };
                self.result(if alt1 { s ^ b } else { s | b });
            }
            0xD0 | 0xD1 | 0xD2 | 0xD3 | 0xD4 | 0xD5 | 0xD6 | 0xD7 | 0xD8 | 0xD9 | 0xDA | 0xDB | 0xDC | 0xDD | 0xDE => {
                let v = rn.wrapping_add(1);
                self.sz(v);
                self.write_reg(n, v);
            }
            0xDF => match alt {
                2 => {
                    self.wait_ram();
                    self.rambr = s as u8 & 1;
                }
                3 => {
                    self.clock = self.clock.max(self.rom_ready);
                    self.rombr = s as u8 & 0x7F;
                }
                _ => {
                    let v = self.rom_byte();
                    self.set_color(v);
                }
            },
            0xE0 | 0xE1 | 0xE2 | 0xE3 | 0xE4 | 0xE5 | 0xE6 | 0xE7 | 0xE8 | 0xE9 | 0xEA | 0xEB | 0xEC | 0xED | 0xEE => {
                let v = rn.wrapping_sub(1);
                self.sz(v);
                self.write_reg(n, v);
            }
            0xEF => {
                let b = u16::from(self.rom_byte());
                let v = match alt {
                    0 => b,
                    1 => b << 8 | (s & 0xFF),
                    2 => (s & 0xFF00) | b,
                    _ => b as u8 as i8 as u16,
                };
                self.write_reg(self.dreg, v);
            }
            0xF0 | 0xF1 | 0xF2 | 0xF3 | 0xF4 | 0xF5 | 0xF6 | 0xF7 | 0xF8 | 0xF9 | 0xFA | 0xFB | 0xFC | 0xFD | 0xFE
            | 0xFF => {
                // A store waits for RAM before its operands come.
                if alt == 2 {
                    self.wait_ram();
                }
                let (lo, hi) = (self.operand(mem), self.operand(mem));
                let w = u16::from_le_bytes([lo, hi]);
                match alt {
                    0 => self.write_reg(n, w),
                    2 => self.store_word(w, rn, mem),
                    _ => {
                        let v = self.load_word(w, mem);
                        self.write_reg(n, v);
                    }
                }
            }
        }
        true
    }

    // ------------------------------------------------------------------ compiled code's side

    /// What an instruction does as it starts, the cycle of its byte paid: the ROM buffer
    /// reads [ROMBR:R14] if R14 changed.
    pub fn compiled_rom_buffer(&mut self, rom: &[u8], ram: &mut [u8]) {
        self.read_rom_buffer(&Mem { rom, ram });
    }

    /// Wait for RAM to be free, as a store or RAMB does first.
    pub fn compiled_wait_ram(&mut self) {
        self.wait_ram();
    }

    /// Read the byte (`byte`) or the word of RAM at `addr` of RAMBR's bank for a load.
    pub fn compiled_load(&mut self, addr: u16, byte: bool, rom: &[u8], ram: &mut [u8]) -> u16 {
        let mem = Mem { rom, ram };
        if byte { u16::from(self.load_byte(addr, &mem)) } else { self.load_word(addr, &mem) }
    }

    /// Write the low byte of `v` (`byte`) or `v` to RAM at `addr` of RAMBR's bank for a store,
    /// RAM being free.
    pub fn compiled_store(&mut self, addr: u16, v: u16, byte: bool, rom: &[u8], ram: &mut [u8]) {
        let mut mem = Mem { rom, ram };
        if byte {
            self.store_byte(addr, v as u8, &mut mem);
        } else {
            self.store_word(addr, v, &mut mem);
        }
    }

    /// PLOT.
    pub fn compiled_plot(&mut self, rom: &[u8], ram: &mut [u8]) {
        self.plot(&mut Mem { rom, ram });
    }

    /// RPIX, but for its result: the pixel's colour.
    pub fn compiled_rpix(&mut self, rom: &[u8], ram: &mut [u8]) -> u16 {
        self.rpix(&mut Mem { rom, ram })
    }

    /// Read the byte of code at `addr` into the pipeline, as a step does after the byte before
    /// it was paid for: from the cache, loading or filling it, or from ROM or RAM, fetched
    /// ahead at 10 MHz. Compiled code has written the address of the byte read before into
    /// the chip, which the cache's loads and fills follow.
    pub fn compiled_read_code(&mut self, addr: u16, rom: &[u8], ram: &mut [u8]) {
        self.read_code(addr, &Mem { rom, ram });
    }

    /// Run instruction `op` as the interpreter does once its next byte is read.
    pub fn compiled_execute(&mut self, op: u8, rom: &[u8], ram: &mut [u8]) {
        self.finish(op, &mut Mem { rom, ram });
    }

    // ------------------------------------------------------------------ the S-CPU's side

    /// The S-CPU reads `addr` ($3000-$34FF of the system banks), `open` being the byte on
    /// the bus.
    pub fn read(&mut self, addr: u16, open: u8) -> u8 {
        let a = usize::from(addr);
        if (0x3100..0x3300).contains(&a) {
            return self.cache[a - 0x3100];
        }
        let Some(reg) = self.read_reg(a) else { return open };
        match reg {
            0x00..=0x1F => {
                let v = self.r[reg >> 1];
                if reg & 1 == 0 { v as u8 } else { (v >> 8) as u8 }
            }
            0x30 => self.sfr_low(),
            0x31 => {
                let v = self.sfr_high();
                self.sfr &= !sfr::IRQ;
                v
            }
            0x34 => self.pbr,
            0x36 => self.rombr,
            0x3B => self.version,
            0x3C => self.rambr,
            0x3E => self.cbr as u8,
            0x3F => (self.cbr >> 8) as u8,
            _ => 0,
        }
    }

    /// Which of SFR's bytes the S-CPU reads at `addr`, if it does: 0 for the low one, 1 for
    /// the high one.
    pub fn sfr_byte(&self, addr: u16) -> Option<usize> {
        match self.read_reg(usize::from(addr)) {
            Some(r @ (0x30 | 0x31)) => Some(r & 1),
            _ => None,
        }
    }

    /// The register at `a` that the S-CPU reads ($3000-$303F), if any. The GSU-2 has them all in
    /// $3000-$34FF, every 64 bytes, $3020-$302F mirroring $3030-$303F. The MC1 has R0-R15 at
    /// $3000-$301F and $3x40-$3x5F, and SFR at $3x30-$3x3F and $3x60-$3x7F, a byte apart (VCR
    /// at $3x3B and $3x7B), in $3000-$307F, $3300-$337F and $3400-$347F; nothing elsewhere
    /// (fullsnes, "Full I/O Map with Mirrors for Black Blob").
    fn read_reg(&self, a: usize) -> Option<usize> {
        if self.version != MC1 {
            return (0x3000..0x3500).contains(&a).then_some(match a & 0x3F {
                r @ 0x20..=0x2F => r + 0x10,
                r => r,
            });
        }
        let (block, o) = (a & !0x7F, a & 0x7F);
        if !matches!(block, 0x3000 | 0x3300 | 0x3400) {
            return None;
        }
        match o {
            0x00..=0x1F if block == 0x3000 => Some(o),
            0x40..=0x5F => Some(o - 0x40),
            0x30..=0x3F | 0x60..=0x7F if o & 0x0F == 0x0B => Some(0x3B),
            0x30..=0x3F | 0x60..=0x7F => Some(0x30 | (o & 1)),
            _ => None,
        }
    }

    /// The S-CPU writes `addr`.
    pub fn write(&mut self, addr: u16, value: u8, rom: &[u8], ram: &mut [u8]) {
        let a = usize::from(addr);
        if (0x3100..0x3300).contains(&a) {
            let i = a - 0x3100;
            self.cache[i] = value;
            // Writing the last byte of a line makes the line the cache's.
            if i & 15 == 15 {
                self.loaded[i >> 4] = 0xFFFF;
            }
            return;
        }
        if !(0x3000..0x3500).contains(&a) {
            return;
        }
        let reg = match a & 0x3F {
            r @ 0x20..=0x2F => r + 0x10,
            r => r,
        };
        match reg {
            0x00..=0x1F if reg & 1 == 0 => self.latch = value,
            0x00..=0x1F => {
                let n = reg >> 1;
                self.r[n] = u16::from_le_bytes([self.latch, value]);
                if n == 14 {
                    self.rom_due = true;
                }
                if n == 15 {
                    self.start(&Mem { rom, ram });
                }
            }
            0x30 => {
                self.sfr = (self.sfr & !0x3E) | u16::from(value & 0x3E);
                // Clearing GO empties the cache, which then holds the code from $0000, but for
                // the MC1's. Setting it goes on from where the GSU stopped.
                if !self.running() && self.version != MC1 {
                    self.flush_cache(0);
                }
            }
            0x33 => self.bramr = value & 1,
            0x34 => self.pbr = value & 0x7F,
            0x37 => self.cfgr = value,
            0x38 => self.scbr = value,
            0x39 => self.clsr = value & 1,
            0x3A => self.scmr = value,
            _ => {}
        }
    }

    /// The vector that the S-CPU fetches at `addr` while the GSU has ROM: $0104 for COP, $0108
    /// for the NMI, $010C for the IRQ, $0100 for the others.
    pub fn vector(addr: u32) -> u8 {
        let v: u16 = match addr & 0xE {
            0x4 => 0x0104,
            0xA => 0x0108,
            0xE => 0x010C,
            _ => 0x0100,
        };
        if addr & 1 == 0 { v as u8 } else { (v >> 8) as u8 }
    }
}

/// The offsets in [`Gsu`] of the fields that compiled code reads and writes between calls of
/// the `compiled_` functions, which it keeps up to date as the interpreter would. `bool`s are
/// a byte of 0 or 1.
pub mod layout {
    use std::mem::offset_of;

    use super::Gsu;

    pub const R: usize = offset_of!(Gsu, r);
    pub const SFR: usize = offset_of!(Gsu, sfr);
    pub const CLOCK: usize = offset_of!(Gsu, clock);
    /// `u8`.
    pub const PIPE: usize = offset_of!(Gsu, pipe);
    /// `u32`: the address of the byte in the pipeline.
    pub const ORIGIN: usize = offset_of!(Gsu, origin);
    pub const JUMPED: usize = offset_of!(Gsu, jumped);
    pub const ROM_DUE: usize = offset_of!(Gsu, rom_due);
    pub const CHAINED: usize = offset_of!(Gsu, chained);
    pub const SREG: usize = offset_of!(Gsu, sreg);
    pub const DREG: usize = offset_of!(Gsu, dreg);
    pub const CBR: usize = offset_of!(Gsu, cbr);
    /// `[u16; 32]`: the bytes of each line of the cache that are loaded.
    pub const LOADED: usize = offset_of!(Gsu, loaded);
    /// `u8`: the MC1's line being filled, [`super::NO_LINE`] for none.
    pub const FILLING: usize = offset_of!(Gsu, filling);
    /// `u64`s: the master cycles at which the byte of code in the pipeline, fetched ahead,
    /// started to be read, and at which it is there (0 for one not fetched ahead).
    pub const FETCH_FROM: usize = offset_of!(Gsu, fetch) + offset_of!(super::Fetch, from);
    pub const FETCH_READY: usize = offset_of!(Gsu, fetch) + offset_of!(super::Fetch, ready);
    /// `u8` and `bool`s: how many bytes the byte of code in the pipeline loaded from ROM or
    /// RAM, whether it came from the cache, and whether the MC1 read it again although the
    /// cache had it.
    pub const FETCH_LOADS: usize = offset_of!(Gsu, fetch) + offset_of!(super::Fetch, loads);
    pub const FETCH_CACHED: usize = offset_of!(Gsu, fetch) + offset_of!(super::Fetch, cached);
    pub const FETCH_REFILL: usize = offset_of!(Gsu, fetch) + offset_of!(super::Fetch, refill);
    pub const PBR: usize = offset_of!(Gsu, pbr);
    pub const ROM_READY: usize = offset_of!(Gsu, rom_ready);
    pub const ROM_BUFFER: usize = offset_of!(Gsu, rom_buffer);
    pub const ROMBR: usize = offset_of!(Gsu, rombr);
    pub const RAMBR: usize = offset_of!(Gsu, rambr);
    pub const POR: usize = offset_of!(Gsu, por);
    /// `u16`: the address of the last load or store, to which SBK writes.
    pub const RAM_ADDR: usize = offset_of!(Gsu, ram_addr);
    pub const RAM_FREE: usize = offset_of!(Gsu, ram_free);
    pub const CODE_FREE: usize = offset_of!(Gsu, code_free);
    pub const ROM_FREE: usize = offset_of!(Gsu, rom_free);
    /// `u64`: the master cycles that a full row of pixels waiting to go to RAM takes, 0 for
    /// none.
    pub const ROW_DUE: usize = offset_of!(Gsu, row_due);
    pub const COLR: usize = offset_of!(Gsu, colr);
    /// The journal of writes to RAM: `u64`s, the address of its entries (`u32`s: the offset
    /// in RAM shifted left by 8, or'd with the byte it held), the entries recorded, and how
    /// many compiled code may record (0 while it records none).
    pub const JOURNAL_AT: usize = offset_of!(Gsu, journal) + offset_of!(super::Journal, at);
    pub const JOURNAL_LEN: usize = offset_of!(Gsu, journal) + offset_of!(super::Journal, len);
    pub const JOURNAL_LIMIT: usize = offset_of!(Gsu, journal) + offset_of!(super::Journal, limit);
}

/// What a save state keeps of the GSU: the chip and when it next catches up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GsuState {
    pub gsu: Gsu,
    pub sync_at: u64,
}

/// Master cycles that the GSU runs ahead of the S-CPU at most, looking for its STOP
/// ([`SysBus::look_ahead_gsu`]).
const LOOK_AHEAD: u64 = 4096;

impl SysBus {
    /// Have the GSU, if the cartridge has one, as the S-CPU sees it at its moment, for an
    /// access to the chip ([`SysBus::catch_up_gsu`]), the master cycle of which a polling
    /// loop that the JIT goes past finds ([`SysBus::skip_polling_through`]).
    pub fn sync_gsu(&mut self) {
        if self.gsu.is_some() {
            self.gsu_caught_up = self.clock;
            self.catch_up_gsu();
        }
    }

    /// Have the GSU as the S-CPU sees it at its moment, and take the IRQ it requests. If the
    /// chip has run ahead past where the S-CPU sees it as it is (`gsu_from`), it goes back to
    /// where it was before ([`SysBus::gsu_back`]), its writes to RAM since undone; then it runs
    /// up to the S-CPU's moment. Once the S-CPU has got there, it no longer goes back.
    fn catch_up_gsu(&mut self) {
        let Some(gsu) = self.gsu.as_deref_mut() else { return };
        let (rom, ram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let ahead = self.clock < self.gsu_from;
        if std::mem::take(&mut self.gsu_backed) {
            match self.gsu_back.as_deref() {
                Some(back) if ahead => gsu.go_back(back, ram),
                _ => gsu.forget(),
            }
        } else {
            // But for the first byte of a polling loop's 16-bit read of SFR, which may come
            // before where the chip, run ahead without its IRQ enabled, stopped before a STOP
            // ([`SysBus::gsu_polled`]).
            debug_assert!(
                !ahead || gsu.pipe == 0x00,
                "the S-CPU reached the GSU at master cycle {}, which it sees as it is from {}",
                self.clock,
                self.gsu_from
            );
        }
        if gsu.clock < self.clock {
            match self.gsu_engine.as_deref_mut() {
                Some(engine) => gsu.run_compiled(self.clock, rom, ram, engine),
                None => gsu.run_until(self.clock, rom, ram),
            }
        }
        self.gsu_from = self.clock;
        self.cart_irq = gsu.irq_line();
    }

    /// Run the GSU, caught up, ahead of the S-CPU, if it runs with its IRQ enabled: up to the
    /// STOP that requests it, where it waits for ROM or RAM, or as far as the S-CPU may get
    /// before it next reads SFR ([`SysBus::gsu_span`]), recording its writes to RAM. The
    /// S-CPU's access to the chip before there goes back to it as it is now, a copy kept
    /// ([`SysBus::catch_up_gsu`]). The bus's event at the master cycle after the chip's
    /// (`gsu_sync`, [`SysBus::schedule_gsu_sync`]) has it catch up and run further: the IRQ
    /// that a STOP there requests reaches the S-CPU at the cycle after the STOP starts, as it
    /// would with the chip caught up at every cycle, and the S-CPU sees the chip as it would
    /// have at every access.
    fn look_ahead_gsu(&mut self) {
        let span = self.gsu_span();
        let Some(gsu) = self.gsu.as_deref_mut() else { return };
        let to = self.clock + span;
        if gsu.clock < to && gsu.running() && gsu.cfgr & 0x80 == 0 && !gsu.waits() {
            debug_assert!(!self.gsu_backed, "the GSU looks ahead from where it went back to");
            let back = self.gsu_back.get_or_insert_with(|| Box::new(gsu.clone()));
            (**back).clone_from(gsu);
            self.gsu_backed = true;
            gsu.record();
            let (rom, ram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
            gsu.run_ahead(to, rom, ram, self.gsu_engine.as_deref_mut());
            gsu.pause();
            self.gsu_from = to.min(gsu.clock);
        }
        self.schedule_gsu_sync();
    }

    /// Master cycles from now until the S-CPU's next read of SFR at the earliest, as the last
    /// two of each of its bytes foresee it, which a polling loop makes at a steady pace, if it
    /// comes within [`LOOK_AHEAD`]; [`LOOK_AHEAD`] otherwise. The S-CPU's stops while DRAM
    /// refreshes and for DMA and HDMA (`stalled`) put its reads off: they count in no gap, and
    /// those to come before the read make the chip stop short of it, to run ahead again.
    /// A read that has not come when foreseen otherwise, the gap from the last read doubles
    /// until it ends after now, so that the chip runs ahead further and further while none
    /// comes.
    fn gsu_span(&self) -> u64 {
        let now = self.clock - self.stalled;
        let next = |&[a, b]: &[u64; 2]| {
            let mut gap = b - a;
            while b + gap <= now {
                gap *= 2;
            }
            b + gap
        };
        let next = self.gsu_reads.iter().filter(|&&[a, b]| b > a).map(next).min();
        next.map_or(LOOK_AHEAD, |n| (n - now).min(LOOK_AHEAD))
    }

    /// The event at which the GSU catches up and runs ahead further: the master cycle after
    /// the chip's, while it runs with its IRQ enabled and does not wait for ROM or RAM, the
    /// first at which the IRQ may come. Before it, the chip has run ahead of the S-CPU, or
    /// has gone back for the S-CPU's read, which changes nothing of where it next stops.
    pub(crate) fn schedule_gsu_sync(&mut self) {
        let next = self.gsu.as_deref().filter(|g| g.running() && g.cfgr & 0x80 == 0 && !g.waits()).map(|g| g.clock + 1);
        self.gsu_sync = next.unwrap_or(u64::MAX);
        self.update_next_event();
    }

    /// After the S-CPU's read that had the GSU catch up: running ahead again, from where the
    /// read left it, unless it has gone back to before the end of its run ahead, whose event
    /// will have it run ahead.
    fn after_gsu_read(&mut self) {
        if self.gsu.as_deref().is_some_and(|g| g.clock + 1 >= self.gsu_sync) {
            self.look_ahead_gsu();
        }
    }

    /// Whether a polling loop's read at `addr`, of SFR's two bytes if `wide`, else of the
    /// byte, of whose bits the loop uses those in `mask`, is one that the GSU, running ahead,
    /// forecasts ([`SysBus::gsu_ahead`]): of SFR, for bits that stay as they are until a STOP.
    /// Running, the GSU changes its flags, R and the prefixes' bits; GO and IRQ change as it
    /// stops, and its other bits stay clear. Reading $3031 clears IRQ, which the iteration
    /// that ran has done: until the STOP, reads of $3031 read it clear and change nothing.
    /// A 16-bit read must load no register, as BIT's: the GSU, ahead, may stop between the
    /// reads of the two bytes, and the first then sees the flags as they are where it stopped,
    /// not as they were at the read. Not for reads that a debugger watches.
    pub fn gsu_polled(&self, addr: u32, wide: bool, mask: u16) -> bool {
        let running = sfr::Z | sfr::CY | sfr::S | sfr::OV | sfr::R | sfr::ALT1 | sfr::ALT2 | sfr::B;
        let mask = if wide { mask } else { mask & 0xFF };
        self.gsu.is_some()
            && self.watch.is_none()
            && addr & 0x40_0000 == 0
            && addr & 0xFFFF == 0x3030
            && mask & running == 0
    }

    /// Run the GSU ahead of the S-CPU up to master cycle `to`, while the S-CPU does nothing
    /// but run a polling loop of SFR ([`SysBus::gsu_polled`]), stopping before a STOP
    /// ([`Gsu::run_before_stop`]): the master cycle up to which the S-CPU's reads see the bits
    /// they use as they are now and leave the GSU where it is, as they would have had it
    /// catch up to. Until then, the GSU is ahead of where those would have left it, which the
    /// reads that the S-CPU skips do not see, as they use only bits that change as it stops,
    /// and the S-CPU reaches nothing else of the chip before. A read that it makes loads the
    /// other bits too, as the GSU has them where the read has it catch up to: with the IRQ
    /// enabled, which comes as the chip stops and so ends the iterations gone past before the
    /// one in which it comes, whose read may come before the STOP, the chip records its writes
    /// to RAM, for the read to go back to before ([`SysBus::catch_up_gsu`]).
    pub(crate) fn gsu_ahead(&mut self, to: u64) -> u64 {
        let Some(gsu) = self.gsu.as_deref_mut() else { return u64::MAX };
        if gsu.clock >= to {
            return gsu.clock;
        }
        if gsu.running() && gsu.cfgr & 0x80 == 0 {
            if !self.gsu_backed {
                let back = self.gsu_back.get_or_insert_with(|| Box::new(gsu.clone()));
                (**back).clone_from(gsu);
                self.gsu_backed = true;
            }
            gsu.record();
        }
        let (rom, ram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let stop = gsu.run_before_stop(to, rom, ram, self.gsu_engine.as_deref_mut());
        gsu.pause();
        let steady = stop.unwrap_or(gsu.clock);
        self.gsu_from = to.min(gsu.clock);
        self.schedule_gsu_sync();
        steady
    }

    /// After the S-CPU has gone past iterations of a polling loop of SFR up to now, its next
    /// read being the next iteration's: the GSU no longer goes back if its run ahead is as the
    /// S-CPU sees it from now on, and then runs ahead further, as after a read
    /// ([`SysBus::after_gsu_read`]); the next read comes `period` master cycles after `read`,
    /// the last gone past ([`SysBus::gsu_span`]).
    pub(crate) fn gsu_polled_past(&mut self, read: u64, period: u64) {
        self.gsu_seen_past(self.clock);
        self.gsu_caught_up = self.gsu_caught_up.max(read);
        let read = read.saturating_sub(self.stalled);
        self.gsu_reads[0] = [read.saturating_sub(period), read];
        if !self.gsu_backed {
            self.after_gsu_read();
        }
    }

    /// The S-CPU, going past iterations of a polling loop of SFR, has got to master cycle `t`:
    /// the GSU, if it has run ahead, no longer goes back if its run ahead is as the S-CPU sees
    /// it from there on ([`SysBus::catch_up_gsu`]), and forgets the writes it has recorded.
    pub(crate) fn gsu_seen_past(&mut self, t: u64) {
        if self.gsu_backed && self.gsu_from <= t {
            self.gsu_backed = false;
            if let Some(gsu) = self.gsu.as_deref_mut() {
                gsu.forget();
            }
        }
    }

    /// Whether the S-CPU's access to `addr` goes to the chip's registers or cache, or to RAM,
    /// having the GSU catch up.
    pub(crate) fn reaches_gsu(&self, addr: u32) -> bool {
        let system = addr & 0x40_0000 == 0 && matches!(addr & 0xFFFF, 0x3000..=0x34FF);
        self.gsu.is_some() && (system || matches!(self.board.target(addr), Some(CartTarget::Sram(_))))
    }

    /// Before the S-CPU's access to the board's RAM: the GSU catches up, if it may reach RAM
    /// by then, running with RAM given to it. Without, it waits for RAM before an access
    /// there, and only the S-CPU's write to SCMR gives it, so that what the S-CPU reads and
    /// writes there is as the chip leaves it and will find it.
    pub(crate) fn gsu_before_ram(&mut self) -> bool {
        let reaches = self.gsu.as_deref().is_some_and(|g| g.owns(false));
        if reaches {
            self.sync_gsu();
        }
        reaches
    }

    /// After the S-CPU's access to the board's RAM, which had the GSU catch up (`reached`,
    /// [`SysBus::gsu_before_ram`]): running ahead again, after a write anew.
    pub(crate) fn gsu_after_ram(&mut self, reached: bool, write: bool) {
        match (reached, write) {
            (false, _) => {}
            (true, false) => self.after_gsu_read(),
            (true, true) => self.look_ahead_gsu(),
        }
    }

    /// The S-CPU reads `addr` of the chip's registers or cache.
    #[cold]
    #[inline(never)]
    pub(crate) fn gsu_read(&mut self, addr: u32) -> u8 {
        self.sync_gsu();
        let open = self.mdr;
        let Some(gsu) = self.gsu.as_deref_mut() else { return open };
        let v = gsu.read(addr as u16, open);
        if let Some(i) = gsu.sfr_byte(addr as u16) {
            self.gsu_reads[i] = [self.gsu_reads[i][1], self.clock - self.stalled];
        }
        self.cart_irq = gsu.irq_line();
        self.after_gsu_read();
        v
    }

    /// The S-CPU writes `addr` of the chip's registers or cache.
    #[cold]
    #[inline(never)]
    pub(crate) fn gsu_write(&mut self, addr: u32, value: u8) {
        self.sync_gsu();
        let Some(gsu) = self.gsu.as_deref_mut() else { return };
        let (rom, ram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        gsu.write(addr as u16, value, rom, ram);
        self.cart_irq = gsu.irq_line();
        self.look_ahead_gsu();
    }

    /// The vector byte at `addr` that the S-CPU fetches while the GSU has ROM.
    #[cold]
    pub(crate) fn gsu_vector(&mut self, addr: u32) -> Option<u8> {
        self.sync_gsu();
        self.after_gsu_read();
        self.gsu.as_deref()?.owns(true).then(|| Gsu::vector(addr))
    }

    /// The bus's event for the GSU ([`SysBus::schedule_gsu_sync`]).
    pub(crate) fn gsu_event(&mut self) {
        self.catch_up_gsu();
        self.look_ahead_gsu();
    }

    /// The reset button, for the chip.
    pub(crate) fn reset_gsu(&mut self) {
        self.sync_gsu();
        let Some(gsu) = self.gsu.as_deref_mut() else { return };
        gsu.reset();
        self.cart_irq = false;
        self.look_ahead_gsu();
    }

    /// The GSU as the S-CPU sees it at its moment, and the board's RAM as the chip does: as a
    /// catching up there would leave them, whether the chip has run ahead or stayed behind
    /// (without its writes since, if it goes back), but for a run ahead of a polling loop
    /// ([`SysBus::gsu_ahead`]) without its IRQ enabled.
    pub fn gsu_seen(&self) -> Option<(Gsu, Vec<u8>)> {
        let gsu = self.gsu.as_deref()?;
        let rom = self.arena.region(Region::Rom);
        let mut ram = self.arena.region(Region::Sram).to_vec();
        let mut seen = match self.gsu_back.as_deref() {
            Some(back) if self.gsu_backed => {
                gsu.unwrite(&mut ram);
                back.clone()
            }
            _ => gsu.clone(),
        };
        seen.run_until(self.clock, rom, &mut ram);
        Some((seen, ram))
    }

    /// The board's RAM as a save state keeps it: as the GSU sees it ([`SysBus::gsu_seen`]).
    pub(crate) fn sram_state(&self) -> Vec<u8> {
        match self.gsu_seen() {
            Some((_, ram)) => ram,
            None => self.arena.region(Region::Sram).to_vec(),
        }
    }

    /// What a save state keeps of the GSU, if the cartridge has one: the chip as the S-CPU
    /// sees it ([`SysBus::gsu_seen`]), and its event as it would come for that.
    pub(crate) fn gsu_state(&self) -> Option<GsuState> {
        let (gsu, _) = self.gsu_seen()?;
        let due = gsu.running() && gsu.cfgr & 0x80 == 0 && !gsu.waits();
        Some(GsuState { sync_at: if due { gsu.clock + 1 } else { u64::MAX }, gsu })
    }

    /// Take the GSU's state from a save state.
    pub(crate) fn restore_gsu(&mut self, state: GsuState) {
        self.cart_irq = state.gsu.irq_line();
        self.gsu = Some(Box::new(state.gsu));
        self.gsu_sync = state.sync_at;
        (self.gsu_backed, self.gsu_from) = (false, 0);
        self.update_next_event();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A GSU that has run `code` from $70:0000 of a RAM of 128 KiB until STOP, set up by the
    /// S-CPU's writes `regs` (address, value) first; and the RAM.
    fn run(code: &[u8], regs: &[(u16, u8)]) -> (Gsu, Vec<u8>) {
        let (rom, mut ram) = (vec![0u8; 0x8000], vec![0u8; 0x20000]);
        ram[..code.len()].copy_from_slice(code);
        let mut gsu = Gsu::new(GSU2);
        for &(addr, value) in [(0x3034, 0x70), (0x303A, 0x18)].iter().chain(regs) {
            gsu.write(addr, value, &rom, &mut ram);
        }
        gsu.write(0x301E, 0x00, &rom, &mut ram);
        gsu.write(0x301F, 0x00, &rom, &mut ram);
        assert!(gsu.running());
        gsu.run_until(1_000_000, &rom, &mut ram);
        assert!(!gsu.running(), "the GSU did not stop: R15 ${:04X}", gsu.r[15]);
        (gsu, ram)
    }

    #[test]
    fn arithmetic_and_a_store_reach_ram_and_stop_raises_the_irq() {
        let (gsu, ram) = run(
            &[
                0xA1, 0x12, // IBT R1, #$12
                0xF2, 0x56, 0x34, // IWT R2, #$3456
                0xB1, 0x13, 0x52, // FROM R1, TO R3, ADD R2
                0xF4, 0x00, 0x01, // IWT R4, #$0100
                0xB3, 0x34, // FROM R3, STW (R4)
                0x00, 0x01, // STOP, NOP
            ],
            &[],
        );
        assert_eq!(gsu.r[3], 0x3468);
        assert_eq!(&ram[0x100..0x102], &[0x68, 0x34]);
        assert!(gsu.irq_line());
        // CFGR's bit 7 masks it.
        let (gsu, _) = run(&[0x00, 0x01], &[(0x3037, 0x80)]);
        assert!(!gsu.irq_line() && gsu.sfr & sfr::IRQ != 0);
    }

    #[test]
    fn a_run_before_stop_stops_where_runs_up_to_there_leave_the_stop() {
        let (rom, mut ram) = (vec![0u8; 0x8000], vec![0u8; 0x20000]);
        ram[..6].copy_from_slice(&[
            0xA1, 0x12, // IBT R1, #$12
            0xD1, 0xD1, // INC R1, INC R1
            0x00, 0x01, // STOP, NOP
        ]);
        let mut gsu = Gsu::new(GSU2);
        for (addr, value) in [(0x3034, 0x70), (0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x00)] {
            gsu.write(addr, value, &rom, &mut ram);
        }
        let start = gsu.clone();
        let mut ahead = gsu.clone();
        let at = ahead.run_before_stop(1_000_000, &rom, &mut ram, None).expect("a STOP");
        assert!(ahead.running() && ahead.r[1] == 0x14 && ahead.clock == at);
        // Up to that cycle, the same; a cycle later, the STOP has run.
        let mut upto = start.clone();
        upto.run_until(at, &rom, &mut ram);
        assert_eq!(upto, ahead);
        upto.run_until(at + 1, &rom, &mut ram);
        assert!(!upto.running());
        // A target before the STOP: as a run up to there.
        let (mut a, mut b) = (start.clone(), start);
        assert_eq!(a.run_before_stop(at - 1, &rom, &mut ram, None), None);
        b.run_until(at - 1, &rom, &mut ram);
        assert_eq!(a, b);
    }

    #[test]
    fn the_multiplier_gives_the_high_and_low_words() {
        let (gsu, _) = run(
            &[
                0xF0, 0x00, 0x40, // IWT R0, #$4000
                0xF6, 0x00, 0x60, // IWT R6, #$6000
                0x15, 0x3D, 0x9F, // TO R5, LMULT: R5:R4 = R0 * R6
                0x17, 0x9F, // TO R7, FMULT
                0x00, 0x01,
            ],
            &[],
        );
        assert_eq!((gsu.r[5], gsu.r[4], gsu.r[7]), (0x1800, 0x0000, 0x1800));
    }

    #[test]
    fn the_gsu_waits_for_ram_to_store_there() {
        let (mut rom, mut ram) = (vec![0u8; 0x8000], vec![0u8; 0x20000]);
        rom[..10].copy_from_slice(&[
            0xF1, 0x00, 0x01, // IWT R1, #$0100
            0xF0, 0x34, 0x12, // IWT R0, #$1234
            0x31, // STW (R1)
            0x00, 0x01, 0x01, // STOP, NOP
        ]);
        let mut gsu = Gsu::new(GSU2);
        // Code in ROM, RAM kept by the S-CPU.
        for (addr, value) in [(0x3034, 0x00), (0x303A, 0x10), (0x301E, 0x00), (0x301F, 0x00)] {
            gsu.write(addr, value, &rom, &mut ram);
        }
        gsu.run_until(100_000, &rom, &mut ram);
        assert!(gsu.running() && ram[0x100] == 0 && gsu.r[0] == 0x1234);
        gsu.write(0x303A, 0x18, &rom, &mut ram);
        gsu.run_until(200_000, &rom, &mut ram);
        assert!(!gsu.running() && ram[0x100..0x102] == [0x34, 0x12]);
    }

    #[test]
    fn sbk_writes_to_the_last_address_loaded_or_stored() {
        let (_, ram) = run(
            &[
                0xF1, 0x00, 0x02, // IWT R1, #$0200
                0xF2, 0x00, 0x03, // IWT R2, #$0300
                0x41, // LDW (R1)
                0xF0, 0x34, 0x12, 0x90, // IWT R0, #$1234; SBK
                0xF0, 0x78, 0x56, 0x32, // IWT R0, #$5678; STW (R2)
                0xF0, 0xBC, 0x9A, 0x90, // IWT R0, #$9ABC; SBK
                0x00, 0x01,
            ],
            &[],
        );
        assert_eq!((&ram[0x200..0x202], &ram[0x300..0x302]), (&[0x34, 0x12][..], &[0xBC, 0x9A][..]));
    }

    #[test]
    fn a_plotted_pixel_reaches_its_bitplanes_and_reads_back() {
        // 4 bitplanes, 128 lines high, the screen at $1000 (SCBR 4).
        let (gsu, ram) = run(
            &[
                0xA0, 0x0A, 0x4E, // IBT R0, #$0A; COLOR
                0xA1, 0x03, 0xA2, 0x05, // IBT R1, #3; IBT R2, #5
                0x4C, // PLOT
                0xA1, 0x03, 0x14, 0x3D, 0x4C, // IBT R1, #3; TO R4, RPIX
                0x00, 0x01,
            ],
            &[(0x303A, 0x19), (0x3038, 0x04)],
        );
        // The row of line 5 in the first character, pixel 3 being bit 4: bitplanes 1 and 3.
        let row = 0x1000 + 5 * 2;
        assert_eq!([ram[row], ram[row + 1], ram[row + 16], ram[row + 17]], [0x00, 0x10, 0x00, 0x10]);
        assert_eq!(gsu.r[4], 0x0A);
    }

    #[test]
    fn the_mc1_keeps_its_cache_without_go_and_shows_its_registers_elsewhere() {
        let (rom, mut ram) = (vec![0u8; 0x8000], vec![0u8; 0x20000]);
        for version in [MC1, GSU2] {
            let mut gsu = Gsu::new(version);
            // Writing a line's last byte makes it the cache's; then GO is cleared.
            gsu.write(0x310F, 0x01, &rom, &mut ram);
            gsu.write(0x3030, 0x00, &rom, &mut ram);
            assert_eq!(gsu.loaded[0] != 0, version == MC1);
            gsu.write(0x3034, 0x70, &rom, &mut ram);
            gsu.write(0x3000, 0x34, &rom, &mut ram);
            gsu.write(0x3001, 0x12, &rom, &mut ram);
            let read = [0x3034, 0x303B, 0x307B, 0x3040, 0x3020, 0x3300].map(|a| gsu.read(a, 0xEE));
            if version == MC1 {
                // PBR is not readable: SFR's low byte is there.
                assert_eq!(read, [0x00, MC1, MC1, 0x34, 0xEE, 0xEE]);
            } else {
                assert_eq!(read, [0x70, GSU2, GSU2, 0x34, 0x00, 0x34]);
            }
        }
    }

    #[test]
    fn the_s_cpu_sees_the_version_and_the_cache() {
        let (rom, mut ram) = (vec![0u8; 0x8000], vec![0u8; 0x20000]);
        let mut gsu = Gsu::new(GSU2);
        gsu.write(0x3100, 0x55, &rom, &mut ram);
        assert_eq!(gsu.read(0x3100, 0xFF), 0x55);
        assert_eq!(gsu.read(0x303B, 0xFF), GSU2);
        assert_eq!(gsu.read(0x3500, 0xFF), 0xFF);
    }
}
