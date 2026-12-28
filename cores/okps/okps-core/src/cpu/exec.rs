//! The interpreter: one instruction at a time.

use super::{CAUSE_IRQ, CAUSE_SOFTWARE, Cpu, DELAY, DELAY_TAKEN, Exception, NO_DELAY, dcic, sr};
use crate::gte;

/// An access that nothing answers, which is a bus error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unanswered;

/// What the processor is connected to. Each access adds the cycles that it waits to the clock;
/// addresses are aligned to the size of the access.
pub trait Bus {
    fn clock(&mut self) -> &mut u64;
    /// Whether the interrupt controller requests an interrupt.
    fn irq(&self) -> bool;
    /// The instruction at `addr`.
    fn fetch(&mut self, addr: u32) -> Result<u32, Unanswered>;
    /// The byte, halfword or word at `addr`, extended with zeros.
    fn read(&mut self, addr: u32, size: Size) -> Result<u32, Unanswered>;
    /// Writes to `addr`; `value` is the whole register, also of a byte or halfword.
    fn write(&mut self, addr: u32, size: Size, value: u32) -> Result<(), Unanswered>;
    /// Writes the bytes of SWL or, with `right`, SWR: those of the word around `addr` on its left or
    /// right side, `addr` included.
    fn write_side(&mut self, addr: u32, right: bool, value: u32) -> Result<(), Unanswered> {
        write_parts(self, addr, right, value)
    }
    /// The word around `addr` for LWL or, with `right`, LWR, of which only the bytes that it takes
    /// are read where a byte or halfword takes less time.
    fn read_side(&mut self, addr: u32, right: bool) -> Result<u32, Unanswered> {
        read_parts(self, addr, right)
    }
    /// The status register's bit that has loads and stores go to the instruction cache changed.
    fn isolate(&mut self, isolated: bool);
    /// An instruction that the processor does not have; whether something else ran it.
    fn trap(&mut self, _cpu: &mut Cpu, _op: u32) -> bool {
        false
    }
}

/// [`Bus::write_side`] with the stores that it is made of outside the processor's chip.
pub fn write_parts<B: Bus + ?Sized>(bus: &mut B, addr: u32, right: bool, value: u32) -> Result<(), Unanswered> {
    let (word, at) = (addr & !3, addr & 3);
    match (right, at) {
        (false, 0) => bus.write(word, Size::Byte, value >> 24),
        (false, 1) => bus.write(word, Size::Half, value >> 16),
        (false, 2) => {
            bus.write(word, Size::Half, value >> 8)?;
            bus.write(word | 2, Size::Byte, value >> 24)
        }
        (true, 1) => {
            bus.write(addr, Size::Byte, value)?;
            bus.write(addr + 1, Size::Half, value >> 8)
        }
        (true, 2) => bus.write(addr, Size::Half, value),
        (true, 3) => bus.write(addr, Size::Byte, value),
        _ => bus.write(word, Size::Word, value),
    }
}

/// [`Bus::read_side`] with the loads that it is made of outside the processor's chip.
pub fn read_parts<B: Bus + ?Sized>(bus: &mut B, addr: u32, right: bool) -> Result<u32, Unanswered> {
    let (word, at) = (addr & !3, addr & 3);
    Ok(match (right, at) {
        (false, 0) => bus.read(word, Size::Byte)?,
        (false, 1) => bus.read(word, Size::Half)?,
        (false, 2) => bus.read(word, Size::Half)? | bus.read(word | 2, Size::Byte)? << 16,
        (true, 1) => bus.read(addr, Size::Byte)? << 8 | bus.read(addr + 1, Size::Half)? << 16,
        (true, 2) => bus.read(addr, Size::Half)? << 16,
        (true, 3) => bus.read(addr, Size::Byte)? << 24,
        _ => bus.read(word, Size::Word)?,
    })
}

/// The size of an access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Size {
    Byte = 1,
    Half = 2,
    Word = 4,
}

/// Cycles until the product of a multiplication by `v` is there.
pub fn multiply_cycles(v: u32, signed: bool) -> u64 {
    let v = if signed && (v as i32) < 0 { !v } else { v };
    match v {
        0..0x800 => 6,
        0x800..0x10_0000 => 9,
        _ => 13,
    }
}

/// Cycles until the result of a division is there.
pub const DIVIDE_CYCLES: u64 = 36;

/// The quotient and the remainder, as DIV gives them.
pub fn divide_signed(a: u32, b: u32) -> (u32, u32) {
    match (a as i32, b as i32) {
        (n, 0) => (if n >= 0 { u32::MAX } else { 1 }, a),
        (i32::MIN, -1) => (a, 0),
        (n, d) => ((n / d) as u32, (n % d) as u32),
    }
}

/// The quotient and the remainder, as DIVU gives them.
pub fn divide_unsigned(a: u32, b: u32) -> (u32, u32) {
    if b == 0 { (u32::MAX, a) } else { (a / b, a % b) }
}

/// The register `old` after LWL or, with `right`, LWR of `word`, the word around `addr`.
pub fn merge_load(old: u32, word: u32, addr: u32, right: bool) -> u32 {
    let shift = 8 * (addr & 3);
    if right { old & !(u32::MAX >> shift) | word >> shift } else { old & (0x00FF_FFFF >> shift) | word << (24 - shift) }
}

/// The word `old` after SWL or, with `right`, SWR of `value` at `addr` in it.
pub fn merge_store(old: u32, value: u32, addr: u32, right: bool) -> u32 {
    let shift = 8 * (addr & 3);
    if right {
        old & !(u32::MAX << shift) | value << shift
    } else {
        old & (0xFFFF_FF00 << shift) | value >> (24 - shift)
    }
}

impl Cpu {
    /// Run the next instruction. Interrupts are [`Cpu::take_interrupt`]'s.
    pub fn step<B: Bus>(&mut self, bus: &mut B) {
        self.step_here(bus);
    }

    /// [`Cpu::step`], but a part of the caller.
    #[inline(always)]
    pub fn step_here<B: Bus>(&mut self, bus: &mut B) {
        let (at, delay) = (self.pc, self.delay);
        let hit = self.has_breakpoints() && self.hits_breakpoint(at, dcic::CODE, dcic::HIT_CODE);
        // An instruction that is not even fetched takes its cycle too.
        if hit && at & 3 == 0 {
            *bus.clock() += 1;
            return self.except_breakpoint(at, delay);
        }
        if at & 3 != 0 {
            *bus.clock() += 1;
            self.cop0.bad_vaddr = at;
            return self.except(Exception::AddressLoad, 0, at, delay);
        }
        match bus.fetch(at) {
            Ok(op) => self.execute(bus, op),
            Err(Unanswered) => {
                *bus.clock() += 1;
                self.except(Exception::BusFetch, 0, at, delay);
            }
        }
    }

    /// Take an interrupt before the next instruction, if one is due and enabled; whether it did.
    #[inline(always)]
    pub fn take_interrupt<B: Bus>(&mut self, bus: &mut B) -> bool {
        if self.hold != 0 {
            self.hold = 0;
            return false;
        }
        self.interrupted(bus.irq()) && {
            self.enter_interrupt(bus);
            true
        }
    }

    #[cold]
    fn enter_interrupt<B: Bus>(&mut self, bus: &mut B) {
        let (at, delay) = (self.pc, self.delay);
        let op = if at & 3 == 0 { bus.fetch(at).unwrap_or(0) } else { 0 };
        // A command of the GTE runs all the same, and once more when the handler returns to it:
        // handlers skip it.
        if op >> 25 == 0x25 && self.cop0.sr & sr::CU0 << 2 != 0 {
            self.wait_for_gte(bus);
            self.gte_ready = *bus.clock() + gte::cycles(op);
            self.gte.command(op & 0x1FF_FFFF);
        }
        self.except(Exception::Interrupt, op, at, delay);
    }

    #[inline(always)]
    fn set(&mut self, n: usize, v: u32) {
        self.r[n] = v;
        self.r[0] = 0;
    }

    /// Have register `n` get `v` after the next instruction. A load into the same register just
    /// before is lost: `old` is what the register had before both.
    #[inline(always)]
    fn load(&mut self, n: usize, v: u32, before: (u32, u32)) {
        if n as u32 == before.0 {
            self.r[n] = before.1;
        }
        (self.load, self.load_value) = (n as u32, v);
    }

    /// Go to `to` after the next instruction, which is in the delay slot, if `taken`.
    #[inline(always)]
    fn branch(&mut self, taken: bool, to: u32) {
        if taken {
            self.next_pc = to;
            self.delay = DELAY_TAKEN;
        } else {
            self.delay = DELAY;
        }
    }

    /// Run `op`, the instruction at `pc`, which was fetched.
    #[inline(always)]
    pub fn execute<B: Bus>(&mut self, bus: &mut B, op: u32) {
        *bus.clock() += 1;
        let (at, delay) = (self.pc, self.delay);
        let (rs, rt, rd) = ((op >> 21 & 31) as usize, (op >> 16 & 31) as usize, (op >> 11 & 31) as usize);
        let (a, b) = (self.r[rs], self.r[rt]);
        // What the last instruction loaded arrives after this one read its operands.
        let before = (self.load, self.r[self.load as usize]);
        self.r[self.load as usize] = self.load_value;
        self.r[0] = 0;
        self.load = 0;

        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);
        self.delay = NO_DELAY;

        let imm = op as i16 as u32;
        let zero_imm = op & 0xFFFF;
        macro_rules! except {
            ($why:expr) => {
                except!($why, op)
            };
            ($why:expr, $op:expr) => {{
                // The instruction has not run: what it changed so far is what comes after it.
                self.next_pc = self.pc;
                return self.except($why, $op, at, delay);
            }};
        }
        macro_rules! checked {
            ($rd:expr, $sum:expr) => {
                match $sum {
                    Some(v) => self.set($rd, v as u32),
                    None => except!(Exception::Overflow),
                }
            };
        }
        /// Whether a hardware breakpoint at the address of data is an exception.
        macro_rules! hit {
            ($addr:expr, $why:expr) => {
                self.has_breakpoints() && {
                    let (kind, hit) = match $why {
                        Exception::AddressLoad => (dcic::READ, dcic::HIT_READ),
                        _ => (dcic::WRITE, dcic::HIT_WRITE),
                    };
                    self.hits_breakpoint($addr, dcic::DATA | kind, dcic::HIT_DATA | hit)
                }
            };
        }
        macro_rules! look {
            ($addr:expr, $why:expr) => {
                if hit!($addr, $why) {
                    self.next_pc = self.pc;
                    return self.except_breakpoint(at, delay);
                }
            };
        }
        /// The address of a load or store of `$size` bytes, if it is aligned.
        macro_rules! address {
            ($size:expr, $why:expr) => {{
                let addr = a.wrapping_add(imm);
                if addr & ($size as u32 - 1) != 0 {
                    _ = hit!(addr, $why);
                    self.cop0.bad_vaddr = addr;
                    except!($why);
                }
                look!(addr, $why);
                addr
            }};
        }
        macro_rules! read {
            ($addr:expr, $size:expr) => {
                match bus.read($addr, $size) {
                    Ok(v) => v,
                    Err(Unanswered) => except!(Exception::BusData, 0),
                }
            };
        }
        macro_rules! write {
            ($addr:expr, $size:expr, $v:expr) => {
                if bus.write($addr, $size, $v).is_err() {
                    except!(Exception::BusData, 0)
                }
            };
        }
        /// The coprocessor `$n` is usable, or an exception.
        macro_rules! usable {
            ($n:expr) => {
                if self.cop0.sr >> 28 >> $n & 1 == 0 {
                    except!(Exception::Coprocessor)
                }
            };
        }

        match op >> 26 {
            0x00 => match op & 0x3F {
                0x00 => self.set(rd, b << (op >> 6 & 31)),
                0x02 => self.set(rd, b >> (op >> 6 & 31)),
                0x03 => self.set(rd, ((b as i32) >> (op >> 6 & 31)) as u32),
                0x04 => self.set(rd, b << (a & 31)),
                0x06 => self.set(rd, b >> (a & 31)),
                0x07 => self.set(rd, ((b as i32) >> (a & 31)) as u32),
                0x08 => self.branch(true, a),
                0x09 => {
                    self.set(rd, self.next_pc);
                    self.branch(true, a);
                }
                0x0C => except!(Exception::Syscall),
                0x0D => except!(Exception::Break),
                0x10 => {
                    self.wait_for_product(bus);
                    self.set(rd, self.hi);
                }
                0x11 => self.hi = a,
                0x12 => {
                    self.wait_for_product(bus);
                    self.set(rd, self.lo);
                }
                0x13 => self.lo = a,
                0x18 => {
                    let product = (i64::from(a as i32) * i64::from(b as i32)) as u64;
                    (self.hi, self.lo) = ((product >> 32) as u32, product as u32);
                    self.product_ready = *bus.clock() + 1 + multiply_cycles(a, true);
                }
                0x19 => {
                    let product = u64::from(a) * u64::from(b);
                    (self.hi, self.lo) = ((product >> 32) as u32, product as u32);
                    self.product_ready = *bus.clock() + 1 + multiply_cycles(a, false);
                }
                0x1A => {
                    (self.lo, self.hi) = divide_signed(a, b);
                    self.product_ready = *bus.clock() + 1 + DIVIDE_CYCLES;
                }
                0x1B => {
                    (self.lo, self.hi) = divide_unsigned(a, b);
                    self.product_ready = *bus.clock() + 1 + DIVIDE_CYCLES;
                }
                0x20 => checked!(rd, (a as i32).checked_add(b as i32)),
                0x21 => self.set(rd, a.wrapping_add(b)),
                0x22 => checked!(rd, (a as i32).checked_sub(b as i32)),
                0x23 => self.set(rd, a.wrapping_sub(b)),
                0x24 => self.set(rd, a & b),
                0x25 => self.set(rd, a | b),
                0x26 => self.set(rd, a ^ b),
                0x27 => self.set(rd, !(a | b)),
                0x2A => self.set(rd, u32::from((a as i32) < b as i32)),
                0x2B => self.set(rd, u32::from(a < b)),
                _ => except!(Exception::Reserved),
            },
            // BLTZ, BGEZ and those with a link, by bit 16 and bits 17 to 20.
            0x01 => {
                let taken = ((a as i32) < 0) != (rt & 1 != 0);
                if rt & 0x1E == 0x10 {
                    self.set(31, self.next_pc);
                }
                self.branch(taken, self.pc.wrapping_add(imm << 2));
            }
            0x02 => self.branch(true, self.pc & 0xF000_0000 | (op & 0x3FF_FFFF) << 2),
            0x03 => {
                self.set(31, self.next_pc);
                self.branch(true, self.pc & 0xF000_0000 | (op & 0x3FF_FFFF) << 2);
            }
            0x04 => self.branch(a == b, self.pc.wrapping_add(imm << 2)),
            0x05 => self.branch(a != b, self.pc.wrapping_add(imm << 2)),
            0x06 => self.branch(a as i32 <= 0, self.pc.wrapping_add(imm << 2)),
            0x07 => self.branch(a as i32 > 0, self.pc.wrapping_add(imm << 2)),
            0x08 => checked!(rt, (a as i32).checked_add(imm as i32)),
            0x09 => self.set(rt, a.wrapping_add(imm)),
            0x0A => self.set(rt, u32::from((a as i32) < imm as i32)),
            0x0B => self.set(rt, u32::from(a < imm)),
            0x0C => self.set(rt, a & zero_imm),
            0x0D => self.set(rt, a | zero_imm),
            0x0E => self.set(rt, a ^ zero_imm),
            0x0F => self.set(rt, zero_imm << 16),
            0x10 => match rs {
                0x00 => {
                    let v = match rd {
                        3 => self.cop0.debug[0],
                        5 => self.cop0.debug[1],
                        6 => self.cop0.tar,
                        7 => self.cop0.debug[2],
                        8 => self.cop0.bad_vaddr,
                        9 => self.cop0.debug[3],
                        11 => self.cop0.debug[4],
                        12 => self.cop0.sr,
                        13 => self.cop0.cause | if bus.irq() { CAUSE_IRQ } else { 0 },
                        14 => self.cop0.epc,
                        15 => 2,
                        16.. => 0x20,
                        _ => except!(Exception::Reserved),
                    };
                    self.load(rt, v, before);
                }
                0x04 => match rd {
                    3 => self.cop0.debug[0] = b,
                    5 => self.cop0.debug[1] = b,
                    7 => self.cop0.debug[2] = b & 0xFF80_F03F,
                    9 => self.cop0.debug[3] = b,
                    11 => self.cop0.debug[4] = b,
                    12 => {
                        self.hold = 1;
                        self.cop0.sr = b & sr::WRITABLE;
                        bus.isolate(b & sr::ISC != 0);
                    }
                    13 => self.cop0.cause = self.cop0.cause & !CAUSE_SOFTWARE | b & CAUSE_SOFTWARE,
                    _ => {}
                },
                // RFE; other commands do nothing, but the TLB's, which there is none of.
                0x10..=0x1F => match op & 0x3F {
                    0x10 => self.cop0.sr = self.cop0.sr & !0xF | self.cop0.sr >> 2 & 0xF,
                    0x01 | 0x02 | 0x06 | 0x08 => except!(Exception::Reserved),
                    _ => {}
                },
                _ => except!(Exception::Reserved),
            },
            0x12 => {
                usable!(2);
                match rs {
                    0x00 => {
                        self.wait_for_gte(bus);
                        self.load(rt, self.gte.read_data(rd), before);
                    }
                    0x02 => {
                        self.wait_for_gte(bus);
                        self.load(rt, self.gte.read_control(rd), before);
                    }
                    0x04 => self.gte.write_data(rd, b),
                    0x06 => self.gte.write_control(rd, b),
                    // A branch on a flag that is never set.
                    0x08 => self.branch(rt & 1 == 0, self.pc.wrapping_add(imm << 2)),
                    0x10.. => {
                        self.wait_for_gte(bus);
                        self.gte_ready = *bus.clock() + gte::cycles(op);
                        self.gte.command(op & 0x1FF_FFFF);
                    }
                    _ => {}
                }
            }
            // There are no coprocessors 1 and 3, but an instruction for one that is enabled does
            // nothing.
            0x11 => usable!(1),
            0x13 => usable!(3),
            0x20 => {
                let addr = address!(Size::Byte, Exception::AddressLoad);
                let v = read!(addr, Size::Byte);
                self.load(rt, v as i8 as u32, before);
            }
            0x21 => {
                let addr = address!(Size::Half, Exception::AddressLoad);
                let v = read!(addr, Size::Half);
                self.load(rt, v as i16 as u32, before);
            }
            0x22 | 0x26 => {
                let (addr, right) = (a.wrapping_add(imm), op >> 26 == 0x26);
                look!(if right { addr } else { addr & !3 }, Exception::AddressLoad);
                let Ok(v) = bus.read_side(addr, right) else { except!(Exception::BusData, 0) };
                let old = self.r[rt];
                self.load(rt, merge_load(old, v, addr, right), before);
            }
            0x23 => {
                let addr = address!(Size::Word, Exception::AddressLoad);
                let v = read!(addr, Size::Word);
                self.load(rt, v, before);
            }
            0x24 => {
                let addr = address!(Size::Byte, Exception::AddressLoad);
                let v = read!(addr, Size::Byte);
                self.load(rt, v, before);
            }
            0x25 => {
                let addr = address!(Size::Half, Exception::AddressLoad);
                let v = read!(addr, Size::Half);
                self.load(rt, v, before);
            }
            0x28 => {
                let addr = address!(Size::Byte, Exception::AddressStore);
                write!(addr, Size::Byte, b);
            }
            0x29 => {
                let addr = address!(Size::Half, Exception::AddressStore);
                write!(addr, Size::Half, b);
            }
            0x2A | 0x2E => {
                let (addr, right) = (a.wrapping_add(imm), op >> 26 == 0x2E);
                look!(if right { addr } else { addr & !3 }, Exception::AddressStore);
                if bus.write_side(addr, right, b).is_err() {
                    except!(Exception::BusData, 0)
                }
            }
            0x2B => {
                let addr = address!(Size::Word, Exception::AddressStore);
                write!(addr, Size::Word, b);
            }
            0x32 => {
                usable!(2);
                let addr = address!(Size::Word, Exception::AddressLoad);
                let v = read!(addr, Size::Word);
                self.gte.write_data(rt, v);
            }
            0x3A => {
                usable!(2);
                let addr = address!(Size::Word, Exception::AddressStore);
                self.wait_for_gte(bus);
                write!(addr, Size::Word, self.gte.read_data(rt));
            }
            // Loads into and stores from the coprocessors that have no registers to load.
            n @ (0x30 | 0x31 | 0x33) => {
                usable!(n & 3);
                let addr = address!(Size::Word, Exception::AddressLoad);
                read!(addr, Size::Word);
            }
            n @ (0x38 | 0x39 | 0x3B) => {
                usable!(n & 3);
                let addr = address!(Size::Word, Exception::AddressStore);
                write!(addr, Size::Word, 0);
            }
            _ => {
                if !bus.trap(self, op) {
                    except!(Exception::Reserved)
                }
            }
        }
    }

    #[inline(always)]
    fn wait_for_product<B: Bus>(&mut self, bus: &mut B) {
        let clock = bus.clock();
        *clock = self.product_ready.max(*clock);
    }

    #[inline(always)]
    fn wait_for_gte<B: Bus>(&mut self, bus: &mut B) {
        let clock = bus.clock();
        if self.gte_ready > *clock {
            // Having to wait takes a cycle more than what the GTE still needs.
            *clock = self.gte_ready + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_factors_multiply_sooner() {
        let times = |signed| {
            [0, 0x7FF, 0x800, 0xF_FFFF, 0x10_0000, 0x8000_0000, 0xFFF0_0000, 0xFFFF_F7FF, 0xFFFF_F800]
                .map(|v| multiply_cycles(v, signed))
        };
        assert_eq!(times(true), [6, 6, 9, 9, 13, 13, 9, 9, 6]);
        assert_eq!(times(false), [6, 6, 9, 9, 13, 13, 13, 13, 13]);
    }
}
