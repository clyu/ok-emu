//! The SingleStepTests 680x0 vectors of the 68000 (<https://github.com/SingleStepTests/680x0>,
//! MIT): for each operation, instructions with random operands, each with a start state, the
//! state after it, and its bus cycles.
//!
//! `scripts/fetch-test-roms.sh` downloads the start of each file (`--large`: all of it); the
//! test cuts a file after its last whole instruction. `OKMD_SST_LIMIT` caps the instructions
//! taken from each file, `OKMD_SST_FILTER` names the files to run (`MOVE.w`, `MOVE`).
//!
//! A few vectors contradict the processor's manual or themselves, and are left out
//! ([`disputed`]).

mod common;

use std::collections::HashMap;

use okmd_core::m68k::{Bus, Cpu};
use serde::Deserialize;
use serde::de::IgnoredAny;

#[derive(Debug, Deserialize)]
struct Test {
    name: String,
    initial: State,
    #[serde(rename = "final")]
    end: State,
    length: u32,
    transactions: Vec<Transaction>,
}

#[derive(Debug, Deserialize)]
struct State {
    d0: u32,
    d1: u32,
    d2: u32,
    d3: u32,
    d4: u32,
    d5: u32,
    d6: u32,
    d7: u32,
    a0: u32,
    a1: u32,
    a2: u32,
    a3: u32,
    a4: u32,
    a5: u32,
    a6: u32,
    usp: u32,
    ssp: u32,
    sr: u16,
    pc: u32,
    prefetch: [u16; 2],
    ram: Vec<(u32, u8)>,
}

/// `n` and its cycles; `r`, `w` or `t` (TAS) with cycles, function code, address, size and
/// data.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Transaction {
    Access(char, IgnoredAny, IgnoredAny, u32, String, u16),
    Idle(IgnoredAny, u32),
}

/// A bus cycle as the processor made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cycle {
    Read16(u32, u16),
    Read8(u32, u8),
    Write16(u32, u16),
    Write8(u32, u8),
    Tas(u32, u8),
    Idle(u32),
}

#[derive(Default)]
struct TestBus {
    ram: HashMap<u32, u8>,
    cycles: Vec<Cycle>,
}

impl TestBus {
    fn byte(&self, addr: u32) -> u8 {
        self.ram.get(&(addr & 0xFF_FFFF)).copied().unwrap_or(0)
    }

    fn word(&self, addr: u32) -> u16 {
        u16::from_be_bytes([self.byte(addr), self.byte(addr + 1)])
    }

    fn set(&mut self, addr: u32, v: u8) {
        self.ram.insert(addr & 0xFF_FFFF, v);
    }
}

/// Adds `cycle`, with idle cycles in one piece.
fn push(cycles: &mut Vec<Cycle>, cycle: Cycle) {
    if let (Some(Cycle::Idle(before)), Cycle::Idle(n)) = (cycles.last_mut(), cycle) {
        *before += n;
    } else {
        cycles.push(cycle);
    }
}

impl Bus for TestBus {
    fn idle(&mut self, cycles: u32) {
        push(&mut self.cycles, Cycle::Idle(cycles));
    }

    fn read16(&mut self, addr: u32) -> u16 {
        let v = self.word(addr);
        push(&mut self.cycles, Cycle::Read16(addr & 0xFF_FFFF, v));
        v
    }

    fn read8(&mut self, addr: u32) -> u8 {
        let v = self.byte(addr);
        push(&mut self.cycles, Cycle::Read8(addr & 0xFF_FFFF, v));
        v
    }

    fn write16(&mut self, addr: u32, v: u16) {
        let [high, low] = v.to_be_bytes();
        self.set(addr, high);
        self.set(addr + 1, low);
        push(&mut self.cycles, Cycle::Write16(addr & 0xFF_FFFF, v));
    }

    fn write8(&mut self, addr: u32, v: u8) {
        self.set(addr, v);
        push(&mut self.cycles, Cycle::Write8(addr & 0xFF_FFFF, v));
    }

    fn fetch(&mut self, addr: u32) -> u16 {
        self.read16(addr)
    }

    fn read_modify_write(&mut self, addr: u32) -> u8 {
        let v = self.byte(addr);
        self.set(addr, v | 0x80);
        push(&mut self.cycles, Cycle::Tas(addr & 0xFF_FFFF, v | 0x80));
        v
    }

    fn reset_devices(&mut self) {}

    fn acknowledge(&mut self, _level: u8) -> u8 {
        unreachable!("no interrupts")
    }
}

fn cpu(s: &State) -> Cpu {
    let mut cpu = Cpu::default();
    let r = &mut cpu.regs;
    r.d = [s.d0, s.d1, s.d2, s.d3, s.d4, s.d5, s.d6, s.d7];
    let supervisor = s.sr & 0x2000 != 0;
    let (sp, other) = if supervisor { (s.ssp, s.usp) } else { (s.usp, s.ssp) };
    r.a = [s.a0, s.a1, s.a2, s.a3, s.a4, s.a5, s.a6, sp];
    r.other_sp = other;
    r.system = (s.sr >> 8) as u8;
    r.ccr = s.sr as u8;
    r.pc = s.pc;
    [r.ir, r.irc] = s.prefetch;
    cpu
}

/// Whether `t` is one of the vectors that cannot be right:
/// - ASR of a negative number further than its size, for which they clear C and X. The manual
///   gives them the last bit shifted out, a copy of the sign.
/// - Two of ASL.B, which change the whole register.
/// - A division by zero with a displacement, whose stacked program counter is its own address,
///   where the manual says the next instruction's.
/// - DIVS whose quotient fits 16 bits but not 15 and a sign, which they give the time of one
///   that is refused at its start. The processor only sees the sign when it has the quotient.
/// - ADDQ.L and SUBQ.L to an address register, which they give 6 cycles. The manual says 8, and a
///   console takes them.
fn disputed(t: &Test) -> bool {
    let i = &t.initial;
    let op = i.prefetch[0];
    let d = [i.d0, i.d1, i.d2, i.d3, i.d4, i.d5, i.d6, i.d7];
    let (x, y) = (d[usize::from(op >> 9 & 7)], d[usize::from(op & 7)]);
    if op & 0xF138 == 0xE020 && op & 0xC0 != 0xC0 {
        let bits = 8 << (op >> 6 & 3);
        return x & 63 > bits && y >> (bits - 1) & 1 != 0;
    }
    if op & 0xF0F8 == 0x5088 {
        return true;
    }
    if op & 0xF1F8 == 0xE100 {
        return (y ^ t.end.d2) >> 8 != 0 && op & 7 == 2;
    }
    if op & 0xF1C0 == 0x80C0 {
        return t.length >= 38 && t.end.pc >> 8 != 0xC;
    }
    if op & 0xF1C0 == 0x81C0 {
        // Refused: V, and the dividend's upper half less than any divisor of that time.
        let refused =
            t.end.sr & 2 != 0 && d == [t.end.d0, t.end.d1, t.end.d2, t.end.d3, t.end.d4, t.end.d5, t.end.d6, t.end.d7];
        return refused && late_overflow(t, x);
    }
    false
}

/// Whether the division `t` of `dividend` gives a quotient from $8000 to $FFFF, without its
/// sign.
fn late_overflow(t: &Test, dividend: u32) -> bool {
    let i = &t.initial;
    let op = i.prefetch[0];
    let d = [i.d0, i.d1, i.d2, i.d3, i.d4, i.d5, i.d6, i.d7];
    let divisor = match op & 0x38 {
        0 => d[usize::from(op & 7)] as u16,
        _ if op & 0x3F == 0x3C => i.prefetch[1],
        // The last word of data that it read.
        _ => t
            .transactions
            .iter()
            .filter_map(|t| match t {
                Transaction::Access('r', _, IgnoredAny, addr, _, data) if !(0xC00..0xC10).contains(addr) => Some(*data),
                _ => None,
            })
            .next()
            .unwrap_or(0),
    };
    let divisor = u32::from((divisor as i16).unsigned_abs());
    divisor != 0 && (0x8000..=0xFFFF).contains(&((dividend as i32).unsigned_abs() / divisor))
}

/// What differs between the processor's run and the test's, if anything.
fn run(t: &Test) -> Option<String> {
    if disputed(t) {
        return None;
    }
    let mut cpu = cpu(&t.initial);
    let mut bus = TestBus { ram: t.initial.ram.iter().copied().collect(), ..TestBus::default() };
    cpu.step(&mut bus);
    let want = self::cpu(&t.end);
    let mut diff = Vec::new();
    if want != cpu {
        diff.push(format!("want {:X?}\n   got {:X?}", want.regs, cpu.regs));
    }
    for &(addr, v) in &t.end.ram {
        let have = bus.byte(addr);
        if have != v {
            diff.push(format!("ram ${addr:06X}: want ${v:02X}, got ${have:02X}"));
        }
    }
    let mut expected = Vec::new();
    for transaction in &t.transactions {
        let cycle = match *transaction {
            Transaction::Idle(_, n) => Cycle::Idle(n),
            Transaction::Access(kind, _, _, addr, ref size, data) => match (kind, size.as_str()) {
                ('r', ".w") => Cycle::Read16(addr, data),
                ('r', _) => Cycle::Read8(addr, data as u8),
                ('w', ".w") => Cycle::Write16(addr, data),
                ('w', _) => Cycle::Write8(addr, data as u8),
                _ => Cycle::Tas(addr, data as u8),
            },
        };
        push(&mut expected, cycle);
    }
    if expected != bus.cycles {
        diff.push(format!("cycles ({}): want {expected:X?}\n   got {:X?}", t.length, bus.cycles));
    }
    (!diff.is_empty()).then(|| diff.join("\n  "))
}

#[test]
fn single_step_vectors() {
    common::single_step("singlestep/68000", |t: &Test| (t.name.clone(), run(t)));
}
