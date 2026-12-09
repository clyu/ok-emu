//! The instructions of the 65816.

use super::flags::{C, D, I, M, N, V, X, Z};
use super::{Bus, Cpu, vectors};

/// Addressing modes of operands in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Imm,
    Abs,
    AbsX,
    AbsY,
    Long,
    LongX,
    Dp,
    DpX,
    DpY,
    /// (dp)
    DpInd,
    /// [dp]
    DpIndLong,
    /// (dp,X)
    DpXInd,
    /// (dp),Y
    DpIndY,
    /// [dp],Y
    DpIndLongY,
    /// sr,S
    Sr,
    /// (sr,S),Y
    SrIndY,
}

/// What an instruction does to its operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    Modify,
}

/// Where the two bytes of an operand lie: the second one wraps in bank 0 for the direct page
/// and stack modes, and runs on into the next bank for the others.
#[derive(Debug, Clone, Copy)]
struct Loc {
    lo: u32,
    hi: u32,
}

impl Loc {
    fn long(addr: u32) -> Self {
        Self { lo: addr & 0xFF_FFFF, hi: (addr + 1) & 0xFF_FFFF }
    }
}

/// The ALU operations of the instructions with the most addressing modes (opcode bits 5-7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Alu {
    Ora,
    And,
    Eor,
    Adc,
    Sta,
    Lda,
    Cmp,
    Sbc,
}

impl Cpu {
    /// Run the instruction `op`, whose opcode has been fetched. Gives I as the poll of the
    /// interrupts in its last cycle sees it: I as the instruction leaves it, but for those that
    /// change I in that cycle, after the poll (CLI, SEI, REP, SEP and PLP), which give it as it
    /// was.
    pub(super) fn execute(&mut self, bus: &mut impl Bus, op: u8) -> bool {
        // The eight ALU instructions in their fifteen modes.
        if let Some(mode) = alu_mode(op)
            && op != 0x89
        {
            let alu =
                [Alu::Ora, Alu::And, Alu::Eor, Alu::Adc, Alu::Sta, Alu::Lda, Alu::Cmp, Alu::Sbc][usize::from(op >> 5)];
            let wide = !self.m8();
            if alu == Alu::Sta {
                self.store(bus, mode, wide, self.a);
            } else {
                let v = self.load(bus, mode, wide);
                self.alu(alu, v, wide);
            }
            return self.flag(I);
        }
        match op {
            // ---------------------------------------------------------- read-modify-write
            0x06 => self.modify(bus, Mode::Dp, Self::asl),
            0x0E => self.modify(bus, Mode::Abs, Self::asl),
            0x16 => self.modify(bus, Mode::DpX, Self::asl),
            0x1E => self.modify(bus, Mode::AbsX, Self::asl),
            0x26 => self.modify(bus, Mode::Dp, Self::rol),
            0x2E => self.modify(bus, Mode::Abs, Self::rol),
            0x36 => self.modify(bus, Mode::DpX, Self::rol),
            0x3E => self.modify(bus, Mode::AbsX, Self::rol),
            0x46 => self.modify(bus, Mode::Dp, Self::lsr),
            0x4E => self.modify(bus, Mode::Abs, Self::lsr),
            0x56 => self.modify(bus, Mode::DpX, Self::lsr),
            0x5E => self.modify(bus, Mode::AbsX, Self::lsr),
            0x66 => self.modify(bus, Mode::Dp, Self::ror),
            0x6E => self.modify(bus, Mode::Abs, Self::ror),
            0x76 => self.modify(bus, Mode::DpX, Self::ror),
            0x7E => self.modify(bus, Mode::AbsX, Self::ror),
            0xC6 => self.modify(bus, Mode::Dp, Self::dec),
            0xCE => self.modify(bus, Mode::Abs, Self::dec),
            0xD6 => self.modify(bus, Mode::DpX, Self::dec),
            0xDE => self.modify(bus, Mode::AbsX, Self::dec),
            0xE6 => self.modify(bus, Mode::Dp, Self::inc),
            0xEE => self.modify(bus, Mode::Abs, Self::inc),
            0xF6 => self.modify(bus, Mode::DpX, Self::inc),
            0xFE => self.modify(bus, Mode::AbsX, Self::inc),
            0x04 => self.modify(bus, Mode::Dp, Self::tsb),
            0x0C => self.modify(bus, Mode::Abs, Self::tsb),
            0x14 => self.modify(bus, Mode::Dp, Self::trb),
            0x1C => self.modify(bus, Mode::Abs, Self::trb),
            0x0A => self.accumulator(bus, Self::asl),
            0x2A => self.accumulator(bus, Self::rol),
            0x4A => self.accumulator(bus, Self::lsr),
            0x6A => self.accumulator(bus, Self::ror),
            0x1A => self.accumulator(bus, Self::inc),
            0x3A => self.accumulator(bus, Self::dec),

            // ---------------------------------------------------------- BIT
            0x89 => {
                let wide = !self.m8();
                let v = self.load(bus, Mode::Imm, wide);
                self.set_flag(Z, self.a & v & mask(wide) == 0);
            }
            0x24 => self.bit(bus, Mode::Dp),
            0x2C => self.bit(bus, Mode::Abs),
            0x34 => self.bit(bus, Mode::DpX),
            0x3C => self.bit(bus, Mode::AbsX),

            // ---------------------------------------------------------- index registers
            0xA2 => self.ldx(bus, Mode::Imm),
            0xA6 => self.ldx(bus, Mode::Dp),
            0xAE => self.ldx(bus, Mode::Abs),
            0xB6 => self.ldx(bus, Mode::DpY),
            0xBE => self.ldx(bus, Mode::AbsY),
            0xA0 => self.ldy(bus, Mode::Imm),
            0xA4 => self.ldy(bus, Mode::Dp),
            0xAC => self.ldy(bus, Mode::Abs),
            0xB4 => self.ldy(bus, Mode::DpX),
            0xBC => self.ldy(bus, Mode::AbsX),
            0x86 => self.store(bus, Mode::Dp, !self.x8(), self.x),
            0x8E => self.store(bus, Mode::Abs, !self.x8(), self.x),
            0x96 => self.store(bus, Mode::DpY, !self.x8(), self.x),
            0x84 => self.store(bus, Mode::Dp, !self.x8(), self.y),
            0x8C => self.store(bus, Mode::Abs, !self.x8(), self.y),
            0x94 => self.store(bus, Mode::DpX, !self.x8(), self.y),
            0xE0 => self.compare_index(bus, Mode::Imm, self.x),
            0xE4 => self.compare_index(bus, Mode::Dp, self.x),
            0xEC => self.compare_index(bus, Mode::Abs, self.x),
            0xC0 => self.compare_index(bus, Mode::Imm, self.y),
            0xC4 => self.compare_index(bus, Mode::Dp, self.y),
            0xCC => self.compare_index(bus, Mode::Abs, self.y),
            0x64 => self.store(bus, Mode::Dp, !self.m8(), 0),
            0x74 => self.store(bus, Mode::DpX, !self.m8(), 0),
            0x9C => self.store(bus, Mode::Abs, !self.m8(), 0),
            0x9E => self.store(bus, Mode::AbsX, !self.m8(), 0),
            0xE8 => self.implied(bus, |c| c.set_x(c.x.wrapping_add(1)), |c| (c.x, !c.x8())),
            0xC8 => self.implied(bus, |c| c.set_y(c.y.wrapping_add(1)), |c| (c.y, !c.x8())),
            0xCA => self.implied(bus, |c| c.set_x(c.x.wrapping_sub(1)), |c| (c.x, !c.x8())),
            0x88 => self.implied(bus, |c| c.set_y(c.y.wrapping_sub(1)), |c| (c.y, !c.x8())),

            // ---------------------------------------------------------- transfers
            0xAA => self.implied(bus, |c| c.set_x(c.a), |c| (c.x, !c.x8())),
            0xA8 => self.implied(bus, |c| c.set_y(c.a), |c| (c.y, !c.x8())),
            0x8A => self.implied(bus, |c| c.set_a(c.x), |c| (c.a, !c.m8())),
            0x98 => self.implied(bus, |c| c.set_a(c.y), |c| (c.a, !c.m8())),
            0x9B => self.implied(bus, |c| c.set_y(c.x), |c| (c.y, !c.x8())),
            0xBB => self.implied(bus, |c| c.set_x(c.y), |c| (c.x, !c.x8())),
            0xBA => self.implied(bus, |c| c.set_x(c.s), |c| (c.x, !c.x8())),
            0x9A => {
                self.last_of_two(bus);
                self.s = if self.e { 0x0100 | (self.x & 0xFF) } else { self.x };
            }
            0x1B => {
                self.last_of_two(bus);
                self.s = if self.e { 0x0100 | (self.a & 0xFF) } else { self.a };
            }
            0x3B => self.implied(bus, |c| c.a = c.s, |c| (c.a, true)),
            0x5B => self.implied(bus, |c| c.d = c.a, |c| (c.d, true)),
            0x7B => self.implied(bus, |c| c.a = c.d, |c| (c.a, true)),
            0xEB => {
                bus.idle();
                bus.idle();
                self.a = self.a.swap_bytes();
                self.nz8(self.a as u8);
            }
            0xFB => {
                self.last_of_two(bus);
                let carry = self.flag(C);
                self.set_flag(C, self.e);
                self.e = carry;
                if self.e {
                    self.p |= M | X;
                }
                self.fix_modes();
            }

            // ---------------------------------------------------------- flags
            0x18 => self.flag_op(bus, C, false),
            0x38 => self.flag_op(bus, C, true),
            0x58 | 0x78 => {
                // An IRQ that is up at CLI waits for the instruction after it; one up at SEI
                // comes after it all the same.
                let masked = self.flag(I);
                self.flag_op(bus, I, op == 0x78);
                return masked;
            }
            0xB8 => self.flag_op(bus, V, false),
            0xD8 => self.flag_op(bus, D, false),
            0xF8 => self.flag_op(bus, D, true),
            0xC2 | 0xE2 => {
                let masked = self.flag(I);
                let v = self.fetch(bus);
                bus.idle();
                if op == 0xC2 {
                    self.p &= !v;
                } else {
                    self.p |= v;
                }
                self.fix_modes();
                return masked;
            }

            // ---------------------------------------------------------- stack
            0x48 => self.push_reg(bus, self.a, !self.m8()),
            0xDA => self.push_reg(bus, self.x, !self.x8()),
            0x5A => self.push_reg(bus, self.y, !self.x8()),
            0x08 => self.push_reg(bus, u16::from(self.p), false),
            0x8B => self.push_reg(bus, u16::from(self.db), false),
            0x4B => self.push_reg(bus, u16::from(self.pb), false),
            0x0B => {
                bus.idle();
                self.push_new(bus, (self.d >> 8) as u8);
                self.push_new(bus, self.d as u8);
                self.end_new_stack();
            }
            0x68 => {
                let v = self.pull_reg(bus, !self.m8());
                self.set_a(v);
                self.nz(v, !self.m8());
            }
            0xFA => {
                let v = self.pull_reg(bus, !self.x8());
                self.set_x(v);
                self.nz(v, !self.x8());
            }
            0x7A => {
                let v = self.pull_reg(bus, !self.x8());
                self.set_y(v);
                self.nz(v, !self.x8());
            }
            0x28 => {
                let masked = self.flag(I);
                let v = self.pull_reg(bus, false);
                self.set_p(v as u8);
                return masked;
            }
            0xAB => {
                bus.idle();
                bus.idle();
                self.db = self.pull_new(bus);
                self.end_new_stack();
                self.nz8(self.db);
            }
            0x2B => {
                bus.idle();
                bus.idle();
                let lo = self.pull_new(bus);
                let hi = self.pull_new(bus);
                self.end_new_stack();
                self.d = u16::from_le_bytes([lo, hi]);
                self.nz16(self.d);
            }
            0xF4 => {
                let v = self.fetch16(bus);
                self.push_new(bus, (v >> 8) as u8);
                self.push_new(bus, v as u8);
                self.end_new_stack();
            }
            0xD4 => {
                let offset = u16::from(self.fetch(bus));
                self.direct_penalty(bus);
                // A 65816 instruction: its pointer does not wrap in the page.
                let lo = bus.read(self.direct_long(offset));
                let hi = bus.read(self.direct_long(offset.wrapping_add(1)));
                self.push_new(bus, hi);
                self.push_new(bus, lo);
                self.end_new_stack();
            }
            0x62 => {
                let offset = self.fetch16(bus);
                bus.idle();
                let v = self.pc.wrapping_add(offset);
                self.push_new(bus, (v >> 8) as u8);
                self.push_new(bus, v as u8);
                self.end_new_stack();
            }

            // ---------------------------------------------------------- branches
            0x10 => self.branch(bus, !self.flag(N)),
            0x30 => self.branch(bus, self.flag(N)),
            0x50 => self.branch(bus, !self.flag(V)),
            0x70 => self.branch(bus, self.flag(V)),
            0x90 => self.branch(bus, !self.flag(C)),
            0xB0 => self.branch(bus, self.flag(C)),
            0xD0 => self.branch(bus, !self.flag(Z)),
            0xF0 => self.branch(bus, self.flag(Z)),
            0x80 => self.branch(bus, true),
            0x82 => {
                let offset = self.fetch16(bus);
                bus.idle();
                self.pc = self.pc.wrapping_add(offset);
            }

            // ---------------------------------------------------------- jumps and calls
            0x4C => self.pc = self.fetch16(bus),
            0x5C => {
                let target = self.fetch16(bus);
                self.pb = self.fetch(bus);
                self.pc = target;
            }
            0x6C => {
                let ptr = self.fetch16(bus);
                let lo = bus.read(u32::from(ptr));
                let hi = bus.read(u32::from(ptr.wrapping_add(1)));
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            0x7C => {
                let ptr = self.fetch16(bus).wrapping_add(self.x);
                bus.idle();
                let bank = u32::from(self.pb) << 16;
                let lo = bus.read(bank | u32::from(ptr));
                let hi = bus.read(bank | u32::from(ptr.wrapping_add(1)));
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            0xDC => {
                let ptr = self.fetch16(bus);
                let lo = bus.read(u32::from(ptr));
                let hi = bus.read(u32::from(ptr.wrapping_add(1)));
                self.pb = bus.read(u32::from(ptr.wrapping_add(2)));
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            0x20 => {
                let target = self.fetch16(bus);
                bus.idle();
                let ret = self.pc.wrapping_sub(1);
                self.push(bus, (ret >> 8) as u8);
                self.push(bus, ret as u8);
                self.pc = target;
            }
            0x22 => {
                let target = self.fetch16(bus);
                self.push_new(bus, self.pb);
                bus.idle();
                let bank = self.fetch(bus);
                let ret = self.pc.wrapping_sub(1);
                self.push_new(bus, (ret >> 8) as u8);
                self.push_new(bus, ret as u8);
                self.end_new_stack();
                self.pb = bank;
                self.pc = target;
            }
            0xFC => {
                let lo = self.fetch(bus);
                self.push_new(bus, (self.pc >> 8) as u8);
                self.push_new(bus, self.pc as u8);
                let hi = self.fetch(bus);
                bus.idle();
                let ptr = u16::from_le_bytes([lo, hi]).wrapping_add(self.x);
                let bank = u32::from(self.pb) << 16;
                let lo = bus.read(bank | u32::from(ptr));
                let hi = bus.read(bank | u32::from(ptr.wrapping_add(1)));
                self.end_new_stack();
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            0x60 => {
                bus.idle();
                bus.idle();
                let lo = self.pull(bus);
                let hi = self.pull(bus);
                bus.idle();
                self.pc = u16::from_le_bytes([lo, hi]).wrapping_add(1);
            }
            0x6B => {
                bus.idle();
                bus.idle();
                let lo = self.pull_new(bus);
                let hi = self.pull_new(bus);
                self.pb = self.pull_new(bus);
                self.end_new_stack();
                self.pc = u16::from_le_bytes([lo, hi]).wrapping_add(1);
            }
            0x40 => {
                bus.idle();
                bus.idle();
                let p = self.pull(bus);
                self.set_p(p);
                let lo = self.pull(bus);
                let hi = self.pull(bus);
                if !self.e {
                    self.pb = self.pull(bus);
                }
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            0x00 | 0x02 => {
                // The signature byte after the opcode.
                self.fetch(bus);
                if !self.e {
                    self.push(bus, self.pb);
                }
                self.push(bus, (self.pc >> 8) as u8);
                self.push(bus, self.pc as u8);
                self.push(bus, self.p);
                let vector = match (op, self.e) {
                    (0x00, false) => vectors::BRK_NATIVE,
                    (0x00, true) => vectors::IRQ_EMULATION,
                    (_, false) => vectors::COP_NATIVE,
                    (_, true) => vectors::COP_EMULATION,
                };
                self.enter(bus, vector);
            }

            // ---------------------------------------------------------- block moves
            0x54 | 0x44 => {
                let dst = self.fetch(bus);
                let src = self.fetch(bus);
                self.db = dst;
                let v = bus.read(u32::from(src) << 16 | u32::from(self.x));
                bus.write(u32::from(dst) << 16 | u32::from(self.y), v);
                bus.idle();
                let step = if op == 0x54 { 1 } else { 0xFFFF };
                self.set_x(self.x.wrapping_add(step));
                self.set_y(self.y.wrapping_add(step));
                bus.idle();
                // The instruction runs again for every byte until C goes past zero.
                self.a = self.a.wrapping_sub(1);
                if self.a != 0xFFFF {
                    self.pc = self.pc.wrapping_sub(3);
                }
            }

            // ---------------------------------------------------------- the rest
            0xEA => self.last_of_two(bus),
            // WDM: a two-byte no-op that reads its second byte as an operand, in a cycle as
            // long as the read (in slow memory, 2 master cycles more than NOP's second).
            0x42 => {
                self.fetch(bus);
            }
            0xDB => {
                bus.idle();
                bus.idle();
                self.stopped = true;
            }
            0xCB => {
                bus.idle();
                bus.idle();
                self.waiting = true;
            }
            _ => unreachable!("opcode ${op:02X} has no arm"),
        }
        self.flag(I)
    }

    // ------------------------------------------------------------------ operands

    /// The address of the operand of `mode`, with the cycles of computing it.
    fn operand(&mut self, bus: &mut impl Bus, mode: Mode, access: Access) -> Loc {
        let db = u32::from(self.db) << 16;
        // Indexed modes take a cycle more to add the index, unless a read with 8-bit index
        // registers stays in the page.
        let indexed = |c: &Self, bus: &mut dyn FnMut(), base: u32, index: u16| -> Loc {
            let addr = (base + u32::from(index)) & 0xFF_FFFF;
            if access != Access::Read || !c.x8() || (base ^ addr) & 0xFF_FF00 != 0 {
                bus();
            }
            Loc::long(addr)
        };
        match mode {
            Mode::Imm => unreachable!("immediate operands are fetched"),
            Mode::Abs => Loc::long(db | u32::from(self.fetch16(bus))),
            Mode::AbsX | Mode::AbsY => {
                let base = db | u32::from(self.fetch16(bus));
                let index = if mode == Mode::AbsX { self.x } else { self.y };
                indexed(self, &mut || bus.idle(), base, index)
            }
            Mode::Long | Mode::LongX => {
                let lo = self.fetch16(bus);
                let addr = u32::from(self.fetch(bus)) << 16 | u32::from(lo);
                Loc::long(if mode == Mode::LongX { addr + u32::from(self.x) } else { addr })
            }
            Mode::Dp | Mode::DpX | Mode::DpY => {
                let mut offset = u16::from(self.fetch(bus));
                self.direct_penalty(bus);
                if mode != Mode::Dp {
                    bus.idle();
                    offset = offset.wrapping_add(if mode == Mode::DpX { self.x } else { self.y });
                }
                Loc { lo: self.direct(offset), hi: self.direct(offset.wrapping_add(1)) }
            }
            Mode::DpInd | Mode::DpIndY | Mode::DpXInd => {
                let mut offset = u16::from(self.fetch(bus));
                self.direct_penalty(bus);
                if mode == Mode::DpXInd {
                    bus.idle();
                    offset = offset.wrapping_add(self.x);
                }
                let at = self.direct(offset);
                // In emulation mode, (dp,X) takes the pointer's high byte from the next byte
                // of the page of its low byte's, even with D's low byte not zero (gilyon's
                // cputest, test $27).
                let next = if self.e && mode == Mode::DpXInd {
                    (at & 0xFF00) | (at + 1) & 0xFF
                } else {
                    self.direct(offset.wrapping_add(1))
                };
                let lo = bus.read(at);
                let hi = bus.read(next);
                let base = db | u32::from(u16::from_le_bytes([lo, hi]));
                if mode == Mode::DpIndY { indexed(self, &mut || bus.idle(), base, self.y) } else { Loc::long(base) }
            }
            Mode::DpIndLong | Mode::DpIndLongY => {
                let offset = u16::from(self.fetch(bus));
                self.direct_penalty(bus);
                let lo = bus.read(self.direct_long(offset));
                let hi = bus.read(self.direct_long(offset.wrapping_add(1)));
                let bank = bus.read(self.direct_long(offset.wrapping_add(2)));
                let addr = u32::from_le_bytes([lo, hi, bank, 0]);
                Loc::long(if mode == Mode::DpIndLongY { addr + u32::from(self.y) } else { addr })
            }
            Mode::Sr => {
                let offset = u16::from(self.fetch(bus));
                bus.idle();
                let at = self.s.wrapping_add(offset);
                Loc { lo: u32::from(at), hi: u32::from(at.wrapping_add(1)) }
            }
            Mode::SrIndY => {
                let offset = u16::from(self.fetch(bus));
                bus.idle();
                let at = self.s.wrapping_add(offset);
                let lo = bus.read(u32::from(at));
                let hi = bus.read(u32::from(at.wrapping_add(1)));
                bus.idle();
                Loc::long((db | u32::from(u16::from_le_bytes([lo, hi]))) + u32::from(self.y))
            }
        }
    }

    /// Read an operand of 8 or 16 bits.
    fn load(&mut self, bus: &mut impl Bus, mode: Mode, wide: bool) -> u16 {
        if mode == Mode::Imm {
            return if wide { self.fetch16(bus) } else { u16::from(self.fetch(bus)) };
        }
        let loc = self.operand(bus, mode, Access::Read);
        let lo = u16::from(bus.read(loc.lo));
        if wide { lo | u16::from(bus.read(loc.hi)) << 8 } else { lo }
    }

    /// Write an operand of 8 or 16 bits, the low byte first.
    fn store(&mut self, bus: &mut impl Bus, mode: Mode, wide: bool, v: u16) {
        let loc = self.operand(bus, mode, Access::Write);
        bus.write(loc.lo, v as u8);
        if wide {
            bus.write(loc.hi, (v >> 8) as u8);
        }
    }

    /// Read, modify (a cycle) and write back an operand as wide as the accumulator, the high
    /// byte first.
    fn modify(&mut self, bus: &mut impl Bus, mode: Mode, f: fn(&mut Self, u16, bool) -> u16) {
        let wide = !self.m8();
        let loc = self.operand(bus, mode, Access::Modify);
        let mut v = u16::from(bus.read(loc.lo));
        if wide {
            v |= u16::from(bus.read(loc.hi)) << 8;
        }
        bus.idle();
        let v = f(self, v, wide);
        if wide {
            bus.write(loc.hi, (v >> 8) as u8);
        }
        bus.write(loc.lo, v as u8);
    }

    /// A shift, rotate, increment or decrement of the accumulator.
    fn accumulator(&mut self, bus: &mut impl Bus, f: fn(&mut Self, u16, bool) -> u16) {
        self.last_of_two(bus);
        let wide = !self.m8();
        let v = f(self, self.a & mask(wide), wide);
        self.set_a(v);
    }

    /// A two-cycle instruction that changes a register, then sets N and Z of the value that
    /// `result` gives, as wide as it says.
    fn implied(&mut self, bus: &mut impl Bus, f: fn(&mut Self), result: fn(&Self) -> (u16, bool)) {
        self.last_of_two(bus);
        f(self);
        let (v, wide) = result(self);
        self.nz(v, wide);
    }

    fn flag_op(&mut self, bus: &mut impl Bus, flag: u8, on: bool) {
        self.last_of_two(bus);
        self.set_flag(flag, on);
    }

    /// The second and last cycle of an instruction of one byte and two cycles (the implied
    /// ones, and those of the accumulator): an internal cycle, unless the poll at its start
    /// finds an interrupt that the processor takes after the instruction, with I as it is
    /// before the cycle (CLI and SEI change it after the poll). Then the processor reads the
    /// byte after the opcode, which the interrupt's first cycle reads again: a 65816 with an
    /// IRQ asserted during TXY's opcode fetch puts a valid address on the bus in TXY's second
    /// cycle, and the S-CPU gives the read the time of its address and the read's effects
    /// (CLC run from $217F, where the S-SMP's port reads $18, before an IRQ reads WMDATA at
    /// $2180 twice: test 5 of jonasquinn's test_irqb). XBA, of two internal cycles, keeps
    /// them both.
    fn last_of_two(&mut self, bus: &mut impl Bus) {
        if bus.peek_interrupt().and_then(|i| Self::takes(i, self.flag(I))).is_some() {
            bus.read(self.pc24());
        } else {
            bus.idle();
        }
    }

    fn push_reg(&mut self, bus: &mut impl Bus, v: u16, wide: bool) {
        bus.idle();
        if wide {
            self.push(bus, (v >> 8) as u8);
        }
        self.push(bus, v as u8);
    }

    fn pull_reg(&mut self, bus: &mut impl Bus, wide: bool) -> u16 {
        bus.idle();
        bus.idle();
        let lo = u16::from(self.pull(bus));
        if wide { lo | u16::from(self.pull(bus)) << 8 } else { lo }
    }

    fn branch(&mut self, bus: &mut impl Bus, taken: bool) {
        let offset = self.fetch(bus) as i8;
        if taken {
            bus.idle();
            let target = self.pc.wrapping_add_signed(i16::from(offset));
            // In emulation mode, as on the 6502, a cycle more to cross a page.
            if self.e && (target ^ self.pc) & 0xFF00 != 0 {
                bus.idle();
            }
            self.pc = target;
        }
    }

    fn bit(&mut self, bus: &mut impl Bus, mode: Mode) {
        let wide = !self.m8();
        let v = self.load(bus, mode, wide);
        let top = if wide { 0x8000 } else { 0x80 };
        self.set_flag(Z, self.a & v & mask(wide) == 0);
        self.set_flag(N, v & top != 0);
        self.set_flag(V, v & (top >> 1) != 0);
    }

    fn ldx(&mut self, bus: &mut impl Bus, mode: Mode) {
        let wide = !self.x8();
        let v = self.load(bus, mode, wide);
        self.x = v;
        self.nz(v, wide);
    }

    fn ldy(&mut self, bus: &mut impl Bus, mode: Mode) {
        let wide = !self.x8();
        let v = self.load(bus, mode, wide);
        self.y = v;
        self.nz(v, wide);
    }

    fn compare_index(&mut self, bus: &mut impl Bus, mode: Mode, reg: u16) {
        let wide = !self.x8();
        let v = self.load(bus, mode, wide);
        self.compare(reg, v, wide);
    }

    // ------------------------------------------------------------------ ALU

    fn alu(&mut self, alu: Alu, v: u16, wide: bool) {
        match alu {
            Alu::Ora => self.logic(self.a | v, wide),
            Alu::And => self.logic(self.a & v, wide),
            Alu::Eor => self.logic(self.a ^ v, wide),
            Alu::Adc if self.flag(D) => self.decimal(v, wide, adc_bcd_byte),
            Alu::Sbc if self.flag(D) => self.decimal(v, wide, sbc_bcd_byte),
            Alu::Adc => self.add_binary(v, wide),
            // In binary, A - v - (1 - C) is A + !v + C, in A, N, V, Z and C alike.
            Alu::Sbc => self.add_binary(!v, wide),
            Alu::Lda => {
                self.set_a(v);
                self.nz(v, wide);
            }
            Alu::Cmp => self.compare(self.a, v, wide),
            Alu::Sta => unreachable!("stores take no operand"),
        }
    }

    /// A + `v` + C in binary.
    #[inline]
    fn add_binary(&mut self, v: u16, wide: bool) {
        let m = u32::from(mask(wide));
        let (a, v) = (u32::from(self.a) & m, u32::from(v) & m);
        let sum = a + v + u32::from(self.p & C);
        let sign = (m + 1) >> 1;
        self.finish_arith((sum & m) as u16, (a ^ sum) & (v ^ sum) & sign != 0, sum > m, wide);
    }

    /// ADC or SBC in decimal mode, one byte at a time from the low one with the carry passed
    /// on: 16 bits are two 8-bit operations, with N and V from the high byte and Z from both
    /// (the "Decimal Mode" tutorial on 6502.org, Appendix C).
    #[cold]
    #[inline(never)]
    fn decimal(&mut self, v: u16, wide: bool, byte: fn(u8, u8, bool) -> BcdByte) {
        let low = byte(self.a as u8, v as u8, self.flag(C));
        if wide {
            let high = byte((self.a >> 8) as u8, (v >> 8) as u8, low.carry);
            self.finish_arith(u16::from_le_bytes([low.value, high.value]), high.overflow, high.carry, true);
        } else {
            self.finish_arith(u16::from(low.value), low.overflow, low.carry, false);
        }
    }

    /// Store the result of ADC or SBC, `r` being as wide as the accumulator, and set N, V, Z
    /// and C. With an 8-bit accumulator its high byte stays.
    #[inline]
    fn finish_arith(&mut self, r: u16, overflow: bool, carry: bool, wide: bool) {
        let n = (if wide { r >> 8 } else { r }) as u8 & N;
        let flags = n | (u8::from(overflow) * V) | (u8::from(r == 0) * Z) | (u8::from(carry) * C);
        self.p = (self.p & !(N | V | Z | C)) | flags;
        self.a = if wide { r } else { (self.a & 0xFF00) | r };
    }

    fn logic(&mut self, r: u16, wide: bool) {
        self.set_a(r);
        self.nz(r, wide);
    }

    fn compare(&mut self, reg: u16, v: u16, wide: bool) {
        let (reg, v) = (reg & mask(wide), v & mask(wide));
        self.set_flag(C, reg >= v);
        self.nz(reg.wrapping_sub(v), wide);
    }

    fn asl(&mut self, v: u16, wide: bool) -> u16 {
        let top = if wide { 0x8000 } else { 0x80 };
        self.set_flag(C, v & top != 0);
        let r = (v << 1) & mask(wide);
        self.nz(r, wide);
        r
    }

    fn lsr(&mut self, v: u16, wide: bool) -> u16 {
        self.set_flag(C, v & 1 != 0);
        let r = (v & mask(wide)) >> 1;
        self.nz(r, wide);
        r
    }

    fn rol(&mut self, v: u16, wide: bool) -> u16 {
        let top = if wide { 0x8000 } else { 0x80 };
        let r = ((v << 1) | u16::from(self.flag(C))) & mask(wide);
        self.set_flag(C, v & top != 0);
        self.nz(r, wide);
        r
    }

    fn ror(&mut self, v: u16, wide: bool) -> u16 {
        let top = if wide { 0x8000 } else { 0x80 };
        let r = ((v & mask(wide)) >> 1) | if self.flag(C) { top } else { 0 };
        self.set_flag(C, v & 1 != 0);
        self.nz(r, wide);
        r
    }

    fn inc(&mut self, v: u16, wide: bool) -> u16 {
        let r = v.wrapping_add(1) & mask(wide);
        self.nz(r, wide);
        r
    }

    fn dec(&mut self, v: u16, wide: bool) -> u16 {
        let r = v.wrapping_sub(1) & mask(wide);
        self.nz(r, wide);
        r
    }

    fn tsb(&mut self, v: u16, wide: bool) -> u16 {
        self.set_flag(Z, self.a & v & mask(wide) == 0);
        (v | self.a) & mask(wide)
    }

    fn trb(&mut self, v: u16, wide: bool) -> u16 {
        self.set_flag(Z, self.a & v & mask(wide) == 0);
        v & !self.a & mask(wide)
    }
}

fn mask(wide: bool) -> u16 {
    if wide { 0xFFFF } else { 0xFF }
}

/// What a decimal ADC or SBC makes of one byte.
struct BcdByte {
    value: u8,
    carry: bool,
    overflow: bool,
}

/// Decimal ADC of one byte, for valid and invalid BCD alike, after Appendix A of the "Decimal
/// Mode" tutorial on 6502.org: Seq. 1 for the value and C, Seq. 2 for V, which is taken before
/// the high digit's correction. (Seq. 2's signed range test is the usual test on the sign bits
/// of that sum.)
fn adc_bcd_byte(a: u8, b: u8, carry: bool) -> BcdByte {
    let (a, b) = (u16::from(a), u16::from(b));
    let mut low = (a & 0x0F) + (b & 0x0F) + u16::from(carry);
    if low >= 0x0A {
        low = ((low + 0x06) & 0x0F) + 0x10;
    }
    let mut sum = (a & 0xF0) + (b & 0xF0) + low;
    let overflow = (a ^ sum) & (b ^ sum) & 0x80 != 0;
    if sum >= 0xA0 {
        sum += 0x60;
    }
    BcdByte { value: sum as u8, carry: sum >= 0x100, overflow }
}

/// Decimal SBC of one byte, for valid and invalid BCD alike, after the same appendix: Seq. 3
/// for the value (the 65816's column), with C and V those of the binary subtraction.
fn sbc_bcd_byte(a: u8, b: u8, carry: bool) -> BcdByte {
    let (a, b, borrow) = (i16::from(a), i16::from(b), i16::from(!carry));
    let binary = a - b - borrow;
    let mut low = (a & 0x0F) - (b & 0x0F) - borrow;
    if low < 0 {
        low = ((low - 0x06) & 0x0F) - 0x10;
    }
    let mut r = (a & 0xF0) - (b & 0xF0) + low;
    if r < 0 {
        r -= 0x60;
    }
    BcdByte { value: r as u8, carry: binary >= 0, overflow: (a ^ b) & (a ^ binary) & 0x80 != 0 }
}

/// The mode of the ALU instructions (ORA, AND, EOR, ADC, STA, LDA, CMP, SBC) by the low five
/// bits of the opcode.
fn alu_mode(op: u8) -> Option<Mode> {
    Some(match op & 0x1F {
        0x01 => Mode::DpXInd,
        0x03 => Mode::Sr,
        0x05 => Mode::Dp,
        0x07 => Mode::DpIndLong,
        0x09 => Mode::Imm,
        0x0D => Mode::Abs,
        0x0F => Mode::Long,
        0x11 => Mode::DpIndY,
        0x12 => Mode::DpInd,
        0x13 => Mode::SrIndY,
        0x15 => Mode::DpX,
        0x17 => Mode::DpIndLongY,
        0x19 => Mode::AbsY,
        0x1D => Mode::AbsX,
        0x1F => Mode::LongX,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{Bus, Cpu, Interrupt};
    use super::I;

    /// Memory of a byte everywhere, with `requested` up from cycle `from` on (0 the first),
    /// noting the cycles as the processor makes them: the address of each read, none for the
    /// others.
    struct Requesting {
        byte: u8,
        requested: Interrupt,
        from: usize,
        cycles: Vec<Option<u32>>,
    }

    impl Bus for Requesting {
        fn read(&mut self, addr: u32) -> u8 {
            self.cycles.push(Some(addr));
            self.byte
        }

        fn write(&mut self, _: u32, _: u8) {
            self.cycles.push(None);
        }

        fn idle(&mut self) {
            self.cycles.push(None);
        }

        fn interrupt(&mut self) -> Option<Interrupt> {
            (self.cycles.len() > self.from).then_some(self.requested)
        }

        fn peek_interrupt(&self) -> Option<Interrupt> {
            (self.cycles.len() >= self.from).then_some(self.requested)
        }
    }

    /// The instructions of a byte and two cycles: the implied ones (CLC to XCE) and those of
    /// the accumulator.
    const ONE_BYTE: [u8; 31] = [
        0x18, 0x38, 0x58, 0x78, 0xB8, 0xD8, 0xF8, 0xCA, 0x88, 0xE8, 0xC8, 0xEA, 0xAA, 0xA8, 0x5B, 0x1B, 0x7B, 0x3B,
        0xBA, 0x8A, 0x9A, 0x9B, 0x98, 0xBB, 0xFB, 0x0A, 0x2A, 0x4A, 0x6A, 0x1A, 0x3A,
    ];

    /// The cycles of `op` at $12:8000 with P `p` and `requested` up from cycle `from`, and the
    /// interrupt to take after it.
    fn run(op: u8, p: u8, requested: Interrupt, from: usize) -> (Vec<Option<u32>>, Option<Interrupt>) {
        let mut bus = Requesting { byte: op, requested, from, cycles: Vec::new() };
        let mut cpu = Cpu { e: false, p, pb: 0x12, pc: 0x8000, ..Cpu::default() };
        cpu.step(&mut bus);
        (bus.cycles, cpu.pending)
    }

    #[test]
    fn an_interrupt_after_an_instruction_of_a_byte_and_two_cycles_has_it_read_the_next() {
        use Interrupt::{Irq, Nmi};
        let read = vec![Some(0x12_8000), Some(0x12_8001)];
        let internal = vec![Some(0x12_8000), None];
        for op in ONE_BYTE {
            assert_eq!(run(op, 0, Irq, 1), (read.clone(), Some(Irq)), "${op:02X}");
            assert_eq!(run(op, I, Nmi, 1), (read.clone(), Some(Nmi)), "${op:02X}: an NMI with I set");
            // I as the poll sees it, before CLI clears it and SEI sets it.
            assert_eq!(run(op, I, Irq, 1), (internal.clone(), None), "${op:02X}: an IRQ with I set");
            assert_eq!(run(op, 0, Irq, 2), (internal.clone(), None), "${op:02X}: requested after the poll");
        }
        let xba = vec![Some(0x12_8000), None, None];
        assert_eq!(run(0xEB, 0, Irq, 1), (xba.clone(), Some(Irq)), "XBA");
    }
}
