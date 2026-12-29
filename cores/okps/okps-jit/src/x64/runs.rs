//! The interpreter of new code, whose instructions it decodes once: fetching and decoding them each time takes
//! the core's interpreter most of its time, and compiling an instruction takes as long as some 60 runs of it here.
//! In a scene that begins, much of the code runs some ten to a hundred times in the first frame.
//!
//! A *run* is the code from an address on, up to the delay slot of the first jump, or [`LINES`] lines of the
//! instruction cache at most. It is a list of [`Step`]s: one for each instruction, with the numbers of its
//! registers and what depends on its address worked out, and more for what an instruction leaves to come after the
//! next. Instructions that do alike have the same kind of step, as the host guesses better which of fewer kinds
//! comes next. After a run comes the one that starts where it led to, as long as there is one and
//! [`Seen::follow`] has it run here.
//!
//! What comes between two instructions stops a run there, as it does compiled code: an event, or what an access
//! to a device brought about, an interrupt or changed code. It also stops before an instruction that raises an
//! exception, and one that the instruction cache has otherwise than RAM: these are the core's interpreter's.

use okps_core::arena::{RAM_SIZE, SCRATCHPAD_SIZE};
use okps_core::bus::{Board, RAM_READ_WAIT, RAM_WRITE, RAM_WRITE_LEAD, RAM_WRITE_NEXT, STALE};
use okps_core::cpu::exec::{Bus, DIVIDE_CYCLES, Size, divide_signed, divide_unsigned, merge_load, multiply_cycles};
use okps_core::cpu::{Cpu, DELAY, DELAY_TAKEN, NO_DELAY, sr};
use okps_core::gte;
use okps_core::system::PlayStation;

use super::seen::Seen;
use crate::frontend::is_compiled_at;

/// The most lines of the cache that a run has code in.
pub const LINES: usize = 8;
/// The most instructions of a run.
pub const LONGEST: usize = 4 * LINES;
/// The steps that there is room for, 512 KB of them. New ones take the place of the oldest: were there always
/// more, the host would have to map a page for every 60 instructions.
const MOST: usize = 1 << 16;
/// The most steps of a run: each instruction may have one more, and three come before them and two after.
const LONGEST_STEPS: usize = 2 * LONGEST + 5;

/// What a step does: `d` = `s` op (`t` + `imm`) where nothing else is said. Those from [`Kind::Add`] on are
/// instructions, and those from [`Kind::Branch`] on have a delay slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum Kind {
    // A run begins with one of each of these three, which nothing goes through.
    /// It starts at the address `imm`.
    Head,
    /// It has code in `d` lines of the cache after the first, of which it has the words `s`. No loaded value may
    /// be on its way to one of the registers `imm` as it begins.
    Takes,
    /// The numbers of the steps, from the first of these three on, before which the second line begins, `d`,
    /// the third, `s`, the fourth, `t`, and the others, `imm`.
    Lines,

    /// `d` gets the loaded value that is held in the place `s` ([`ODD`]).
    Arrive,
    /// `d` gets `imm`, the address to return to.
    Link,
    /// The run ends, after `t` instructions: the next is where the jump goes, or at `imm` if there is none or it
    /// is not taken. The value held in the place `s` is on its way to `d`.
    Exit,
    /// None: the instruction is always the core's interpreter's.
    Other,

    Add,
    Sub,
    And,
    Or,
    Xor,
    Nor,
    Slt,
    Sltu,
    /// They raise an exception if the result does not fit.
    AddChecked,
    SubChecked,
    /// `d` = `t` shifted by `s` + `imm`.
    Sll,
    Srl,
    Sra,
    Mult,
    Multu,
    Div,
    Divu,
    FromHi,
    FromLo,
    ToHi,
    ToLo,
    // The four that load a register from `s` + `imm`, or from the GTE's register `s`: `t` has `HELD` and those
    // around it.
    Load,
    Lwl,
    Lwr,
    FromGte,
    /// The GTE's register `d` gets the word at `s` + `imm`.
    LoadGte,
    /// `t` goes to `s` + `imm`, as wide as the lower bits of the opcode, `d`, say.
    Store,
    Swl,
    Swr,
    StoreGte,
    /// The GTE's register `d` gets `t`.
    ToGte,
    /// The GTE begins the command `imm`, which takes it `d` cycles.
    Command,
    /// To `imm` if `s` and `t` are as `d` says ([`LESS`] and those after it).
    Branch,
    /// To `imm`.
    Jump,
    /// To `s`. `d` gets `imm`.
    JumpRegister,
}

/// A loaded value comes to its register after the next instruction has read its operands. Where that instruction
/// tells the difference, or the run ends, the load is [`HELD`]: the value waits for [`Kind::Arrive`] in one of two
/// places, that of the loads with an odd or that of those with an even number in the run, as the next one may be
/// a load that is held too.
const ODD: u8 = 1;
const HELD: u8 = 2;
/// LWL and LWR leave bytes of the register as the load before them has them, which the other place holds.
const MERGED: u8 = 4;
/// The lower three bits of the opcode of a [`Kind::Load`] lie from this bit on.
const PART: u32 = 3;

/// What takes a branch: that `s` is negative,
const LESS: u8 = 1;
/// or that `s` and `t` are the same,
const SAME: u8 = 2;
/// or, with this, that neither is so of those two that it has.
const NOT: u8 = 4;

/// By the lower two bits of the opcode of a load or store: the bits that it has of a word, the bits of the address
/// that are to be 0,
const BYTES: [(u32, u32); 4] = [(0xFF, 0), (0xFFFF, 1), (u32::MAX, 3), (u32::MAX, 3)];
/// how it is called,
const SIZES: [Size; 4] = [Size::Byte, Size::Half, Size::Word, Size::Word];
/// and the sign of what it loads.
const SIGNS: [u32; 4] = [0x80, 0x8000, 0, 0];

#[derive(Debug, Clone, Copy)]
#[repr(C)]
struct Step {
    kind: Kind,
    d: u8,
    s: u8,
    t: u8,
    imm: u32,
}

const NOP: Step = step(Kind::Add, 0, 0, 0, 0);
const _: () = assert!(size_of::<Step>() == 8);

const fn step(kind: Kind, d: u8, s: u8, t: u8, imm: u32) -> Step {
    Step { kind, d, s, t, imm }
}

impl Step {
    /// Of [`Kind::Lines`], the number of the step before which the first of the `missing` lines begins.
    #[cold]
    fn line(self, missing: u32) -> usize {
        let [a, b, c, d] = self.imm.to_le_bytes();
        let at = [3, self.d, self.s, self.t, a, b, c, d];
        if missing == 0 { usize::MAX } else { usize::from(at[missing.trailing_zeros() as usize & 7]) }
    }
}

/// How to decode an instruction: which of its fields are the step's, and what else there is to know.
#[derive(Debug, Clone, Copy)]
struct Form {
    kind: Kind,
    /// The bit from which on the register that it changes is in the instruction, if [`WRITES`].
    d: u8,
    /// [`S`] and the others.
    has: u8,
    /// `imm`: these bits of the instruction, of which `sign` is one, from bit `from` on and shifted by `by`.
    bits: u32,
    sign: u32,
    from: u8,
    by: u8,
}

/// It takes the register in the field `s`,
const S: u8 = 1;
/// or `t`,
const T: u8 = 2;
/// changes `d`,
const WRITES: u8 = 4;
/// which gets its value after the next instruction,
const LOADS: u8 = 8;
/// and the next instruction is in its delay slot.
const JUMPS: u8 = 16;

/// By the lower 6 bits of an instruction whose upper 6 are 0, and from 64 on by those of the others.
static FORMS: [Form; 128] = {
    const OTHER: Form = Form { kind: Kind::Other, d: 0, has: 0, bits: 0, sign: 0, from: 0, by: 0 };
    const fn plain(kind: Kind, has: u8) -> Form {
        Form { kind, d: 11, has, ..OTHER }
    }
    const fn signed(kind: Kind, has: u8) -> Form {
        Form { kind, d: 16, has, bits: 0xFFFF, sign: 0x8000, ..OTHER }
    }
    const fn unsigned(kind: Kind) -> Form {
        Form { kind, d: 16, has: S | WRITES, bits: 0xFFFF, ..OTHER }
    }
    const fn shift(kind: Kind) -> Form {
        Form { kind, d: 11, has: T | WRITES, bits: 31, from: 6, ..OTHER }
    }
    const fn branch() -> Form {
        Form { by: 2, ..signed(Kind::Branch, S | T | JUMPS) }
    }
    const THREE: u8 = S | T | WRITES;
    let mut f = [OTHER; 128];
    f[0x00] = shift(Kind::Sll);
    f[0x02] = shift(Kind::Srl);
    f[0x03] = shift(Kind::Sra);
    f[0x04] = plain(Kind::Sll, THREE);
    f[0x06] = plain(Kind::Srl, THREE);
    f[0x07] = plain(Kind::Sra, THREE);
    f[0x08] = plain(Kind::JumpRegister, S | JUMPS);
    f[0x09] = plain(Kind::JumpRegister, S | JUMPS | WRITES);
    f[0x10] = plain(Kind::FromHi, WRITES);
    f[0x11] = plain(Kind::ToHi, S);
    f[0x12] = plain(Kind::FromLo, WRITES);
    f[0x13] = plain(Kind::ToLo, S);
    f[0x18] = plain(Kind::Mult, S | T);
    f[0x19] = plain(Kind::Multu, S | T);
    f[0x1A] = plain(Kind::Div, S | T);
    f[0x1B] = plain(Kind::Divu, S | T);
    f[0x20] = plain(Kind::AddChecked, THREE);
    f[0x21] = plain(Kind::Add, THREE);
    f[0x22] = plain(Kind::SubChecked, THREE);
    f[0x23] = plain(Kind::Sub, THREE);
    f[0x24] = plain(Kind::And, THREE);
    f[0x25] = plain(Kind::Or, THREE);
    f[0x26] = plain(Kind::Xor, THREE);
    f[0x27] = plain(Kind::Nor, THREE);
    f[0x2A] = plain(Kind::Slt, THREE);
    f[0x2B] = plain(Kind::Sltu, THREE);
    f[0x40 | 0x01] = Form { by: 2, ..signed(Kind::Branch, S | JUMPS) };
    f[0x40 | 0x02] = Form { bits: 0x3FF_FFFF, by: 2, ..plain(Kind::Jump, JUMPS) };
    f[0x40 | 0x03] = Form { bits: 0x3FF_FFFF, by: 2, ..plain(Kind::Jump, JUMPS) };
    f[0x40 | 0x04] = branch();
    f[0x40 | 0x05] = branch();
    // The field `t` says nothing here.
    f[0x40 | 0x06] = f[0x40 | 0x01];
    f[0x40 | 0x07] = f[0x40 | 0x01];
    f[0x40 | 0x08] = signed(Kind::AddChecked, S | WRITES);
    f[0x40 | 0x09] = signed(Kind::Add, S | WRITES);
    f[0x40 | 0x0A] = signed(Kind::Slt, S | WRITES);
    f[0x40 | 0x0B] = signed(Kind::Sltu, S | WRITES);
    f[0x40 | 0x0C] = unsigned(Kind::And);
    f[0x40 | 0x0D] = unsigned(Kind::Or);
    f[0x40 | 0x0E] = unsigned(Kind::Xor);
    f[0x40 | 0x0F] = Form { has: WRITES, by: 16, ..unsigned(Kind::Add) };
    f[0x40 | 0x20] = signed(Kind::Load, S | WRITES | LOADS);
    f[0x40 | 0x21] = f[0x40 | 0x20];
    f[0x40 | 0x22] = signed(Kind::Lwl, S | WRITES | LOADS);
    f[0x40 | 0x23] = f[0x40 | 0x20];
    f[0x40 | 0x24] = f[0x40 | 0x20];
    f[0x40 | 0x25] = f[0x40 | 0x20];
    f[0x40 | 0x26] = signed(Kind::Lwr, S | WRITES | LOADS);
    f[0x40 | 0x28] = signed(Kind::Store, S | T);
    f[0x40 | 0x29] = f[0x40 | 0x28];
    f[0x40 | 0x2A] = signed(Kind::Swl, S | T);
    f[0x40 | 0x2B] = f[0x40 | 0x28];
    f[0x40 | 0x2E] = signed(Kind::Swr, S | T);
    f[0x40 | 0x32] = signed(Kind::LoadGte, S);
    f[0x40 | 0x3A] = signed(Kind::StoreGte, S);
    f
};

/// An instruction as it is decoded.
#[derive(Debug, Clone, Copy)]
struct Decoded {
    step: Step,
    /// [`Form::has`].
    has: u8,
    /// What register 31 gets of JAL, BLTZAL and BGEZAL: the address to return to, or 0.
    link: u32,
}

impl Decoded {
    /// Whether it takes register `r`, which is not 0, as it was before what the last instruction loaded, or
    /// loads something else into it. LWL and LWR also have the register that they change as an operand, but
    /// with that value.
    #[inline(always)]
    fn takes(&self, r: u8) -> bool {
        let Step { d, s, t, .. } = self.step;
        self.has & S != 0 && s == r || self.has & T != 0 && t == r || self.has & LOADS != 0 && d == r
    }

    /// The register that it changes, or 0.
    #[inline(always)]
    fn changes(&self) -> u8 {
        match self.link {
            0 if self.has & WRITES != 0 => self.step.d,
            0 => 0,
            _ => 31,
        }
    }
}

/// Decodes `op` at `pc`.
#[inline(always)]
fn decode(op: u32, pc: u32) -> Decoded {
    let form = &FORMS[if op >> 26 == 0 { op as usize & 0x3F } else { 0x40 | op as usize >> 26 }];
    let field = |from: u32| (op >> from & 31) as u8;
    let keep = |bit: u8| if form.has & bit != 0 { 31 } else { 0 };
    let imm = ((op >> form.from & form.bits) ^ form.sign).wrapping_sub(form.sign) << form.by;
    let (d, s, t) = (field(form.d.into()) & keep(WRITES), field(21) & keep(S), field(16) & keep(T));
    let mut to = Decoded { step: Step { kind: form.kind, d, s, t, imm }, has: form.has, link: 0 };
    let step = &mut to.step;
    let next = pc.wrapping_add(4);
    match form.kind {
        Kind::Load => step.t = ((op >> 26 & 7) as u8) << PART,
        Kind::Store => step.d = (op >> 26 & 3) as u8,
        Kind::Branch => {
            step.imm = next.wrapping_add(imm);
            step.d = match op >> 26 {
                1 if op >> 16 & 1 == 0 => LESS,
                1 => LESS | NOT,
                4 => SAME,
                5 => SAME | NOT,
                6 => LESS | SAME,
                _ => LESS | SAME | NOT,
            };
            if op >> 26 == 1 && op >> 17 & 0xF == 8 {
                to.link = pc.wrapping_add(8);
            }
        }
        Kind::Jump => {
            step.imm = next & 0xF000_0000 | imm;
            if op >> 26 == 3 {
                to.link = pc.wrapping_add(8);
            }
        }
        Kind::JumpRegister => step.imm = pc.wrapping_add(8),
        Kind::LoadGte => step.d = field(16),
        Kind::StoreGte => step.t = field(16),
        Kind::Other if op >> 26 == 0x12 => {
            // The control registers' numbers follow those of the data registers.
            let n = field(11) + 32 * (op >> 22 & 1) as u8;
            (to.step, to.has) = match field(21) {
                0x00 | 0x02 => (self::step(Kind::FromGte, field(16), n, 0, 0), WRITES | LOADS),
                0x04 | 0x06 => (self::step(Kind::ToGte, n, 0, field(16), 0), T),
                0x10.. => (self::step(Kind::Command, gte::cycles(op) as u8, 0, 0, op & 0x1FF_FFFF), 0),
                _ => (to.step, 0),
            };
        }
        // Register 0 stays 0. The others that change it see to that when they run.
        kind if d == 0 && ((Kind::Add..=Kind::Sltu).contains(&kind) || (Kind::Sll..=Kind::Sra).contains(&kind)) => {
            *step = NOP;
        }
        _ => {}
    }
    to
}

/// The runs, one after the other, the newest in place of the oldest.
#[derive(Debug)]
pub struct Runs {
    steps: Box<[Step; MOST]>,
    /// Where the next one starts. None starts at 0.
    end: usize,
}

impl Default for Runs {
    fn default() -> Self {
        Self { steps: vec![NOP; MOST].into_boxed_slice().try_into().expect("it has that length"), end: 1 }
    }
}

impl Runs {
    /// Whether a run from `pc` on starts at `start`, where another may have taken its place.
    pub fn has(&self, start: usize, pc: u32) -> bool {
        let head = self.steps[start % MOST];
        head.kind == Kind::Head && head.imm == pc
    }

    fn put(&mut self, step: Step) {
        self.steps[self.end % MOST] = step;
        self.end += 1;
    }

    /// Decodes the code from `pc` on, where compiled code may run, as far as it goes on there and `ends` is not
    /// true of an instruction. Gives where the run starts and how many instructions it has; `None` if the first is
    /// the core's interpreter's.
    pub fn add(&mut self, bus: &Board, pc: u32, ends: impl Fn(u32) -> bool) -> Option<(usize, usize)> {
        if self.end + LONGEST_STEPS > MOST {
            self.end = 1;
        }
        let start = self.end;
        self.end += 3;
        // It stays in a page, whose lines are in order in the cache.
        let end = ((pc & !0xF) + 16 * LINES as u32).min((pc | 0xFFF) + 1);
        let insn = |at: u32| {
            let there = at != end && is_compiled_at(at) && !PlayStation::is_hooked(at);
            there.then(|| decode(bus.ram_word(at), at)).filter(|i| i.step.kind != Kind::Other)
        };
        let line = |at: u32| (at as usize & 0xFFF) / 16 - (pc as usize & 0xFFF) / 16;
        let mut lines = [0u8; LINES];
        let mut takes = 0;
        // The register that the last instruction loaded, or 0, and the step that does so.
        let (mut loading, mut load) = (0, 0);
        let (mut at, mut n, mut slot) = (pc, 0, false);
        let mut next = insn(at);
        while let Some(i) = next {
            if n != 0 && !slot && ends(at) {
                break;
            }
            next = insn(at.wrapping_add(4));
            // A run has all of a jump and its delay slot, or none.
            if i.has & JUMPS != 0 && next.is_none_or(|slot| slot.has & JUMPS != 0) {
                break;
            }
            if at & 0xF == 0 {
                lines[line(at)] = (self.end - start) as u8;
            }
            if n == 0 {
                takes = (1..32).filter(|&r| i.takes(r)).fold(0, |all, r| all | 1 << r);
            }
            let odd = n as u8 & ODD;
            let mut now = i.step;
            let was = std::mem::take(&mut loading);
            let held = was != 0 && i.takes(was);
            if held {
                self.steps[load].t |= HELD;
            }
            if i.has & LOADS != 0 {
                now.t |= odd | if now.d == 0 { HELD } else { 0 } | if held && was == now.d { MERGED } else { 0 };
                (loading, load) = (i.step.d, self.end);
            }
            self.put(now);
            if i.link != 0 {
                self.put(step(Kind::Link, 31, 0, 0, i.link));
            }
            if held && was != i.changes() {
                self.put(step(Kind::Arrive, was, odd ^ ODD, 0, 0));
            }
            n += 1;
            at = at.wrapping_add(4);
            if slot {
                break;
            }
            slot = i.has & JUMPS != 0;
        }
        if n == 0 {
            self.end = start;
            return None;
        }
        if loading != 0 {
            self.steps[load].t |= HELD;
        }
        self.put(step(Kind::Exit, loading, (n as u8 - 1) & ODD, n as u8, at));
        self.steps[start] = step(Kind::Head, 0, 0, 0, pc);
        self.steps[start + 1] = step(Kind::Takes, line(at - 4) as u8, (0xF << (pc >> 2 & 3) & 0xF) as u8, 0, takes);
        let [_, d, s, t, rest @ ..] = lines;
        self.steps[start + 2] = step(Kind::Lines, d, s, t, u32::from_le_bytes(rest));
        Some((start, n))
    }

    /// Runs the run that starts at `start` and those that follow, from the next instruction on, before which nothing
    /// comes and where compiled code may run. Adds to `ran` how many instructions that was. If false, the next is
    /// the core's interpreter's, and nothing comes before it.
    #[inline(never)]
    pub fn run(&self, mut start: usize, seen: &mut Seen, console: &mut PlayStation, ran: &mut u64) -> bool {
        let (cpu, bus) = (&mut console.cpu, &mut console.bus);
        let (mut clock, mut stored, mut deadline) = (bus.clock, bus.stored, bus.sched.deadline());
        // Nothing has run yet.
        let mut first = true;
        'run: loop {
            let steps = &self.steps[start..];
            let [head, takes, lines, ..] = steps else { unreachable!("a run starts there") };
            let pc = cpu.pc;
            if head.kind != Kind::Head || head.imm != pc || takes.imm >> (cpu.load & 31) & 1 != 0 {
                cpu.next_pc = pc.wrapping_add(4);
                (bus.clock, bus.stored) = (clock, stored);
                return !first;
            }
            first = false;
            cpu.settle();
            // The lines that the cache does not have as RAM does, by the bits from the lowest on.
            let phys = pc & 0x1FFF_FFFF;
            let page = phys & 0xFFFF_F000;
            let words = u32::from(takes.s);
            let line = |k: u32| ((phys >> 4) + k) as usize & 0xFF;
            let mut missing = u32::from(bus.cache.tags[line(0)] & (0xFFFF_F000 | STALE | words) != page | words);
            for k in 1..=u32::from(takes.d) & (LINES as u32 - 1) {
                missing |= u32::from(bus.cache.tags[line(k)] & (0xFFFF_F000 | STALE | 0xF) != page | 0xF) << k;
            }
            // The step before which the first of them is to be filled.
            let mut limit = if missing == 0 { usize::MAX } else { lines.line(missing) };
            let mut held = [0; 2];
            let (mut next, mut taken) = (0, false);
            let mut at = 3;
            let done = loop {
                if at == limit {
                    let k = missing.trailing_zeros();
                    let addr = if k == 0 { phys } else { (phys & !0xF) + 16 * k };
                    let word = page | 1 << (addr >> 2 & 3);
                    if bus.cache.tags[line(k)] & (0xFFFF_F000 | word) == word {
                        // It has something else there, as it was before RAM changed.
                        break false;
                    }
                    (bus.clock, bus.stored) = (clock, stored);
                    bus.fill_line(addr).expect("RAM answers");
                    clock = bus.clock;
                    missing &= missing - 1;
                    limit = lines.line(missing);
                }
                let step = steps[at];
                let (d, s, t) = (usize::from(step.d & 31), usize::from(step.s & 31), usize::from(step.t & 31));
                let imm = step.imm;
                /// `d` gets a result.
                macro_rules! set {
                    ($v:expr) => {{
                        cpu.r[d] = $v;
                        clock += 1;
                    }};
                }
                /// It does so where there is one, else the instruction raises an exception.
                macro_rules! checked {
                    ($v:expr) => {
                        match $v {
                            Some(v) => {
                                set!(v as u32);
                                cpu.r[0] = 0;
                            }
                            None => break false,
                        }
                    };
                }
                /// `d` gets a loaded value, now or later.
                macro_rules! coming {
                    ($v:expr) => {{
                        let v = $v;
                        if step.t & HELD == 0 { cpu.r[d] = v } else { held[usize::from(step.t & ODD)] = v }
                    }};
                }
                /// An access that the board does, and what is done with what it gives. The instruction is the last if
                /// something comes before the next one now.
                macro_rules! outside {
                    ($access:expr, $then:expr) => {{
                        (bus.clock, bus.stored) = (clock + 1, stored);
                        let Ok(v) = $access else { break false };
                        $then(v);
                        (clock, stored, deadline) = (bus.clock, bus.stored, bus.sched.deadline());
                        if cpu.interrupted(bus.irq()) || !bus.code_writes.is_empty() || !bus.cache_is_usual() {
                            at += 1;
                            break true;
                        }
                    }};
                }
                /// A load of as much as the lower bits of the opcode, `size`, say, and what is done with it.
                macro_rules! load {
                    ($size:expr, $then:expr) => {{
                        let (bytes, low) = BYTES[$size & 3];
                        let addr = cpu.r[s].wrapping_add(imm);
                        let shift = 8 * (addr & 3);
                        if addr & low != 0 {
                            break false;
                        }
                        // RAM, and the scratchpad below, both but where nothing is cached.
                        if addr & 0x7F80_0000 == 0 {
                            clock = (clock + 1).max(stored) + RAM_READ_WAIT;
                            $then(bus.ram_word(addr) >> shift & bytes);
                        } else if addr & 0x7FFF_FC00 == 0x1F80_0000 {
                            clock += 1;
                            let at = addr as usize & (SCRATCHPAD_SIZE - 4);
                            let word = bus.arena.scratchpad()[at..at + 4].try_into().expect("four bytes");
                            $then(u32::from_le_bytes(word) >> shift & bytes);
                        } else {
                            outside!(bus.read(addr, SIZES[$size & 3]), $then);
                        }
                    }};
                }
                macro_rules! store {
                    ($size:expr, $v:expr) => {{
                        let (bytes, low) = BYTES[$size & 3];
                        let addr = cpu.r[s].wrapping_add(imm);
                        let shift = 8 * (addr & 3);
                        let v = $v;
                        if addr & low != 0 {
                            break false;
                        }
                        if addr & 0x7F80_0000 == 0 {
                            clock += 1;
                            stored = (clock + RAM_WRITE).max(stored + RAM_WRITE_NEXT);
                            clock = clock.max(stored - RAM_WRITE_LEAD);
                            let to = addr as usize & (RAM_SIZE - 4);
                            let word = bus.ram_word(addr) & !(bytes << shift) | (v & bytes) << shift;
                            bus.arena.ram_mut()[to..to + 4].copy_from_slice(&word.to_le_bytes());
                            if bus.arena.is_code(to) {
                                bus.ram_changes(to);
                                if !bus.code_writes.is_empty() {
                                    at += 1;
                                    break true;
                                }
                            }
                        } else if addr & 0x7FFF_FC00 == 0x1F80_0000 {
                            clock += 1;
                            let at = addr as usize & (SCRATCHPAD_SIZE - 4);
                            let to = &mut bus.arena.scratchpad_mut()[at..at + 4];
                            let word = u32::from_le_bytes((&*to).try_into().expect("four bytes"));
                            to.copy_from_slice(&(word & !(bytes << shift) | (v & bytes) << shift).to_le_bytes());
                        } else {
                            outside!(bus.write(addr, SIZES[$size & 3], v), |()| ());
                        }
                    }};
                }
                macro_rules! load_side {
                    ($right:expr) => {{
                        let addr = cpu.r[s].wrapping_add(imm);
                        let old = if step.t & MERGED != 0 { held[usize::from(!step.t & ODD)] } else { cpu.r[d] };
                        if addr & 0x7F80_0000 == 0 {
                            clock = (clock + 1).max(stored) + RAM_READ_WAIT;
                            coming!(merge_load(old, bus.ram_word(addr), addr, $right));
                        } else {
                            outside!(bus.read_side(addr, $right), |v| coming!(merge_load(old, v, addr, $right)));
                        }
                    }};
                }
                /// The GTE raises an exception where the program has not made it usable.
                macro_rules! usable {
                    () => {
                        if cpu.cop0.sr & sr::CU0 << 2 == 0 {
                            break false;
                        }
                    };
                }
                /// The instruction's cycle passes, and those that the GTE still needs.
                macro_rules! wait_for_gte {
                    () => {{
                        clock += 1;
                        if cpu.gte_ready > clock {
                            clock = cpu.gte_ready + 1;
                        }
                    }};
                }
                /// LO and HI get their values, which are there after so many cycles.
                macro_rules! product {
                    ($pair:expr, $cycles:expr) => {{
                        clock += 1;
                        (cpu.lo, cpu.hi) = $pair;
                        cpu.product_ready = clock + 1 + $cycles;
                    }};
                }
                match step.kind {
                    Kind::Head | Kind::Takes | Kind::Lines | Kind::Other => unreachable!("no run goes through these"),
                    Kind::Arrive => {
                        cpu.r[d] = held[usize::from(step.s & ODD)];
                        at += 1;
                        continue;
                    }
                    Kind::Link => {
                        cpu.r[d] = imm;
                        at += 1;
                        continue;
                    }
                    Kind::Exit => {
                        *ran += u64::from(step.t);
                        cpu.pc = if taken { next } else { imm };
                        let value = held[usize::from(step.s & ODD)];
                        (cpu.load, cpu.load_value) = (d as u32, if d != 0 { value } else { 0 });
                        if cpu.pc == pc {
                            seen.looped(pc);
                        }
                        start = seen.follow(cpu.pc);
                        if start != 0 {
                            continue 'run;
                        }
                        cpu.next_pc = cpu.pc.wrapping_add(4);
                        (bus.clock, bus.stored) = (clock, stored);
                        return true;
                    }
                    Kind::Add => set!(cpu.r[s].wrapping_add(cpu.r[t]).wrapping_add(imm)),
                    Kind::Sub => set!(cpu.r[s].wrapping_sub(cpu.r[t])),
                    Kind::And => set!(cpu.r[s] & (cpu.r[t] | imm)),
                    Kind::Or => set!(cpu.r[s] | cpu.r[t] | imm),
                    Kind::Xor => set!(cpu.r[s] ^ cpu.r[t] ^ imm),
                    Kind::Nor => set!(!(cpu.r[s] | cpu.r[t])),
                    Kind::Slt => set!(u32::from((cpu.r[s] as i32) < (cpu.r[t] | imm) as i32)),
                    Kind::Sltu => set!(u32::from(cpu.r[s] < cpu.r[t] | imm)),
                    Kind::AddChecked => checked!((cpu.r[s] as i32).checked_add((cpu.r[t] | imm) as i32)),
                    Kind::SubChecked => checked!((cpu.r[s] as i32).checked_sub(cpu.r[t] as i32)),
                    Kind::Sll => set!(cpu.r[t] << (cpu.r[s].wrapping_add(imm) & 31)),
                    Kind::Srl => set!(cpu.r[t] >> (cpu.r[s].wrapping_add(imm) & 31)),
                    Kind::Sra => set!((cpu.r[t] as i32 >> (cpu.r[s].wrapping_add(imm) & 31)) as u32),
                    Kind::Mult => {
                        let v = i64::from(cpu.r[s] as i32) * i64::from(cpu.r[t] as i32);
                        product!((v as u32, (v >> 32) as u32), multiply_cycles(cpu.r[s], true));
                    }
                    Kind::Multu => {
                        let v = u64::from(cpu.r[s]) * u64::from(cpu.r[t]);
                        product!((v as u32, (v >> 32) as u32), multiply_cycles(cpu.r[s], false));
                    }
                    Kind::Div => product!(divide_signed(cpu.r[s], cpu.r[t]), DIVIDE_CYCLES),
                    Kind::Divu => product!(divide_unsigned(cpu.r[s], cpu.r[t]), DIVIDE_CYCLES),
                    Kind::FromHi => {
                        set!(cpu.hi);
                        cpu.r[0] = 0;
                        clock = clock.max(cpu.product_ready);
                    }
                    Kind::FromLo => {
                        set!(cpu.lo);
                        cpu.r[0] = 0;
                        clock = clock.max(cpu.product_ready);
                    }
                    Kind::ToHi => (clock, cpu.hi) = (clock + 1, cpu.r[s]),
                    Kind::ToLo => (clock, cpu.lo) = (clock + 1, cpu.r[s]),
                    Kind::Load => {
                        let part = usize::from(step.t >> PART);
                        let sign = if part & 4 != 0 { 0 } else { SIGNS[part & 3] };
                        load!(part, |v: u32| coming!((v ^ sign).wrapping_sub(sign)));
                    }
                    Kind::Lwl => load_side!(false),
                    Kind::Lwr => load_side!(true),
                    Kind::FromGte => {
                        usable!();
                        wait_for_gte!();
                        let n = usize::from(step.s);
                        coming!(if n < 32 { cpu.gte.read_data(n) } else { cpu.gte.read_control(n - 32) });
                    }
                    Kind::LoadGte => {
                        usable!();
                        load!(3, |v| cpu.gte.write_data(d, v));
                    }
                    Kind::Store => store!(usize::from(step.d), cpu.r[t]),
                    Kind::Swl => {
                        let addr = cpu.r[s].wrapping_add(imm);
                        outside!(bus.write_side(addr, false, cpu.r[t]), |()| ());
                    }
                    Kind::Swr => {
                        let addr = cpu.r[s].wrapping_add(imm);
                        outside!(bus.write_side(addr, true, cpu.r[t]), |()| ());
                    }
                    Kind::StoreGte => {
                        usable!();
                        if cpu.r[s].wrapping_add(imm) & 3 != 0 {
                            break false;
                        }
                        wait_for_gte!();
                        // The access has the instruction's cycle. If it raises an exception, the other
                        // interpreter has no more to wait for, and comes to the same cycle.
                        clock -= 1;
                        store!(3, cpu.gte.read_data(t));
                    }
                    Kind::ToGte => {
                        usable!();
                        clock += 1;
                        match usize::from(step.d) {
                            n @ 0..32 => cpu.gte.write_data(n, cpu.r[t]),
                            n => cpu.gte.write_control(n & 31, cpu.r[t]),
                        }
                    }
                    Kind::Command => {
                        usable!();
                        wait_for_gte!();
                        cpu.gte_ready = clock + u64::from(step.d);
                        cpu.gte.command(imm);
                    }
                    Kind::Branch => {
                        clock += 1;
                        let (a, b) = (cpu.r[s], cpu.r[t]);
                        let is = if (a as i32) < 0 { LESS } else { 0 } | if a == b { SAME } else { 0 };
                        next = imm;
                        taken = (is & step.d != 0) != (step.d & NOT != 0);
                    }
                    Kind::Jump => {
                        clock += 1;
                        (next, taken) = (imm, true);
                    }
                    Kind::JumpRegister => {
                        clock += 1;
                        (next, taken) = (cpu.r[s], true);
                        cpu.r[d] = imm;
                        cpu.r[0] = 0;
                    }
                }
                at += 1;
                if clock >= deadline {
                    break true;
                }
            };
            (bus.clock, bus.stored) = (clock, stored);
            *ran += stop(steps, at, cpu, held, taken.then_some(next));
            return done;
        }
    }
}

/// A run stops before the step `at`: the processor becomes as it is between the two instructions there. `taken` is
/// where a jump of the run goes, if it is taken. Gives how many instructions ran.
#[cold]
#[inline(never)]
fn stop(steps: &[Step], at: usize, cpu: &mut Cpu, held: [u32; 2], taken: Option<u32>) -> u64 {
    let ran = &steps[3..at];
    let count = ran.iter().filter(|s| s.kind >= Kind::Add).count();
    let pc = steps[0].imm.wrapping_add(4 * count as u32);
    (cpu.pc, cpu.next_pc, cpu.delay) = (pc, pc.wrapping_add(4), NO_DELAY);
    (cpu.load, cpu.load_value) = (0, 0);
    let place = |bits: u8| held[usize::from(bits & ODD)];
    // What the last instruction leaves to come after the next one.
    if let Some(last) = ran.iter().rfind(|s| s.kind >= Kind::Add) {
        if (Kind::Load..=Kind::FromGte).contains(&last.kind) && last.t & HELD != 0 && last.d != 0 {
            (cpu.load, cpu.load_value) = (last.d.into(), place(last.t));
        }
        if last.kind >= Kind::Branch {
            cpu.delay = if taken.is_some() { DELAY_TAKEN } else { DELAY };
            cpu.next_pc = taken.unwrap_or(cpu.next_pc);
        }
    }
    // What comes before the next one all the same.
    for step in &steps[at..] {
        match step.kind {
            Kind::Arrive => cpu.r[usize::from(step.d & 31)] = place(step.s),
            Kind::Link => cpu.r[usize::from(step.d & 31)] = step.imm,
            Kind::Exit => {
                cpu.pc = taken.unwrap_or(step.imm);
                cpu.next_pc = cpu.pc.wrapping_add(4);
                break;
            }
            _ => break,
        }
    }
    count as u64
}

#[cfg(test)]
mod tests {
    use okps_core::asm::{Asm, reg::*};
    use okps_core::system::Setup;

    use super::*;

    const CODE: u32 = 0x8001_0000;

    /// A console about to run what `build` makes, at [`CODE`].
    fn console(build: impl FnOnce(&mut Asm)) -> PlayStation {
        let mut a = Asm::new(CODE);
        build(&mut a);
        let mut console = PlayStation::new(Setup::default()).unwrap();
        for (n, w) in a.finish().0.into_iter().enumerate() {
            console.bus.set_ram_word(CODE + 4 * n as u32, w);
        }
        console.cpu.jump(CODE);
        console
    }

    #[test]
    fn a_run_goes_up_to_a_delay_slot_a_block_or_the_interpreter_s_instruction() {
        let console = console(|a| {
            a.addiu(T0, T0, 1).beq(T0, T1, "end").addiu(T0, T0, 1).addiu(T0, T0, 1).label("end");
            a.pad_to(CODE + 0x100).addiu(T0, T0, 1).mfc0(T1, 12).nop();
            a.pad_to(CODE + 0x200).addiu(T0, T0, 1).j("end").mfc0(T1, 12).nop();
            a.pad_to(CODE + 0x300).j("end").j("end").nop();
            a.pad_to(CODE + 0x2000);
        });
        let mut runs = Runs::default();
        let mut len =
            |at: u32, block: u32| runs.add(&console.bus, CODE + at, |pc| pc == CODE + block).map(|(_, len)| len as u32);
        assert_eq!(len(0, 0x10), Some(3));
        // A block at the delay slot does not end it before that, nor does one where it starts itself.
        assert_eq!([len(0, 8), len(0, 0), len(0, 4)], [Some(3), Some(3), Some(1)]);
        assert_eq!([len(0x100, 0), len(0x104, 0)], [Some(1), None]);
        // A jump whose delay slot is the interpreter's is that too.
        assert_eq!([len(0x200, 0), len(0x204, 0), len(0x300, 0), len(0x304, 0)], [Some(1), None, None, Some(2)]);
        // It has so many lines of the cache at most, and none of the next page.
        assert_eq!([0x1000, 0x1004, 0x100C].map(|at| len(at, 0)), [32, 31, 29].map(Some));
        assert_eq!([0x1F80, 0x1F84, 0x1FFC].map(|at| len(at, 0)), [32, 31, 1].map(Some));
    }

    #[test]
    fn a_run_is_there_until_another_takes_its_place() {
        let console = console(|a| _ = a.pad_to(CODE + 0x4000));
        let mut runs = Runs::default();
        assert!(!runs.has(0, CODE) && !runs.has(0, 0));
        let mut starts = Vec::new();
        for n in 0..3 * MOST as u32 / 20 {
            let pc = CODE + 4 * (n % 0x1000);
            let (start, len) = runs.add(&console.bus, pc, |_| false).unwrap();
            assert!(start != 0 && start + len + 4 == runs.end && runs.end <= MOST);
            assert!(runs.has(start, pc) && !runs.has(start, pc + 4) && !runs.has(start + 1, pc));
            // Those that are left are the newest, and as they were made.
            starts.push((start, runs.end, pc));
            if n % 500 == 0 {
                let left = starts.iter().rev().take_while(|&&(start, _, pc)| runs.has(start, pc)).count();
                let left = &starts[starts.len() - left..];
                let steps: usize = left.iter().map(|(start, end, _)| end - start).sum();
                assert!(steps + 2 * LONGEST_STEPS > MOST || left.len() == starts.len(), "{steps} steps are left");
                assert!(left.iter().all(|&(_, end, _)| runs.steps[end - 1].kind == Kind::Exit));
            }
        }
    }

    /// Runs what `build` makes up to its label "end", decoded and in the core's interpreter, which comes to the
    /// same. Gives the console, and how many instructions were left to that interpreter.
    fn run_alike(sr: u32, build: impl Fn(&mut Asm)) -> (PlayStation, u32) {
        let mut end = 0;
        let [mut interpreted, mut decoded] = [(); 2].map(|()| {
            let mut console = console(|a| {
                build(a);
                end = a.here();
                a.nop();
            });
            console.cpu.cop0.sr = sr;
            // An instruction that raises an exception is counted in S7 and left out.
            let mut a = Asm::new(0x8000_0080);
            a.mfc0(K0, 14).nop().addiu(K0, K0, 4).addiu(S7, S7, 1).jr(K0).rfe();
            a.finish().0.into_iter().zip((0x80..).step_by(4)).for_each(|(w, at)| console.bus.set_ram_word(at, w));
            console
        });
        while interpreted.cpu.pc != end {
            interpreted.step();
        }
        let (mut runs, mut seen, mut left) = (Runs::default(), Seen::new(false), 0);
        while decoded.cpu.pc != end {
            decoded.prepare();
            let pc = decoded.cpu.pc;
            let may = decoded.cpu.delay == NO_DELAY && decoded.cpu.hold == 0;
            let run = may.then(|| runs.add(&decoded.bus, pc, |pc| pc == end)).flatten();
            if let Some((start, len)) = run {
                (0..len as u32).for_each(|n| decoded.bus.mark_compiled((pc + 4 * n) as usize & (RAM_SIZE - 16)));
                if runs.run(start, &mut seen, &mut decoded, &mut 0) {
                    decoded.bus.code_writes.clear();
                    continue;
                }
            }
            decoded.execute();
            left += 1;
        }
        let state = |c: &PlayStation| (c.cpu.settled(), c.bus.clock, c.bus.cache.tags, c.bus.arena.ram().to_vec());
        assert!(state(&interpreted) == state(&decoded), "{:X?}\n{:X?}", interpreted.cpu, decoded.cpu);
        (decoded, left)
    }

    #[test]
    fn code_that_a_run_changes_ahead_of_it_runs_as_it_is_then() {
        // By the cache's segment and by the one that is not cached.
        for segment in [0x8000_0000, 0xA000_0000] {
            let mut new = Asm::new(0);
            new.addiu(S0, S0, 5);
            let new = new.finish().0[0];
            let (console, left) = run_alike(0, |a| {
                a.la(T0, "changed").sll(T0, T0, 4).srl(T0, T0, 4).lui(T2, segment >> 16).or(T0, T0, T2).li(T1, new);
                a.pad_to(CODE + 0x40).sw(T1, 0, T0).nop().pad_to(CODE + 0x50).label("changed").addiu(S0, S0, 1);
            });
            assert_eq!((console.cpu.r[S0 as usize], left), (5, 0), "{segment:X}");
        }
    }

    #[test]
    fn a_branch_that_links_may_test_the_register_as_it_was_before_a_load() {
        for [before, loaded] in [[0, u32::MAX], [u32::MAX, 0]] {
            let (console, left) = run_alike(0, |a| {
                a.li(T0, 0x8004_0000).li(T1, loaded).li(RA, before).sw(T1, 0, T0).lw(RA, 0, T0);
                a.bltzal(RA, "taken").nop().addiu(S0, S0, 1).label("taken").mov(S1, RA);
            });
            assert_eq!((console.cpu.r[S0 as usize], left), (u32::from(before == 0), 0));
            assert_eq!(console.bus.ram_word(console.cpu.r[S1 as usize]), 0x2610_0001, "it returns after the slot");
        }
    }

    #[test]
    fn the_gte_is_there_where_the_program_made_it_usable() {
        for (sr, exceptions) in [(sr::CU0 << 2, 0), (0, 7)] {
            let (console, left) = run_alike(sr, |a| {
                a.li(T0, 0x8004_0000).li(T1, 0x1234).sw(T1, 0, T0).mtc2(T1, 0).ctc2(T1, 0).lwc2(1, 0, T0);
                a.swc2(0, 4, T0).mfc2(T2, 0).cfc2(T3, 0).cop2(0x018_0001).nop().nop();
            });
            assert_eq!(console.cpu.r[S7 as usize], exceptions);
            assert_eq!(console.cpu.r[T2 as usize], if exceptions == 0 { 0x1234 } else { 0 });
            // Each of them is left to the interpreter, and of the handler MFC0, and RFE with the jump before it.
            assert_eq!(left, exceptions * 4);
        }
    }

    #[test]
    fn a_loop_runs_from_the_middle_of_a_line_filled_from_there() {
        let (console, left) = run_alike(0, |a| {
            a.li(T0, 10).j("middle").nop().pad_to(CODE + 0x48).label("middle").addiu(T0, T0, -1).addiu(S0, S0, 1);
            a.bne(T0, ZERO, "middle").nop();
        });
        assert_eq!((console.cpu.r[S0 as usize], left), (10, 0));
    }
}
