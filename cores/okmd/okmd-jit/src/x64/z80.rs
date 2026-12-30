//! The Z80's compiled code: the engine that runs it as the Z80 is brought up to the 68000
//! ([`Engine`]), in a code cache of its own.
//!
//! Drivers change their own code, and are changed as another is loaded. The RAM keeps a mark for each
//! byte that code was compiled from ([`Ram::code`]), by which all that writes to it tells that one
//! has changed: the engine then drops the blocks that have it ([`X64Z80Jit::look_again`]).
//! In both Sonics it is the same two operands some 70 times a frame: compiled anew, the code reads
//! those as it runs.

mod emit;
#[cfg(test)]
mod tests;

use std::ops::Range;

use ok_jit_x64::CodeMemory;
use okmd_core::bus::Bus;
use okmd_core::clock::Z80_DIVIDER;
use okmd_core::sub::{Engine, RAM_SIZE, Ram, Stop};
use okmd_core::z80::{Cpu, F};

use crate::{JitError, Z80Stats};
use emit::{After, Ctx, Emitted, Env, LONGEST_RUN, Left, Reason, Rests, Source, emit_block, emit_globals};

type EnterFn = unsafe extern "sysv64" fn(*mut Ctx, *const u8, *mut Cpu) -> Left;

/// The code cache's size, how much of it is ready before the first frame, and room for the largest block.
const CACHE_SIZE: usize = 4 << 20;
const READY: usize = 256 << 10;
const LARGEST: usize = 64 << 10;

/// The times that an opcode may change before its instruction is left to the interpreter.
const MOST_CHANGES: u8 = 16;
/// The bytes that are another program if they have changed at once.
const ANOTHER: usize = 16;

/// Log2 of the jumps back to the start of a loop, at most, before it is looked at again.
const LONGEST_REST: u8 = 6;

/// [`X64Z80Jit::marks`]: compiled code rests on the byte as an opcode, or as an operand.
const OPCODE: u8 = 1;
const OPERAND: u8 = 2;

#[derive(Debug)]
struct Block {
    /// Its code, by the host addresses, none for an instruction that is the interpreter's,
    code: Range<u64>,
    /// the instructions that it can be entered at,
    starts: Box<[u16]>,
    /// the bytes that it was compiled from, in the order of their addresses,
    rests: Box<[Rests]>,
    /// and the addresses from the first of those to the last.
    span: Range<u16>,
}

impl Block {
    fn new(code: Range<u64>, starts: Box<[u16]>, rests: Box<[Rests]>) -> Self {
        debug_assert!(rests.is_sorted_by(|a, b| a.addr < b.addr), "{rests:?}");
        let span = if let [first, .., last] | [first @ last] = &*rests { first.addr..last.addr + 1 } else { 0..0 };
        Self { code, starts, rests, span }
    }

    fn rests_on(&self, addr: u16) -> bool {
        self.span.contains(&addr) && self.rests.binary_search_by_key(&addr, |r| r.addr).is_ok()
    }
}

/// What is known by the addresses in the RAM.
#[derive(Debug)]
struct Table<T>(Box<[T; RAM_SIZE]>);

impl<T: Copy> Table<T> {
    fn new(v: T) -> Self {
        Self(Box::new([v; RAM_SIZE]))
    }
}

#[derive(Debug)]
pub struct X64Z80Jit {
    code: CodeMemory,
    enter: EnterFn,
    env: Env,
    globals_end: usize,
    ctx: Box<Ctx>,
    blocks: Vec<Block>,
    /// The instructions at these addresses are the interpreter's.
    left: Table<bool>,
    /// How compiled code rests on each byte, and what that was.
    marks: Table<u8>,
    from: Table<u8>,
    /// The operands that have changed, which code reads as it runs.
    read: Table<bool>,
    /// How often each opcode has changed, and those that have too often.
    changes: Table<u8>,
    unstable: Table<bool>,
    /// How often each loop did not only wait, up to [`LONGEST_REST`], since it last did.
    works: Table<u8>,
    emitted: Emitted,
    stats: Z80Stats,
}

impl X64Z80Jit {
    pub fn new() -> Result<Self, JitError> {
        let mut code = CodeMemory::new("okmd-z80-jit-code", CACHE_SIZE)?;
        let globals = emit_globals(code.next_rx(), read as usize, read16 as usize, write as usize);
        let base = code.append(&globals.code).ok_or(JitError::Unsupported)?;
        // SAFETY: `enter` points at the entry routine just written, which follows the System V calling
        // convention that `EnterFn` declares.
        let enter: EnterFn = unsafe { std::mem::transmute::<usize, EnterFn>(code.rx_base() + base + globals.enter) };
        let mut ctx = Ctx::new();
        ctx.entries.fill(globals.env.next() as u64);
        Ok(Self {
            globals_end: code.cursor(),
            code,
            enter,
            env: globals.env,
            ctx,
            blocks: Vec::new(),
            left: Table::new(false),
            marks: Table::new(0),
            from: Table::new(0),
            read: Table::new(false),
            changes: Table::new(0),
            unstable: Table::new(false),
            works: Table::new(0),
            emitted: Emitted::default(),
            stats: Z80Stats::default(),
        })
    }

    /// Has the memory for the first code ready.
    pub fn prepare(&self) {
        self.code.populate(0..READY);
    }

    pub fn stats(&self) -> Z80Stats {
        Z80Stats { accesses: self.ctx.accesses, ..self.stats }
    }

    /// Drops all compiled code, and what is known of the program.
    pub fn flush(&mut self) {
        self.blocks.clear();
        self.ctx.entries.fill(self.env.next() as u64);
        self.ctx.retries.fill(0);
        for bytes in [&mut self.marks, &mut self.changes, &mut self.works] {
            bytes.0.fill(0);
        }
        for flags in [&mut self.left, &mut self.read, &mut self.unstable] {
            flags.0.fill(false);
        }
        self.code.truncate(self.globals_end);
        self.stats.flushes += 1;
    }

    /// Something that compiled code rests on may have changed, or the RAM is another.
    #[cold]
    #[inline(never)]
    fn look_again(&mut self, ram: &mut Ram) {
        let changed = self.changed(&ram.bytes);
        if changed.len() > ANOTHER {
            self.flush();
        } else if !changed.is_empty() {
            for a in changed.iter().map(|&a| usize::from(a)) {
                if self.marks.0[a] & OPCODE == 0 {
                    self.read.0[a] = true;
                } else {
                    self.changes.0[a] = self.changes.0[a].saturating_add(1);
                    self.unstable.0[a] = self.changes.0[a] >= MOST_CHANGES;
                }
            }
            self.stats.changes += changed.len() as u64;
            self.drop_blocks(&changed);
        }
        ram.code.copy_from_slice(&self.marks.0[..]);
    }

    /// The addresses of the bytes that compiled code rests on and that have changed. A driver that
    /// starts something new may change one after the other, each of which is looked for here.
    fn changed(&self, bytes: &[u8; RAM_SIZE]) -> Vec<u16> {
        // Compared all at once, as most of these parts have none.
        const PART: usize = 64;
        let (marks, from) = (self.marks.0.as_chunks::<PART>().0, self.from.0.as_chunks::<PART>().0);
        let mut changed = Vec::new();
        for (i, now) in bytes.as_chunks::<PART>().0.iter().enumerate() {
            let (marks, from) = (&marks[i], &from[i]);
            let differs = |a: usize| (marks[a] != 0) & (now[a] != from[a]);
            if (0..PART).fold(false, |any, a| any | differs(a)) {
                changed.extend((0..PART).filter(|&a| differs(a)).map(|a| (i * PART + a) as u16));
            }
        }
        changed
    }

    /// Drops the blocks that rest on a byte at one of the addresses `changed`.
    fn drop_blocks(&mut self, changed: &[u16]) {
        let next = self.env.next() as u64;
        // Bytes from the one address to before the other have lost their marks.
        let (mut from, mut to) = (u16::MAX, 0);
        self.blocks.retain(|b| {
            let keep = !changed.iter().any(|&a| b.rests_on(a));
            if !keep {
                for &pc in &b.starts {
                    let entry = &mut self.ctx.entries[usize::from(pc)];
                    if b.code.contains(entry) {
                        *entry = next;
                    }
                    self.left.0[usize::from(pc)] = false;
                }
                for r in &b.rests {
                    self.marks.0[usize::from(r.addr)] = 0;
                }
                (from, to) = (from.min(b.span.start), to.max(b.span.end));
            }
            keep
        });
        // Those that other blocks rest on too get them back.
        let near = |b: &&Block| b.span.start < to && from < b.span.end;
        for r in self.blocks.iter().filter(near).flat_map(|b| &b.rests) {
            self.marks.0[usize::from(r.addr)] |= if r.operand { OPERAND } else { OPCODE };
        }
    }

    /// The code at `pc`, compiled now if there is none, unless the instruction there is the interpreter's.
    #[inline(never)]
    fn find(&mut self, ram: &mut Ram, pc: u16) -> Option<u64> {
        if self.left.0[usize::from(pc)] {
            return None;
        }
        if self.code.remaining() < LARGEST {
            self.flush();
        }
        let source =
            Source { bytes: &ram.bytes, read: &self.read.0, unstable: &self.unstable.0, entries: &self.ctx.entries };
        emit_block(&mut self.emitted, source, pc, self.code.next_rx(), &self.env);
        for r in &self.emitted.rests {
            let a = usize::from(r.addr);
            self.marks.0[a] |= if r.operand { OPERAND } else { OPCODE };
            ram.code[a] = self.marks.0[a];
            self.from.0[a] = ram.bytes[a];
        }
        let compiled = !self.emitted.starts.is_empty();
        let at = if compiled { self.code.append(&self.emitted.code) } else { None };
        let entry = (self.code.rx_base() + at.unwrap_or(0)) as u64;
        let len = if at.is_some() { self.emitted.code.len() as u64 } else { 0 };
        let starts = if compiled { self.emitted.starts.iter().map(|s| s.0).collect() } else { Box::from([pc]) };
        self.blocks.push(Block::new(entry..entry + len, starts, self.emitted.rests.as_slice().into()));
        if at.is_none() {
            self.left.0[usize::from(pc)] = true;
            return None;
        }
        let next = self.env.next() as u64;
        for &(pc, offset) in &self.emitted.starts {
            let e = &mut self.ctx.entries[usize::from(pc)];
            if *e == next {
                *e = entry + u64::from(offset);
            }
        }
        self.stats.blocks_compiled += 1;
        self.stats.code_bytes += len;
        Some(self.ctx.entries[usize::from(pc)])
    }
}

impl Engine for X64Z80Jit {
    fn run(&mut self, cpu: &mut Cpu, bus: &mut Bus, end: u64) -> Stop {
        // The opcodes fetched, and what the last instruction leaves, once compiled code has run.
        let (mut fetches, mut after) = (0, None);
        let stop = loop {
            if std::mem::take(&mut bus.sub.code_changed) {
                self.look_again(bus.sub.ram_of_engine());
            }
            let time = bus.sub.time();
            if time >= end || bus.sub.leave {
                break Stop::End;
            }
            let Some(&entry) = self.ctx.entries.get(usize::from(cpu.pc)) else { break Stop::Interpret };
            let entry = if entry == self.env.next() as u64 {
                let Some(entry) = self.find(bus.sub.ram_of_engine(), cpu.pc) else { break Stop::Interpret };
                entry
            } else {
                entry
            };
            let given = (end - time).min(LONGEST_RUN);
            self.ctx.end = time + given;
            self.ctx.clock = -(given as i32) << 8;
            self.ctx.ram = (&raw mut *bus.sub.ram_of_engine()) as u64;
            self.ctx.bus = (&raw mut *bus) as u64;
            self.stats.entries += 1;
            // SAFETY: `entry` is that of an instruction in the code cache, whose block is as the RAM is. The
            // code reaches the RAM, below its size, the processor and the context, which outlive the call,
            // and the bus through [`read`], [`read16`] and [`write`] alone, while nothing here holds that.
            let left = unsafe { (self.enter)(&mut *self.ctx, entry as *const u8, cpu) };
            bus.sub.ran_to(self.ctx.time(0));
            fetches += self.ctx.clock & 0xFF;
            after = Some(left.after());
            match left.reason() {
                Reason::Stop | Reason::Next => {}
                Reason::Interpret => break Stop::Interpret,
                Reason::Loop => break Stop::Loop,
            }
        };
        if let Some(after) = after {
            cpu.refresh = cpu.refresh & 0x80 | cpu.refresh.wrapping_add(fetches as u8) & 0x7F;
            cpu.hold = after == After::Ei;
            cpu.iff_read = false;
            cpu.q = if after == After::Flags { cpu.r[F] } else { 0 };
        }
        stop
    }

    fn looked(&mut self, head: u16, waits: bool) {
        let head = usize::from(head);
        let works = &mut self.works.0[head];
        // A second look, an iteration later, finds that a loop left all as it was.
        self.ctx.retries[head] = if waits { 0 } else { (1 << *works) - 1 };
        *works = if waits { 0 } else { (*works + 1).min(LONGEST_REST) };
    }
}

impl Ctx {
    /// The master clock `clocks` after the start of the instruction that runs.
    fn time(&self, clocks: u32) -> u64 {
        self.end.wrapping_add_signed(i64::from(self.clock >> 8)) + u64::from(clocks)
    }

    /// It is `time` then: far behind the end, if the Z80 had to wait for a long DMA.
    fn set_time(&mut self, clocks: u32, time: u64) {
        let start = time - u64::from(clocks);
        self.end = self.end.max(start);
        self.clock = -((self.end - start) as i32) << 8 | self.clock & 0xFF;
    }

    /// Lends the bus.
    ///
    /// # Safety
    ///
    /// Compiled code runs, from [`X64Z80Jit::run`], which put the bus there.
    unsafe fn bus<'a>(&self) -> &'a mut Bus {
        // SAFETY: `X64Z80Jit::run` leaves it to compiled code, and that to the function that it calls.
        unsafe { &mut *(self.bus as *mut Bus) }
    }
}

/// Called by compiled code for a read of something else than RAM, or beyond the RAM's first appearance:
/// the byte at `addr`, `clocks` after the start of the instruction.
///
/// # Safety
///
/// `ctx` is the context of the compiled code that calls it, from [`X64Z80Jit::run`], whose bus it
/// holds.
unsafe extern "sysv64" fn read(ctx: *mut Ctx, addr: u32, _: u32, clocks: u32) -> u32 {
    // SAFETY: the caller's.
    let (ctx, bus) = unsafe { (&mut *ctx, (*ctx).bus()) };
    let (v, time) = bus.read_from_sub(addr as u16, ctx.time(0), clocks);
    if bus.sub.leave {
        ctx.end = time;
    }
    ctx.set_time(clocks, time);
    ctx.accesses += 1;
    v.into()
}

/// The same for two bytes, one after the other.
///
/// # Safety
///
/// As for [`read`].
unsafe extern "sysv64" fn read16(ctx: *mut Ctx, addr: u32, _: u32, clocks: u32) -> u32 {
    // SAFETY: the caller's.
    let byte = |i: u32| unsafe { read(ctx, (addr + i) & 0xFFFF, 0, clocks + i * 3 * Z80_DIVIDER as u32) };
    byte(0) | byte(1) << 8
}

/// The same for a write of `value`. One that changes compiled code ends the run after the instruction, as
/// what has the Z80 leave does.
///
/// # Safety
///
/// As for [`read`].
unsafe extern "sysv64" fn write(ctx: *mut Ctx, addr: u32, value: u32, clocks: u32) -> u32 {
    // SAFETY: the caller's.
    let (ctx, bus) = unsafe { (&mut *ctx, (*ctx).bus()) };
    let time = bus.write_from_sub(addr as u16, value as u8, ctx.time(0), clocks);
    if bus.sub.code_changed || bus.sub.leave {
        ctx.end = time;
    }
    ctx.set_time(clocks, time);
    ctx.accesses += 1;
    0
}
