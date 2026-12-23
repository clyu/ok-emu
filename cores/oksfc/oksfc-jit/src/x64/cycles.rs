//! The cycles of the S-CPU's instructions that compiled code runs whole though the HDMA of a line
//! comes in them ([`oksfc_core::bus::SysBus::pass_hdma`]): in what order an instruction takes
//! them, as the interpreter does.

use std::sync::LazyLock;

use oksfc_core::bus::{ACCESS, FAST, SLOW, WRITES, WRITES_LOW};
use oksfc_core::cpu::{Bus, Cpu, Interrupt, flags};

/// The cycles of an instruction: up to 10, in 4 bits each from the lowest, as
/// [`oksfc_core::bus::SysBus::replay`] takes them, with 6 master cycles for the fetches of its
/// bytes and 8 for its other accesses; and above them those that it takes in some cases, and
/// what it writes ([`WRITES`], [`WRITES_LOW`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cycles(u64);

const IDLE: u64 = FAST / 2;
const FETCH: u64 = ACCESS | (FAST / 2);
const MEMORY: u64 = ACCESS | (SLOW / 2);
/// The bits of the cycles, and the lowest of each.
const CYCLES: u64 = 0xFF_FFFF_FFFF;
const ONES: u64 = 0x11_1111_1111;
/// 4 bits: the place of the idle cycle that it takes if it indexes to another page or its
/// branch is taken; 0 for none.
const MAYBE: u32 = 40;
/// Its third cycle is an idle one if D's low byte is not 0.
const DIRECT: u64 = 1 << 44;
/// 10 bits: which of its cycles access what is not always in 8 master cycles, as ROM may be
/// fast and registers are; all then in the same time, as compiled code has it.
const DATA: u32 = 45;

/// The cycles of every instruction, by its opcode and, in the two bits above, M and X.
static TABLE: LazyLock<[Cycles; 1024]> =
    LazyLock::new(|| std::array::from_fn(|i| Cycles::record(i as u8, i & 0x100 != 0, i & 0x200 != 0)));

impl Cycles {
    /// Of the instruction `op`, with 8-bit A if `m8` and 8-bit X and Y if `x8`.
    pub fn of(op: u8, m8: bool, x8: bool) -> Self {
        TABLE[usize::from(op) | usize::from(m8) << 8 | usize::from(x8) << 9]
    }

    /// [`Cycles::of`], found by having the interpreter run it with and without what may add a
    /// cycle.
    fn record(op: u8, m8: bool, x8: bool) -> Self {
        let p = if m8 { flags::M } else { 0 } | if x8 { flags::X } else { 0 };
        let flags = flags::N | flags::V | flags::Z | flags::C;
        let runs = [Recorder::run(op, p, 0, 0), Recorder::run(op, p | flags, 0xFF, 0)];
        // A branch is taken in one of them.
        let [sure, all] = if runs[0].n <= runs[1].n { [&runs[0], &runs[1]] } else { [&runs[1], &runs[0]] };
        let maybe = if sure.n < all.n { u64::from((sure.cycles ^ all.cycles).trailing_zeros() / 4) } else { 0 };
        let direct = if Recorder::run(op, p, 0, 1).n > runs[0].n { DIRECT } else { 0 };
        Self(sure.cycles & CYCLES | maybe << MAYBE | direct | sure.data << DATA | sure.writes)
    }

    /// [`WRITES`], [`WRITES_LOW`] or neither.
    pub fn writes(self) -> u64 {
        self.0 & (WRITES | WRITES_LOW)
    }

    /// The instruction has more bytes than its opcode.
    pub fn long(self) -> bool {
        self.0 >> 4 & 15 == FETCH
    }

    /// These with the fetches of the instruction's bytes in `speed` master cycles each, for
    /// [`taken`].
    pub fn fetched(self, speed: u64) -> u64 {
        // Of the cycles, only those fetches have both the lowest bit and the highest.
        self.0 + if speed == SLOW { self.0 & self.0 >> 3 & ONES } else { 0 }
    }
}

/// The cycles that an instruction took, `took` master cycles in all, of those it may
/// ([`Cycles::fetched`]); `dl`: D's low byte is not 0.
pub fn taken(may: u64, took: u64, dl: bool) -> u64 {
    let idle = |cycles: u64, place: u64| {
        let after = u64::MAX << (4 * place);
        cycles & !after | IDLE << (4 * place) | (cycles & after) << 4
    };
    let time = |cycles: u64| {
        let halves = cycles & (7 * ONES);
        let pairs = (halves & 0x0F_0F0F_0F0F) + (halves >> 4 & 0x0F_0F0F_0F0F);
        2 * (pairs.wrapping_mul(0x0101_0101_0101_0101) >> 56)
    };
    let mut cycles = may & CYCLES;
    let dl = dl && may & DIRECT != 0;
    let sure = time(cycles) + if dl { FAST } else { 0 };
    // Fast accesses take off less than the idle cycle adds.
    let maybe = took > sure;
    if took != sure + if maybe { FAST } else { 0 } {
        for n in (0..10).filter(|n| may >> (DATA + n) & 1 != 0) {
            cycles -= ((SLOW - FAST) / 2) << (4 * n);
        }
    }
    if maybe {
        cycles = idle(cycles, may >> MAYBE & 15);
    }
    if dl {
        cycles = idle(cycles, 2);
    }
    debug_assert_eq!(took, time(cycles), "{may:X}, D's low byte {dl}");
    cycles
}

/// A bus that records the cycles of an instruction.
#[derive(Default)]
struct Recorder {
    op: u8,
    n: u32,
    cycles: u64,
    /// Those that access the data bank, or read a pointer in the bank of the code.
    data: u64,
    writes: u64,
}

impl Recorder {
    /// The bank of the code, another than those of the instruction's data.
    const CODE: u8 = 0x40;
    /// What everything reads but the opcode: with it, the instruction reaches bank $50, but bank
    /// 0 for the stack and the direct page, and its branch another address; and an index of $FF
    /// leaves the page.
    const BYTE: u8 = 0x50;

    /// The instruction `op`, native, with the flags `p`, `index` in X and Y and `d` in D.
    fn run(op: u8, p: u8, index: u16, d: u16) -> Self {
        let mut bus = Self { op, ..Self::default() };
        let mut cpu = Cpu {
            p,
            x: index,
            y: index,
            d,
            s: 0x1F0,
            db: Self::BYTE,
            pb: Self::CODE,
            pc: 0,
            e: false,
            ..Cpu::default()
        };
        cpu.step(&mut bus);
        bus
    }

    fn cycle(&mut self, cycle: u64) {
        // No instruction that is compiled takes more than these.
        self.cycles |= cycle.checked_shl(4 * self.n).unwrap_or(0);
        self.n += 1;
    }

    fn access(&mut self, addr: u32) {
        if matches!((addr >> 16) as u8, Self::BYTE | Self::CODE) && self.n < 10 {
            self.data |= 1 << self.n;
        }
        self.cycle(MEMORY);
    }
}

impl Bus for Recorder {
    fn read(&mut self, addr: u32) -> u8 {
        let code = (addr >> 16) as u8 == Self::CODE && (addr & 0xFFFF) < 4;
        if code {
            self.cycle(FETCH);
        } else {
            self.access(addr);
        }
        if code && addr as u16 == 0 { self.op } else { Self::BYTE }
    }

    fn write(&mut self, addr: u32, _: u8) {
        self.writes |= if addr >> 16 == 0 { WRITES_LOW } else { WRITES };
        self.access(addr);
    }

    fn idle(&mut self) {
        self.cycle(IDLE);
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        None
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::classify;
    use oksfc_core::cpu::disasm::Decoded;

    /// Whatever adds a cycle to an instruction that is compiled, and whatever the speeds of its
    /// code and its data, the time that it took and D tell its cycles.
    #[test]
    fn the_time_that_an_instruction_took_tells_its_cycles() {
        let mut compiled = 0;
        for i in 0..1024 {
            let (op, m8, x8) = (i as u8, i & 0x100 != 0, i & 0x200 != 0);
            let d = Decoded::decode(0, m8, x8, |addr| if addr == 0 { op } else { Recorder::BYTE });
            if classify(&d).is_none() {
                continue;
            }
            compiled += 1;
            let p = if m8 { flags::M } else { 0 } | if x8 { flags::X } else { 0 };
            for case in 0..32 {
                let one = |bit: u32| case >> bit & 1 != 0;
                let flags = if one(0) { flags::N | flags::V | flags::Z | flags::C } else { 0 };
                let run = Recorder::run(op, p | flags, if one(1) { 0xFF } else { 0 }, one(2).into());
                let (code, data) = (if one(3) { FAST } else { SLOW }, if one(4) { FAST } else { SLOW });
                let (mut cycles, mut took) = (0, 0);
                for n in 0..run.n {
                    let cycle = match run.cycles >> (4 * n) & 15 {
                        FETCH => ACCESS | (code / 2),
                        _ if run.data >> n & 1 != 0 => ACCESS | (data / 2),
                        cycle => cycle,
                    };
                    cycles |= cycle << (4 * n);
                    took += 2 * (cycle & 7);
                }
                let found = taken(Cycles::of(op, m8, x8).fetched(code), took, one(2));
                assert_eq!(found, cycles, "{op:02X}, M {m8}, X {x8}, case {case:05b}: {found:X} for {cycles:X}");
            }
        }
        assert!(compiled > 800, "{compiled} instructions");
    }

    #[test]
    fn an_instruction_s_cycles_come_in_order_with_what_it_writes() {
        let of = |op, m8, x8| (Cycles::of(op, m8, x8).0 & CYCLES, Cycles::of(op, m8, x8).writes());
        // LDA abs of 8 and of 16 bits, STA long, PHA, ASL dp of 16 bits, JSL, JSR (abs,X).
        assert_eq!(of(0xAD, true, true), (0xCBBB, 0));
        assert_eq!(of(0xAD, false, true), (0xC_CBBB, 0));
        assert_eq!(of(0x8F, true, true), (0xC_BBBB, WRITES));
        assert_eq!(of(0x48, true, true), (0xC3B, WRITES_LOW));
        assert_eq!(of(0x06, false, true), (0xCC3_CCBB, WRITES_LOW));
        assert_eq!(of(0x22, true, true), (0xCCB3_CBBB, WRITES_LOW));
        assert_eq!(of(0xFC, true, true), (0xCC3B_CCBB, WRITES_LOW));
    }
}
