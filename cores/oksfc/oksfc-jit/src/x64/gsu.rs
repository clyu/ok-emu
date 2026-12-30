//! The GSU's code compiled for x86-64 ([`crate::gsu`]): the code cache, the dispatcher that
//! [`Gsu::run_compiled`] calls, and the code generation.
//!
//! Registers while generated code runs:
//!
//! | host  | role                                                              |
//! |-------|-------------------------------------------------------------------|
//! | r15   | `&mut Gsu`, plus [`MIDDLE`]                                       |
//! | r14   | `&GsuCtx`                                                         |
//! | r13   | the GSU's clock                                                   |
//! | r12d  | S and Z: Z = (r12d & 0xFFFF) == 0, S = (r12d & 0x18000) != 0      |
//! | ebx   | CY (0/1)                                                          |
//! | ebp   | OV (0/1)                                                          |
//!
//! Scratch: eax, ecx, edx, esi, edi, r8-r11. A 16-bit result sets r12d to itself, so that bit
//! 15 is S; bit 16 holds an S that Z does not follow (MERGE's, or SFR's with both).
//!
//! The chip's other registers are its fields, which generated code reads and writes in place.
//! It reads ROM for the ROM buffer and loads and stores to RAM itself where their sizes are
//! powers of two, with the timing of the interpreter's functions when no code is fetched ahead
//! from RAM (none is while compiled code runs), and has those functions do it otherwise
//! (`Gsu::compiled_*`), as they do the plotting and a full row of pixels due to go to RAM before
//! an access waits for RAM. SFR's flags, the clock, R15, the pipeline (the byte in it
//! and its address), the prefixes and `jumped` it keeps itself, and writes back at its exits
//! and before it calls [`Gsu::compiled_execute`]. Each instruction costs what the
//! interpreter's functions add, and its bytes': in a block of the cache, a cycle each from the
//! cache (a block's bytes are all in the cache, loaded); in a block of code in ROM, their reads
//! from ROM, at 10 MHz fetched ahead, with the cache loading them as the interpreter's reads do
//! (shared routines pay and fetch, see [`RomRoutines`]); a jump's target read neither way,
//! by the interpreter's read ([`Em::read_code`], [`Em::after_read`]). Between two
//! instructions, an exit leaves the rest to the dispatcher once the clock reaches the target,
//! as [`Gsu::run_until`] would stop there; a run that starts again there enters the block at a
//! resume entry, compiled as the second such run starts, which checks what the code after it
//! takes as known. An exit linked to a resume entry may reach it with the ROM buffer's read
//! due or `chained` set otherwise, as a loop's jump back to the instruction after one that
//! wrote R14 does on every iteration: the key then gets a block of its own, whose start takes
//! neither as known, and the dispatcher and those exits go to it ([`X64GsuJit::replace`]). So
//! does the key of an entry of code in ROM out of the cache's window whose end the window has
//! come to hold since it was compiled, as code that runs up to a CACHE that moves the window
//! there does on its next pass: its new block ends before the window; and that of an entry of
//! the cache whose end the window no longer holds: its new block ends at the window's edge.
//!
//! A block leaves out what it seldom runs, where the interpreter's read reads a byte of code
//! ([`Path`]): compiled as the first run comes to it, from a stub that jumps there from then on.
//!
//! No jump, call or return (with the compare or test fused with it) crosses or ends at a
//! 32-byte boundary, but the jumps to the exit routines ([`align_jump`]).

use std::any::Any;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::mem::offset_of;

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler as Asm, CodeMemory, align_fused, align_fused_short, align_jump, map_ready, vec_ready};
use oksfc_core::gsu::{CACHE_SIZE, Gsu, GsuEngine, NO_LINE, Ran, layout, por, sfr};

use crate::gsu::{Block, BlockEnd, Flow, GsuKey, Insn, Mode, Prefix, decode_block, in_window};
use crate::{GsuStats, JitError};

type EnterFn = unsafe extern "sysv64" fn(*mut GsuCtx, *const u8) -> u32;

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

/// The code cache's size, and what is left of it as it is flushed: more than a block takes.
const CODE_SIZE: usize = 32 << 20;
const ROOM: usize = 256 << 10;
/// How much of the code cache [`X64GsuJit::prepare`] has ready: about what Doom and Star Fox
/// have compiled once their 3D engines run.
const READY: usize = 4 << 20;
/// How many places [`X64GsuJit::places`] has room for from the start, and the lists of what they
/// lead to by what they hold beside it: Doom has 16646 places, 7972 exits, 1456 blocks and 2872
/// paths, and no game had more. 2 MB.
const PLACES: usize = 7 << 12;

/// What generated code reads besides the chip (`r14` points here).
#[derive(Debug, Default)]
#[repr(C)]
pub struct GsuCtx {
    pub gsu: u64,
    pub rom: u64,
    pub rom_len: u64,
    pub ram: u64,
    pub ram_len: u64,
    /// The chip's code cache.
    pub cache: u64,
    /// Compiled code stops between two instructions once the clock reaches this.
    pub target: u64,
    /// Set by an entry that leaves where a block compiled for its key now would run
    /// ([`X64GsuJit::replace`]).
    pub replace: u64,
}

mod off {
    use super::*;
    pub const GSU: i8 = offset_of!(GsuCtx, gsu) as i8;
    pub const CACHE: i8 = offset_of!(GsuCtx, cache) as i8;
    pub const ROM: i8 = offset_of!(GsuCtx, rom) as i8;
    pub const RAM: i8 = offset_of!(GsuCtx, ram) as i8;
    pub const TARGET: i8 = offset_of!(GsuCtx, target) as i8;
    pub const REPLACE: i8 = offset_of!(GsuCtx, replace) as i8;
}

/// How far into the chip r15 points: the fields that generated code uses, which the chip has next
/// to each other, are then all within a displacement of a byte, not of four, which made a sixth of
/// the code.
const MIDDLE: usize = layout::LOADED + 128;

/// The displacement from r15 of the field at `offset` in the chip.
const fn near(offset: usize) -> i8 {
    let at = offset as isize - MIDDLE as isize;
    assert!(at >= i8::MIN as isize && at <= i8::MAX as isize, "a field out of a byte's reach from `MIDDLE`");
    at as i8
}

/// The fields' displacements from r15.
const R: i8 = near(layout::R);
const SFR: i8 = near(layout::SFR);
const CLOCK: i8 = near(layout::CLOCK);
const PIPE: i8 = near(layout::PIPE);
const ORIGIN: i8 = near(layout::ORIGIN);
const JUMPED: i8 = near(layout::JUMPED);
const ROM_DUE: i8 = near(layout::ROM_DUE);
const CHAINED: i8 = near(layout::CHAINED);
const SREG: i8 = near(layout::SREG);
const DREG: i8 = near(layout::DREG);
const CBR: i8 = near(layout::CBR);
const LOADED: i8 = near(layout::LOADED);
const FILLING: i8 = near(layout::FILLING);
const ROM_READY: i8 = near(layout::ROM_READY);
const ROM_BUFFER: i8 = near(layout::ROM_BUFFER);
const RAMBR: i8 = near(layout::RAMBR);
const ROMBR: i8 = near(layout::ROMBR);
const POR: i8 = near(layout::POR);
const RAM_ADDR: i8 = near(layout::RAM_ADDR);
const RAM_FREE: i8 = near(layout::RAM_FREE);
const CODE_FREE: i8 = near(layout::CODE_FREE);
const ROM_FREE: i8 = near(layout::ROM_FREE);
const ROW_DUE: i8 = near(layout::ROW_DUE);
const COLR: i8 = near(layout::COLR);
const FETCH_FROM: i8 = near(layout::FETCH_FROM);
const FETCH_READY: i8 = near(layout::FETCH_READY);
const FETCH_LOADS: i8 = near(layout::FETCH_LOADS);
const FETCH_CACHED: i8 = near(layout::FETCH_CACHED);
const FETCH_REFILL: i8 = near(layout::FETCH_REFILL);
const PBR: i8 = near(layout::PBR);
const JOURNAL_AT: i8 = near(layout::JOURNAL_AT);
const JOURNAL_LEN: i8 = near(layout::JOURNAL_LEN);
const JOURNAL_LIMIT: i8 = near(layout::JOURNAL_LIMIT);

/// The displacement of register `n` from r15.
fn reg(n: u8) -> i8 {
    R + 2 * n as i8
}

/// The line of the cache that holds `addr`.
fn line_of(addr: u16) -> usize {
    (usize::from(addr) % CACHE_SIZE) >> 4
}

/// SFR's flags that generated code keeps in registers, and the prefixes' bits.
const FLAGS: u16 = sfr::Z | sfr::CY | sfr::S | sfr::OV;
const PREFIXES: u16 = sfr::ALT1 | sfr::ALT2 | sfr::B;

/// Why generated code returned to the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Reason {
    /// It stopped between two instructions: the clock reached the target, or the next is
    /// not compiled in the block it ran.
    Next = 0,
    /// The block's bytes are not what it was compiled from, or not all loaded, or not in the
    /// cache's window: nothing of it ran (the blocks that linked to it may have).
    EntryFailed = 1,
    /// Plus a path's index in [`X64GsuJit::paths`]: a run came to the path's stub, and goes on
    /// in the path once it is compiled. The chip holds the clock and the flags only.
    Path = 2,
}

// ---------------------------------------------------------------------- the interpreter's side

/// The chip and the memories of the context.
///
/// # Safety
///
/// `gsu` and `ctx` are those that the dispatcher gave the generated code, which calls this
/// while nothing else uses them.
unsafe fn parts<'a>(gsu: *mut Gsu, ctx: *const GsuCtx) -> (&'a mut Gsu, &'a [u8], &'a mut [u8]) {
    // SAFETY: the dispatcher set the context from the slices it was given, which outlive the
    // run of generated code.
    unsafe {
        let ctx = &*ctx;
        let rom = std::slice::from_raw_parts(ctx.rom as *const u8, ctx.rom_len as usize);
        let ram = std::slice::from_raw_parts_mut(ctx.ram as *mut u8, ctx.ram_len as usize);
        (&mut *gsu, rom, ram)
    }
}

unsafe extern "sysv64" fn h_rom_buffer(gsu: *mut Gsu, ctx: *const GsuCtx) {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_rom_buffer(rom, ram);
}

unsafe extern "sysv64" fn h_wait_ram(gsu: *mut Gsu, ctx: *const GsuCtx) {
    // SAFETY: see `parts`.
    let (gsu, _, _) = unsafe { parts(gsu, ctx) };
    gsu.compiled_wait_ram();
}

unsafe extern "sysv64" fn h_load(gsu: *mut Gsu, ctx: *const GsuCtx, addr: u32, byte: u32) -> u32 {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_load(addr as u16, byte != 0, rom, ram).into()
}

unsafe extern "sysv64" fn h_store(gsu: *mut Gsu, ctx: *const GsuCtx, addr: u32, value: u32, byte: u32) {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_store(addr as u16, value as u16, byte != 0, rom, ram);
}

unsafe extern "sysv64" fn h_plot(gsu: *mut Gsu, ctx: *const GsuCtx) {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_plot(rom, ram);
}

unsafe extern "sysv64" fn h_rpix(gsu: *mut Gsu, ctx: *const GsuCtx) -> u32 {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_rpix(rom, ram).into()
}

unsafe extern "sysv64" fn h_read_code(gsu: *mut Gsu, ctx: *const GsuCtx, addr: u32) {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_read_code(addr as u16, rom, ram);
}

unsafe extern "sysv64" fn h_execute(gsu: *mut Gsu, ctx: *const GsuCtx, op: u32) {
    // SAFETY: see `parts`.
    let (gsu, rom, ram) = unsafe { parts(gsu, ctx) };
    gsu.compiled_execute(op as u8, rom, ram);
}

// ---------------------------------------------------------------------- the dispatcher

/// A map keyed by [`GsuKey::packed`], hashed as the S-CPU's blocks' keys are. The dispatcher has
/// its keys as such numbers alone, and takes them apart only for the code that it compiles: a
/// [`GsuKey`] in memory, its bytes just written one by one, holds up the loads of several at once
/// that hash or compare it, which took 1% of a frame that looks for thousands of new keys.
type KeyMap<V> = HashMap<u64, V, BuildHasherDefault<KeyHasher>>;

#[derive(Debug, Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b.into());
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

/// Slots of [`X64GsuJit::recent`].
const RECENT: usize = 8192;

/// The slot of a packed key in [`X64GsuJit::recent`].
fn recent_slot(packed: u64) -> usize {
    (packed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - RECENT.trailing_zeros())) as usize
}

/// What the dispatcher has at a key.
#[derive(Debug, Clone, Copy, Default)]
enum Entry {
    /// Nothing yet: at most exits lead there.
    #[default]
    None,
    /// Nothing yet: a run started there once, which the interpreter ran. The next has the code
    /// compiled ([`X64GsuJit::is_new`]).
    Seen,
    /// The interpreter runs the instruction there.
    Interpret,
    /// Compiled code, at this address: a block, or a resume entry of a block that holds the
    /// instruction there ([`emit_resume_entry`]).
    Compiled(usize),
}

/// A key's entry and the exits that lead to the key.
#[derive(Debug, Default)]
struct Place {
    entry: Entry,
    /// The last exit made, as its index in [`X64GsuJit::exits`] plus one, or 0 for none.
    exits: u32,
}

/// An exit that jumps to the entry of the key that it leads to, once there is one.
#[derive(Debug, Clone, Copy)]
struct Exit {
    /// The cache offset of its jump's rel32.
    rel32: u32,
    /// The exit made before it that leads to the same key, as [`Place::exits`].
    before: u32,
}

/// A block compiled: what the resume entries of its points are compiled from.
#[derive(Debug)]
struct Source {
    block: Block,
    /// The point before each of its instructions after the first.
    points: Vec<Resume>,
}

/// A path that a block left to compile as a run comes to it.
#[derive(Debug, Clone, Copy)]
struct Left {
    /// The block's index in [`X64GsuJit::sources`].
    source: usize,
    /// The path's stub, in the code cache, whose first five bytes a jump to the path replaces.
    stub: usize,
    path: Path,
}

/// The bytes of the address space that each of [`X64GsuJit::holding`]'s lists is for.
const SPAN: usize = 64;

/// The GSU's compiler: what [`Gsu::run_compiled`] runs.
#[derive(Debug)]
pub struct X64GsuJit {
    code: CodeMemory,
    enter: EnterFn,
    env: Env,
    globals_end: usize,
    places: KeyMap<Place>,
    /// Compile code the first time it runs, not the second.
    eager: bool,
    /// The address of the instruction before which the interpreter's run of new code stopped, if
    /// not after a jump, until the next run: it goes on there.
    new_at: Option<u16>,
    /// The entries of keys looked up lately, in front of `places`: a packed key plus one (0
    /// for none), and its block's entry or 0 for the interpreter's.
    recent: Box<[(u64, usize); RECENT]>,
    /// The exits that lead to the keys in `places`, but for those that lead to an instruction
    /// that the interpreter runs.
    exits: Vec<Exit>,
    /// The blocks compiled.
    sources: Vec<Source>,
    /// For each [`SPAN`] bytes of the address space, the indices in `sources` of the blocks with
    /// an instruction there, in ascending order, which [`X64GsuJit::point`] looks through: a
    /// block has some twenty points, few of which a run ever starts at, and a map of the keys
    /// of all took longer to fill.
    holding: Box<[Vec<u32>]>,
    /// The paths that the blocks left, compiled since or not.
    paths: Vec<Left>,
    ctx: Box<GsuCtx>,
    /// The sizes of ROM and RAM that the code was compiled for, and their masks.
    sizes: (usize, usize),
    masks: Option<Masks>,
    stats: GsuStats,
    /// The last block compiled, decoded and as code, whose buffers the next is compiled in.
    decoded: Block,
    emitted: Emitted,
}

impl X64GsuJit {
    /// With `eager`, code is compiled the first time it runs, not the second.
    pub fn new(eager: bool) -> Result<Self, JitError> {
        let mut code = CodeMemory::new("oksfc-gsu-jit-code", CODE_SIZE)?;
        let base = code.next_rx();
        let (globals, enter, exit, exit_before, rom) = emit_globals(base);
        let offset = code.append(&globals).ok_or(JitError::Unsupported)?;
        let rx = code.rx_base() + offset;
        // SAFETY: `enter` is the entry routine just written, which follows the System V calling
        // convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(rx + enter) };
        let env = Env {
            exit: rx + exit,
            exit_before: rx + exit_before,
            rom: RomRoutines {
                pay: rom.pay.map(|r| rx + r),
                pay_fetch: rom.pay_fetch.map(|r| rx + r),
                fetch: rx + rom.fetch,
            },
            rom_buffer: h_rom_buffer as usize,
            wait_ram: h_wait_ram as usize,
            load: h_load as usize,
            store: h_store as usize,
            plot: h_plot as usize,
            rpix: h_rpix as usize,
            read_code: h_read_code as usize,
            execute: h_execute as usize,
        };
        Ok(Self {
            globals_end: code.cursor(),
            code,
            enter,
            env,
            places: KeyMap::default(),
            eager,
            new_at: None,
            recent: Box::new([(0, 0); RECENT]),
            exits: Vec::new(),
            sources: Vec::new(),
            holding: vec![Vec::new(); (1 << 16) / SPAN].into_boxed_slice(),
            paths: Vec::new(),
            ctx: Box::default(),
            sizes: (0, 0),
            masks: None,
            stats: GsuStats::default(),
            decoded: Block::default(),
            emitted: Emitted::default(),
        })
    }

    /// Have the code cache's first pages ready, for a cartridge with the chip, and room for what is
    /// known of blocks: a frame that compiles hundreds of blocks would otherwise spend a sixth of
    /// its time waiting for them.
    pub fn prepare(&mut self) {
        self.code.populate(0..READY);
        map_ready(&mut self.places, PLACES, |n| (n.into(), Place::default()));
        vec_ready(&mut self.exits, PLACES / 2);
        vec_ready(&mut self.sources, PLACES / 8);
        vec_ready(&mut self.paths, PLACES / 8);
    }

    pub fn stats(&self) -> GsuStats {
        self.stats
    }

    /// Drop all compiled code.
    pub fn flush(&mut self) {
        self.places.clear();
        self.new_at = None;
        self.recent.fill((0, 0));
        self.exits.clear();
        self.sources.clear();
        self.holding.iter_mut().for_each(Vec::clear);
        self.paths.clear();
        self.code.truncate(self.globals_end);
        self.stats.flushes += 1;
    }

    /// The entry of the block of `key`, or its resume entry in another, compiled now if it is
    /// new; `None` if the interpreter runs the instruction there.
    fn entry(&mut self, gsu: &Gsu, key: GsuKey, rom: &[u8], ram: &mut [u8]) -> Option<usize> {
        match self.places.get(&key.packed()).map(|place| place.entry) {
            Some(Entry::Compiled(entry)) => return Some(entry),
            Some(Entry::Interpret) => return None,
            Some(Entry::None | Entry::Seen) | None => {}
        }
        match self.point(key) {
            Some((source, index)) if self.code.remaining() >= ROOM => self.resume_entry(key, source, index),
            _ => self.block(gsu, key, rom, ram),
        }
    }

    /// Have the code compiled for ROM and RAM of these sizes.
    #[cold]
    #[inline(never)]
    fn resize(&mut self, rom: usize, ram: usize) {
        if !self.places.is_empty() {
            self.flush();
        }
        self.sizes = (rom, ram);
        self.masks = Masks::of(rom, ram);
    }

    /// The entry of the key of the instruction in `gsu`'s pipeline, `packed`, which `recent` does
    /// not have, or 0 if the interpreter runs the instruction there; `None` if the code is new,
    /// which the interpreter runs up to a jump.
    #[cold]
    #[inline(never)]
    fn find(&mut self, gsu: &Gsu, packed: u64, rom: &[u8], ram: &mut [u8]) -> Option<usize> {
        if self.is_new(packed) {
            return None;
        }
        let entry = self.entry(gsu, GsuKey::of(gsu), rom, ram).unwrap_or(0);
        self.recent[recent_slot(packed)] = (packed + 1, entry);
        Some(entry)
    }

    /// Go on with a run that started at `clock` and left compiled code for the reason `left`, not
    /// [`Reason::Next`].
    #[cold]
    #[inline(never)]
    fn go_on(&mut self, gsu: &mut Gsu, mut left: u32, clock: u64, target: u64, rom: &[u8], ram: &mut [u8]) -> Ran {
        while left != Reason::Next as u32 {
            let entry = if left >= Reason::Path as u32 {
                self.path(gsu, (left - Reason::Path as u32) as usize)
            } else {
                self.stats.entries_failed += 1;
                let replace = std::mem::take(&mut self.ctx.replace) != 0;
                let replaced = if replace { self.replace(gsu, rom, ram) } else { None };
                // Blocks that linked to the block may have run: then the run ran instructions, and
                // the next is the run's caller's to look at, which may be a STOP that it stops
                // before.
                if gsu.clock != clock {
                    return Ran::Compiled;
                }
                // Nothing ran: the run starts in the new block, if there is one, which is compiled
                // for the chip as it is, so that its start asks for no other.
                let Some(new) = replaced else { return Ran::Nothing };
                new
            };
            left = self.enter(gsu, entry, target, rom, ram);
        }
        Ran::Compiled
    }

    /// Whether the interpreter is to run the code from key `packed` on, as it is new: a run has not
    /// started there before, or the interpreter came to it in new code without a jump. Compiling
    /// code takes tens of times as long as interpreting it once, and most of the blocks that a
    /// frame would compile as a game's 3D engine starts, hundreds, run once in it: they are
    /// compiled in the frames after, as they run again.
    fn is_new(&mut self, packed: u64) -> bool {
        // The key's low bits are its address.
        if self.eager || self.new_at.take() == Some(packed as u16) {
            return !self.eager;
        }
        let entry = &mut self.places.entry(packed).or_default().entry;
        let new = matches!(entry, Entry::None);
        if new {
            *entry = Entry::Seen;
        }
        new
    }

    /// The first block compiled that holds the instruction of `key` after its first, as its
    /// index in `sources`, and the instruction's index in it.
    fn point(&self, key: GsuKey) -> Option<(usize, usize)> {
        self.holding[usize::from(key.addr) / SPAN].iter().find_map(|&n| {
            let Source { block, points } = &self.sources[n as usize];
            let index = block.insns.binary_search_by_key(&key.addr, |insn| insn.addr).ok()?;
            let point = points.get(index.checked_sub(1)?)?;
            (block.insns[index].prefix == key.prefix && point.mode(block) == key.mode).then_some((n as usize, index))
        })
    }

    /// Compile the block of `key`, which has no entry: the block's, or `None` if the interpreter
    /// runs the instruction there.
    fn block(&mut self, gsu: &Gsu, key: GsuKey, rom: &[u8], ram: &mut [u8]) -> Option<usize> {
        if key.mode.rom {
            // Code in ROM is compiled where generated code reads ROM itself.
            if self.masks.is_none() {
                self.places.entry(key.packed()).or_default().entry = Entry::Interpret;
                return None;
            }
            let inside = key.mode.inside;
            let byte = |addr| (in_window(gsu, addr) == inside).then(|| gsu.rom_code_byte(addr, rom));
            decode_block(&mut self.decoded, key, byte);
        } else {
            decode_block(&mut self.decoded, key, |addr| gsu.code_byte(addr, rom, ram));
        }
        if self.decoded.insns.is_empty() {
            self.places.entry(key.packed()).or_default().entry = Entry::Interpret;
            return None;
        }
        if self.code.remaining() < ROOM {
            self.flush();
        }
        let timing = Timing::of(gsu);
        let guess = |n: u8| gsu.r[usize::from(n)];
        let code = |addr: u16| gsu.rom_code_byte(addr, rom);
        let mut emitted = std::mem::take(&mut self.emitted);
        emitted.first_path = self.paths.len() as u32;
        emit_block(&mut emitted, &self.decoded, self.code.next_rx(), &self.env, timing, self.masks, guess, &code);
        let offset = self.code.append(&emitted.code)?;
        let entry = self.code.rx_base() + offset;
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += emitted.code.len() as u64;
        self.set_entry(key, entry);
        self.link_exits(offset, &emitted.links);
        let block = self.decoded.clone();
        let last = block.insns[block.insns.len() - 1].addr;
        for list in &mut self.holding[usize::from(key.addr) / SPAN..=usize::from(last) / SPAN] {
            list.push(self.sources.len() as u32);
        }
        let source = self.sources.len();
        self.paths.extend(emitted.paths.iter().map(|&(at, path)| Left { source, stub: offset + at, path }));
        let points = emitted.resumes.iter().map(|&r| Resume { at: offset as u32 + r.at, ..r }).collect();
        self.sources.push(Source { block, points });
        self.emitted = emitted;
        Some(entry)
    }

    /// Compile the resume entry of `key`, for the point before instruction `index` of the block
    /// `source` of `sources`.
    fn resume_entry(&mut self, key: GsuKey, source: usize, index: usize) -> Option<usize> {
        let Source { block, points } = &self.sources[source];
        let resume = points[index - 1];
        let (base, to) = (self.code.next_rx(), self.code.rx_base() + resume.at as usize);
        emit_resume_entry(&mut self.emitted, block, base, &self.env, index, resume, to);
        let entry = self.code.rx_base() + self.code.append(&self.emitted.code)?;
        self.stats.code_bytes += self.emitted.code.len() as u64;
        self.set_entry(key, entry);
        Some(entry)
    }

    /// Compile path `index` of `paths`, which a run has come to, for the chip as it is, and have
    /// its stub jump there: its entry.
    fn path(&mut self, gsu: &Gsu, index: usize) -> usize {
        let Left { source, stub, path } = self.paths[index];
        let block = std::mem::take(&mut self.sources[source].block);
        if self.code.remaining() < ROOM {
            // The path goes on without its block.
            self.flush();
        }
        let mut emitted = std::mem::take(&mut self.emitted);
        emit_path(&mut emitted, &block, self.code.next_rx(), &self.env, Timing::of(gsu), self.masks, path);
        let offset = self.code.append(&emitted.code).expect("a path takes less than the room left");
        self.stats.code_bytes += emitted.code.len() as u64;
        if let Some(source) = self.sources.get_mut(source) {
            source.block = block;
            let rel = (offset as i64 - (stub + 5) as i64) as i32;
            self.code.patch(stub + 1, &rel.to_le_bytes());
            self.code.patch(stub, &[0xE9]);
        }
        self.link_exits(offset, &emitted.links);
        self.emitted = emitted;
        self.code.rx_base() + offset
    }

    /// Have the exits that lead to `key` jump to `entry`, compiled for it, as those to come do.
    fn set_entry(&mut self, key: GsuKey, entry: usize) {
        let place = self.places.entry(key.packed()).or_default();
        place.entry = Entry::Compiled(entry);
        let mut next = place.exits;
        while let Some(&Exit { rel32, before }) = next.checked_sub(1).map(|i| &self.exits[i as usize]) {
            self.link(rel32, entry);
            next = before;
        }
    }

    /// Have `links`, the exits of code at cache offset `offset`, jump to the entries of the keys
    /// they lead to, now or once there are any ([`X64GsuJit::set_entry`]).
    fn link_exits(&mut self, offset: usize, links: &[Link]) {
        for link in links {
            let place = self.places.entry(link.target).or_default();
            if matches!(place.entry, Entry::Interpret) {
                continue;
            }
            let rel32 = (offset + link.rel32) as u32;
            self.exits.push(Exit { rel32, before: place.exits });
            place.exits = self.exits.len() as u32;
            if let Entry::Compiled(entry) = place.entry {
                self.link(rel32, entry);
            }
        }
    }

    /// Make the exit whose jump's rel32 is at cache offset `rel32` jump to `entry`.
    fn link(&mut self, rel32: u32, entry: usize) {
        let from = self.code.rx_base() + rel32 as usize + 4;
        let rel = (entry as i64 - from as i64) as i32;
        self.code.patch(rel32 as usize, &rel.to_le_bytes());
        self.stats.links += 1;
    }

    /// Give the key of the entry that a run has just left a block compiled for it now, where
    /// one would run: for a resume entry left as the ROM buffer's read due or `chained` was not
    /// as the code after it takes them, a block of its own that takes neither as known as it
    /// starts; for an entry of code in ROM out of the cache's window that the window holds the
    /// end of, one that ends before the window, and for an entry of the cache that the window
    /// does not hold the end of, one that ends at its edge, so shorter either way (its key gets
    /// a new block at most as many times as the block reads bytes). The dispatcher and the
    /// exits linked to the key then go to the block, whose entry it returns, if there is one.
    fn replace(&mut self, gsu: &Gsu, rom: &[u8], ram: &mut [u8]) -> Option<usize> {
        let key = GsuKey::of(gsu);
        if !matches!(self.places.get(&key.packed()), Some(Place { entry: Entry::Compiled(_), .. })) {
            return None;
        }
        let entry = self.block(gsu, key, rom, ram);
        let packed = key.packed();
        self.recent[recent_slot(packed)] = (packed + 1, entry.unwrap_or(0));
        entry
    }

    /// Run generated code from `entry` until the clock reaches `target`: why it returned.
    fn enter(&mut self, gsu: &mut Gsu, entry: usize, target: u64, rom: &[u8], ram: &mut [u8]) -> u32 {
        let ctx = &mut *self.ctx;
        ctx.gsu = std::ptr::from_mut(gsu) as u64;
        (ctx.rom, ctx.rom_len) = (rom.as_ptr() as u64, rom.len() as u64);
        (ctx.ram, ctx.ram_len) = (ram.as_mut_ptr() as u64, ram.len() as u64);
        ctx.cache = gsu.cache.as_ptr() as u64;
        ctx.target = target;
        self.stats.runs += 1;
        self.new_at = None;
        // SAFETY: `entry` is a block of this cache; generated code reaches the chip and the
        // memories only through the context, while nothing else uses them.
        unsafe { (self.enter)(ctx, entry as *const u8) }
    }
}

impl GsuEngine for X64GsuJit {
    fn run(&mut self, gsu: &mut Gsu, target: u64, rom: &[u8], ram: &mut [u8]) -> Ran {
        if self.sizes != (rom.len(), ram.len()) {
            self.resize(rom.len(), ram.len());
        }
        let packed = GsuKey::of(gsu).packed();
        let entry = match self.recent[recent_slot(packed)] {
            (k, entry) if k == packed + 1 => entry,
            _ => match self.find(gsu, packed, rom, ram) {
                Some(entry) => entry,
                None => return Ran::New,
            },
        };
        if entry == 0 {
            self.stats.declined += 1;
            return Ran::Nothing;
        }
        let clock = gsu.clock;
        match self.enter(gsu, entry, target, rom, ram) {
            left if left == Reason::Next as u32 => Ran::Compiled,
            left => self.go_on(gsu, left, clock, target, rom, ram),
        }
    }

    fn ran_new(&mut self, count: u64, next: Option<u16>) {
        self.stats.declined += count;
        self.new_at = next;
    }
}

impl X64GsuJit {
    /// `self` as `Any`, to get it back from the bus.
    pub fn from_engine(engine: Box<dyn GsuEngine>) -> Option<Box<Self>> {
        (engine as Box<dyn Any>).downcast().ok()
    }
}

// ---------------------------------------------------------------------- code generation

/// Host addresses baked into generated code.
#[derive(Debug, Clone, Copy)]
struct Env {
    /// The exit routine: reached with the reason in eax and the prefixes' SFR bits in ecx.
    exit: usize,
    /// The exit before an instruction run after one that did not jump, for the next: reached
    /// with rcx holding [`before`]'s description of it.
    exit_before: usize,
    /// The routines for bytes of code read from ROM.
    rom: RomRoutines,
    rom_buffer: usize,
    wait_ram: usize,
    load: usize,
    store: usize,
    plot: usize,
    rpix: usize,
    read_code: usize,
    execute: usize,
}

/// The routines that pay for a byte of code read from ROM, at 10 MHz fetched ahead, and fetch
/// the next ([`Em::pay_rom`], [`Em::fetch_ahead`]), which clobber rax and rcx.
#[derive(Debug, Clone, Copy, Default)]
struct RomRoutines {
    /// The pay: at 10 MHz with a pause after an instruction that took more than its cycle, at
    /// 10 MHz with the pause unless `chained`, at 21 MHz.
    pay: [usize; 3],
    /// The pay at 10 MHz (with the pause, or unless `chained`), then the fetch.
    pay_fetch: [usize; 2],
    fetch: usize,
}

/// Master cycles of the chip's mode.
#[derive(Debug, Clone, Copy, Default)]
struct Timing {
    /// A byte of code from the cache, and from ROM or RAM.
    cache: i32,
    fetch: i32,
    /// MULT and UMULT's wait, FMULT and LMULT's.
    multiply: i32,
    multiply_long: i32,
    /// A load of a byte or a word, and how long a store of one holds RAM.
    ram_byte: i32,
    ram_word: i32,
    /// The ROM buffer's read.
    rom_buffer: i32,
}

impl Timing {
    fn of(gsu: &Gsu) -> Self {
        Self {
            cache: gsu.cache_cycles() as i32,
            fetch: gsu.fetch_cycles() as i32,
            multiply: gsu.multiply_wait(false) as i32,
            multiply_long: gsu.multiply_wait(true) as i32,
            ram_byte: gsu.ram_cycles(true) as i32,
            ram_word: gsu.ram_cycles(false) as i32,
            rom_buffer: gsu.rom_buffer_cycles() as i32,
        }
    }
}

/// The masks of the offsets in ROM and RAM, whose sizes are powers of two, for code that
/// reads and writes them itself; without them it has the helpers do so.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Masks {
    rom: u32,
    ram: u32,
}

impl Masks {
    fn of(rom: usize, ram: usize) -> Option<Self> {
        let mask = |len: usize| (len.is_power_of_two() && (2..=1 << 24).contains(&len)).then(|| (len - 1) as u32);
        Some(Self { rom: mask(rom)?, ram: mask(ram)? })
    }
}

/// A compiled block, and the buffers that [`emit_block`] assembles it in: the dispatcher keeps
/// them from one block to the next, as with buffers of their own, blocks spent a good part of
/// their compilation growing them.
#[derive(Debug)]
struct Emitted {
    code: Vec<u8>,
    /// The block's exits that can jump to the block they go on in.
    links: Vec<Link>,
    /// The point before each of the block's instructions after the first ([`Em::resume`]).
    resumes: Vec<Resume>,
    /// The paths that the block leaves to compile as a run comes to them, each with its stub's
    /// offset in the code, and the index in [`X64GsuJit::paths`] of the first.
    paths: Vec<(usize, Path)>,
    first_path: u32,
    /// Assembler for address 0, whatever the block's: it encodes only the jumps inside the
    /// block, and the emitter itself those that leave it.
    ops: Asm,
    later: Later,
}

impl Default for Emitted {
    fn default() -> Self {
        Self {
            code: Vec::new(),
            links: Vec::new(),
            resumes: Vec::new(),
            paths: Vec::new(),
            first_path: 0,
            ops: Asm::new(),
            later: Later::default(),
        }
    }
}

/// What a block's instructions leave to emit after them; empty between two blocks.
#[derive(Debug, Default)]
struct Later {
    /// The exits of [`Em::budget`] before an instruction run after one that did not jump: the
    /// offset of the rel32 of the jump there, and [`before`]'s description of the instruction.
    budgets: Vec<(usize, u64)>,
    exits: Vec<(DynamicLabel, At, Reason)>,
    /// Paths that set [`GsuCtx::replace`] and go to an exit.
    replaces: Vec<(DynamicLabel, DynamicLabel)>,
    /// Paths of entries of the cache whose window does not hold the block's last byte, with
    /// ecx the offset in it of the entry's first, and the most that has the window hold the
    /// entry's stretch ([`Em::check_window`]).
    windows: Vec<(DynamicLabel, i32, DynamicLabel)>,
    taken: Vec<(DynamicLabel, Taken)>,
    paths: Vec<(DynamicLabel, Path)>,
}

impl Later {
    fn clear(&mut self) {
        let Self { budgets, exits, replaces, windows, taken, paths } = self;
        budgets.clear();
        exits.clear();
        replaces.clear();
        windows.clear();
        taken.clear();
        paths.clear();
    }
}

/// A point between two instructions of a block where a run may start again, as one stopped
/// there: what the code after it takes as known.
#[derive(Debug, Clone, Copy)]
struct Resume {
    /// Where the code after it is: an offset in the block's code, and in [`Source::points`] in
    /// the code cache.
    at: u32,
    due: Due,
    chained: bool,
    /// In code in ROM, whether the MC1 fills the line of the byte after the instruction's
    /// first, and whether FILLING is known to be [`NO_LINE`].
    fills: bool,
    unfilled: bool,
}

impl Resume {
    /// The mode of the point's key, in `block`.
    fn mode(&self, block: &Block) -> Mode {
        Mode { fills: self.fills, refill: false, ..block.key.mode }
    }
}

/// A path of a block that runs come to seldom: an instruction whose step has the interpreter's
/// read read the byte after it, and then on in the block of where the byte came from. Compiled
/// with their blocks, the paths took a quarter of the code, and runs came to one in five of them
/// in the frames in which Star Fox's 3D engine starts, which compile a hundred blocks.
#[derive(Debug, Clone, Copy)]
enum Path {
    /// The instruction after a jump, whose target the block does not read itself
    /// ([`Em::taken_read`]).
    Taken(Taken),
    /// The first of a stretch of the cache whose bytes are not as compiled
    /// ([`Em::stretch_read`]).
    Stretch(StretchRead),
}

/// The start of a stretch of a block of the cache whose bytes are not as compiled: its first
/// instruction runs with the byte after it read by the interpreter's read
/// ([`Em::check_stretch`]).
#[derive(Debug, Clone, Copy)]
struct StretchRead {
    index: usize,
    due: Due,
    chained: bool,
}

/// An exit to a known address: the offset of the rel32 of its `jmp`, which goes on to the exit
/// until the block it leads to is compiled.
#[derive(Debug)]
struct Link {
    rel32: usize,
    /// [`GsuKey::packed`].
    target: u64,
}

/// An address as the code knows it: a value, or R15 in the chip plus a number (after a jump
/// whose target is not known, which wrote it there).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Val {
    Imm(u16),
    R15(u16),
}

/// The byte in the pipeline: known, the cache's or ROM's (in the code's bank) at an
/// address, or in the chip already (read there by the interpreter's read, [`Em::read_code`]).
#[derive(Debug, Clone, Copy)]
enum Pipe {
    Imm(u8),
    Cache(Val),
    Rom(Val),
    Chip,
}

/// The state between two instructions that an exit writes back.
#[derive(Debug, Clone, Copy)]
struct At {
    r15: Val,
    origin: Val,
    pipe: Pipe,
    jumped: bool,
    prefix: Prefix,
}

impl At {
    /// Before the instruction at `addr`, its byte `op`, run after an instruction that did not
    /// jump.
    fn before(addr: u16, op: u8, prefix: Prefix) -> Self {
        Self { r15: Val::Imm(addr.wrapping_add(1)), origin: Val::Imm(addr), pipe: Pipe::Imm(op), jumped: false, prefix }
    }

    /// The state's description if it is that of [`At::before`], for [`Env::exit_before`].
    fn before_insn(&self) -> Option<u64> {
        match (self.r15, self.origin, self.pipe, self.jumped) {
            (Val::Imm(r15), Val::Imm(origin), Pipe::Imm(op), false) if r15 == origin.wrapping_add(1) => {
                Some(before(origin, op, self.prefix))
            }
            _ => None,
        }
    }

    /// Before the instruction at `target`, after the one after a jump there.
    fn target(target: Val, prefix: Prefix) -> Self {
        let r15 = match target {
            Val::Imm(t) => Val::Imm(t.wrapping_add(1)),
            Val::R15(k) => Val::R15(k.wrapping_add(1)),
        };
        Self { r15, origin: target, pipe: Pipe::Cache(target), jumped: false, prefix }
    }
}

/// Whether the ROM buffer is to read after an instruction: no, yes (it wrote R14), or maybe
/// (unknown: it is the block's first, or the interpreter ran it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    No,
    Yes,
    Maybe,
}

/// A jump, which the block takes out of its straight line.
#[derive(Debug, Clone, Copy)]
struct Taken {
    jump: Insn,
    target: Val,
    /// The value guessed for an unknown target.
    guess: u16,
    delay: Option<Insn>,
    due: Due,
    chained: bool,
}

struct Em<'a> {
    ops: Asm,
    base: usize,
    env: &'a Env,
    timing: Timing,
    masks: Option<Masks>,
    mc1: bool,
    /// The block's code is read from ROM ([`Mode::rom`]), at 10 MHz fetched ahead.
    rom: bool,
    ahead: bool,
    block: &'a Block,
    /// The bytes of code in ROM, for the targets of jumps.
    code: &'a dyn Fn(u16) -> u8,
    /// Code in ROM: the address of the next byte to read, and the line that the MC1 fills as
    /// it reads it, if the block made it the one (else not one that it reads before its next
    /// line's first byte); whether FILLING is known to be [`NO_LINE`].
    cursor: u16,
    filled: Option<usize>,
    unfilled: bool,
    /// Code in ROM: the byte that the interpreter's read reads as the block ends
    /// ([`BlockEnd::Read`]).
    read_next: Option<u16>,
    /// The block's first byte, from the cache, was read again from ROM ([`Mode::refill`]),
    /// which the first instruction's step pays.
    refill: bool,
    later: Later,
    links: Vec<Link>,
    resumes: Vec<Resume>,
    paths: Vec<(usize, Path)>,
    first_path: u32,
    /// The ROM buffer is to read as the next instruction starts.
    due: Due,
    /// The instruction before read RAM: it set `chained`, which the next byte's cycle clears.
    chained: bool,
}

/// Compile `block` for the host address `base` into `out`, in place of what it held; `guess(n)`
/// is register `n` as it is, a guess for the targets of jumps to it that the block does not
/// know; `code(addr)` is the byte of code in ROM at `addr`, for a block of code there.
#[allow(clippy::too_many_arguments)]
fn emit_block(
    out: &mut Emitted,
    block: &Block,
    base: usize,
    env: &Env,
    timing: Timing,
    masks: Option<Masks>,
    guess: impl Fn(u8) -> u16,
    code: &dyn Fn(u16) -> u8,
) {
    let mut em = Em { timing, masks, code, ..Em::new(out, block, base, env) };
    let start = block.key.addr;
    em.check_entry();
    // The register as the block sets it, or as it is.
    let guess = |index: usize, n: u8| block.known(index, n).unwrap_or_else(|| guess(n));
    // The next stretch.
    let mut k = 1;
    for (i, insn) in block.insns.iter().enumerate() {
        if block.stretches.get(k).is_some_and(|&(first, _)| first == i) {
            em.check_stretch(k, At::before(insn.addr, insn.op, insn.prefix));
            k += 1;
        }
        let flow = insn.flow();
        em.prologue(insn);
        em.body(insn, Val::Imm(insn.addr.wrapping_add(1)));
        let next = insn.addr.wrapping_add(u16::from(insn.len));
        let after = insn.prefix.after(insn.op);
        let at_next = || At::before(next, block.bytes[usize::from(next - start)], after);
        match flow {
            Flow::Next => {}
            Flow::Interpreted => {
                em.exit_exact();
                break;
            }
            Flow::Branch { target, always } => {
                let t = Taken {
                    jump: *insn,
                    target: Val::Imm(target),
                    guess: target,
                    delay: block.delay[i],
                    due: em.due,
                    chained: em.chained,
                };
                if always {
                    em.taken_path(t);
                    break;
                }
                let taken = em.ops.new_dynamic_label();
                em.later.taken.push((taken, t));
                em.branch_if(insn.op, taken);
            }
            Flow::Loop => {
                let taken = em.ops.new_dynamic_label();
                let t = Taken {
                    jump: *insn,
                    target: Val::R15(0),
                    guess: guess(i, 13),
                    delay: block.delay[i],
                    due: em.due,
                    chained: em.chained,
                };
                em.later.taken.push((taken, t));
                em.fused_short(
                    |ops| asm!(ops ; test WORD [BYTE r15 + reg(12)], -1i16),
                    |ops| asm!(ops ; jz BYTE >stay),
                );
                asm!(em.ops
                    ; movzx eax, WORD [BYTE r15 + reg(13)]
                    ; mov WORD [BYTE r15 + reg(15)], ax
                );
                em.jmp(taken);
                asm!(em.ops ; stay:);
            }
            Flow::Jump { target } => {
                let (target, g) = match target {
                    Some(t) => (Val::Imm(t), t),
                    None => {
                        let g = match insn.op {
                            0x98..=0x9D => guess(i, insn.op & 15),
                            _ => guess(i, 15),
                        };
                        (Val::R15(0), g)
                    }
                };
                let t =
                    Taken { jump: *insn, target, guess: g, delay: block.delay[i], due: em.due, chained: em.chained };
                em.taken_path(t);
                break;
            }
        }
        if matches!(flow, Flow::Next | Flow::Branch { .. } | Flow::Loop)
            && (i + 1 < block.insns.len() || em.read_next.is_none())
        {
            em.budget(at_next());
            if i + 1 < block.insns.len() {
                em.resume(i + 1);
            }
        }
    }
    match block.end {
        BlockEnd::Control => {}
        BlockEnd::Next(addr, prefix) => {
            let at = At::before(addr, block.bytes[usize::from(addr - start)], prefix);
            em.link_to(addr, prefix, at);
        }
        BlockEnd::Interpret(addr, prefix) => {
            let at = At::before(addr, block.bytes[usize::from(addr - start)], prefix);
            em.exit_inline(at, Reason::Next);
        }
        BlockEnd::Read(addr, prefix) => em.after_read(Val::Imm(addr), addr, prefix),
    }
    for i in 0..em.later.taken.len() {
        let (label, t) = em.later.taken[i];
        asm!(em.ops ; =>label);
        em.taken_path(t);
    }
    em.finish(out);
}

/// Compile `path` of `block` for the host address `base` into `out`, in place of what it held.
fn emit_path(
    out: &mut Emitted,
    block: &Block,
    base: usize,
    env: &Env,
    timing: Timing,
    masks: Option<Masks>,
    path: Path,
) {
    let mut em = Em { timing, masks, ..Em::new(out, block, base, env) };
    match path {
        Path::Taken(t) => em.taken_read(t),
        Path::Stretch(r) => em.stretch_read(r),
    }
    em.finish(out);
}

/// Compile the entry of resume point `r` of `block`, before instruction `index`, for the host
/// address `base` into `out`, in place of what it held; the code after the point is at the host
/// address `to`. The entry checks what that code takes as known, as a block's start does
/// ([`Em::check_entry`]) for the rest of the stretch, and that the ROM buffer is due to read,
/// `chained` set and, in code in ROM, the line that the MC1 fills, as they were there; leaving
/// for the first two, or as the cache's window holds the end of code in ROM out of it, or not
/// the end of a block of the cache, it sets [`GsuCtx::replace`].
fn emit_resume_entry(out: &mut Emitted, block: &Block, base: usize, env: &Env, index: usize, r: Resume, to: usize) {
    let mut em = Em::new(out, block, base, env);
    em.check_resume(index, r);
    em.align_jump(5);
    em.jump_to(to);
    em.finish(out);
}

impl<'a> Em<'a> {
    /// An emitter for code of `block` at the host address `base`, in the buffers of `out`,
    /// which [`Em::finish`] gives back. Code that runs instructions needs `timing`, `masks` and
    /// `code` set too.
    fn new(out: &mut Emitted, block: &'a Block, base: usize, env: &'a Env) -> Self {
        let mode = block.key.mode;
        out.links.clear();
        out.resumes.clear();
        out.paths.clear();
        Em {
            // Taken for the time being; an empty assembler allocates nothing.
            ops: std::mem::replace(&mut out.ops, Asm::new()),
            base,
            env,
            timing: Timing::default(),
            masks: None,
            mc1: mode.mc1,
            rom: mode.rom,
            ahead: !mode.fast_clock,
            block,
            code: &|_| 0,
            cursor: block.key.addr.wrapping_add(1),
            filled: mode.fills.then(|| line_of(block.key.addr.wrapping_add(1))),
            unfilled: false,
            read_next: match block.end {
                BlockEnd::Read(addr, _) => Some(addr),
                _ => None,
            },
            refill: mode.refill,
            later: std::mem::take(&mut out.later),
            links: std::mem::take(&mut out.links),
            resumes: std::mem::take(&mut out.resumes),
            paths: std::mem::take(&mut out.paths),
            first_path: out.first_path,
            due: Due::Maybe,
            chained: true,
        }
    }

    // ------------------------------------------------------------------ plumbing

    /// Jump to the host address `target`, out of the block.
    fn jump_to(&mut self, target: usize) {
        let at = self.ops.offset().0;
        let rel = target as i64 - (self.base + at + 5) as i64;
        self.ops.push(0xE9);
        self.ops.extend((rel as i32).to_le_bytes());
    }

    /// Jump to the exit routine (the reason in eax, the prefixes' bits in ecx).
    fn jump_exit(&mut self) {
        self.jump_to(self.env.exit);
    }

    /// Emit `cmp`, a compare or test, and the conditional jump `jcc` that fuses with it, inside
    /// a 32-byte chunk ([`align_fused`]).
    fn fused(&mut self, cmp: impl Fn(&mut Asm), jcc: impl FnOnce(&mut Asm)) {
        align_fused(&mut self.ops, self.base, cmp, jcc);
    }

    /// The same with a jump that takes a rel8 ([`align_fused_short`]).
    fn fused_short(&mut self, cmp: impl Fn(&mut Asm), jcc: impl FnOnce(&mut Asm)) {
        align_fused_short(&mut self.ops, self.base, cmp, jcc);
    }

    /// Pad so that the next `len` bytes, which end with a jump, stay inside a 32-byte chunk
    /// ([`align_jump`]).
    fn align_jump(&mut self, len: usize) {
        align_jump(&mut self.ops, self.base, len);
    }

    /// Jump to `label`, inside a 32-byte chunk.
    fn jmp(&mut self, label: DynamicLabel) {
        self.align_jump(5);
        asm!(self.ops ; jmp =>label);
    }

    /// Call the helper at `addr`, the clock written back before and read after.
    fn call(&mut self, addr: usize) {
        asm!(self.ops
            ; mov QWORD [BYTE r15 + CLOCK], r13
            ; mov rdi, QWORD [BYTE r14 + off::GSU]
            ; mov rsi, r14
            ; mov rax, QWORD addr as i64
        );
        self.align_jump(2);
        asm!(self.ops
            ; call rax
            ; mov r13, QWORD [BYTE r15 + CLOCK]
        );
    }

    /// An exit with state `at`, in the cold code.
    fn exit(&mut self, at: At, reason: Reason) -> DynamicLabel {
        let label = self.ops.new_dynamic_label();
        self.later.exits.push((label, at, reason));
        label
    }

    /// The stub of `path`, in the cold code.
    fn path(&mut self, path: Path) -> DynamicLabel {
        let label = self.ops.new_dynamic_label();
        self.later.paths.push((label, path));
        label
    }

    /// A path in the cold code that has the dispatcher give the key of the entry it leaves a
    /// block compiled for it now ([`GsuCtx::replace`]) and goes to the entry's exit `fail`.
    fn replace_exit(&mut self, fail: DynamicLabel) -> DynamicLabel {
        let label = self.ops.new_dynamic_label();
        self.later.replaces.push((label, fail));
        label
    }

    /// Leave if the clock has reached the target, with state `at`.
    fn budget(&mut self, at: At) {
        if let Some(d) = at.before_insn() {
            // An instruction has one, most of a block's exits: its jump is known by its place.
            self.align_jump(10);
            let start = self.ops.offset().0;
            asm!(self.ops ; cmp r13, QWORD [BYTE r14 + off::TARGET]);
            self.ops.extend([0x0F, 0x83, 0, 0, 0, 0]);
            debug_assert_eq!(self.ops.offset().0, start + 10, "what it aligned");
            self.later.budgets.push((start + 6, d));
            return;
        }
        let exit = self.exit(at, Reason::Next);
        self.fused(|ops| asm!(ops ; cmp r13, QWORD [BYTE r14 + off::TARGET]), |ops| asm!(ops ; jae =>exit));
    }

    /// Load `v` into ecx.
    fn val_ecx(&mut self, v: Val) {
        match v {
            Val::Imm(x) => asm!(self.ops ; mov ecx, i32::from(x)),
            Val::R15(k) => asm!(self.ops
                ; movzx ecx, WORD [BYTE r15 + reg(15)]
                ; add ecx, i32::from(k)
                ; and ecx, 0xFFFF
            ),
        }
    }

    /// Leave before the instruction that `d` describes ([`before`]).
    fn exit_before(&mut self, d: u64) {
        match u32::try_from(d) {
            Ok(d) => asm!(self.ops ; mov ecx, d as i32),
            Err(_) => asm!(self.ops ; mov rcx, QWORD d as i64),
        }
        self.jump_to(self.env.exit_before);
    }

    /// Write back state `at` and leave for `reason`.
    fn exit_code(&mut self, at: At, reason: Reason) {
        if let Some(d) = at.before_insn().filter(|_| reason == Reason::Next) {
            self.exit_before(d);
            return;
        }
        // The address in the pipeline first: it may come from R15, which follows.
        match at.origin {
            Val::Imm(x) => asm!(self.ops ; mov DWORD [BYTE r15 + ORIGIN], i32::from(x)),
            v => {
                self.val_ecx(v);
                asm!(self.ops ; mov DWORD [BYTE r15 + ORIGIN], ecx);
            }
        }
        match at.pipe {
            Pipe::Imm(b) => asm!(self.ops ; mov BYTE [BYTE r15 + PIPE], b as i8),
            Pipe::Cache(v) => {
                self.val_ecx(v);
                asm!(self.ops
                    ; and ecx, (CACHE_SIZE - 1) as i32
                    ; mov rdx, QWORD [BYTE r14 + off::CACHE]
                    ; movzx eax, BYTE [rdx + rcx]
                    ; mov BYTE [BYTE r15 + PIPE], al
                );
            }
            Pipe::Rom(v) => {
                self.val_ecx(v);
                self.rom_code_offset();
                asm!(self.ops
                    ; mov rdx, QWORD [BYTE r14 + off::ROM]
                    ; movzx eax, BYTE [rdx + rcx]
                    ; mov BYTE [BYTE r15 + PIPE], al
                );
            }
            Pipe::Chip => {}
        }
        match at.r15 {
            Val::Imm(x) => asm!(self.ops ; mov WORD [BYTE r15 + reg(15)], x as i16),
            Val::R15(0) => {}
            Val::R15(k) => asm!(self.ops ; add WORD [BYTE r15 + reg(15)], k as i16),
        }
        let p = at.prefix;
        asm!(self.ops
            ; mov BYTE [BYTE r15 + JUMPED], i8::from(at.jumped)
            ; mov BYTE [BYTE r15 + SREG], p.sreg as i8
            ; mov BYTE [BYTE r15 + DREG], p.dreg as i8
            ; mov ecx, i32::from(p.sfr_bits())
            ; mov eax, reason as i32
        );
        self.jump_exit();
    }

    /// Write back state `at` and leave, here.
    fn exit_inline(&mut self, at: At, reason: Reason) {
        self.exit_code(at, reason);
    }

    /// Leave after the interpreter ran an instruction ([`Em::interpret`]): the chip holds the
    /// state, and the registers the same flags.
    fn exit_exact(&mut self) {
        asm!(self.ops
            ; movzx ecx, WORD [BYTE r15 + SFR]
            ; and ecx, i32::from(PREFIXES)
            ; mov eax, Reason::Next as i32
        );
        self.jump_exit();
    }

    /// Go on in the block of (`addr`, `prefix`) once it is compiled, else leave with state `at`;
    /// in code in ROM, the instruction at `addr` read right after the one before.
    fn link_to(&mut self, addr: u16, prefix: Prefix, at: At) {
        let mut mode = Mode { refill: false, ..self.block.key.mode };
        if mode.rom {
            let next = addr.wrapping_add(1);
            mode.fills = mode.inside && self.mc1 && next & 15 != 0 && self.filled == Some(line_of(next));
        }
        self.link_in(addr, prefix, mode, at);
    }

    /// [`Em::link_to`], to the block of mode `mode`.
    fn link_in(&mut self, addr: u16, prefix: Prefix, mode: Mode, at: At) {
        self.align_jump(5);
        self.ops.extend([0xE9, 0, 0, 0, 0]);
        let rel32 = self.ops.offset().0 - 4;
        self.links.push(Link { rel32, target: GsuKey { addr, prefix, mode }.packed() });
        self.exit_inline(at, Reason::Next);
    }

    /// Into ecx, the offset in ROM of the address in ecx of the code's bank (the block's).
    fn rom_code_offset(&mut self) {
        let Some(m) = self.masks else { unreachable!("code in ROM is compiled with the masks") };
        let bank = u32::from(self.block.key.mode.pbr & 0x7F);
        // Banks $00-$3F hold 32 KB at $8000-$FFFF and its mirror below, $40-$5F 64 KB.
        if bank < 0x40 {
            asm!(self.ops
                ; and ecx, 0x7FFF
                ; or ecx, (bank << 15) as i32
            );
        } else {
            asm!(self.ops ; or ecx, ((bank - 0x40) << 16) as i32);
        }
        asm!(self.ops ; and ecx, m.rom as i32);
    }

    /// The state before the instruction at `target`, after the one after a jump there.
    fn at_target(&self, target: Val, prefix: Prefix) -> At {
        let at = At::target(target, prefix);
        match (self.rom, target) {
            (false, _) => at,
            (true, Val::Imm(t)) => At { pipe: Pipe::Imm((self.code)(t)), ..at },
            (true, v) => At { pipe: Pipe::Rom(v), ..at },
        }
    }

    // ------------------------------------------------------------------ the block's start

    /// Leave before anything of the block unless the cache's window holds its bytes
    /// ([`Em::check_window`]), those of its first stretch loaded and as compiled; for code in
    /// ROM, unless the instruction in the pipeline is the block's first, read from its bank,
    /// and its first stretch reads ROM alone ([`Em::check_rom`]).
    fn check_entry(&mut self) {
        let block = self.block;
        let start = block.key.addr;
        if self.rom {
            // The dispatcher has seen the byte in the pipeline in ROM, a block that links
            // here read it there.
            let fail = self.exit(At::before(start, block.bytes[0], block.key.prefix), Reason::EntryFailed);
            let pbr = block.key.mode.pbr as i8;
            self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + PBR], pbr), |ops| asm!(ops ; jne =>fail));
            // The byte in the pipeline is read: the cache may have loaded it as it did.
            let end_inside = if block.key.mode.inside { fail } else { self.replace_exit(fail) };
            self.check_rom(start, self.stretch_end(0), 1, fail, end_inside);
            let next = start.wrapping_add(1);
            if self.mc1 && block.key.mode.inside && next & 15 != 0 {
                // Whether the MC1 fills the line of the next byte, from its first byte on.
                let line = line_of(next) as i8;
                let cmp = |ops: &mut Asm| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], line);
                if block.key.mode.fills {
                    self.fused(cmp, |ops| asm!(ops ; jne =>fail));
                } else {
                    self.fused(cmp, |ops| asm!(ops ; je =>fail));
                }
            }
            return;
        }
        let fail = self.exit(
            At { pipe: Pipe::Cache(Val::Imm(start)), ..At::before(start, 0, block.key.prefix) },
            Reason::EntryFailed,
        );
        let last = self.stretch_end(0);
        self.check_window(start, last, fail);
        self.check_bytes(start, last, fail);
    }

    /// In the cache, leave to `fail` unless the cache's window holds the bytes from `first` to
    /// the block's last: an instruction that moves it ends the block, so that the code from
    /// `first` on runs with the window as it is, and the stretches after need not check it.
    /// Where the window holds those up to `last`, the end of the stretch of `first`, but not
    /// the block's last, as it does once a CACHE has moved it since the block was compiled, it
    /// sets [`GsuCtx::replace`] too: the key's new block ends at the window's edge.
    fn check_window(&mut self, first: u16, last: u16, fail: DynamicLabel) {
        let end = self.stretch_end(self.block.stretches.len() - 1);
        let room = |to: u16| CACHE_SIZE as i32 - i32::from(to - first + 1);
        let short = if end > last {
            let label = self.ops.new_dynamic_label();
            self.later.windows.push((label, room(last), fail));
            label
        } else {
            fail
        };
        asm!(self.ops
            ; movzx eax, WORD [BYTE r15 + CBR]
            ; mov ecx, i32::from(first)
            ; sub ecx, eax
            ; and ecx, 0xFFFF
        );
        let room = room(end);
        self.fused(|ops| asm!(ops ; cmp ecx, room), |ops| asm!(ops ; ja =>short));
    }

    /// The last byte that stretch `k` reads.
    fn stretch_end(&self, k: usize) -> u16 {
        let b = self.block;
        match b.stretches.get(k + 1) {
            Some(&(_, next)) => next - 1,
            None => b.key.addr + b.bytes.len() as u16 - 1,
        }
    }

    /// At the start of stretch `k` (after a branch not taken, or before a step that reads the
    /// first byte of a line), leave to `fail` unless its bytes are loaded and as compiled (the
    /// block's start has checked that the cache's window holds them, [`Em::check_window`]);
    /// for code in ROM, unless they read ROM alone. In the cache, where the stretch's first
    /// instruction is one byte long and goes on, it runs instead, the byte after it read by
    /// the interpreter's read ([`Path::Stretch`]): the bytes are often those of a line that the MC1 filled up to
    /// the branch's instruction after it, as the loop that the branch closes jumps back to the
    /// middle of the line on every pass, or of a line that the GSU-2 has not run into yet,
    /// which it loads as it reads its bytes ([`Em::stretch_read`]).
    fn check_stretch(&mut self, k: usize, fail: At) {
        let (index, first) = self.block.stretches[k];
        let last = self.stretch_end(k);
        debug_assert!(first <= last, "stretch {k} of the block at {:04X} reads no byte", self.block.key.addr);
        if self.rom {
            let fail = self.exit(fail, Reason::Next);
            self.check_rom(first, last, 0, fail, fail);
            return;
        }
        let insn = self.block.insns[index];
        let fail = if insn.len == 1 && insn.flow() == Flow::Next && self.reads_code() {
            self.path(Path::Stretch(StretchRead { index, due: self.due, chained: self.chained }))
        } else {
            self.exit(fail, Reason::Next)
        };
        self.check_bytes(first, last, fail);
    }

    /// Leave to `fail` unless the bytes `first..=last` of code in ROM lie on the block's side of
    /// the edge of the cache's window, and in it, are not loaded but for the first `read`; out
    /// of it, to `end_inside` where the window holds the last but not the first.
    fn check_rom(&mut self, first: u16, last: u16, read: u16, fail: DynamicLabel, end_inside: DynamicLabel) {
        let len = i32::from(last.wrapping_sub(first)) + 1;
        asm!(self.ops
            ; movzx eax, WORD [BYTE r15 + CBR]
            ; mov ecx, i32::from(first)
            ; sub ecx, eax
            ; and ecx, 0xFFFF
        );
        if !self.block.key.mode.inside {
            // Out of the window: the first byte, and the last, which lies less than a window
            // further.
            self.fused(|ops| asm!(ops ; cmp ecx, CACHE_SIZE as i32), |ops| asm!(ops ; jb =>fail));
            asm!(self.ops
                ; add ecx, len - 1
                ; and ecx, 0xFFFF
            );
            self.fused(|ops| asm!(ops ; cmp ecx, CACHE_SIZE as i32), |ops| asm!(ops ; jb =>end_inside));
            return;
        }
        self.fused(|ops| asm!(ops ; cmp ecx, CACHE_SIZE as i32 - len), |ops| asm!(ops ; ja =>fail));
        let mut masks = [0u16; CACHE_SIZE / 16];
        for k in read..len as u16 {
            let a = first.wrapping_add(k);
            masks[line_of(a)] |= 1 << (a & 15);
        }
        for (line, &m) in masks.iter().enumerate().filter(|(_, m)| **m != 0) {
            self.fused(
                |ops| asm!(ops ; test WORD [BYTE r15 + LOADED + 2 * line as i8], m as i16),
                |ops| asm!(ops ; jnz =>fail),
            );
        }
    }

    /// Leave to `fail` unless the cache has loaded the bytes `first..=last` and holds them as
    /// compiled.
    fn check_bytes(&mut self, first: u16, last: u16, fail: DynamicLabel) {
        let start = self.block.key.addr;
        let bytes = &self.block.bytes[usize::from(first - start)..=usize::from(last - start)];
        // The bytes of each line.
        let mut masks = [0u16; CACHE_SIZE / 16];
        for k in 0..bytes.len() {
            let a = first.wrapping_add(k as u16);
            masks[line_of(a)] |= 1 << (a & 15);
        }
        for (line, &m) in masks.iter().enumerate().filter(|(_, m)| **m != 0) {
            asm!(self.ops
                ; movzx eax, WORD [BYTE r15 + LOADED + 2 * line as i8]
                ; and eax, i32::from(m)
            );
            self.fused(|ops| asm!(ops ; cmp eax, i32::from(m)), |ops| asm!(ops ; jne =>fail));
        }
        // The bytes, in chunks that do not cross the end of the cache.
        asm!(self.ops ; mov rdx, QWORD [BYTE r14 + off::CACHE]);
        let mut k = 0;
        while k < bytes.len() {
            let i = (usize::from(first) + k) % CACHE_SIZE;
            let room = (CACHE_SIZE - i).min(bytes.len() - k);
            let at = i as i32;
            let rest = &bytes[k..k + room];
            let jne = |ops: &mut Asm| asm!(ops ; jne =>fail);
            let n = if let Some(eight) = rest.first_chunk::<8>() {
                asm!(self.ops ; mov rax, QWORD u64::from_le_bytes(*eight) as i64);
                self.fused(|ops| asm!(ops ; cmp QWORD [rdx + at], rax), jne);
                8
            } else if let Some(four) = rest.first_chunk::<4>() {
                let v = u32::from_le_bytes(*four) as i32;
                self.fused(|ops| asm!(ops ; cmp DWORD [rdx + at], v), jne);
                4
            } else if let Some(two) = rest.first_chunk::<2>() {
                let v = u16::from_le_bytes(*two) as i16;
                self.fused(|ops| asm!(ops ; cmp WORD [rdx + at], v), jne);
                2
            } else {
                let v = rest[0] as i8;
                self.fused(|ops| asm!(ops ; cmp BYTE [rdx + at], v), jne);
                1
            };
            k += n;
        }
    }

    // ------------------------------------------------------------------ instructions

    /// What a step does before the instruction: its byte's cycle, the ROM buffer's read if
    /// R14 changed, the MC1's line to fill as its next bytes are read; for code in ROM, the
    /// byte paid for and the next read.
    fn prologue(&mut self, insn: &Insn) {
        if self.rom {
            debug_assert_eq!(self.cursor, insn.addr.wrapping_add(1));
            if self.read_next == Some(self.cursor) {
                self.pay_rom();
                self.clear_chained();
                self.rom_buffer();
                self.read_last();
                return;
            }
            if self.due == Due::No {
                self.pay_and_read();
                return;
            }
            self.pay_rom();
            self.clear_chained();
            self.rom_buffer();
            self.read_rom(true);
            return;
        }
        if std::mem::take(&mut self.refill) {
            // Read again from ROM: a cycle more, and ROM busy for an access from the start.
            asm!(self.ops
                ; lea rax, [r13 + self.timing.fetch]
                ; add r13, 2 * self.timing.cache
            );
            self.fused_short(|ops| asm!(ops ; cmp rax, QWORD [BYTE r15 + ROM_FREE]), |ops| asm!(ops ; jbe BYTE >busy));
            asm!(self.ops
                ; mov QWORD [BYTE r15 + ROM_FREE], rax
                ; busy:
                ; mov BYTE [BYTE r15 + FETCH_REFILL], 0
            );
        } else {
            asm!(self.ops ; add r13, self.timing.cache);
        }
        self.clear_chained();
        self.rom_buffer();
        if self.mc1 {
            // Read in the step: its operands and the byte after them.
            for k in 1..=u16::from(insn.len) {
                let a = insn.addr.wrapping_add(k);
                if a & 15 == 0 {
                    asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], line_of(a) as i8);
                }
            }
        }
    }

    /// The byte of code read clears `chained`.
    fn clear_chained(&mut self) {
        if self.chained {
            asm!(self.ops ; mov BYTE [BYTE r15 + CHAINED], 0);
            self.chained = false;
        }
    }

    /// Pay for the byte of code read from ROM last. At 21 MHz, it is read once ROM is free of
    /// the ROM buffer's read and the MC1's. At 10 MHz, fetched ahead, it is there at its time,
    /// unless the instruction before took more than its cycle (the clock went past the fetch's
    /// start): then it is fetched again once that ends and the first fetch has, and ROM is
    /// free, a cycle later unless the instruction ended reading RAM.
    fn pay_rom(&mut self) {
        let k = if !self.ahead { 2 } else { usize::from(self.chained) };
        self.call_global(self.env.rom.pay[k]);
    }

    /// At 10 MHz, start fetching a byte of code from ROM, once it is free.
    fn fetch_ahead(&mut self) {
        if self.ahead {
            self.call_global(self.env.rom.fetch);
        }
    }

    /// [`Em::pay_rom`], then [`Em::fetch_ahead`], `chained` cleared, and the next byte read.
    fn pay_and_read(&mut self) {
        if self.ahead {
            self.call_global(self.env.rom.pay_fetch[usize::from(self.chained)]);
        } else {
            self.pay_rom();
        }
        self.clear_chained();
        self.read_rom(false);
    }

    /// Read the byte of code in ROM at `cursor` that ends the block, by the interpreter's read,
    /// the byte before paid for ([`BlockEnd::Read`]).
    fn read_last(&mut self) {
        let a = self.cursor;
        self.cursor = a.wrapping_add(1);
        self.read_code(a.wrapping_sub(1), Val::Imm(a));
    }

    /// Call the global routine at `addr`.
    fn call_global(&mut self, addr: usize) {
        self.align_jump(5);
        let at = self.ops.offset().0;
        let rel = addr as i64 - (self.base + at + 5) as i64;
        self.ops.push(0xE8);
        self.ops.extend((rel as i32).to_le_bytes());
    }

    /// Read the byte of code in ROM at `cursor`, right after the one before it, fetched ahead
    /// with `fetch` (else already). Out of the cache's window, the MC1 fills no line; in it,
    /// the cache loads the byte as it is read, on the GSU-2, and on the MC1 in a line that it
    /// fills from its first byte.
    fn read_rom(&mut self, fetch: bool) {
        let a = self.cursor;
        self.cursor = a.wrapping_add(1);
        if fetch {
            self.fetch_ahead();
        }
        if !self.block.key.mode.inside {
            if self.mc1 && !self.unfilled {
                asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], NO_LINE as i8);
                self.unfilled = true;
            }
            return;
        }
        let line = line_of(a);
        if self.mc1 && a & 15 == 0 {
            asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], line as i8);
            self.filled = Some(line);
        }
        if !self.mc1 || self.filled == Some(line) {
            let i = (usize::from(a) % CACHE_SIZE) as i32;
            asm!(self.ops
                ; mov rdx, QWORD [BYTE r14 + off::CACHE]
                ; mov BYTE [rdx + i], (self.code)(a) as i8
                ; or WORD [BYTE r15 + LOADED + 2 * line as i8], (1u16 << (a & 15)) as i16
            );
        }
    }

    /// The ROM buffer's read as an instruction starts, if R14 changed.
    fn rom_buffer(&mut self) {
        match self.due {
            Due::No => {}
            Due::Yes => self.read_rom_buffer(),
            Due::Maybe => {
                self.fused_short(|ops| asm!(ops ; cmp BYTE [BYTE r15 + ROM_DUE], 0), |ops| asm!(ops ; je BYTE >no));
                self.read_rom_buffer();
                asm!(self.ops ; no:);
            }
        }
        self.due = Due::No;
    }

    /// The ROM buffer reads [ROMBR:R14] (ROM being the GSU's, as it is for compiled code).
    fn read_rom_buffer(&mut self) {
        let Some(m) = self.masks else {
            self.call(self.env.rom_buffer);
            return;
        };
        asm!(self.ops
            ; mov BYTE [BYTE r15 + ROM_DUE], 0
            ; movzx eax, BYTE [BYTE r15 + ROMBR]
            ; and eax, 0x7F
            ; movzx edx, WORD [BYTE r15 + reg(14)]
        );
        // Banks $00-$3F hold 32 KB at $8000-$FFFF and its mirror below, $40-$5F 64 KB.
        self.fused_short(|ops| asm!(ops ; cmp eax, 0x40), |ops| asm!(ops ; jae BYTE >high));
        asm!(self.ops
            ; shl eax, 15
            ; and edx, 0x7FFF
        );
        self.align_jump(2);
        asm!(self.ops
            ; jmp BYTE >offset
            ; high:
            ; sub eax, 0x40
            ; shl eax, 16
            ; offset:
            ; or eax, edx
            ; and eax, m.rom as i32
            ; mov rdx, QWORD [BYTE r14 + off::ROM]
            ; movzx eax, BYTE [rdx + rax]
            ; mov BYTE [BYTE r15 + ROM_BUFFER], al
            ; mov rax, QWORD [BYTE r15 + ROM_FREE]
            ; cmp rax, r13
            ; cmovb rax, r13
            ; add rax, self.timing.rom_buffer
            ; mov QWORD [BYTE r15 + ROM_READY], rax
        );
    }

    /// Wait for RAM to be free, a full row of pixels due to go there going first (in the
    /// helper). Code is not fetched ahead from RAM while compiled code runs.
    fn wait_ram(&mut self) {
        if self.masks.is_none() {
            self.call(self.env.wait_ram);
            return;
        }
        self.fused_short(|ops| asm!(ops ; cmp QWORD [BYTE r15 + ROW_DUE], 0), |ops| asm!(ops ; je BYTE >free));
        self.call(self.env.wait_ram);
        asm!(self.ops
            ; free:
            ; mov rax, QWORD [BYTE r15 + RAM_FREE]
            ; cmp r13, rax
            ; cmovb r13, rax
        );
    }

    /// Into ecx, the offset in RAM of the address in edx of RAMBR's bank, which becomes the
    /// last address of a load or store.
    fn ram_offset(&mut self, m: Masks) {
        asm!(self.ops
            ; mov WORD [BYTE r15 + RAM_ADDR], dx
            ; movzx ecx, BYTE [BYTE r15 + RAMBR]
            ; and ecx, 1
            ; shl ecx, 16
            ; or ecx, edx
            ; and ecx, m.ram as i32
            ; mov rdx, QWORD [BYTE r14 + off::RAM]
        );
    }

    /// A load of a byte (`byte`) or a word from the address that `addr` puts in edx, into
    /// eax, once RAM is free.
    fn load(&mut self, byte: bool, addr: impl FnOnce(&mut Self)) {
        let Some(m) = self.masks else {
            addr(self);
            asm!(self.ops ; mov ecx, i32::from(byte));
            self.call(self.env.load);
            self.chained = true;
            return;
        };
        self.wait_ram();
        addr(self);
        let cycles = if byte { self.timing.ram_byte } else { self.timing.ram_word };
        asm!(self.ops
            ; mov BYTE [BYTE r15 + CHAINED], 1
            ; add r13, cycles
        );
        self.ram_offset(m);
        asm!(self.ops ; movzx eax, BYTE [rdx + rcx]);
        if !byte {
            // At an odd address, the byte before is the high byte.
            asm!(self.ops
                ; xor ecx, 1
                ; movzx ecx, BYTE [rdx + rcx]
                ; shl ecx, 8
                ; or eax, ecx
            );
        }
        self.chained = true;
    }

    /// A store of a byte (`byte`) or a word to the address in edx, of the value in eax, RAM
    /// being free.
    fn store(&mut self, byte: bool) {
        let Some(m) = self.masks else {
            asm!(self.ops
                ; mov ecx, eax
                ; mov r8d, i32::from(byte)
            );
            self.call(self.env.store);
            return;
        };
        asm!(self.ops ; mov r8d, eax);
        self.ram_offset(m);
        self.note_write();
        asm!(self.ops ; mov BYTE [rdx + rcx], r8b);
        if !byte {
            asm!(self.ops
                ; xor ecx, 1
                ; shr r8d, 8
            );
            self.note_write();
            asm!(self.ops ; mov BYTE [rdx + rcx], r8b);
        }
        let cycles = if byte { self.timing.ram_byte } else { self.timing.ram_word };
        asm!(self.ops
            ; lea rax, [r13 + cycles]
            ; mov QWORD [BYTE r15 + RAM_FREE], rax
            ; mov QWORD [BYTE r15 + CODE_FREE], rax
        );
    }

    /// Before a write to RAM at the offset in ecx (RAM at rdx): the journal's entry for it,
    /// while the chip records ([`oksfc_core::gsu::layout::JOURNAL_AT`]). Uses eax, r9 and r10.
    fn note_write(&mut self) {
        asm!(self.ops ; mov r9, QWORD [BYTE r15 + JOURNAL_LEN]);
        self.fused_short(
            |ops| asm!(ops ; cmp r9, QWORD [BYTE r15 + JOURNAL_LIMIT]),
            |ops| asm!(ops ; jae BYTE >unrecorded),
        );
        asm!(self.ops
            ; mov r10, QWORD [BYTE r15 + JOURNAL_AT]
            ; mov eax, ecx
            ; shl eax, 8
            ; mov al, BYTE [rdx + rcx]
            ; mov DWORD [r10 + r9 * 4], eax
            ; inc r9
            ; mov QWORD [BYTE r15 + JOURNAL_LEN], r9
            ; unrecorded:
        );
    }

    /// COLOR and GETC: the colour register set to the low byte of edx, with POR's nibble
    /// options.
    fn color(&mut self) {
        asm!(self.ops
            ; movzx eax, BYTE [BYTE r15 + POR]
            ; and edx, 0xFF
        );
        self.fused_short(|ops| asm!(ops ; test eax, i32::from(por::HIGH_NIBBLE)), |ops| asm!(ops ; jz BYTE >low));
        asm!(self.ops
            ; mov ecx, edx
            ; shr ecx, 4
            ; and edx, 0xF0
            ; or edx, ecx
            ; low:
        );
        self.fused_short(|ops| asm!(ops ; test eax, i32::from(por::FREEZE_HIGH)), |ops| asm!(ops ; jz BYTE >set));
        asm!(self.ops
            ; movzx ecx, BYTE [BYTE r15 + COLR]
            ; and ecx, 0xF0
            ; and edx, 0x0F
            ; or edx, ecx
            ; set:
            ; mov BYTE [BYTE r15 + COLR], dl
        );
    }

    /// The cycles of an operand byte read, and for code in ROM, the next byte read.
    fn operand(&mut self) {
        if self.rom {
            if self.read_next == Some(self.cursor) {
                self.pay_rom();
                self.clear_chained();
                self.read_last();
                return;
            }
            self.pay_and_read();
            return;
        }
        asm!(self.ops ; add r13, self.timing.cache);
    }

    /// Register `n` into eax, ecx or edx (0, 1, 2), R15 being `r15`.
    fn get(&mut self, r: u8, n: u8, r15: Val) {
        if n == 15 {
            let Val::Imm(x) = r15 else { unreachable!("an instruction after a jump reads no R15") };
            match r {
                0 => asm!(self.ops ; mov eax, i32::from(x)),
                1 => asm!(self.ops ; mov ecx, i32::from(x)),
                _ => asm!(self.ops ; mov edx, i32::from(x)),
            }
        } else {
            match r {
                0 => asm!(self.ops ; movzx eax, WORD [BYTE r15 + reg(n)]),
                1 => asm!(self.ops ; movzx ecx, WORD [BYTE r15 + reg(n)]),
                _ => asm!(self.ops ; movzx edx, WORD [BYTE r15 + reg(n)]),
            }
        }
    }

    /// Write the low 16 bits of eax to register `n`: R14 has the ROM buffer read as the next
    /// instruction starts, R15 is a jump's target.
    fn set(&mut self, n: u8) {
        asm!(self.ops ; mov WORD [BYTE r15 + reg(n)], ax);
        if n == 14 {
            asm!(self.ops ; mov BYTE [BYTE r15 + ROM_DUE], 1);
            self.due = Due::Yes;
        }
    }

    /// S and Z of eax (16 bits), and the result written to the destination register.
    fn result(&mut self, insn: &Insn) {
        asm!(self.ops ; mov r12d, eax);
        self.set(insn.prefix.dreg);
    }

    /// The second operand of ADD, SUB and the like into ecx: register `n`, or `n` itself
    /// with ALT2 (`imm`).
    fn operand_b(&mut self, insn: &Insn, imm: bool, r15: Val) {
        let n = insn.op & 15;
        if imm {
            asm!(self.ops ; mov ecx, i32::from(n));
        } else {
            self.get(1, n, r15);
        }
    }

    /// Wait for the ROM buffer's byte, into eax.
    fn rom_byte(&mut self) {
        asm!(self.ops
            ; mov rax, QWORD [BYTE r15 + ROM_READY]
            ; cmp r13, rax
            ; cmovb r13, rax
            ; movzx eax, BYTE [BYTE r15 + ROM_BUFFER]
        );
    }

    /// Run the instruction as the interpreter does, the chip's state written back first and
    /// read again after.
    fn interpret(&mut self, insn: &Insn, r15: Val) {
        let next = insn.addr.wrapping_add(1);
        let at = At {
            jumped: false,
            ..At::before(next, self.block.bytes[usize::from(next - self.block.key.addr)], insn.prefix)
        };
        // The step's state once its next byte is read: R15 at it.
        let at = At { r15, ..at };
        self.write_back(at);
        asm!(self.ops ; mov edx, i32::from(insn.op));
        self.call(self.env.execute);
        self.read_flags();
        self.due = Due::Maybe;
        self.chained = true;
    }

    /// Write the flags and the state `at` into the chip.
    fn write_back(&mut self, at: At) {
        match at.origin {
            Val::Imm(x) => asm!(self.ops ; mov DWORD [BYTE r15 + ORIGIN], i32::from(x)),
            Val::R15(_) => unreachable!("the interpreter runs no instruction after a jump"),
        }
        let Pipe::Imm(b) = at.pipe else { unreachable!("the pipeline's byte is known") };
        let Val::Imm(r15) = at.r15 else { unreachable!("R15 is known") };
        let p = at.prefix;
        asm!(self.ops
            ; mov BYTE [BYTE r15 + PIPE], b as i8
            ; mov WORD [BYTE r15 + reg(15)], r15 as i16
            ; mov BYTE [BYTE r15 + JUMPED], 0
            ; mov BYTE [BYTE r15 + SREG], p.sreg as i8
            ; mov BYTE [BYTE r15 + DREG], p.dreg as i8
            ; movzx eax, WORD [BYTE r15 + SFR]
            ; and eax, !i32::from(FLAGS | PREFIXES)
            ; or eax, i32::from(p.sfr_bits())
        );
        self.flags_into_eax();
        asm!(self.ops ; mov WORD [BYTE r15 + SFR], ax);
    }

    /// Or the flags into eax, as SFR's bits.
    fn flags_into_eax(&mut self) {
        asm!(self.ops
            ; lea ecx, [rbx * 4]
            ; or eax, ecx
            ; mov ecx, ebp
            ; shl ecx, 4
            ; or eax, ecx
        );
        self.fused_short(|ops| asm!(ops ; test r12d, 0xFFFF), |ops| asm!(ops ; jnz BYTE >nz));
        asm!(self.ops
            ; or eax, i32::from(sfr::Z)
            ; nz:
        );
        self.fused_short(|ops| asm!(ops ; test r12d, 0x18000), |ops| asm!(ops ; jz BYTE >ns));
        asm!(self.ops
            ; or eax, i32::from(sfr::S)
            ; ns:
        );
    }

    /// The flags from SFR into their registers.
    fn read_flags(&mut self) {
        asm!(self.ops
            ; movzx eax, WORD [BYTE r15 + SFR]
            ; mov ebx, eax
            ; shr ebx, 2
            ; and ebx, 1
            ; mov ebp, eax
            ; shr ebp, 4
            ; and ebp, 1
            ; xor r12d, r12d
            ; test eax, i32::from(sfr::Z)
            ; setz r12b
        );
        self.fused_short(|ops| asm!(ops ; test eax, i32::from(sfr::S)), |ops| asm!(ops ; jz BYTE >ns));
        asm!(self.ops
            ; or r12d, 0x10000
            ; ns:
        );
    }

    /// The instruction's work, R15 being `r15` as it runs.
    fn body(&mut self, insn: &Insn, r15: Val) {
        let (op, alt, n, p) = (insn.op, insn.prefix.alt, insn.op & 15, insn.prefix);
        let alt1 = alt & 1 != 0;
        let s = p.sreg;
        match op {
            0x00 | 0x02 => self.interpret(insn, r15),
            0x01 => {}
            0x03 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; mov ebx, eax
                    ; and ebx, 1
                    ; shr eax, 1
                );
                self.result(insn);
            }
            0x04 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; mov ecx, eax
                    ; shr ecx, 15
                    ; add eax, eax
                    ; or eax, ebx
                    ; and eax, 0xFFFF
                    ; mov ebx, ecx
                );
                self.result(insn);
            }
            // Branches: the offset's cycle; the jump is the block's.
            0x05..=0x0F => self.operand(),
            0x10..=0x1F if p.b => {
                self.get(0, s, r15);
                self.set(n);
            }
            0x10..=0x2F => {}
            0x30..=0x3B => {
                // A store waits for RAM, then writes.
                self.wait_ram();
                self.get(2, n, r15);
                self.get(0, s, r15);
                self.store(alt1);
            }
            0x3C => {
                asm!(self.ops
                    ; movzx eax, WORD [BYTE r15 + reg(12)]
                    ; sub ax, 1
                    ; mov WORD [BYTE r15 + reg(12)], ax
                    ; mov r12d, eax
                );
            }
            0x3D..=0x3F => {}
            0x40..=0x4B => {
                self.load(alt1, |em| em.get(2, n, r15));
                self.set(p.dreg);
            }
            0x4C if alt1 => {
                self.call(self.env.rpix);
                self.result(insn);
                self.chained = true;
            }
            0x4C => self.call(self.env.plot),
            0x4D => {
                self.get(0, s, r15);
                asm!(self.ops ; rol ax, 8);
                self.result(insn);
            }
            0x4E if alt1 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; and eax, 0x1F
                    ; mov BYTE [BYTE r15 + POR], al
                );
            }
            0x4E => {
                self.get(2, s, r15);
                self.color();
            }
            0x4F => {
                self.get(0, s, r15);
                asm!(self.ops ; xor eax, 0xFFFF);
                self.result(insn);
            }
            0x50..=0x5F => {
                self.get(0, s, r15);
                self.operand_b(insn, alt & 2 != 0, r15);
                if alt1 {
                    asm!(self.ops
                        ; bt ebx, 0
                        ; adc ax, cx
                    );
                } else {
                    asm!(self.ops ; add ax, cx);
                }
                asm!(self.ops
                    ; setc bl
                    ; seto bpl
                );
                self.result(insn);
            }
            0x60..=0x6F => {
                self.get(0, s, r15);
                self.operand_b(insn, alt == 2, r15);
                if alt == 1 {
                    // The borrow is CY's complement.
                    asm!(self.ops
                        ; cmp ebx, 1
                        ; sbb ax, cx
                    );
                } else {
                    asm!(self.ops ; sub ax, cx);
                }
                asm!(self.ops
                    ; setnc bl
                    ; seto bpl
                );
                if alt == 3 {
                    asm!(self.ops ; mov r12d, eax);
                } else {
                    self.result(insn);
                }
            }
            0x70 => {
                asm!(self.ops
                    ; movzx eax, WORD [BYTE r15 + reg(7)]
                    ; and eax, 0xFF00
                    ; movzx ecx, WORD [BYTE r15 + reg(8)]
                    ; shr ecx, 8
                    ; or eax, ecx
                    ; xor ebx, ebx
                    ; test eax, 0xE0E0
                    ; setnz bl
                    ; xor ebp, ebp
                    ; test eax, 0xC0C0
                    ; setnz bpl
                    // Z when the high nibbles are not zero; S of either byte's bit 7.
                    ; xor r12d, r12d
                    ; test eax, 0xF0F0
                    ; setz r12b
                );
                self.fused_short(|ops| asm!(ops ; test eax, 0x8080), |ops| asm!(ops ; jz BYTE >ns));
                asm!(self.ops
                    ; or r12d, 0x10000
                    ; ns:
                );
                self.set(p.dreg);
            }
            0x71..=0x7F => {
                self.get(0, s, r15);
                self.operand_b(insn, alt & 2 != 0, r15);
                if alt1 {
                    asm!(self.ops ; not ecx);
                }
                asm!(self.ops ; and eax, ecx);
                self.result(insn);
            }
            0x80..=0x8F => {
                self.get(0, s, r15);
                self.operand_b(insn, alt & 2 != 0, r15);
                if alt1 {
                    asm!(self.ops
                        ; movzx eax, al
                        ; movzx ecx, cl
                        ; imul eax, ecx
                    );
                } else {
                    asm!(self.ops
                        ; movsx eax, al
                        ; movsx ecx, cl
                        ; imul eax, ecx
                        ; and eax, 0xFFFF
                    );
                }
                asm!(self.ops ; add r13, self.timing.multiply);
                self.result(insn);
            }
            0x90 => {
                // SBK: to the address of the last load or store.
                self.wait_ram();
                asm!(self.ops ; movzx edx, WORD [BYTE r15 + RAM_ADDR]);
                self.get(0, s, r15);
                self.store(false);
            }
            0x91..=0x94 => {
                let Val::Imm(r15) = r15 else { unreachable!("LINK reads R15") };
                asm!(self.ops ; mov WORD [BYTE r15 + reg(11)], r15.wrapping_add(u16::from(n)) as i16);
            }
            0x95 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; movsx eax, al
                    ; and eax, 0xFFFF
                );
                self.result(insn);
            }
            0x96 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; mov ecx, eax
                    ; mov ebx, eax
                    ; and ebx, 1
                    ; movsx eax, ax
                    ; sar eax, 1
                    ; and eax, 0xFFFF
                );
                if alt1 {
                    // DIV2 rounds -1 to 0.
                    self.fused_short(|ops| asm!(ops ; cmp ecx, 0xFFFF), |ops| asm!(ops ; jne BYTE >keep));
                    asm!(self.ops
                        ; xor eax, eax
                        ; keep:
                    );
                }
                self.result(insn);
            }
            0x97 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; mov ecx, eax
                    ; and ecx, 1
                    ; shr eax, 1
                    ; mov edx, ebx
                    ; shl edx, 15
                    ; or eax, edx
                    ; mov ebx, ecx
                );
                self.result(insn);
            }
            0x98..=0x9D if alt1 => self.interpret(insn, r15),
            0x98..=0x9D => {
                self.get(0, n, r15);
                self.set(15);
            }
            0x9E => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; and eax, 0xFF
                    ; mov r12d, eax
                    ; shl r12d, 8
                );
                self.set(p.dreg);
            }
            0x9F => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; movsx eax, ax
                    ; movsx ecx, WORD [BYTE r15 + reg(6)]
                    ; imul eax, ecx
                    ; add r13, self.timing.multiply_long
                );
                if alt1 {
                    asm!(self.ops ; mov WORD [BYTE r15 + reg(4)], ax);
                }
                asm!(self.ops
                    ; mov ebx, eax
                    ; shr ebx, 15
                    ; and ebx, 1
                    ; sar eax, 16
                    ; and eax, 0xFFFF
                );
                self.result(insn);
            }
            0xA0..=0xAF => {
                let k = insn.operand[0];
                match alt {
                    0 => {
                        self.operand();
                        asm!(self.ops ; mov eax, i32::from(k as i8 as u16));
                        self.set(n);
                    }
                    2 => {
                        // A store waits for RAM before its operand comes.
                        self.wait_ram();
                        self.operand();
                        asm!(self.ops ; mov edx, i32::from(k) << 1);
                        self.get(0, n, r15);
                        self.store(false);
                    }
                    _ => {
                        self.operand();
                        self.load(false, |em| asm!(em.ops ; mov edx, i32::from(k) << 1));
                        self.set(n);
                    }
                }
            }
            0xB0..=0xBF if p.b => {
                self.get(0, n, r15);
                asm!(self.ops
                    ; mov ebp, eax
                    ; shr ebp, 7
                    ; and ebp, 1
                );
                self.result(insn);
            }
            0xB0..=0xBF => {}
            0xC0 => {
                self.get(0, s, r15);
                asm!(self.ops
                    ; mov r12d, eax
                    ; and r12d, 0xFF00
                    ; shr eax, 8
                );
                self.set(p.dreg);
            }
            0xC1..=0xCF => {
                self.get(0, s, r15);
                self.operand_b(insn, alt & 2 != 0, r15);
                if alt1 {
                    asm!(self.ops ; xor eax, ecx);
                } else {
                    asm!(self.ops ; or eax, ecx);
                }
                self.result(insn);
            }
            0xD0..=0xDE => {
                self.get(0, n, r15);
                asm!(self.ops
                    ; add ax, 1
                    ; mov r12d, eax
                );
                self.set(n);
            }
            0xDF => match alt {
                2 => {
                    self.wait_ram();
                    self.get(0, s, r15);
                    asm!(self.ops
                        ; and eax, 1
                        ; mov BYTE [BYTE r15 + RAMBR], al
                    );
                }
                3 => {
                    asm!(self.ops
                        ; mov rax, QWORD [BYTE r15 + ROM_READY]
                        ; cmp r13, rax
                        ; cmovb r13, rax
                    );
                    self.get(0, s, r15);
                    asm!(self.ops
                        ; and eax, 0x7F
                        ; mov BYTE [BYTE r15 + ROMBR], al
                    );
                }
                _ => {
                    self.rom_byte();
                    asm!(self.ops ; mov edx, eax);
                    self.color();
                }
            },
            0xE0..=0xEE => {
                self.get(0, n, r15);
                asm!(self.ops
                    ; sub ax, 1
                    ; mov r12d, eax
                );
                self.set(n);
            }
            0xEF => {
                self.rom_byte();
                match alt {
                    0 => {}
                    1 => {
                        self.get(1, s, r15);
                        asm!(self.ops
                            ; and ecx, 0xFF
                            ; shl eax, 8
                            ; or eax, ecx
                        );
                    }
                    2 => {
                        self.get(1, s, r15);
                        asm!(self.ops
                            ; and ecx, 0xFF00
                            ; or eax, ecx
                        );
                    }
                    _ => asm!(self.ops
                        ; movsx eax, al
                        ; and eax, 0xFFFF
                    ),
                }
                self.set(p.dreg);
            }
            0xF0..=0xFF => {
                let w = u16::from_le_bytes(insn.operand);
                match alt {
                    0 => {
                        self.operand();
                        self.operand();
                        asm!(self.ops ; mov eax, i32::from(w));
                        self.set(n);
                    }
                    2 => {
                        self.wait_ram();
                        self.operand();
                        self.operand();
                        asm!(self.ops ; mov edx, i32::from(w));
                        self.get(0, n, r15);
                        self.store(false);
                    }
                    _ => {
                        self.operand();
                        self.operand();
                        self.load(false, |em| asm!(em.ops ; mov edx, i32::from(w)));
                        self.set(n);
                    }
                }
            }
        }
    }

    /// Jump to `taken` if the condition of branch `op` holds.
    fn branch_if(&mut self, op: u8, taken: DynamicLabel) {
        let jz = |ops: &mut Asm| asm!(ops ; jz =>taken);
        let jnz = |ops: &mut Asm| asm!(ops ; jnz =>taken);
        match op {
            0x06 | 0x07 => {
                asm!(self.ops
                    ; test r12d, 0x18000
                    ; setnz al
                    ; movzx eax, al
                );
                let cmp = |ops: &mut Asm| asm!(ops ; cmp eax, ebp);
                if op == 0x06 {
                    self.fused(cmp, |ops| asm!(ops ; je =>taken));
                } else {
                    self.fused(cmp, |ops| asm!(ops ; jne =>taken));
                }
            }
            0x08 => self.fused(|ops| asm!(ops ; test r12d, 0xFFFF), jnz),
            0x09 => self.fused(|ops| asm!(ops ; test r12d, 0xFFFF), jz),
            0x0A => self.fused(|ops| asm!(ops ; test r12d, 0x18000), jz),
            0x0B => self.fused(|ops| asm!(ops ; test r12d, 0x18000), jnz),
            0x0C => self.fused(|ops| asm!(ops ; test ebx, ebx), jz),
            0x0D => self.fused(|ops| asm!(ops ; test ebx, ebx), jnz),
            0x0E => self.fused(|ops| asm!(ops ; test ebp, ebp), jz),
            _ => self.fused(|ops| asm!(ops ; test ebp, ebp), jnz),
        }
    }

    // ------------------------------------------------------------------ jumps

    /// Whether the interpreter's read may read a byte of code in a block of the cache: from ROM,
    /// in the block's bank. (Code fetched ahead from RAM would hold up the instruction's
    /// accesses there, which compiled code does not do.)
    fn reads_code(&self) -> bool {
        self.block.key.mode.pbr & 0x7F < 0x60
    }

    /// The state after the jump of `t`, before the instruction after it.
    fn after_jump(&self, t: Taken) -> At {
        let slot = t.jump.addr.wrapping_add(u16::from(t.jump.len));
        At {
            r15: t.target,
            origin: Val::Imm(slot),
            pipe: Pipe::Imm(self.block.bytes[usize::from(slot - self.block.key.addr)]),
            jumped: true,
            prefix: t.jump.prefix.after(t.jump.op),
        }
    }

    /// The jump of `t` taken: the instruction after it runs, its next byte read from the
    /// target, and the block of the target goes on.
    fn taken_path(&mut self, t: Taken) {
        let after_jump = self.after_jump(t);
        self.budget(after_jump);
        let Some(delay) = t.delay else {
            // The interpreter runs the instruction after the jump.
            self.exit_inline(after_jump, Reason::Next);
            return;
        };
        if self.rom {
            self.taken_rom(t, delay, after_jump);
            return;
        }
        let fail = if self.reads_code() { self.path(Path::Taken(t)) } else { self.exit(after_jump, Reason::Next) };
        self.read_target(delay.addr, t.target, fail);
        // The instruction after the jump.
        (self.due, self.chained) = (t.due, t.chained);
        asm!(self.ops ; add r13, self.timing.cache);
        self.clear_chained();
        self.rom_buffer();
        self.body(&delay, t.target);
        let prefix = delay.prefix.after(delay.op);
        let at = At::target(t.target, prefix);
        self.budget(at);
        match t.target {
            Val::Imm(target) => self.link_to(target, prefix, at),
            Val::R15(_) => {
                let other = self.exit(at, Reason::Next);
                let guess = t.guess as i16;
                self.fused(|ops| asm!(ops ; cmp WORD [BYTE r15 + reg(15)], guess), |ops| asm!(ops ; jne =>other));
                self.link_to(t.guess, prefix, At::target(Val::Imm(t.guess), prefix));
            }
        }
    }

    /// [`Em::taken_path`] in code read from ROM, from the instruction after the jump on, which
    /// has the interpreter's read read a target that the cache has, or that it loads or fills
    /// as it reads it ([`Em::rom_target`]). The GSU-2 loads the rest of the line that a jump
    /// leaves in the cache's window, which the code after would read from the cache: there the
    /// interpreter runs the instruction after the jump.
    fn taken_rom(&mut self, t: Taken, delay: Insn, after_jump: At) {
        let mode = self.block.key.mode;
        if !self.mc1 && mode.inside {
            self.exit_inline(after_jump, Reason::Next);
            return;
        }
        let fail = self.path(Path::Taken(t));
        self.rom_target(t.target, fail);
        (self.due, self.chained) = (t.due, t.chained);
        self.pay_rom();
        self.clear_chained();
        self.rom_buffer();
        self.fetch_ahead();
        if self.mc1 {
            asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], NO_LINE as i8);
        }
        self.body(&delay, t.target);
        let prefix = delay.prefix.after(delay.op);
        let at = self.at_target(t.target, prefix);
        self.budget(at);
        let target = match t.target {
            Val::Imm(target) => target,
            Val::R15(_) => {
                let other = self.exit(at, Reason::Next);
                let guess = t.guess as i16;
                self.fused(|ops| asm!(ops ; cmp WORD [BYTE r15 + reg(15)], guess), |ops| asm!(ops ; jne =>other));
                t.guess
            }
        };
        // On in the block of the target's side of the edge of the window.
        let at = self.at_target(Val::Imm(target), prefix);
        if self.mc1 {
            asm!(self.ops
                ; mov ecx, i32::from(target)
                ; sub cx, WORD [BYTE r15 + CBR]
            );
            self.fused_short(|ops| asm!(ops ; cmp cx, CACHE_SIZE as i16), |ops| asm!(ops ; jae BYTE >out));
            self.link_in(target, prefix, Mode { inside: true, fills: false, ..mode }, at);
            asm!(self.ops ; out:);
        }
        self.link_in(target, prefix, Mode { inside: false, fills: false, ..mode }, at);
    }

    /// The rest of [`Em::taken_path`], from the instruction after the jump on, where the block
    /// does not read the jump's target itself: the interpreter's read reads it.
    fn taken_read(&mut self, t: Taken) {
        let Some(delay) = t.delay else { unreachable!("the interpreter runs the instruction after the jump") };
        (self.due, self.chained) = (t.due, t.chained);
        if self.rom {
            self.pay_rom();
        } else {
            if !self.mc1 {
                // The GSU-2 loads the bytes before the target in its line, and the code after
                // would read them from the cache: only a target out of the window goes on.
                let other = self.exit(self.after_jump(t), Reason::Next);
                self.val_ecx(t.target);
                asm!(self.ops ; sub cx, WORD [BYTE r15 + CBR]);
                self.fused(|ops| asm!(ops ; cmp cx, CACHE_SIZE as i16), |ops| asm!(ops ; jb =>other));
            }
            asm!(self.ops ; add r13, self.timing.cache);
        }
        self.clear_chained();
        self.rom_buffer();
        self.read_code(delay.addr, t.target);
        self.body(&delay, t.target);
        self.after_read(t.target, t.guess, delay.prefix.after(delay.op));
    }

    /// The first instruction of a stretch of the cache whose check failed, as its step reads the
    /// byte after it by the interpreter's read, from ROM in the block's bank
    /// ([`Em::check_stretch`]); then on in the block of where the byte came from.
    fn stretch_read(&mut self, r: StretchRead) {
        let insn = self.block.insns[r.index];
        let next = insn.addr.wrapping_add(1);
        (self.due, self.chained) = (r.due, r.chained);
        asm!(self.ops ; add r13, self.timing.cache);
        self.clear_chained();
        self.rom_buffer();
        self.read_code(insn.addr, Val::Imm(next));
        self.body(&insn, Val::Imm(next));
        self.after_read(Val::Imm(next), next, insn.prefix.after(insn.op));
    }

    /// Read the byte of code at `addr` into the pipeline as the interpreter does, right after
    /// the byte at `before` was paid for: the cache loads or fills what it does, and the byte
    /// is fetched ahead if it comes from ROM at 10 MHz ([`Gsu::compiled_read_code`]).
    fn read_code(&mut self, before: u16, addr: Val) {
        asm!(self.ops ; mov DWORD [BYTE r15 + ORIGIN], i32::from(before));
        match addr {
            Val::Imm(a) => asm!(self.ops ; mov edx, i32::from(a)),
            Val::R15(k) => asm!(self.ops
                ; movzx edx, WORD [BYTE r15 + reg(15)]
                ; add edx, i32::from(k)
                ; and edx, 0xFFFF
            ),
        }
        self.call(self.env.read_code);
    }

    /// After the instruction whose step read the byte of code at `addr` ([`Em::read_code`]),
    /// PBR holding the block's bank of code in ROM, the instruction there given by `prefix`:
    /// on in the block of where the byte came from, as the dispatcher would find it, the cache
    /// or ROM in the window or out of it (an unknown address taken as `guess`), else leave.
    fn after_read(&mut self, addr: Val, guess: u16, prefix: Prefix) {
        let at = At { pipe: Pipe::Chip, ..At::target(addr, prefix) };
        self.budget(at);
        let other = self.exit(at, Reason::Next);
        let addr = match addr {
            Val::Imm(a) => a,
            Val::R15(k) => {
                let value = guess.wrapping_sub(k) as i16;
                self.fused(|ops| asm!(ops ; cmp WORD [BYTE r15 + reg(15)], value), |ops| asm!(ops ; jne =>other));
                guess
            }
        };
        let at = At { pipe: Pipe::Chip, ..At::target(Val::Imm(addr), prefix) };
        let mode = self.block.key.mode;
        let cache = self.ops.new_dynamic_label();
        // Read from ROM, a byte loaded from there and no more, in the code's bank.
        self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + FETCH_CACHED], 0), |ops| asm!(ops ; jne =>cache));
        self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + FETCH_LOADS], 1), |ops| asm!(ops ; jne =>other));
        let rom = Mode { rom: true, inside: false, fills: false, ..mode };
        let outside = self.ops.new_dynamic_label();
        asm!(self.ops
            ; mov ecx, i32::from(addr)
            ; sub cx, WORD [BYTE r15 + CBR]
        );
        self.fused(|ops| asm!(ops ; cmp cx, CACHE_SIZE as i16), |ops| asm!(ops ; jae =>outside));
        let next = addr.wrapping_add(1);
        if self.mc1 && next & 15 != 0 {
            // Whether the MC1 fills the line of the byte after.
            let line = line_of(next) as i8;
            self.fused_short(|ops| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], line), |ops| asm!(ops ; je BYTE >fills));
            self.link_in(addr, prefix, Mode { inside: true, ..rom }, at);
            asm!(self.ops ; fills:);
            self.link_in(addr, prefix, Mode { inside: true, fills: true, ..rom }, at);
        } else {
            self.link_in(addr, prefix, Mode { inside: true, ..rom }, at);
        }
        asm!(self.ops ; =>outside);
        self.link_in(addr, prefix, rom, at);
        // From the cache, loading nothing, on the MC1 maybe read again from ROM (from the
        // cache, after a byte from there, it is not).
        asm!(self.ops ; =>cache);
        self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + FETCH_LOADS], 0), |ops| asm!(ops ; jne =>other));
        let cached = Mode { rom: false, inside: false, fills: false, refill: false, ..mode };
        if self.rom && self.mc1 {
            self.fused_short(
                |ops| asm!(ops ; cmp BYTE [BYTE r15 + FETCH_REFILL], 0),
                |ops| asm!(ops ; jne BYTE >refill),
            );
            self.link_in(addr, prefix, cached, at);
            asm!(self.ops ; refill:);
            self.link_in(addr, prefix, Mode { refill: true, ..cached }, at);
        } else {
            self.link_in(addr, prefix, cached, at);
        }
    }

    /// Go to `fail` unless the jump's `target` is read from ROM, the cache loading nothing as
    /// the interpreter reads it: out of the cache's window, or on the MC1, in it, neither
    /// loaded nor the first byte of its line (which the MC1 fills from there) nor in the line
    /// filled. Either way, the MC1 fills no line after it.
    fn rom_target(&mut self, target: Val, fail: DynamicLabel) {
        self.val_ecx(target);
        asm!(self.ops
            ; mov eax, ecx
            ; sub ax, WORD [BYTE r15 + CBR]
        );
        self.fused_short(|ops| asm!(ops ; cmp ax, CACHE_SIZE as i16), |ops| asm!(ops ; jae BYTE >out));
        if !self.mc1 {
            self.jmp(fail);
        } else {
            let jnz = |ops: &mut Asm| asm!(ops ; jnz =>fail);
            let je = |ops: &mut Asm| asm!(ops ; je =>fail);
            match target {
                Val::Imm(t) if t & 15 == 0 => self.jmp(fail),
                Val::Imm(t) => {
                    let line = line_of(t);
                    let bit = (1u16 << (t & 15)) as i16;
                    self.fused(|ops| asm!(ops ; test WORD [BYTE r15 + LOADED + 2 * line as i8], bit), jnz);
                    self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], line as i8), je);
                }
                Val::R15(_) => {
                    self.fused(|ops| asm!(ops ; test ecx, 15), |ops| asm!(ops ; jz =>fail));
                    asm!(self.ops
                        ; mov eax, ecx
                        ; shr eax, 4
                        ; and eax, (CACHE_SIZE / 16 - 1) as i32
                    );
                    self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], al), je);
                    asm!(self.ops
                        ; movzx edx, WORD [BYTE r15 + rax * 2 + LOADED]
                        ; and ecx, 15
                        ; shr edx, cl
                    );
                    self.fused(|ops| asm!(ops ; test edx, 1), jnz);
                }
            }
        }
        asm!(self.ops ; out:);
    }

    /// The read of a jump's `target` after the instruction at `slot`, as the interpreter
    /// makes it: going to `fail` unless the cache holds the target and has loaded, on the
    /// GSU-2, the rest of the line left and the target's line up to it (on the MC1, the
    /// target), so that nothing is loaded.
    fn read_target(&mut self, slot: u16, target: Val, fail: DynamicLabel) {
        if let Val::Imm(t) = target
            && t == slot.wrapping_add(1)
        {
            // The byte after: read as one in a row.
            self.loaded_bits(target, false, fail);
            if self.mc1 && t & 15 == 0 {
                asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], line_of(t) as i8);
            }
            return;
        }
        if let Val::R15(_) = target {
            // A target right after is read as one in a row, which this does not do.
            let after = slot.wrapping_add(1) as i16;
            self.fused(|ops| asm!(ops ; cmp WORD [BYTE r15 + reg(15)], after), |ops| asm!(ops ; je =>fail));
        }
        if !self.mc1 && slot & 15 != 15 {
            let line = line_of(slot) as i8;
            let rest = 0xFFFFu16 << ((slot & 15) + 1);
            asm!(self.ops
                ; movzx eax, WORD [BYTE r15 + LOADED + 2 * line]
                ; and eax, i32::from(rest)
            );
            self.fused(|ops| asm!(ops ; cmp eax, i32::from(rest)), |ops| asm!(ops ; jne =>fail));
        }
        self.loaded_bits(target, !self.mc1, fail);
        if self.mc1 {
            // The MC1 fills the line from its first byte, and stops filling another.
            match target {
                Val::Imm(t) => {
                    let line = line_of(t) as i8;
                    if t & 15 == 0 {
                        asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], line);
                    } else {
                        self.fused_short(
                            |ops| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], line),
                            |ops| asm!(ops ; je BYTE >same),
                        );
                        asm!(self.ops
                            ; mov BYTE [BYTE r15 + FILLING], NO_LINE as i8
                            ; same:
                        );
                    }
                }
                v => {
                    self.val_ecx(v);
                    asm!(self.ops
                        ; mov eax, ecx
                        ; shr eax, 4
                        ; and eax, (CACHE_SIZE / 16 - 1) as i32
                    );
                    self.fused_short(|ops| asm!(ops ; test ecx, 15), |ops| asm!(ops ; jz BYTE >first));
                    self.fused_short(
                        |ops| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], al),
                        |ops| asm!(ops ; je BYTE >done),
                    );
                    asm!(self.ops
                        ; mov al, NO_LINE as i8
                        ; first:
                        ; mov BYTE [BYTE r15 + FILLING], al
                        ; done:
                    );
                }
            }
        }
    }

    /// Go to `fail` unless `target` is in the cache's window and its line has loaded it and,
    /// with `before`, the bytes before it.
    fn loaded_bits(&mut self, target: Val, before: bool, fail: DynamicLabel) {
        self.val_ecx(target);
        asm!(self.ops
            ; mov eax, ecx
            ; sub ax, WORD [BYTE r15 + CBR]
        );
        self.fused(|ops| asm!(ops ; cmp ax, CACHE_SIZE as i16), |ops| asm!(ops ; jae =>fail));
        match target {
            Val::Imm(t) => {
                let line = line_of(t) as i8;
                let bit = 1u32 << (t & 15);
                let mask = if before { (bit << 1) - 1 } else { bit };
                asm!(self.ops
                    ; movzx eax, WORD [BYTE r15 + LOADED + 2 * line]
                    ; and eax, mask as i32
                );
                self.fused(|ops| asm!(ops ; cmp eax, mask as i32), |ops| asm!(ops ; jne =>fail));
            }
            Val::R15(_) => {
                // ecx holds the target.
                asm!(self.ops
                    ; mov eax, ecx
                    ; shr eax, 4
                    ; and eax, (CACHE_SIZE / 16 - 1) as i32
                    ; movzx edx, WORD [BYTE r15 + rax * 2 + LOADED]
                    ; and ecx, 15
                    ; mov eax, 1
                    ; shl eax, cl
                );
                if before {
                    asm!(self.ops
                        ; lea eax, [rax * 2 - 1]
                    );
                }
                asm!(self.ops ; and edx, eax);
                self.fused(|ops| asm!(ops ; cmp edx, eax), |ops| asm!(ops ; jne =>fail));
            }
        }
    }

    // ------------------------------------------------------------------ entries between

    /// Mark the point before instruction `index` (after the exit for the clock there) as one
    /// where a run may start again: runs that stop between two instructions, as the S-CPU
    /// has the GSU catch up, start again there, and would otherwise each need a block. The
    /// second run that does has the entry there compiled ([`emit_resume_entry`]): the entries of
    /// all points would take half of the code, and runs start at a few percent of them in the
    /// frames that compile hundreds of blocks, as a game's 3D engine starts.
    fn resume(&mut self, index: usize) {
        debug_assert_eq!(self.resumes.len(), index - 1, "each instruction after the first has a point");
        let next = self.block.insns[index].addr.wrapping_add(1);
        let inside = self.block.key.mode.inside;
        let fills = inside && self.mc1 && next & 15 != 0 && self.filled == Some(line_of(next));
        let (at, due, chained, unfilled) = (self.ops.offset().0 as u32, self.due, self.chained, self.unfilled);
        self.resumes.push(Resume { at, due, chained, fills, unfilled });
    }

    /// The checks of [`emit_resume_entry`].
    fn check_resume(&mut self, index: usize, r: Resume) {
        let block = self.block;
        let mode = block.key.mode;
        let insn = block.insns[index];
        let (a, start) = (insn.addr, block.key.addr);
        let next = a.wrapping_add(1);
        let mut at = At::before(a, block.bytes[usize::from(a - start)], insn.prefix);
        if !mode.rom {
            // The cache may no longer hold the byte as compiled.
            at.pipe = Pipe::Cache(Val::Imm(a));
        }
        let fail = self.exit(at, Reason::EntryFailed);
        // Leaving for these, it tells the dispatcher to give the key a block of its own.
        let replace =
            if r.due != Due::Maybe || !r.chained || mode.rom && !mode.inside { self.replace_exit(fail) } else { fail };
        let due = |ops: &mut Asm| asm!(ops ; cmp BYTE [BYTE r15 + ROM_DUE], 0);
        match r.due {
            Due::No => self.fused(due, |ops| asm!(ops ; jne =>replace)),
            Due::Yes => self.fused(due, |ops| asm!(ops ; je =>replace)),
            Due::Maybe => {}
        }
        if !r.chained {
            self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + CHAINED], 0), |ops| asm!(ops ; jne =>replace));
        }
        // The stretch that the instruction is in.
        let k = block.stretches.iter().rposition(|&(first, _)| first <= index).unwrap_or(0);
        let last = self.stretch_end(k);
        if mode.rom {
            let pbr = mode.pbr as i8;
            self.fused(|ops| asm!(ops ; cmp BYTE [BYTE r15 + PBR], pbr), |ops| asm!(ops ; jne =>fail));
            self.check_rom(a, last, 1, fail, replace);
            if self.mc1 && mode.inside && next & 15 != 0 {
                let line = line_of(next) as i8;
                let cmp = |ops: &mut Asm| asm!(ops ; cmp BYTE [BYTE r15 + FILLING], line);
                if r.fills {
                    self.fused(cmp, |ops| asm!(ops ; jne =>fail));
                } else {
                    self.fused(cmp, |ops| asm!(ops ; je =>fail));
                }
            }
            if self.mc1 && r.unfilled {
                asm!(self.ops ; mov BYTE [BYTE r15 + FILLING], NO_LINE as i8);
            }
        } else {
            self.check_window(a, last, fail);
            self.check_bytes(a, last, fail);
        }
    }

    // ------------------------------------------------------------------ the end

    fn finish(mut self, out: &mut Emitted) {
        for i in 0..self.later.windows.len() {
            let (label, room, fail) = self.later.windows[i];
            asm!(self.ops ; =>label);
            self.fused(|ops| asm!(ops ; cmp ecx, room), |ops| asm!(ops ; ja =>fail));
            asm!(self.ops ; mov QWORD [BYTE r14 + off::REPLACE], 1);
            self.jmp(fail);
        }
        for i in 0..self.later.replaces.len() {
            let (label, fail) = self.later.replaces[i];
            asm!(self.ops
                ; =>label
                ; mov QWORD [BYTE r14 + off::REPLACE], 1
            );
            self.jmp(fail);
        }
        for i in 0..self.later.paths.len() {
            let (label, path) = self.later.paths[i];
            // The jump to the path takes the place of the first instruction.
            self.align_jump(5);
            self.paths.push((self.ops.offset().0, path));
            asm!(self.ops
                ; =>label
                ; mov eax, (Reason::Path as u32 + self.first_path + i as u32) as i32
                ; xor ecx, ecx
            );
            self.jump_exit();
        }
        for i in 0..self.later.budgets.len() {
            let (rel32, d) = self.later.budgets[i];
            self.ops.set_u32(rel32, (self.ops.offset().0 - (rel32 + 4)) as u32);
            self.exit_before(d);
        }
        for i in 0..self.later.exits.len() {
            let (label, at, reason) = self.later.exits[i];
            asm!(self.ops ; =>label);
            self.exit_code(at, reason);
        }
        self.later.clear();
        self.ops.finish(&mut out.code);
        (out.ops, out.later) = (self.ops, self.later);
        (out.links, out.resumes, out.paths) = (self.links, self.resumes, self.paths);
    }
}

/// The state before the instruction at `addr`, its byte `op`, run after an instruction that did
/// not jump, with the prefixes `prefix`, for [`Env::exit_before`]: the address in bits 0-15,
/// the byte in bits 16-23, the source and destination registers in bits 24-27 and 28-31, the
/// prefixes' SFR bits from bit 32.
fn before(addr: u16, op: u8, prefix: Prefix) -> u64 {
    u64::from(addr)
        | u64::from(op) << 16
        | u64::from(prefix.sreg) << 24
        | u64::from(prefix.dreg) << 28
        | u64::from(prefix.sfr_bits()) << 32
}

/// Emit the entry and exit routines at host address `base`: `enter(ctx, entry) -> reason`
/// reads the clock and the flags from the chip and jumps to `entry`; the exit routine (reached
/// with the reason in eax and the prefixes' SFR bits in ecx) writes them back with those bits
/// and returns the reason; the exit before an instruction ([`before`]) writes that state and
/// goes on to the exit routine.
fn emit_globals(base: usize) -> (Vec<u8>, usize, usize, usize, RomRoutines) {
    let mut ops = Asm::new();
    let (to_exit, to_fetch) = (ops.new_dynamic_label(), ops.new_dynamic_label());
    let enter = ops.offset().0;
    asm!(ops
        ; push rbx
        ; push rbp
        ; push r12
        ; push r13
        ; push r14
        ; push r15
        ; sub rsp, 8
        ; mov r14, rdi
        ; mov r15, QWORD [BYTE r14 + off::GSU]
        ; add r15, MIDDLE as i32
        ; mov r13, QWORD [BYTE r15 + CLOCK]
        ; movzx eax, WORD [BYTE r15 + SFR]
        ; mov ebx, eax
        ; shr ebx, 2
        ; and ebx, 1
        ; mov ebp, eax
        ; shr ebp, 4
        ; and ebp, 1
        ; xor r12d, r12d
        ; test eax, i32::from(sfr::Z)
        ; setz r12b
    );
    align_fused_short(&mut ops, base, |ops| asm!(ops ; test eax, i32::from(sfr::S)), |ops| asm!(ops ; jz BYTE >ns));
    asm!(ops
        ; or r12d, 0x10000
        ; ns:
    );
    align_jump(&mut ops, base, 2);
    asm!(ops ; jmp rsi);
    ops.align(16, 0xCC);
    let exit = ops.offset().0;
    asm!(ops
        ; =>to_exit
        ; mov QWORD [BYTE r15 + CLOCK], r13
        ; movzx edx, WORD [BYTE r15 + SFR]
        ; and edx, !i32::from(FLAGS | PREFIXES)
        ; or edx, ecx
        ; lea ecx, [rbx * 4]
        ; or edx, ecx
        ; mov ecx, ebp
        ; shl ecx, 4
        ; or edx, ecx
    );
    align_fused_short(&mut ops, base, |ops| asm!(ops ; test r12d, 0xFFFF), |ops| asm!(ops ; jnz BYTE >nz));
    asm!(ops
        ; or edx, i32::from(sfr::Z)
        ; nz:
    );
    align_fused_short(&mut ops, base, |ops| asm!(ops ; test r12d, 0x18000), |ops| asm!(ops ; jz BYTE >ns));
    asm!(ops
        ; or edx, i32::from(sfr::S)
        ; ns:
        ; mov WORD [BYTE r15 + SFR], dx
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
    );
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    ops.align(16, 0xCC);
    let exit_before = ops.offset().0;
    asm!(ops
        ; movzx eax, cx
        ; mov DWORD [BYTE r15 + ORIGIN], eax
        ; inc eax
        ; mov WORD [BYTE r15 + reg(15)], ax
        ; mov eax, ecx
        ; shr eax, 16
        ; mov BYTE [BYTE r15 + PIPE], al
        ; shr eax, 8
        ; mov edx, eax
        ; and edx, 15
        ; mov BYTE [BYTE r15 + SREG], dl
        ; shr eax, 4
        ; mov BYTE [BYTE r15 + DREG], al
        ; mov BYTE [BYTE r15 + JUMPED], 0
        ; shr rcx, 32
        ; mov eax, Reason::Next as i32
        ; jmp =>to_exit
    );
    // The cycles of a byte of code read from ROM, at 10 MHz and 21, and of a pause at 10 MHz.
    let mut gsu = Gsu::new(oksfc_core::gsu::GSU2);
    gsu.clsr = 1;
    let fetch_21 = gsu.fetch_cycles() as i32;
    gsu.clsr = 0;
    let (fetch_10, pause) = (gsu.fetch_cycles() as i32, gsu.cache_cycles() as i32);
    let mut rom = RomRoutines::default();
    // At 21 MHz, the byte is read once ROM is free.
    ops.align(16, 0xCC);
    rom.pay[2] = ops.offset().0;
    asm!(ops
        ; mov rax, QWORD [BYTE r15 + ROM_READY]
        ; cmp r13, rax
        ; cmovb r13, rax
        ; mov rax, QWORD [BYTE r15 + ROM_FREE]
        ; cmp r13, rax
        ; cmovb r13, rax
        ; add r13, fetch_21
    );
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    // At 10 MHz, fetched ahead, then the next fetched (for `pay_fetch`).
    for (k, fetch) in [(0, false), (1, false), (0, true), (1, true)] {
        ops.align(16, 0xCC);
        let at = ops.offset().0;
        if fetch {
            rom.pay_fetch[k] = at;
        } else {
            rom.pay[k] = at;
        }
        align_fused_short(
            &mut ops,
            base,
            |ops| asm!(ops ; cmp r13, QWORD [BYTE r15 + FETCH_FROM]),
            |ops| asm!(ops ; jbe BYTE >ready),
        );
        asm!(ops ; lea rax, [r13 + pause]);
        if k == 1 {
            asm!(ops
                ; cmp BYTE [BYTE r15 + CHAINED], 0
                ; cmovne rax, r13
            );
        }
        asm!(ops
            ; mov rcx, QWORD [BYTE r15 + FETCH_READY]
            ; cmp rax, rcx
            ; cmovb rax, rcx
            ; mov rcx, QWORD [BYTE r15 + ROM_READY]
            ; cmp rax, rcx
            ; cmovb rax, rcx
            ; mov rcx, QWORD [BYTE r15 + ROM_FREE]
            ; cmp rax, rcx
            ; cmovb rax, rcx
            ; lea r13, [rax + fetch_10]
        );
        align_jump(&mut ops, base, 2);
        asm!(ops
            ; jmp BYTE >paid
            ; ready:
            ; mov r13, QWORD [BYTE r15 + FETCH_READY]
            ; paid:
        );
        if !fetch {
            align_jump(&mut ops, base, 1);
            asm!(ops ; ret);
            continue;
        }
        align_jump(&mut ops, base, 5);
        asm!(ops ; jmp =>to_fetch);
    }
    ops.align(16, 0xCC);
    rom.fetch = ops.offset().0;
    asm!(ops
        ; =>to_fetch
        ; mov rax, QWORD [BYTE r15 + ROM_READY]
        ; cmp rax, r13
        ; cmovb rax, r13
        ; mov rcx, QWORD [BYTE r15 + ROM_FREE]
        ; cmp rax, rcx
        ; cmovb rax, rcx
        ; add rax, fetch_10
        ; mov QWORD [BYTE r15 + FETCH_READY], rax
        ; mov QWORD [BYTE r15 + FETCH_FROM], r13
    );
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    (ops.finalize(), enter, exit, exit_before, rom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ok_jit_x64::split_jumps;

    /// Blocks with every kind of jump and call that the emitter makes, of code in the cache and
    /// in ROM, in the cache's window and out of it, on the GSU-2 and the MC1, the resume entries
    /// of their points and the paths they leave, compiled at every alignment, and the global
    /// routines at every alignment: no jump but those to the exit routines crosses or ends at a
    /// 32-byte boundary, nor do those that take the place of the paths' stubs.
    #[test]
    fn jumps_stay_inside_32_byte_chunks() {
        let (exit, exit_before, helper) = (0x3F00_0000, 0x3F00_0100, 0x3F00_1000);
        let rom = RomRoutines {
            pay: [0x3F00_2000, 0x3F00_2040, 0x3F00_2080],
            pay_fetch: [0x3F00_20C0, 0x3F00_2100],
            fetch: 0x3F00_2140,
        };
        let env = Env {
            exit,
            exit_before,
            rom,
            rom_buffer: helper,
            wait_ram: helper,
            load: helper,
            store: helper,
            plot: helper,
            rpix: helper,
            read_code: helper,
            execute: helper,
        };
        let timing =
            Timing { cache: 2, fetch: 6, multiply: 2, multiply_long: 8, ram_byte: 6, ram_word: 8, rom_buffer: 6 };
        #[rustfmt::skip]
        let programs: &[(u16, &[u8])] = &[
            // IWT R14 (the ROM buffer's read), GETB, GETC (across a line), IWT R1, LDW (R1),
            // STW (R1), DIV2, MERGE, PLOT, RPIX, COLOR, FMULT, LOOP, every conditional branch,
            // JMP R11, each jump with a NOP after it.
            (0x800C, &[0xFE, 0x00, 0x80, 0xEF, 0xDF, 0xF1, 0x34, 0x12, 0x41, 0x31, 0x3D, 0x96,
                0x70, 0x4C, 0x3D, 0x4C, 0x4E, 0x9F, 0x3C, 0x01, 0x06, 0xFE, 0x01, 0x07, 0xFE, 0x01,
                0x08, 0xFE, 0x01, 0x09, 0xFE, 0x01, 0x0A, 0xFE, 0x01, 0x0B, 0xFE, 0x01, 0x0C, 0xFE,
                0x01, 0x0D, 0xFE, 0x01, 0x0E, 0xFE, 0x01, 0x0F, 0xFE, 0x01, 0x9B, 0x01]),
            // Inside a line: the same without the jumps, read up to its end.
            (0x8000, &[0xFE, 0x00, 0x80, 0xEF, 0xDF, 0x41, 0x31, 0x3D, 0x96, 0x70, 0x4C, 0x4E, 0x01]),
            // BNE, LOOP and JMP R11 inside a line.
            (0x8000, &[0x08, 0xFE, 0x01, 0x3C, 0x01, 0x9B, 0x01]),
            (0x8000, &[0x05, 0xFE, 0x01]),             // BRA
            (0x8000, &[0x05, 0xFE, 0xF1, 0x34, 0x12]), // BRA, then what the interpreter runs
            (0x8000, &[0xFF, 0x00, 0x90, 0x01]),       // IWT R15
            (0x8000, &[0x02, 0x01]),                   // CACHE
        ];
        let cache = Mode {
            mc1: false,
            fast_clock: false,
            fast_multiplier: false,
            rom: false,
            inside: false,
            fills: false,
            pbr: 0x01,
            refill: false,
        };
        let (rom_in, rom_out) = (Mode { rom: true, inside: true, ..cache }, Mode { rom: true, ..cache });
        let modes = [
            cache,
            Mode { mc1: true, ..cache },
            Mode { mc1: true, refill: true, ..cache },
            Mode { pbr: 0x70, ..cache },
            rom_in,
            rom_out,
            Mode { fast_clock: true, ..rom_in },
            Mode { fast_clock: true, ..rom_out },
            Mode { mc1: true, ..rom_in },
            Mode { mc1: true, fills: true, ..rom_in },
            Mode { mc1: true, ..rom_out },
        ];
        let exits = |target: u64| target == exit as u64 || target == exit_before as u64;
        let (mut block, mut emitted, mut entry) = (Block::default(), Emitted::default(), Emitted::default());
        for &(addr, code) in programs {
            let byte = |a: u16| code.get(usize::from(a.wrapping_sub(addr))).copied();
            let rom_byte = |a: u16| byte(a).unwrap_or(0);
            for mode in modes {
                decode_block(&mut block, GsuKey { addr, prefix: Prefix::default(), mode }, byte);
                assert!(!block.insns.is_empty(), "${addr:04X} {mode:?} compiles");
                // Code in ROM is compiled with the masks only.
                let masks = [Some(Masks { rom: 0x1F_FFFF, ram: 0xFFFF }), None];
                for &m in &masks[..if mode.rom { 1 } else { 2 }] {
                    for misalign in 0..32 {
                        let base = 0x4000_0000 + misalign;
                        emit_block(&mut emitted, &block, base, &env, timing, m, |n| 0x8000 + u16::from(n), &rom_byte);
                        let split = split_jumps(base as u64, &emitted.code, exits);
                        assert!(split.is_empty(), "${addr:04X} {mode:?} {m:?} at +{misalign}: {split:?}");
                        for (i, &r) in emitted.resumes.iter().enumerate() {
                            emit_resume_entry(&mut entry, &block, base, &env, i + 1, r, base + r.at as usize);
                            let split = split_jumps(base as u64, &entry.code, exits);
                            assert!(split.is_empty(), "point {i} of ${addr:04X} {mode:?} at +{misalign}: {split:?}");
                        }
                        let mut linked = emitted.code.clone();
                        for &(at, path) in &emitted.paths {
                            linked[at..at + 5].copy_from_slice(&[0xE9, 0, 0, 0, 0]);
                            emit_path(&mut entry, &block, base, &env, timing, m, path);
                            let split = split_jumps(base as u64, &entry.code, exits);
                            assert!(split.is_empty(), "{path:?} of ${addr:04X} {mode:?} at +{misalign}: {split:?}");
                        }
                        let split = split_jumps(base as u64, &linked, exits);
                        assert!(split.is_empty(), "${addr:04X} {mode:?} {m:?} at +{misalign}, linked: {split:?}");
                    }
                }
            }
        }
        for misalign in 0..32 {
            let base = 0x4000_0000 + misalign;
            let (code, _, exit, ..) = emit_globals(base);
            let split = split_jumps(base as u64, &code, |target| target == (base + exit) as u64);
            assert!(split.is_empty(), "the global routines at +{misalign}: {split:?}");
        }
    }

    /// A GSU-2 about to run `code` from its cache, a line of it, where compiled code may, and
    /// its ROM and RAM.
    fn chip(code: &[u8]) -> (Gsu, Vec<u8>, Vec<u8>) {
        let (rom, mut ram) = (vec![0; 0x10000], vec![0; 0x20000]);
        let mut gsu = Gsu::new(oksfc_core::gsu::GSU2);
        for i in 0..16 {
            gsu.write(0x3100 + i, code.get(usize::from(i)).copied().unwrap_or(0), &rom, &mut ram);
        }
        for (addr, value) in [(0x303A, 0x18), (0x301E, 0x00), (0x301F, 0x00)] {
            gsu.write(addr, value, &rom, &mut ram);
        }
        // Up to where compiled code may run, the interpreter.
        while !gsu.compiled_may_run(&rom) {
            gsu.run_until(gsu.clock + 1, &rom, &mut ram);
        }
        (gsu, rom, ram)
    }

    /// A key finds the point of a block before the instruction at its address if its prefixes and
    /// its mode are the instruction's: not the block's first instruction, nor an operand.
    #[test]
    fn points_are_found_by_their_keys() {
        // INC R0; IWT R1, #$1234; ALT1; INC R0; STOP.
        let (gsu, rom, mut ram) = chip(&[0xD0, 0xF1, 0x34, 0x12, 0x3D, 0xD0]);
        let mut jit = X64GsuJit::new(true).unwrap();
        let first = GsuKey::of(&gsu);
        assert_eq!(first.addr, 0);
        assert!(jit.entry(&gsu, first, &rom, &mut ram).is_some());
        let alt1 = Prefix { alt: 1, ..Prefix::default() };
        let plain = |addr| GsuKey { addr, ..first };
        let found = [
            (plain(0), None),
            (plain(1), Some((0, 1))),
            (plain(2), None),
            (plain(4), Some((0, 2))),
            (plain(5), None),
            (GsuKey { prefix: alt1, ..plain(5) }, Some((0, 3))),
            (plain(6), None),
            (GsuKey { mode: Mode { pbr: 0x01, ..first.mode }, ..plain(1) }, None),
            (GsuKey { mode: Mode { fast_clock: true, ..first.mode }, ..plain(1) }, None),
        ];
        for (key, point) in found {
            assert_eq!(jit.point(key), point, "{key:?}");
        }
    }

    /// A run that starts again inside a block has the resume entry there compiled, no block, and
    /// the next run that does compiles nothing.
    #[test]
    fn resume_entries_are_compiled_as_runs_start_there() {
        // INC R0 eight times, STOP.
        let (gsu, rom, mut ram) = chip(&[0xD0; 8]);
        let mut jit = X64GsuJit::new(true).unwrap();
        // The block whole, then twice in two runs, the second of which starts in its middle.
        let mut compiled = Vec::new();
        for halves in [false, true, true] {
            let mut gsu = gsu.clone();
            if halves {
                let target = gsu.clock + 3;
                assert_eq!(jit.run(&mut gsu, target, &rom, &mut ram), Ran::Compiled);
                assert!((1..7).contains(&gsu.r[0]), "stopped inside the block: R0 = {}", gsu.r[0]);
            }
            assert_eq!(jit.run(&mut gsu, u64::MAX, &rom, &mut ram), Ran::Compiled);
            assert_eq!(gsu.r[0], 8);
            compiled.push((jit.stats().blocks_compiled, jit.stats().code_bytes));
        }
        let [whole, first, second] = compiled[..] else { unreachable!() };
        assert_eq!((whole.0, first.0), (1, 1));
        assert!(first.1 > whole.1, "the entry is compiled: {compiled:?}");
        assert_eq!(first, second);
    }

    /// A path is compiled as the first run comes to it, and the run goes on there, as the next
    /// does without the dispatcher; also where the code cache has no room left for it.
    #[test]
    fn paths_are_compiled_as_runs_come_to_them() {
        // INC R0; BRA $FFFB, out of the cache's window; INC R0. ROM holds STOP there.
        let (start, rom, mut ram) = chip(&[0xD0, 0x05, 0xF8, 0xD0]);
        let run = |jit: &mut X64GsuJit, ram: &mut [u8]| {
            let (mut gsu, before) = (start.clone(), jit.stats());
            assert_eq!(jit.run(&mut gsu, u64::MAX, &rom, ram), Ran::Compiled);
            assert_eq!(gsu.r[0], 2);
            let mut interpreted = start.clone();
            interpreted.run_until(gsu.clock, &rom, ram);
            assert_eq!(gsu, interpreted);
            let stats = jit.stats() - before;
            (stats.runs, stats.code_bytes > 0, stats.flushes)
        };
        let compiled = |ram: &mut [u8]| {
            // A run of the block's first instruction.
            let (mut jit, mut gsu) = (X64GsuJit::new(true).unwrap(), start.clone());
            assert_eq!(jit.run(&mut gsu, start.clock + 1, &rom, ram), Ran::Compiled);
            assert_eq!(gsu.r[0], 1);
            jit
        };
        let mut jit = compiled(&mut ram);
        assert_eq!(run(&mut jit, &mut ram), (2, true, 0));
        assert_eq!(run(&mut jit, &mut ram), (1, false, 0));
        let mut jit = compiled(&mut ram);
        while jit.code.remaining() >= ROOM {
            jit.code.append(&[0xCC; 0x1000]).unwrap();
        }
        assert_eq!(run(&mut jit, &mut ram), (2, true, 1));
        // The flush has dropped the block, which the next run compiles again, and its path.
        assert_eq!(run(&mut jit, &mut ram), (2, true, 0));
    }

    /// Code is compiled the second time a run starts there: the first time, the interpreter runs
    /// it, to the jump that ends it, and a loop is compiled as it comes round again. A run that
    /// stops in new code goes on in it.
    #[test]
    fn code_is_compiled_the_second_time_it_runs() {
        // IBT R12, #64; IBT R13, #$05; NOP; at $0005 INC R0, LOOP, NOP; STOP.
        let (start, rom, mut ram) = chip(&[0xAC, 0x40, 0xAD, 0x05, 0x01, 0xD0, 0x3C, 0x01]);
        for stop in [1000, 1] {
            let mut jit = X64GsuJit::new(false).unwrap();
            // A run of `cycles`, then others to the end.
            let mut run = |cycles| {
                let (mut gsu, before) = (start.clone(), jit.stats());
                gsu.run_compiled(gsu.clock + cycles, &rom, &mut ram, &mut jit);
                while gsu.running() {
                    gsu.run_compiled(gsu.clock + 1000, &rom, &mut ram, &mut jit);
                }
                assert_eq!(gsu.r[0], 64);
                let stats = jit.stats() - before;
                (stats.declined, stats.blocks_compiled)
            };
            // The instructions left to the interpreter, but those after a jump, for which the
            // engine is not asked: up to the end of the loop's second iteration, and STOP; then
            // the code before the loop.
            assert_eq!(run(stop), (8, 1), "stopped after {stop} cycles");
            assert_eq!(run(1000), (1, 1), "stopped after {stop} cycles");
            assert_eq!(run(1000), (1, 0), "stopped after {stop} cycles");
        }
    }

    /// A run that first starts inside a block is the interpreter's up to a jump, as in other new
    /// code, not an instruction at a time, and the second has the resume entry there compiled.
    #[test]
    fn a_run_that_first_starts_inside_a_block_is_new_code() {
        // INC R0 eight times, STOP.
        let (start, rom, mut ram) = chip(&[0xD0; 8]);
        let mut jit = X64GsuJit::new(false).unwrap();
        let mut inside = start.clone();
        inside.run_until(start.clock + 3, &rom, &mut ram);
        assert!((1..7).contains(&inside.r[0]), "stopped inside the block: R0 = {}", inside.r[0]);
        for (from, blocks) in [(&start, 1), (&inside, 1)] {
            assert_eq!(jit.run(&mut from.clone(), u64::MAX, &rom, &mut ram), Ran::New);
            jit.ran_new(1, None);
            assert_eq!(jit.run(&mut from.clone(), u64::MAX, &rom, &mut ram), Ran::Compiled);
            assert_eq!(jit.stats().blocks_compiled, blocks);
        }
    }
}
