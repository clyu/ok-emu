//! Loops in which a program waits: for an interrupt's handler to count a frame, for the end of a DMA
//! transfer, for the GPU or the MDEC to be done. Each iteration does what the last one did until an event
//! changes something, and many count down how long they wait at most, in a register or in memory.
//!
//! Where an event comes, the program may be in such a loop ([`Waits::may_wait`]). The interpreter then
//! runs an iteration, from the next instruction to where that comes next, and beside each value that it
//! computes this works out how much the value changes from one iteration to the next: its *slope*. The
//! values of the iterations that follow are known by that, as long as
//!
//! - what the iteration takes from the one before has changed by the slope that it was given;
//! - each branch goes the same way ([`less`] and [`equal`] say for how long), and what else depends on
//!   a value does so linearly, modulo 2^32;
//! - the loop reads the same: from memory, which only its own stores and DMA change, and from devices up
//!   to when they may give something else ([`Board::steady_until`]);
//! - it takes the same time: the cache is left as it was found, and RAM is as far behind with stores where
//!   the iteration ends as where it began;
//! - no event comes.
//!
//! So many iterations are skipped at once, up to the last one that ends before the next event. That one
//! happens within an iteration, and the loop goes on alike after it, up to the next one, unless
//!
//! - a word or a register that it reads has changed;
//! - DMA held the processor up while the loop's stores were on their way;
//! - there is an interrupt, or a frame ends.
//!
//! The interpreter then brings the processor from the start of the iteration to where the event came. This
//! is no way to read a timer ([`Board::keeps_time`]): the loop is looked at again after each event.
//!
//! Compiled code itself skips iterations of the shortest loops ([`super::spin`]).
//!
//! What the interpreter runs here takes the host far longer than compiled code, so this keeps account of
//! what each loop took and what it saved ([`Place`]).

use okps_core::arena::{RAM_SIZE, SCRATCHPAD_SIZE};
use okps_core::bus::{Board, is_cached_segment};
use okps_core::cpu::NO_DELAY;
use okps_core::sched::Event;
use okps_core::system::PlayStation;

use super::Key;
use super::spin::Spins;
use crate::frontend::{Alu, Cond, Op, Operand, Part, Shift};
use crate::{ExitReason, JitStats};

/// The most instructions of a loop. Those that call the kernel in each iteration have about a hundred.
const LONGEST: usize = 128;

/// The iterations that the interpreter runs one after the other before one is like the next: one finds the
/// slopes, unless what it began with was still from before the loop or an event, and the next uses them.
const TRIES: u32 = 4;

/// About how many cycles of the host an instruction takes that the interpreter runs here, one of compiled
/// code in such loops, and a read of a device in that.
const STEP: i64 = 150;
const COMPILED: i64 = 1;
const DEVICE: i64 = 100;

/// How many of them running a loop here may take beyond what skipping saves, in all, and how many saved
/// ones are remembered of it at most.
const ADVANCE: i64 = 4 * LONGEST as i64 * STEP;

/// How many events pay for an instruction that the interpreter ran in vain,
const PRICE: i64 = 8;
/// and how many are counted for it at most before and after it ran.
const LOOKS: i64 = 4 * LONGEST as i64;
const DEBT: i64 = PRICE * 4 * LONGEST as i64;

/// The slots of [`Waits::places`].
const PLACES: usize = 4096;
/// The most [`Place::failures`] that count.
const FAILURES: u8 = 6;

/// An address where an event came, or in a loop that was run here: what is known of the loop there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Place {
    pc: u32,
    /// The cycles of the host that skipping saved, less those that it took: 0 if they are not more, or if
    /// there is no such loop.
    saved: i32,
    /// How often in a row running it here was not worth it since they are 0,
    failures: u8,
    /// and how many events to pass before it is tried again.
    pass: u16,
}

/// The loops in which the program waits.
#[derive(Debug)]
pub struct Waits {
    /// Look wherever an event comes.
    eager: bool,
    /// By the address.
    places: Box<[Place]>,
    /// The slots of those with something else than 0 in [`Place::saved`] or [`Place::pass`], by their bits. An
    /// event hardly ever comes where one of them is, and the places are so many that most reads of one would
    /// have to wait for the host's memory.
    noted: [u64; PLACES / 64],
    /// The stack pointer and the return address when the last event came.
    last: (u32, u32),
    /// Where compiled code left an event to the dispatcher, for it to run the loop there ([`Waits::stops`]).
    stopped: Option<u32>,
    /// Whether the events that compiled code came to were odd in number.
    turn: bool,
    /// The events that came, less those that paid for what was run in vain: with more than none left, a
    /// loop is looked for where none is known.
    looks: i64,
    iteration: Iteration,
    /// The addresses of the loop that was found last.
    path: Vec<u32>,
    /// The loops that compiled code itself skips iterations of.
    pub spins: Spins,
}

/// A word of memory that an iteration uses.
#[derive(Debug, Clone, Copy)]
struct Word {
    /// Its physical address, that of the first of RAM's repetitions.
    at: u32,
    /// What it had before the iteration,
    was: u32,
    /// and the slope of that.
    given: u32,
    /// The slope of what it has.
    slope: u32,
    /// The iteration uses what the one before left there,
    taken: bool,
    /// and changes it.
    stored: bool,
}

/// A read of a device's register in an iteration.
#[derive(Debug, Clone, Copy)]
struct Read {
    /// Which of its instructions did it, from 0 on.
    insn: usize,
    phys: u32,
    /// The word there,
    word: u32,
    /// and what the instruction loaded.
    value: u32,
}

/// An iteration as it runs.
#[derive(Debug)]
struct Iteration {
    pc: u32,
    clock: u64,
    /// The registers before it, and the slopes of what it takes from the one before in them.
    was: [u32; 32],
    given: [u32; 32],
    /// The slopes of the registers,
    slopes: [u32; 32],
    /// and the register that a loaded value is on its way to, or 0, with its slope.
    load: (u8, u32),
    /// Those that it took from the one before, and those that it changed, by their bits.
    taken: u32,
    changed: u32,
    memory: Vec<Word>,
    /// How many cycles RAM was behind with stores before it.
    behind: u64,
    /// The addresses of its instructions, and the time from its start to the end of each.
    pcs: Vec<u32>,
    ends: Vec<u32>,
    /// The iterations after it in which all branches go as they did in it,
    same: u64,
    /// and the time after it for which devices give what it read from them.
    slack: u64,
    reads: Vec<Read>,
    /// One of them cannot be read as of before an event any more once that came.
    keeps: bool,
    /// The cache had all of its code,
    cached: bool,
    /// or these of its lines were filled, with the tags that they had before.
    filled: Vec<(u32, u32)>,
}

impl Default for Iteration {
    fn default() -> Self {
        Self {
            pc: 0,
            clock: 0,
            was: [0; 32],
            given: [0; 32],
            slopes: [0; 32],
            load: (0, 0),
            taken: 0,
            changed: 0,
            memory: Vec::new(),
            behind: 0,
            pcs: Vec::with_capacity(LONGEST),
            ends: Vec::with_capacity(LONGEST),
            same: 0,
            slack: 0,
            reads: Vec::new(),
            keeps: false,
            cached: false,
            filled: Vec::new(),
        }
    }
}

/// The steps for which `v`, which changes by `slope` in each, stays between `low` and `high`.
fn within(v: i64, slope: i64, low: i64, high: i64) -> u64 {
    let room = if slope > 0 { high - v } else { v - low };
    room.max(0).checked_div(slope.abs()).map_or(u64::MAX, |steps| steps as u64)
}

/// The steps for which `a` < `b` stays as true or false as it is, while the two, given with their slopes,
/// change: at least so many.
fn less(a: (u32, u32), b: (u32, u32), signed: bool) -> u64 {
    if a.1 == 0 && b.1 == 0 {
        return u64::MAX;
    }
    let wide = |v: u32| if signed { i64::from(v as i32) } else { i64::from(v) };
    let (low, high) = if signed { (i64::from(i32::MIN), i64::from(i32::MAX)) } else { (0, i64::from(u32::MAX)) };
    let (x, y) = (wide(a.0), wide(b.0));
    match (a.1 as i32, b.1 as i32) {
        (slope, 0) if x < y => within(x, slope.into(), low, y - 1),
        (slope, 0) => within(x, slope.into(), y, high),
        (0, slope) if x < y => within(y, slope.into(), x + 1, high),
        (0, slope) => within(y, slope.into(), low, x),
        _ => 0,
    }
}

/// The same for `a` == `b`.
pub fn equal(a: (u32, u32), b: (u32, u32)) -> u64 {
    let (apart, slope) = (a.0.wrapping_sub(b.0), a.1.wrapping_sub(b.1));
    match (apart, slope) {
        (_, 0) => u64::MAX,
        (0, _) => 0,
        // They are equal next once it has come to 0, or to 2^32.
        _ => within(apart.into(), i64::from(slope as i32), 1, u32::MAX.into()),
    }
}

/// The word around the physical address `addr` in memory, if it is there: RAM or the scratchpad.
fn memory(addr: u32) -> Option<u32> {
    let phys = addr & 0x1FFF_FFFF;
    match addr >> 29 {
        0 | 4 | 5 if phys < 0x80_0000 => Some(phys & (RAM_SIZE as u32 - 4)),
        0 | 4 if phys & !0x3FF == 0x1F80_0000 => Some(phys & !3),
        _ => None,
    }
}

/// Where a word of the scratchpad is in it, by the address that [`memory`] gives.
fn scratchpad(at: u32) -> Option<std::ops::Range<usize>> {
    let from = at as usize & (SCRATCHPAD_SIZE - 1);
    (at >= RAM_SIZE as u32).then_some(from..from + 4)
}

fn word(bus: &Board, at: u32) -> u32 {
    match scratchpad(at) {
        Some(bytes) => u32::from_le_bytes(bus.arena.scratchpad()[bytes].try_into().expect("four bytes")),
        None => bus.ram_word(at),
    }
}

fn set_word(bus: &mut Board, at: u32, v: u32) {
    match scratchpad(at) {
        Some(bytes) => bus.arena.scratchpad_mut()[bytes].copy_from_slice(&v.to_le_bytes()),
        None => bus.set_ram_word(at, v),
    }
}

impl Iteration {
    /// Whether one can start or end before the next instruction: nothing of the one before is left.
    fn may_start(console: &PlayStation) -> bool {
        console.cpu.delay == NO_DELAY && console.cpu.load == 0
    }

    /// Starts one before the next instruction, with what the last one found to be the slopes of what each
    /// takes from the one before.
    fn start(&mut self, console: &PlayStation) {
        self.pc = console.cpu.pc;
        self.clock = console.bus.clock;
        self.was = console.cpu.r;
        self.slopes = self.given;
        self.load = (0, 0);
        (self.taken, self.changed) = (0, 0);
        self.memory.retain_mut(|w| {
            w.was = word(&console.bus, w.at);
            w.slope = w.given;
            (w.taken, w.stored) = (false, false);
            w.given != 0
        });
        self.behind = console.bus.stored.saturating_sub(self.clock);
        self.pcs.clear();
        self.ends.clear();
        self.filled.clear();
        self.reads.clear();
        (self.same, self.slack, self.keeps, self.cached) = (u64::MAX, u64::MAX, false, true);
    }

    /// Whether the next instruction is the one that it started with, called from the same place.
    fn ended(&self, console: &PlayStation) -> bool {
        let cpu = &console.cpu;
        cpu.pc == self.pc && Self::may_start(console) && cpu.r[29] == self.was[29] && cpu.r[31] == self.was[31]
    }

    /// The branches of the iterations that follow go as they do now for `steps` of them.
    fn limit(&mut self, steps: u64) {
        self.same = self.same.min(steps);
    }

    /// The value of a register, with its slope.
    fn register(&mut self, console: &PlayStation, n: u8) -> (u32, u32) {
        self.taken |= 1 << n & !self.changed;
        (console.cpu.r[usize::from(n)], self.slopes[usize::from(n)])
    }

    fn operand(&mut self, console: &PlayStation, operand: Operand) -> (u32, u32) {
        match operand {
            Operand::Reg(n) => self.register(console, n),
            Operand::Imm(v) => (v, 0),
        }
    }

    fn set(&mut self, n: u8, slope: u32) {
        if n != 0 {
            self.slopes[usize::from(n)] = slope;
            self.changed |= 1 << n;
        }
    }

    /// The word of memory at `at` as the iteration has it.
    fn word(&mut self, bus: &Board, at: u32) -> &mut Word {
        let n = self.memory.iter().position(|w| w.at == at).unwrap_or_else(|| {
            let was = word(bus, at);
            self.memory.push(Word { at, was, given: 0, slope: 0, taken: false, stored: false });
            self.memory.len() - 1
        });
        &mut self.memory[n]
    }

    /// The slope of the result of an operation of the arithmetic unit; `None` if that does not change
    /// linearly.
    fn alu(&mut self, op: Alu, a: (u32, u32), b: (u32, u32), overflows: bool) -> Option<u32> {
        if a.1 == 0 && b.1 == 0 {
            return Some(0);
        }
        Some(match op {
            Alu::Add | Alu::Sub => {
                let sign = if op == Alu::Add { 1 } else { -1 };
                let [(x, by_x), (y, by_y)] = [a, b].map(|(v, by)| (i64::from(v as i32), i64::from(by as i32)));
                if overflows {
                    // As long as neither of the two wraps, and the result does not.
                    for (v, by) in [(x, by_x), (y, by_y), (x + sign * y, by_x + sign * by_y)] {
                        self.limit(within(v, by, i32::MIN.into(), i32::MAX.into()));
                    }
                }
                (by_x + sign * by_y) as u32
            }
            Alu::Slt | Alu::Sltu => {
                self.limit(less(a, b, op == Alu::Slt));
                0
            }
            // How programs move a register to another.
            Alu::Or if a == (0, 0) || b == (0, 0) => a.1 | b.1,
            _ => return None,
        })
    }

    /// Runs the next instruction, before which nothing comes; whether it is of a loop that waits. If not,
    /// it may not have run.
    fn step(&mut self, console: &mut PlayStation) -> bool {
        self.try_step(console).is_some()
    }

    #[inline]
    fn try_step(&mut self, console: &mut PlayStation) -> Option<()> {
        let pc = console.cpu.pc;
        if PlayStation::is_hooked(pc) {
            // What prints a character does so each time.
            let (_, slope) = self.register(console, 9);
            if slope != 0 || console.hooks() {
                return None;
            }
        }
        self.cached &= is_cached_segment(pc);
        if !console.bus.has_code(pc) {
            self.cached = false;
            let line = pc >> 4 & 0xFF;
            if self.filled.iter().all(|&(filled, _)| filled != line) {
                self.filled.push((line, console.bus.cache.tags[line as usize]));
            }
        }
        let op = Op::decode(pc, console.bus.peek_code(pc))?;
        // The register that it changes, with the slope of what that gets,
        let mut to = (0, 0);
        // or of what it loads, and the address if that is a device's.
        let mut loaded = (0, 0);
        let mut device = None;
        match op {
            Op::Alu { op, d, s, t, overflows } => {
                let (a, b) = (self.register(console, s), self.operand(console, t));
                to = (d, self.alu(op, a, b, overflows)?);
            }
            Op::Shift { op, d, t, by } => {
                let (v, by) = (self.register(console, t), self.operand(console, by));
                let slope = match op {
                    _ if by.1 != 0 => return None,
                    Shift::Left => v.1 << (by.0 & 31),
                    _ if v.1 != 0 => return None,
                    _ => 0,
                };
                to = (d, slope);
            }
            Op::Load { part, t, base, disp, .. } => {
                let addr = self.address(console, part, base, disp)?;
                let slope = if let Some(at) = memory(addr) {
                    let w = self.word(&console.bus, at);
                    w.taken |= !w.stored;
                    if part != Part::Word && w.slope != 0 {
                        return None;
                    }
                    w.slope
                } else {
                    device = Some(addr);
                    0
                };
                loaded = (t, slope);
            }
            Op::Store { part, t, base, disp } => {
                let addr = self.address(console, part, base, disp)?;
                let (_, slope) = self.register(console, t);
                let w = self.word(&console.bus, memory(addr)?);
                if part != Part::Word {
                    // The rest of the word stays.
                    w.taken |= !w.stored;
                    if slope != 0 || w.slope != 0 {
                        return None;
                    }
                }
                (w.slope, w.stored) = (slope, true);
            }
            Op::Branch { cond, s, t, link, .. } => {
                let (a, b) = (self.register(console, s), self.register(console, t));
                self.limit(match cond {
                    Cond::Equal | Cond::NotEqual => equal(a, b),
                    Cond::Negative | Cond::NotNegative => less(a, (0, 0), true),
                    Cond::Positive | Cond::NotPositive => less((0, 0), a, true),
                });
                to = (31 * u8::from(link), 0);
            }
            Op::Jump { link, .. } => to = (link, 0),
            Op::JumpRegister { s, link } => {
                if self.register(console, s).1 != 0 {
                    return None;
                }
                to = (link, 0);
            }
            _ => return None,
        }
        console.execute();
        // What the instruction before loaded has arrived, unless this one loads the same register.
        let (n, slope) = std::mem::replace(&mut self.load, loaded);
        if n != loaded.0 {
            self.set(n, slope);
        }
        self.set(to.0, to.1);
        let bus = &console.bus;
        self.pcs.push(pc);
        self.ends.push((bus.clock - self.clock) as u32);
        if let Some(addr) = device {
            let phys = addr & 0x1FFF_FFFF;
            self.slack = self.slack.min(bus.steady_until(phys)?.checked_sub(bus.clock + 1)?);
            self.keeps |= Board::keeps_time(phys);
            let (word, value) = (bus.peek_register(phys)?, console.cpu.load_value);
            self.reads.push(Read { insn: self.pcs.len() - 1, phys, word, value });
        }
        // One that changes code does not wait.
        bus.code_writes.is_empty().then_some(())
    }

    /// The address of an access, if it stays the same and is one that the instruction can go to.
    fn address(&mut self, console: &PlayStation, part: Part, base: u8, disp: i16) -> Option<u32> {
        let (v, slope) = self.register(console, base);
        let addr = v.wrapping_add_signed(disp.into());
        let whole = !matches!(part, Part::Left | Part::Right) && addr & (part.align() - 1) == 0;
        (whole && slope == 0 && matches!(addr >> 29, 0 | 4 | 5)).then_some(addr)
    }

    /// It has ended: whether those after it are like it. If not, the next one may start with slopes that
    /// this one found.
    fn repeats(&mut self, console: &PlayStation) -> bool {
        let bus = &console.bus;
        let mut repeats = self.behind == bus.stored.saturating_sub(bus.clock)
            && self.filled.iter().all(|&(line, tag)| bus.cache.tags[line as usize] == tag);
        for n in 1..32 {
            let given = if self.taken >> n & 1 != 0 { console.cpu.r[n].wrapping_sub(self.was[n]) } else { 0 };
            repeats &= given == self.given[n] && (given == 0 && self.taken >> n & 1 == 0 || given == self.slopes[n]);
            self.given[n] = given;
        }
        for w in &mut self.memory {
            let given = if w.taken { word(bus, w.at).wrapping_sub(w.was) } else { 0 };
            repeats &= given == w.given && (!w.taken || given == w.slope);
            w.given = given;
        }
        repeats
    }

    /// Whether what it does stays the same when DMA holds the processor up within one like it, unless that
    /// changes what it reads.
    fn bears_dma(&self) -> bool {
        self.cached && self.memory.iter().all(|w| !w.stored || w.at >= RAM_SIZE as u32)
    }

    /// Events came after the first `begun` instructions of the next one, which begins now: whether one of its
    /// reads after them, or one of the iteration after it, finds something else than before. If not, `slack`
    /// is from now on.
    fn finds_changes(&mut self, bus: &mut Board, begun: usize) -> bool {
        // DMA changes RAM.
        if self.memory.iter().any(|w| !w.stored && word(bus, w.at) != w.was) {
            return true;
        }
        let (clock, cycles) = (bus.clock, self.cycles());
        self.slack = u64::MAX;
        let changed = self.reads.iter().any(|read| {
            let end = clock + u64::from(self.ends[read.insn]);
            bus.clock = if read.insn < begun { end + cycles } else { end };
            let steady = bus.steady_until(read.phys).and_then(|time| time.checked_sub(bus.clock + 1));
            // From the iteration before this one on.
            self.slack = self.slack.min(steady.unwrap_or(0).saturating_add(bus.clock + cycles - end));
            steady.is_none() || bus.peek_register(read.phys) != Some(read.word)
        });
        bus.clock = clock;
        changed
    }

    /// Runs the first `count` instructions of the next one, which came before the last events. These held
    /// the processor up for `held` cycles.
    fn begin(&mut self, console: &mut PlayStation, count: usize, held: u64) {
        let mut swap = |bus: &mut Board| {
            for w in self.memory.iter_mut().filter(|w| !w.stored) {
                let v = word(bus, w.at);
                if v != w.was {
                    set_word(bus, w.at, std::mem::replace(&mut w.was, v));
                }
            }
        };
        swap(&mut console.bus);
        console.bus.clock -= held;
        for insn in 0..count {
            console.execute();
            if let Some(read) = self.reads.iter().find(|read| read.insn == insn) {
                console.cpu.load_value = read.value;
            }
        }
        console.bus.clock += held;
        swap(&mut console.bus);
    }

    /// The cycles of the host that skipping one like it saves, about.
    fn worth(&self) -> i64 {
        COMPILED * self.ends.len() as i64 + DEVICE * self.reads.len() as i64
    }

    /// The time that it took.
    fn cycles(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0).into()
    }

    /// Skips the next `count` iterations, which are like it.
    fn skip(&mut self, console: &mut PlayStation, count: u64) {
        let steps = count as u32;
        for (r, slope) in console.cpu.r.iter_mut().zip(self.slopes) {
            *r = r.wrapping_add(slope.wrapping_mul(steps));
        }
        let bus = &mut console.bus;
        for w in self.memory.iter().filter(|w| w.stored && w.slope != 0) {
            set_word(bus, w.at, word(bus, w.at).wrapping_add(w.slope.wrapping_mul(steps)));
        }
        let cycles = count * self.cycles();
        bus.clock += cycles;
        bus.stored += cycles;
        self.same -= count;
        self.slack -= cycles;
    }
}

impl Waits {
    /// `eager` has the program looked at wherever an event comes, worth it or not.
    pub fn new(eager: bool) -> Self {
        Self {
            eager,
            places: vec![Place::default(); PLACES].into_boxed_slice(),
            noted: [0; PLACES / 64],
            last: (0, 0),
            stopped: None,
            turn: false,
            looks: LOOKS,
            iteration: Iteration::default(),
            path: Vec::new(),
            spins: Spins::default(),
        }
    }

    fn slot(pc: u32) -> usize {
        (pc.wrapping_mul(0x9E37_79B9) >> 20) as usize % PLACES
    }

    /// What is known of the loop at `pc`.
    fn place(&self, pc: u32) -> Place {
        let place = self.places[Self::slot(pc)];
        if place.pc == pc { place } else { Place { pc, ..Place::default() } }
    }

    /// Whether [`Waits::place`] may have something else than 0 in what [`Waits::noted`] tells of.
    fn is_noted(&self, pc: u32) -> bool {
        let slot = Self::slot(pc);
        self.noted[slot / 64] >> (slot % 64) & 1 != 0
    }

    /// Keeps what is known of a loop from now on, in the place of another's.
    fn note(&mut self, place: Place) {
        let slot = Self::slot(place.pc);
        self.places[slot] = place;
        let bit = 1 << (slot % 64);
        if place.saved > 0 || place.pass > 0 {
            self.noted[slot / 64] |= bit;
        } else {
            self.noted[slot / 64] &= !bit;
        }
    }

    /// An event came before the next instruction, where nothing keeps compiled code from running: whether
    /// to look if the program waits there. Skipping was worth it there, or the program is where it was at the
    /// last event, as far as the stack tells, and not too much was run in vain, here and elsewhere. Compiled code
    /// skips more in the loops that [`Spins`] knows, which this takes more time for.
    fn may_wait(&mut self, console: &PlayStation) -> bool {
        let r = &console.cpu.r;
        let now = (r[29], r[31]);
        let stays = std::mem::replace(&mut self.last, now) == now;
        self.looks = LOOKS.min(self.looks + 1);
        !self.spins.has(console.cpu.pc) && self.may_wait_at(console.cpu.pc, stays && self.looks > 0)
    }

    /// The same for the place `pc`, with `looks` if one is to be looked at of which nothing is known.
    fn may_wait_at(&mut self, pc: u32, looks: bool) -> bool {
        if self.eager {
            return true;
        }
        if !self.is_noted(pc) {
            return looks;
        }
        let place = self.place(pc);
        if place.saved > 0 {
            return true;
        }
        if place.pass > 0 {
            self.note(Place { pass: place.pass - 1, ..place });
            return false;
        }
        looks
    }

    /// [`Waits::may_wait`] for compiled code, before the event: whether that is the dispatcher's, which then
    /// looks at the program there. An eager one leaves every other event to compiled code where running a
    /// loop here was not worth it, so that both ways are taken.
    pub fn stops(&mut self, console: &PlayStation) -> bool {
        self.turn = !self.turn;
        let passes = self.eager && self.turn && self.place(console.cpu.pc).failures > 0;
        let stops = self.may_wait(console) && !passes;
        self.stopped = stops.then_some(console.cpu.pc);
        stops
    }

    /// [`Waits::may_wait`] for the dispatcher, after the event.
    pub fn looks_at(&mut self, console: &PlayStation) -> bool {
        self.stopped.take() == Some(console.cpu.pc) || self.may_wait(console)
    }

    /// Runs the program from the next instruction on, before which no event is due, as long as it waits,
    /// and until the frame `frame` ends. `after` is called as in [`super::X64Jit::drive`].
    pub fn run<E>(
        &mut self,
        console: &mut PlayStation,
        frame: u64,
        stats: &mut JitStats,
        after: &mut impl FnMut(&PlayStation, Option<(Key, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let (pc, before) = (console.cpu.pc, stats.interpreted);
        let mut saved = 0;
        self.path.clear();
        let ran = self.run_on(console, frame, stats, &mut saved, after);
        let interpreted = (stats.interpreted - before) as i64;
        saved -= STEP * interpreted;
        let mut place = self.place(pc);
        place.saved = (i64::from(place.saved) + saved).clamp(0, ADVANCE) as i32;
        if saved > 0 {
            (place.failures, place.pass) = (0, 0);
        } else {
            if place.saved == 0 {
                place.failures = FAILURES.min(place.failures + 1);
                place.pass = (1 << (2 * place.failures)) - 1;
            }
            self.looks = (-DEBT).max(self.looks - PRICE * interpreted);
        }
        self.note(place);
        // The next event may come at any other of its instructions.
        for n in 0..self.path.len() {
            let pc = self.path[n];
            self.note(Place { pc, ..place });
        }
        ran
    }

    /// [`Waits::run`], but for what is known of the places. It adds the cycles of the host that skipping
    /// saves to `saved`.
    fn run_on<E>(
        &mut self,
        console: &mut PlayStation,
        frame: u64,
        stats: &mut JitStats,
        saved: &mut i64,
        after: &mut impl FnMut(&PlayStation, Option<(Key, ExitReason)>) -> Result<(), E>,
    ) -> Result<(), E> {
        let before = stats.interpreted;
        let it = &mut self.iteration;
        it.given = [0; 32];
        it.memory.clear();
        // Compiled code has loaded values in their registers sooner than the interpreter, which comes to no
        // instruction again with nothing on its way that it did not come to so before.
        console.execute();
        stats.interpreted += 1;
        after(console, None)?;
        if console.bus.gpu.frames != frame {
            // One of the replacement BIOS had a time that events came in.
            return Ok(());
        }
        let mut tries = 0;
        while tries < TRIES {
            let mut started = false;
            // An iteration, which an event ends early.
            loop {
                let (pc, due) = (console.cpu.pc, console.bus.clock >= console.bus.sched.deadline());
                console.prepare();
                if console.cpu.pc != pc || console.bus.gpu.frames != frame {
                    // An instruction ends the frame, and begins the handler.
                    console.execute();
                    stats.interpreted += 1;
                    return after(console, None);
                }
                if due || !started {
                    started = Iteration::may_start(console);
                    it.start(console);
                }
                let ran = it.ends.len();
                let goes_on = it.step(console) && it.ends.len() < LONGEST;
                if it.ends.len() > ran {
                    stats.interpreted += 1;
                    after(console, None)?;
                }
                if !goes_on || (stats.interpreted - before) as i64 > (*saved + ADVANCE) / STEP {
                    return Ok(());
                }
                if started && it.ended(console) {
                    break;
                }
            }
            tries += 1;
            if !it.repeats(console) {
                continue;
            }
            tries = 0;
            self.path.clone_from(&it.pcs);
            let from = Key::new(it.pc, 0);
            let cycles = it.cycles();
            // How many instructions of the next iteration came before the last event, and how long DMA held
            // the processor up then.
            let (mut begun, mut held) = (0, 0);
            while let Some(left) = console.bus.sched.deadline().checked_sub(console.bus.clock + 1) {
                // Those that end before the event.
                let mut count = left / cycles;
                let goes_on = !it.keeps && count < it.same && (count + 1).saturating_mul(cycles) <= it.slack;
                count = count.min(it.same).min(it.slack / cycles);
                if count > 0 {
                    it.skip(console, count);
                    begun = 0;
                    stats.skipped += count * it.ends.len() as u64;
                    *saved += count as i64 * it.worth();
                    after(console, Some((from, ExitReason::Skipped)))?;
                }
                if !goes_on {
                    break;
                }
                // The event comes in the next iteration, before the first instruction that starts late
                // enough.
                let bus = &mut console.bus;
                let clock = bus.clock;
                let left = bus.sched.deadline() - clock;
                let n = it.ends.partition_point(|&end| u64::from(end) < left);
                let at = clock + u64::from(it.ends[n]);
                if bus.sched.time(Event::Dma) <= at && !it.bears_dma() {
                    break;
                }
                begun = n + 1;
                bus.clock = at;
                bus.events();
                // It goes on as if it had begun later.
                held = bus.clock - at;
                bus.clock = clock + held;
                if bus.gpu.frames != frame || console.cpu.interrupted(bus.irq.pending()) || it.finds_changes(bus, begun)
                {
                    break;
                }
            }
            if begun > 0 {
                it.begin(console, begun, held);
                stats.interpreted += begun as u64;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Xorshift.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as u32
        }
    }

    #[test]
    fn a_place_is_what_was_noted_of_it_until_another_takes_its_slot() {
        let mut rng = Rng(1);
        let mut waits = Waits::new(false);
        // Some of them share a slot.
        let pcs: Vec<u32> =
            std::iter::from_fn(|| Some(rng.next() & !3)).filter(|&pc| Waits::slot(pc) < 80).take(120).collect();
        let mut known = std::collections::HashMap::new();
        let (mut waited, mut passed, mut lost) = (0, 0, 0);
        for _ in 0..200_000 {
            let pc = pcs[rng.next() as usize % pcs.len()];
            if rng.next().is_multiple_of(16) {
                let mut some = |most: u32| if rng.next().is_multiple_of(2) { rng.next() % most } else { 0 };
                let place = Place { pc, saved: some(3) as i32, failures: some(7) as u8, pass: some(20) as u16 };
                waits.note(place);
                let before = known.len();
                known.retain(|&other, _| Waits::slot(other) != Waits::slot(pc) || other == pc);
                lost += before - known.len();
                known.insert(pc, place);
            }
            let looks = rng.next().is_multiple_of(2);
            let expected = match known.get_mut(&pc) {
                Some(place) if place.saved > 0 => {
                    waited += 1;
                    true
                }
                Some(place) if place.pass > 0 => {
                    passed += 1;
                    place.pass -= 1;
                    false
                }
                _ => looks,
            };
            assert_eq!(waits.may_wait_at(pc, looks), expected, "{pc:X}");
            assert_eq!(waits.place(pc), known.get(&pc).copied().unwrap_or(Place { pc, ..Place::default() }));
        }
        assert!(waited > 10_000 && passed > 10_000 && lost > 1000, "{waited}, {passed}, {lost}");
    }

    /// For how many steps `is` stays as it is, up to `most`.
    fn steps(is: impl Fn(u32) -> bool, most: u32) -> u64 {
        (1..=most).take_while(|&step| is(step) == is(0)).count() as u64
    }

    #[test]
    fn comparisons_stay_the_same_for_as_long_as_is_told() {
        const MOST: u32 = 300;
        let mut rng = Rng(1);
        for n in 0..100_000 {
            // Two values near each other or near where numbers wrap, with small slopes or none.
            let near = [0, 0x8000_0000, rng.next()][rng.next() as usize % 3];
            let mut value = |still: bool| {
                let (v, slope) = (rng.next() % 200, rng.next() % 16);
                (near.wrapping_add(v).wrapping_sub(100), if still { 0 } else { slope.wrapping_sub(8) })
            };
            let (a, b) = (value(n % 3 == 0), value(n % 3 == 1));
            let at = |(v, slope): (u32, u32), step: u32| v.wrapping_add(slope.wrapping_mul(step));
            let told = |steps: u64| steps.min(MOST.into());
            let real = steps(|step| at(a, step) == at(b, step), MOST);
            let (told_equal, apart) = (told(equal(a, b)), a.1.wrapping_sub(b.1) as i32);
            // It stops where the difference passes 0, although it may not come to it.
            assert!(told_equal == real || told_equal < real && apart.abs() > 1, "{a:X?} == {b:X?}: {told_equal}");
            for signed in [false, true] {
                let below = |step| {
                    let (x, y) = (at(a, step), at(b, step));
                    if signed { (x as i32) < (y as i32) } else { x < y }
                };
                let (told, real) = (told(less(a, b, signed)), steps(below, MOST));
                // It stops where one wraps, although that may change nothing, and where both change.
                let wraps = |(v, slope): (u32, u32)| {
                    let v = if signed { v ^ 0x8000_0000 } else { v };
                    i64::from(v) + i64::from(slope as i32) * (told as i64 + 1)
                };
                let wrapped = [a, b].map(wraps).iter().any(|v| u32::try_from(*v).is_err());
                let both = a.1 != 0 && b.1 != 0;
                assert!(told == real || told < real && (wrapped || both), "{a:X?} < {b:X?}: {told} of {real}");
            }
        }
    }
}
