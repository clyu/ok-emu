//! The instructions of the SPC700.

use super::flags::{B, C, H, I, N, P, V, Z};
use super::{Cycles, Regs};

// The addressing modes and the ALU operations are inlined into `execute`, the operations
// passed to the modes as functions of their own types rather than as pointers, and the flags
// are set without branches. Called, and the operations through pointers, they mispredicted
// 4-8% more of games' branches, and took 0.9-2.0% more cycles for 0.1-0.4% fewer
// instructions.

/// An ALU operation on A (or another register) and an operand.
trait Alu: Fn(&mut Running, u8, u8) -> u8 {}
impl<F: Fn(&mut Running, u8, u8) -> u8> Alu for F {}
/// A shift, rotate, increment or decrement.
trait Unary: Fn(&mut Running, u8) -> u8 {}
impl<F: Fn(&mut Running, u8) -> u8> Unary for F {}

/// The registers while instructions run: a copy of [`Regs`] that belongs to the run's loop, which
/// has it in the host's registers and on its stack. Through a reference, every instruction
/// loaded the registers that it might use and stored those it changed.
///
/// The flags that most instructions set are apart from PSW, as what they follow from: a result
/// goes to N and Z whole, and only an instruction that tests one of them or takes PSW works it
/// out.
#[derive(Debug, Clone, Copy)]
pub(super) struct Running {
    a: u8,
    x: u8,
    y: u8,
    sp: u8,
    pub(super) pc: u16,
    /// N is its bit 7.
    n: u8,
    /// Z is set while it is 0.
    z: u8,
    c: bool,
    /// The address of the direct page, by P: $0000 or $0100.
    page: u16,
    /// V, B, H and I, in their places.
    flags: u8,
    pub(super) stopped: bool,
    /// The last instruction has jumped, perhaps back, or stopped the processor: few do, and only
    /// after those does the run's loop look at more than its cycles.
    pub(super) jumped: bool,
}

impl From<Regs> for Running {
    #[inline(always)]
    fn from(r: Regs) -> Self {
        let mut running = Self {
            a: r.a,
            x: r.x,
            y: r.y,
            sp: r.sp,
            pc: r.pc,
            n: 0,
            z: 0,
            c: false,
            page: 0,
            flags: 0,
            stopped: r.stopped,
            jumped: false,
        };
        running.set_psw(r.psw);
        running
    }
}

impl From<Running> for Regs {
    #[inline(always)]
    fn from(r: Running) -> Self {
        Self { a: r.a, x: r.x, y: r.y, sp: r.sp, psw: r.psw(), pc: r.pc, stopped: r.stopped }
    }
}

impl Running {
    #[inline(always)]
    fn psw(&self) -> u8 {
        let mut psw = self.flags;
        for f in [N, Z, C, P] {
            psw |= if self.flag(f) { f } else { 0 };
        }
        psw
    }

    #[inline(always)]
    fn set_psw(&mut self, psw: u8) {
        self.flags = psw & (V | B | H | I);
        for f in [N, Z, C, P] {
            self.set(f, psw & f != 0);
        }
    }

    /// One instruction. It and [`Running::execute`] are inlined into the loop of the instructions
    /// run whole, for these registers to be in the host's.
    #[inline(always)]
    pub(super) fn instruction(&mut self, bus: &mut impl Cycles) {
        self.jumped = false;
        let op = self.fetch(bus);
        self.execute(bus, op);
    }

    #[inline(always)]
    pub(super) fn fetch(&mut self, bus: &mut impl Cycles) -> u8 {
        let v = bus.read(self.pc);
        self.pc = self.pc.wrapping_add(1);
        v
    }

    #[inline(always)]
    fn fetch16(&mut self, bus: &mut impl Cycles) -> u16 {
        let lo = self.fetch(bus);
        u16::from(lo) | u16::from(self.fetch(bus)) << 8
    }

    /// The direct page address of `offset`: page 0, or page 1 with P set.
    #[inline(always)]
    fn dp(&self, offset: u8) -> u16 {
        self.page | u16::from(offset)
    }

    #[inline(always)]
    fn load(&mut self, bus: &mut impl Cycles, offset: u8) -> u8 {
        bus.read(self.dp(offset))
    }

    #[inline(always)]
    fn store(&mut self, bus: &mut impl Cycles, offset: u8, v: u8) {
        bus.write(self.dp(offset), v);
    }

    #[inline(always)]
    fn push(&mut self, bus: &mut impl Cycles, v: u8) {
        bus.write(0x0100 | u16::from(self.sp), v);
        self.sp = self.sp.wrapping_sub(1);
    }

    #[inline(always)]
    fn pull(&mut self, bus: &mut impl Cycles) -> u8 {
        self.sp = self.sp.wrapping_add(1);
        bus.read(0x0100 | u16::from(self.sp))
    }

    #[inline(always)]
    fn flag(&self, f: u8) -> bool {
        match f {
            N => self.n & 0x80 != 0,
            Z => self.z == 0,
            C => self.c,
            P => self.page != 0,
            _ => self.flags & f != 0,
        }
    }

    #[inline(always)]
    fn set(&mut self, f: u8, on: bool) {
        match f {
            N => self.n = u8::from(on) << 7,
            Z => self.z = u8::from(!on),
            C => self.c = on,
            P => self.page = u16::from(on) << 8,
            // Without a branch, which the flags' values would mispredict.
            _ => self.flags = self.flags & !f | if on { f } else { 0 },
        }
    }

    #[inline(always)]
    fn nz(&mut self, v: u8) {
        (self.n, self.z) = (v, v);
    }

    /// The dummy read of the byte after the opcode, which instructions without an operand
    /// make.
    #[inline(always)]
    fn dummy(&mut self, bus: &mut impl Cycles) {
        bus.read(self.pc);
    }

    /// Executes the instruction of opcode `op`, which has been fetched. Called rather than
    /// inlined into the run loop, each instruction also went through the call, the prologue
    /// and epilogue that saved and restored the host's registers, and the return: games took
    /// 0.9% more cycles in play on average, and up to 2.3%, for 1.7% more instructions.
    #[inline(always)]
    pub(super) fn execute(&mut self, bus: &mut impl Cycles, op: u8) {
        let r = *self;
        // Every opcode has an arm, and no guard, so that the jump to it has nothing to test first.
        match op {
            // ---------------------------------------------------------------- ALU group
            // The six ALU instructions of A, by the high nibble's upper bits, in their twelve
            // modes. An arm for each opcode, which `alu_mode` then has as a constant, reaches
            // the code of the instruction in one jump: tested for first and then told apart
            // by the operation and the mode, games took 0.5% more cycles in play on average,
            // and up to 2.0%, for 0.8% more instructions.
            0x04 => self.alu_mode(bus, 0x04, Self::or),
            0x05 => self.alu_mode(bus, 0x05, Self::or),
            0x06 => self.alu_mode(bus, 0x06, Self::or),
            0x07 => self.alu_mode(bus, 0x07, Self::or),
            0x08 => self.alu_mode(bus, 0x08, Self::or),
            0x09 => self.alu_mode(bus, 0x09, Self::or),
            0x14 => self.alu_mode(bus, 0x14, Self::or),
            0x15 => self.alu_mode(bus, 0x15, Self::or),
            0x16 => self.alu_mode(bus, 0x16, Self::or),
            0x17 => self.alu_mode(bus, 0x17, Self::or),
            0x18 => self.alu_mode(bus, 0x18, Self::or),
            0x19 => self.alu_mode(bus, 0x19, Self::or),
            0x24 => self.alu_mode(bus, 0x24, Self::and),
            0x25 => self.alu_mode(bus, 0x25, Self::and),
            0x26 => self.alu_mode(bus, 0x26, Self::and),
            0x27 => self.alu_mode(bus, 0x27, Self::and),
            0x28 => self.alu_mode(bus, 0x28, Self::and),
            0x29 => self.alu_mode(bus, 0x29, Self::and),
            0x34 => self.alu_mode(bus, 0x34, Self::and),
            0x35 => self.alu_mode(bus, 0x35, Self::and),
            0x36 => self.alu_mode(bus, 0x36, Self::and),
            0x37 => self.alu_mode(bus, 0x37, Self::and),
            0x38 => self.alu_mode(bus, 0x38, Self::and),
            0x39 => self.alu_mode(bus, 0x39, Self::and),
            0x44 => self.alu_mode(bus, 0x44, Self::eor),
            0x45 => self.alu_mode(bus, 0x45, Self::eor),
            0x46 => self.alu_mode(bus, 0x46, Self::eor),
            0x47 => self.alu_mode(bus, 0x47, Self::eor),
            0x48 => self.alu_mode(bus, 0x48, Self::eor),
            0x49 => self.alu_mode(bus, 0x49, Self::eor),
            0x54 => self.alu_mode(bus, 0x54, Self::eor),
            0x55 => self.alu_mode(bus, 0x55, Self::eor),
            0x56 => self.alu_mode(bus, 0x56, Self::eor),
            0x57 => self.alu_mode(bus, 0x57, Self::eor),
            0x58 => self.alu_mode(bus, 0x58, Self::eor),
            0x59 => self.alu_mode(bus, 0x59, Self::eor),
            0x64 => self.alu_mode(bus, 0x64, Self::cmp),
            0x65 => self.alu_mode(bus, 0x65, Self::cmp),
            0x66 => self.alu_mode(bus, 0x66, Self::cmp),
            0x67 => self.alu_mode(bus, 0x67, Self::cmp),
            0x68 => self.alu_mode(bus, 0x68, Self::cmp),
            0x69 => self.alu_mode(bus, 0x69, Self::cmp),
            0x74 => self.alu_mode(bus, 0x74, Self::cmp),
            0x75 => self.alu_mode(bus, 0x75, Self::cmp),
            0x76 => self.alu_mode(bus, 0x76, Self::cmp),
            0x77 => self.alu_mode(bus, 0x77, Self::cmp),
            0x78 => self.alu_mode(bus, 0x78, Self::cmp),
            0x79 => self.alu_mode(bus, 0x79, Self::cmp),
            0x84 => self.alu_mode(bus, 0x84, Self::adc),
            0x85 => self.alu_mode(bus, 0x85, Self::adc),
            0x86 => self.alu_mode(bus, 0x86, Self::adc),
            0x87 => self.alu_mode(bus, 0x87, Self::adc),
            0x88 => self.alu_mode(bus, 0x88, Self::adc),
            0x89 => self.alu_mode(bus, 0x89, Self::adc),
            0x94 => self.alu_mode(bus, 0x94, Self::adc),
            0x95 => self.alu_mode(bus, 0x95, Self::adc),
            0x96 => self.alu_mode(bus, 0x96, Self::adc),
            0x97 => self.alu_mode(bus, 0x97, Self::adc),
            0x98 => self.alu_mode(bus, 0x98, Self::adc),
            0x99 => self.alu_mode(bus, 0x99, Self::adc),
            0xA4 => self.alu_mode(bus, 0xA4, Self::sbc),
            0xA5 => self.alu_mode(bus, 0xA5, Self::sbc),
            0xA6 => self.alu_mode(bus, 0xA6, Self::sbc),
            0xA7 => self.alu_mode(bus, 0xA7, Self::sbc),
            0xA8 => self.alu_mode(bus, 0xA8, Self::sbc),
            0xA9 => self.alu_mode(bus, 0xA9, Self::sbc),
            0xB4 => self.alu_mode(bus, 0xB4, Self::sbc),
            0xB5 => self.alu_mode(bus, 0xB5, Self::sbc),
            0xB6 => self.alu_mode(bus, 0xB6, Self::sbc),
            0xB7 => self.alu_mode(bus, 0xB7, Self::sbc),
            0xB8 => self.alu_mode(bus, 0xB8, Self::sbc),
            0xB9 => self.alu_mode(bus, 0xB9, Self::sbc),
            // ---------------------------------------------------------- loads into A, X, Y
            0xE4 => self.direct_read(bus, Self::ld, Reg::A),
            0xE5 => self.absolute_read(bus, Self::ld, Reg::A),
            0xE6 => {
                self.dummy(bus);
                let v = self.load(bus, r.x);
                self.a = self.ld(r.a, v);
            }
            0xE7 => {
                let offset = self.fetch(bus);
                bus.idle();
                let addr = self.pointer(bus, offset.wrapping_add(r.x));
                let v = bus.read(addr);
                self.a = self.ld(r.a, v);
            }
            0xE8 => {
                let v = self.fetch(bus);
                self.a = self.ld(r.a, v);
            }
            0xF4 => self.direct_indexed_read(bus, Self::ld, Reg::A, r.x),
            0xF5 => self.absolute_indexed_read(bus, Self::ld, r.x),
            0xF6 => self.absolute_indexed_read(bus, Self::ld, r.y),
            0xF7 => {
                let offset = self.fetch(bus);
                bus.idle();
                let base = self.pointer(bus, offset);
                let v = bus.read(base.wrapping_add(u16::from(r.y)));
                self.a = self.ld(r.a, v);
            }
            0xBF => {
                // MOV A, (X)+
                self.dummy(bus);
                let v = self.load(bus, r.x);
                self.x = r.x.wrapping_add(1);
                bus.idle();
                self.a = self.ld(r.a, v);
            }
            0xCD => {
                let v = self.fetch(bus);
                self.x = self.ld(r.x, v);
            }
            0xF8 => self.direct_read(bus, Self::ld, Reg::X),
            0xF9 => self.direct_indexed_read(bus, Self::ld, Reg::X, r.y),
            0xE9 => self.absolute_read(bus, Self::ld, Reg::X),
            0x8D => {
                let v = self.fetch(bus);
                self.y = self.ld(r.y, v);
            }
            0xEB => self.direct_read(bus, Self::ld, Reg::Y),
            0xFB => self.direct_indexed_read(bus, Self::ld, Reg::Y, r.x),
            0xEC => self.absolute_read(bus, Self::ld, Reg::Y),

            // ---------------------------------------------------------- stores
            0xC4 => self.direct_write(bus, r.a),
            0xD8 => self.direct_write(bus, r.x),
            0xCB => self.direct_write(bus, r.y),
            0xD4 => self.direct_indexed_write(bus, r.a, r.x),
            0xD9 => self.direct_indexed_write(bus, r.x, r.y),
            0xDB => self.direct_indexed_write(bus, r.y, r.x),
            0xC5 => self.absolute_write(bus, r.a, None),
            0xC9 => self.absolute_write(bus, r.x, None),
            0xCC => self.absolute_write(bus, r.y, None),
            0xD5 => self.absolute_write(bus, r.a, Some(r.x)),
            0xD6 => self.absolute_write(bus, r.a, Some(r.y)),
            0xC6 => {
                self.dummy(bus);
                self.load(bus, r.x);
                self.store(bus, r.x, r.a);
            }
            0xAF => {
                // MOV (X)+, A
                self.dummy(bus);
                bus.idle();
                self.store(bus, r.x, r.a);
                self.x = r.x.wrapping_add(1);
            }
            0xC7 => {
                let offset = self.fetch(bus);
                bus.idle();
                let addr = self.pointer(bus, offset.wrapping_add(r.x));
                bus.read(addr);
                bus.write(addr, r.a);
            }
            0xD7 => {
                let offset = self.fetch(bus);
                let base = self.pointer(bus, offset);
                bus.idle();
                let addr = base.wrapping_add(u16::from(r.y));
                bus.read(addr);
                bus.write(addr, r.a);
            }
            0xFA => {
                // MOV dp, dp: no read of the destination.
                let src = self.fetch(bus);
                let v = self.load(bus, src);
                let dst = self.fetch(bus);
                self.store(bus, dst, v);
            }
            0x8F => {
                let imm = self.fetch(bus);
                let addr = self.fetch(bus);
                self.load(bus, addr);
                self.store(bus, addr, imm);
            }

            // ---------------------------------------------------------- register transfers
            0x7D => self.transfer(bus, r.x, Reg::A),
            0xDD => self.transfer(bus, r.y, Reg::A),
            0x5D => self.transfer(bus, r.a, Reg::X),
            0xFD => self.transfer(bus, r.a, Reg::Y),
            0x9D => self.transfer(bus, r.sp, Reg::X),
            0xBD => {
                self.dummy(bus);
                self.sp = r.x;
            }

            // ---------------------------------------------------------- compares of X and Y
            0xC8 => {
                let v = self.fetch(bus);
                self.cmp(r.x, v);
            }
            0x3E => self.direct_read(bus, Self::cmp, Reg::X),
            0x1E => self.absolute_read(bus, Self::cmp, Reg::X),
            0xAD => {
                let v = self.fetch(bus);
                self.cmp(r.y, v);
            }
            0x7E => self.direct_read(bus, Self::cmp, Reg::Y),
            0x5E => self.absolute_read(bus, Self::cmp, Reg::Y),

            // ---------------------------------------------------------- read-modify-write
            0x0B => self.direct_modify(bus, Self::asl),
            0x2B => self.direct_modify(bus, Self::rol),
            0x4B => self.direct_modify(bus, Self::lsr),
            0x6B => self.direct_modify(bus, Self::ror),
            0x8B => self.direct_modify(bus, Self::dec),
            0xAB => self.direct_modify(bus, Self::inc),
            0x1B => self.direct_indexed_modify(bus, Self::asl),
            0x3B => self.direct_indexed_modify(bus, Self::rol),
            0x5B => self.direct_indexed_modify(bus, Self::lsr),
            0x7B => self.direct_indexed_modify(bus, Self::ror),
            0x9B => self.direct_indexed_modify(bus, Self::dec),
            0xBB => self.direct_indexed_modify(bus, Self::inc),
            0x0C => self.absolute_modify(bus, Self::asl),
            0x2C => self.absolute_modify(bus, Self::rol),
            0x4C => self.absolute_modify(bus, Self::lsr),
            0x6C => self.absolute_modify(bus, Self::ror),
            0x8C => self.absolute_modify(bus, Self::dec),
            0xAC => self.absolute_modify(bus, Self::inc),
            0x1C => self.implied(bus, Self::asl, Reg::A),
            0x3C => self.implied(bus, Self::rol, Reg::A),
            0x5C => self.implied(bus, Self::lsr, Reg::A),
            0x7C => self.implied(bus, Self::ror, Reg::A),
            0x9C => self.implied(bus, Self::dec, Reg::A),
            0xBC => self.implied(bus, Self::inc, Reg::A),
            0x1D => self.implied(bus, Self::dec, Reg::X),
            0x3D => self.implied(bus, Self::inc, Reg::X),
            0xDC => self.implied(bus, Self::dec, Reg::Y),
            0xFC => self.implied(bus, Self::inc, Reg::Y),

            // ---------------------------------------------------------- 16-bit
            0xBA | 0x7A | 0x9A => {
                // MOVW, ADDW, SUBW YA, dp
                let addr = self.fetch(bus);
                let lo = self.load(bus, addr);
                bus.idle();
                let hi = self.load(bus, addr.wrapping_add(1));
                let data = u16::from_le_bytes([lo, hi]);
                let ya = u16::from_le_bytes([r.a, r.y]);
                let v = match op {
                    0xBA => {
                        self.set(Z, data == 0);
                        self.set(N, data & 0x8000 != 0);
                        data
                    }
                    0x7A => self.addw(ya, data),
                    _ => self.subw(ya, data),
                };
                [self.a, self.y] = v.to_le_bytes();
            }
            0x5A => {
                // CMPW YA, dp
                let addr = self.fetch(bus);
                let lo = self.load(bus, addr);
                let hi = self.load(bus, addr.wrapping_add(1));
                let ya = i32::from(u16::from_le_bytes([r.a, r.y]));
                let z = ya - i32::from(u16::from_le_bytes([lo, hi]));
                self.set(C, z >= 0);
                self.set(Z, z as u16 == 0);
                self.set(N, z & 0x8000 != 0);
            }
            0xDA => {
                // MOVW dp, YA
                let addr = self.fetch(bus);
                self.load(bus, addr);
                self.store(bus, addr, r.a);
                self.store(bus, addr.wrapping_add(1), r.y);
            }
            0x3A | 0x1A => {
                // INCW, DECW dp
                let addr = self.fetch(bus);
                let lo = self.load(bus, addr);
                let step: u16 = if op == 0x3A { 1 } else { 0xFFFF };
                let low = u16::from(lo).wrapping_add(step);
                self.store(bus, addr, low as u8);
                let hi = self.load(bus, addr.wrapping_add(1));
                let v = low.wrapping_add(u16::from(hi) << 8);
                self.store(bus, addr.wrapping_add(1), (v >> 8) as u8);
                self.set(Z, v == 0);
                self.set(N, v & 0x8000 != 0);
            }

            // ---------------------------------------------------------- multiply, divide, BCD
            0xCF => {
                self.dummy(bus);
                for _ in 0..7 {
                    bus.idle();
                }
                let ya = u16::from(r.y) * u16::from(r.a);
                [self.a, self.y] = ya.to_le_bytes();
                self.nz(self.y);
            }
            0x9E => {
                self.dummy(bus);
                for _ in 0..10 {
                    bus.idle();
                }
                self.divide();
            }
            0xDF => {
                self.dummy(bus);
                bus.idle();
                let mut a = r.a;
                if self.flag(C) || a > 0x99 {
                    a = a.wrapping_add(0x60);
                    self.set(C, true);
                }
                if self.flag(H) || a & 0x0F > 0x09 {
                    a = a.wrapping_add(0x06);
                }
                self.a = a;
                self.nz(a);
            }
            0xBE => {
                self.dummy(bus);
                bus.idle();
                let mut a = r.a;
                if !self.flag(C) || a > 0x99 {
                    a = a.wrapping_sub(0x60);
                    self.set(C, false);
                }
                if !self.flag(H) || a & 0x0F > 0x09 {
                    a = a.wrapping_sub(0x06);
                }
                self.a = a;
                self.nz(a);
            }
            0x9F => {
                self.dummy(bus);
                bus.idle();
                bus.idle();
                bus.idle();
                self.a = r.a.rotate_left(4);
                self.nz(self.a);
            }

            // ---------------------------------------------------------- branches
            0x2F => self.branch(bus, true),
            0x10 => self.branch(bus, !self.flag(N)),
            0x30 => self.branch(bus, self.flag(N)),
            0x50 => self.branch(bus, !self.flag(V)),
            0x70 => self.branch(bus, self.flag(V)),
            0x90 => self.branch(bus, !self.flag(C)),
            0xB0 => self.branch(bus, self.flag(C)),
            0xD0 => self.branch(bus, !self.flag(Z)),
            0xF0 => self.branch(bus, self.flag(Z)),
            0x03 | 0x13 | 0x23 | 0x33 | 0x43 | 0x53 | 0x63 | 0x73 | 0x83 | 0x93 | 0xA3 | 0xB3 | 0xC3 | 0xD3 | 0xE3
            | 0xF3 => {
                // BBS (even high nibble) and BBC dp.bit
                let addr = self.fetch(bus);
                let v = self.load(bus, addr);
                bus.idle();
                let rel = self.fetch(bus);
                let set = v & 1 << (op >> 5) != 0;
                self.take(bus, rel, set == (op & 0x10 == 0));
            }
            0x2E => {
                // CBNE dp
                let addr = self.fetch(bus);
                let v = self.load(bus, addr);
                bus.idle();
                let rel = self.fetch(bus);
                self.take(bus, rel, r.a != v);
            }
            0xDE => {
                // CBNE dp+X
                let addr = self.fetch(bus);
                bus.idle();
                let v = self.load(bus, addr.wrapping_add(r.x));
                bus.idle();
                let rel = self.fetch(bus);
                self.take(bus, rel, r.a != v);
            }
            0x6E => {
                // DBNZ dp
                let addr = self.fetch(bus);
                let v = self.load(bus, addr).wrapping_sub(1);
                self.store(bus, addr, v);
                let rel = self.fetch(bus);
                self.take(bus, rel, v != 0);
            }
            0xFE => {
                // DBNZ Y
                self.dummy(bus);
                bus.idle();
                let rel = self.fetch(bus);
                self.y = r.y.wrapping_sub(1);
                self.take(bus, rel, self.y != 0);
            }

            // ---------------------------------------------------------- jumps and calls
            0x5F => {
                let target = self.fetch16(bus);
                self.jump(target);
            }
            0x1F => {
                let base = self.fetch16(bus);
                bus.idle();
                let at = base.wrapping_add(u16::from(r.x));
                let lo = bus.read(at);
                let hi = bus.read(at.wrapping_add(1));
                self.jump(u16::from_le_bytes([lo, hi]));
            }
            0x3F => {
                let target = self.fetch16(bus);
                bus.idle();
                self.push(bus, (self.pc >> 8) as u8);
                self.push(bus, self.pc as u8);
                bus.idle();
                bus.idle();
                self.jump(target);
            }
            0x4F => {
                let low = self.fetch(bus);
                bus.idle();
                self.push(bus, (self.pc >> 8) as u8);
                self.push(bus, self.pc as u8);
                bus.idle();
                self.jump(0xFF00 | u16::from(low));
            }
            0x01 | 0x11 | 0x21 | 0x31 | 0x41 | 0x51 | 0x61 | 0x71 | 0x81 | 0x91 | 0xA1 | 0xB1 | 0xC1 | 0xD1 | 0xE1
            | 0xF1 => {
                // TCALL n
                self.dummy(bus);
                bus.idle();
                self.push(bus, (self.pc >> 8) as u8);
                self.push(bus, self.pc as u8);
                bus.idle();
                let vector = 0xFFDE - (u16::from(op >> 4) << 1);
                let lo = bus.read(vector);
                let hi = bus.read(vector + 1);
                self.jump(u16::from_le_bytes([lo, hi]));
            }
            0x0F => {
                // BRK
                self.dummy(bus);
                self.push(bus, (self.pc >> 8) as u8);
                self.push(bus, self.pc as u8);
                self.push(bus, self.psw());
                bus.idle();
                let lo = bus.read(0xFFDE);
                let hi = bus.read(0xFFDF);
                self.jump(u16::from_le_bytes([lo, hi]));
                self.set(I, false);
                self.set(B, true);
            }
            0x6F => {
                self.dummy(bus);
                bus.idle();
                let lo = self.pull(bus);
                let hi = self.pull(bus);
                self.jump(u16::from_le_bytes([lo, hi]));
            }
            0x7F => {
                self.dummy(bus);
                bus.idle();
                let psw = self.pull(bus);
                self.set_psw(psw);
                let lo = self.pull(bus);
                let hi = self.pull(bus);
                self.jump(u16::from_le_bytes([lo, hi]));
            }

            // ---------------------------------------------------------- stack
            0x2D | 0x4D | 0x6D | 0x0D => {
                self.dummy(bus);
                let v = match op {
                    0x2D => r.a,
                    0x4D => r.x,
                    0x6D => r.y,
                    _ => r.psw(),
                };
                self.push(bus, v);
                bus.idle();
            }
            0xAE | 0xCE | 0xEE | 0x8E => {
                self.dummy(bus);
                bus.idle();
                let v = self.pull(bus);
                match op {
                    0xAE => self.a = v,
                    0xCE => self.x = v,
                    0xEE => self.y = v,
                    _ => self.set_psw(v),
                }
            }

            // ---------------------------------------------------------- bits
            0x02 | 0x12 | 0x22 | 0x32 | 0x42 | 0x52 | 0x62 | 0x72 | 0x82 | 0x92 | 0xA2 | 0xB2 | 0xC2 | 0xD2 | 0xE2
            | 0xF2 => {
                // SET1 (even high nibble) and CLR1 dp.bit
                let addr = self.fetch(bus);
                let v = self.load(bus, addr);
                let bit = 1 << (op >> 5);
                self.store(bus, addr, if op & 0x10 == 0 { v | bit } else { v & !bit });
            }
            0x0E | 0x4E => {
                // TSET1, TCLR1 !abs
                let addr = self.fetch16(bus);
                let v = bus.read(addr);
                let diff = r.a.wrapping_sub(v);
                self.nz(diff);
                bus.read(addr);
                bus.write(addr, if op == 0x0E { v | r.a } else { v & !r.a });
            }
            0x0A | 0x2A | 0x4A | 0x6A | 0x8A | 0xAA | 0xCA | 0xEA => {
                // OR1, AND1, EOR1, MOV1 and NOT1 with a bit of !abs (13 bits, the bit number
                // in the top 3).
                let operand = self.fetch16(bus);
                let (addr, bit) = (operand & 0x1FFF, operand >> 13);
                let v = bus.read(addr);
                let m = v >> bit & 1 != 0;
                let c = self.flag(C);
                match op {
                    0x0A => {
                        bus.idle();
                        self.set(C, c | m);
                    }
                    0x2A => {
                        bus.idle();
                        self.set(C, c | !m);
                    }
                    0x4A => self.set(C, c & m),
                    0x6A => self.set(C, c & !m),
                    0x8A => {
                        bus.idle();
                        self.set(C, c ^ m);
                    }
                    0xAA => self.set(C, m),
                    0xCA => {
                        bus.idle();
                        let v = (v & !(1 << bit)) | u8::from(c) << bit;
                        bus.write(addr, v);
                    }
                    _ => bus.write(addr, v ^ 1 << bit),
                }
            }

            // ---------------------------------------------------------- flags
            0x60 => self.flag_op(bus, C, false),
            0x80 => self.flag_op(bus, C, true),
            0x20 => self.flag_op(bus, P, false),
            0x40 => self.flag_op(bus, P, true),
            0xE0 => {
                self.dummy(bus);
                self.set(V | H, false);
            }
            0xED => {
                self.dummy(bus);
                bus.idle();
                self.set(C, !self.flag(C));
            }
            0xA0 | 0xC0 => {
                self.dummy(bus);
                bus.idle();
                self.set(I, op == 0xA0);
            }

            // ---------------------------------------------------------- the rest
            0x00 => self.dummy(bus),
            0xEF | 0xFF => {
                // SLEEP and STOP: nothing on the S-SMP wakes it.
                self.dummy(bus);
                bus.idle();
                (self.stopped, self.jumped) = (true, true);
            }
        }
    }

    /// An instruction of the ALU group: `alu` in the mode of opcode `op`.
    #[inline(always)]
    fn alu_mode(&mut self, bus: &mut impl Cycles, op: u8, alu: impl Alu) {
        let r = *self;
        match op & 0x1F {
            0x04 => self.direct_read(bus, alu, Reg::A),
            0x05 => self.absolute_read(bus, alu, Reg::A),
            0x06 => {
                self.dummy(bus);
                let v = self.load(bus, r.x);
                self.a = alu(self, r.a, v);
            }
            0x07 => {
                let offset = self.fetch(bus);
                bus.idle();
                let addr = self.pointer(bus, offset.wrapping_add(r.x));
                let v = bus.read(addr);
                self.a = alu(self, r.a, v);
            }
            0x08 => {
                let v = self.fetch(bus);
                self.a = alu(self, r.a, v);
            }
            0x09 => {
                let src = self.fetch(bus);
                let rhs = self.load(bus, src);
                let dst = self.fetch(bus);
                let lhs = self.load(bus, dst);
                let v = alu(self, lhs, rhs);
                if is_cmp(op) {
                    bus.idle();
                } else {
                    self.store(bus, dst, v);
                }
            }
            0x14 => self.direct_indexed_read(bus, alu, Reg::A, r.x),
            0x15 => self.absolute_indexed_read(bus, alu, r.x),
            0x16 => self.absolute_indexed_read(bus, alu, r.y),
            0x17 => {
                let offset = self.fetch(bus);
                bus.idle();
                let base = self.pointer(bus, offset);
                let v = bus.read(base.wrapping_add(u16::from(r.y)));
                self.a = alu(self, r.a, v);
            }
            0x18 => {
                let imm = self.fetch(bus);
                let addr = self.fetch(bus);
                let lhs = self.load(bus, addr);
                let v = alu(self, lhs, imm);
                if is_cmp(op) {
                    bus.idle();
                } else {
                    self.store(bus, addr, v);
                }
            }
            _ => {
                // 0x19: (X), (Y)
                self.dummy(bus);
                let rhs = self.load(bus, r.y);
                let lhs = self.load(bus, r.x);
                let v = alu(self, lhs, rhs);
                if is_cmp(op) {
                    bus.idle();
                } else {
                    self.store(bus, r.x, v);
                }
            }
        }
    }

    // ------------------------------------------------------------------ addressing

    /// A 16-bit pointer at direct page `offset`; its high byte wraps within the page.
    #[inline(always)]
    fn pointer(&mut self, bus: &mut impl Cycles, offset: u8) -> u16 {
        let lo = self.load(bus, offset);
        let hi = self.load(bus, offset.wrapping_add(1));
        u16::from_le_bytes([lo, hi])
    }

    #[inline(always)]
    fn reg(&mut self, reg: Reg) -> &mut u8 {
        match reg {
            Reg::A => &mut self.a,
            Reg::X => &mut self.x,
            Reg::Y => &mut self.y,
        }
    }

    #[inline(always)]
    fn direct_read(&mut self, bus: &mut impl Cycles, alu: impl Alu, reg: Reg) {
        let addr = self.fetch(bus);
        let v = self.load(bus, addr);
        let r = *self.reg(reg);
        let out = alu(self, r, v);
        *self.reg(reg) = out;
    }

    #[inline(always)]
    fn direct_indexed_read(&mut self, bus: &mut impl Cycles, alu: impl Alu, reg: Reg, index: u8) {
        let addr = self.fetch(bus);
        bus.idle();
        let v = self.load(bus, addr.wrapping_add(index));
        let r = *self.reg(reg);
        let out = alu(self, r, v);
        *self.reg(reg) = out;
    }

    #[inline(always)]
    fn absolute_read(&mut self, bus: &mut impl Cycles, alu: impl Alu, reg: Reg) {
        let addr = self.fetch16(bus);
        let v = bus.read(addr);
        let r = *self.reg(reg);
        let out = alu(self, r, v);
        *self.reg(reg) = out;
    }

    #[inline(always)]
    fn absolute_indexed_read(&mut self, bus: &mut impl Cycles, alu: impl Alu, index: u8) {
        let base = self.fetch16(bus);
        bus.idle();
        let v = bus.read(base.wrapping_add(u16::from(index)));
        self.a = alu(self, self.a, v);
    }

    #[inline(always)]
    fn direct_write(&mut self, bus: &mut impl Cycles, v: u8) {
        let addr = self.fetch(bus);
        self.load(bus, addr);
        self.store(bus, addr, v);
    }

    #[inline(always)]
    fn direct_indexed_write(&mut self, bus: &mut impl Cycles, v: u8, index: u8) {
        let addr = self.fetch(bus).wrapping_add(index);
        bus.idle();
        self.load(bus, addr);
        self.store(bus, addr, v);
    }

    /// A store to !abs, or !abs+`index` with a cycle more to add it, after a read of the
    /// address.
    #[inline(always)]
    fn absolute_write(&mut self, bus: &mut impl Cycles, v: u8, index: Option<u8>) {
        let mut addr = self.fetch16(bus);
        if let Some(index) = index {
            bus.idle();
            addr = addr.wrapping_add(u16::from(index));
        }
        bus.read(addr);
        bus.write(addr, v);
    }

    #[inline(always)]
    fn direct_modify(&mut self, bus: &mut impl Cycles, f: impl Unary) {
        let addr = self.fetch(bus);
        let v = self.load(bus, addr);
        let out = f(self, v);
        self.store(bus, addr, out);
    }

    #[inline(always)]
    fn direct_indexed_modify(&mut self, bus: &mut impl Cycles, f: impl Unary) {
        let addr = self.fetch(bus).wrapping_add(self.x);
        bus.idle();
        let v = self.load(bus, addr);
        let out = f(self, v);
        self.store(bus, addr, out);
    }

    #[inline(always)]
    fn absolute_modify(&mut self, bus: &mut impl Cycles, f: impl Unary) {
        let addr = self.fetch16(bus);
        let v = bus.read(addr);
        let out = f(self, v);
        bus.write(addr, out);
    }

    #[inline(always)]
    fn implied(&mut self, bus: &mut impl Cycles, f: impl Unary, reg: Reg) {
        self.dummy(bus);
        let r = *self.reg(reg);
        let out = f(self, r);
        *self.reg(reg) = out;
    }

    #[inline(always)]
    fn transfer(&mut self, bus: &mut impl Cycles, v: u8, to: Reg) {
        self.dummy(bus);
        *self.reg(to) = v;
        self.nz(v);
    }

    #[inline(always)]
    fn flag_op(&mut self, bus: &mut impl Cycles, f: u8, on: bool) {
        self.dummy(bus);
        self.set(f, on);
    }

    #[inline(always)]
    fn jump(&mut self, target: u16) {
        (self.pc, self.jumped) = (target, true);
    }

    #[inline(always)]
    fn branch(&mut self, bus: &mut impl Cycles, taken: bool) {
        let rel = self.fetch(bus);
        self.take(bus, rel, taken);
    }

    /// The two cycles more of a branch taken, which moves the PC by `rel`.
    #[inline(always)]
    fn take(&mut self, bus: &mut impl Cycles, rel: u8, taken: bool) {
        if taken {
            bus.idle();
            bus.idle();
            self.jump(self.pc.wrapping_add_signed(i16::from(rel as i8)));
        }
    }

    // ------------------------------------------------------------------ ALU

    #[inline(always)]
    fn ld(&mut self, _: u8, v: u8) -> u8 {
        self.nz(v);
        v
    }

    #[inline(always)]
    fn or(&mut self, a: u8, v: u8) -> u8 {
        self.ld(a, a | v)
    }

    #[inline(always)]
    fn and(&mut self, a: u8, v: u8) -> u8 {
        self.ld(a, a & v)
    }

    #[inline(always)]
    fn eor(&mut self, a: u8, v: u8) -> u8 {
        self.ld(a, a ^ v)
    }

    /// Compare: the flags of `a - v`, and `a` unchanged.
    #[inline(always)]
    fn cmp(&mut self, a: u8, v: u8) -> u8 {
        self.set(C, a >= v);
        self.nz(a.wrapping_sub(v));
        a
    }

    #[inline(always)]
    fn adc(&mut self, a: u8, v: u8) -> u8 {
        let r = u16::from(a) + u16::from(v) + u16::from(self.flag(C));
        self.set(C, r > 0xFF);
        self.set(H, (u16::from(a) ^ u16::from(v) ^ r) & 0x10 != 0);
        self.set(V, !(a ^ v) & (a ^ r as u8) & 0x80 != 0);
        self.ld(a, r as u8)
    }

    #[inline(always)]
    fn sbc(&mut self, a: u8, v: u8) -> u8 {
        self.adc(a, !v)
    }

    fn addw(&mut self, ya: u16, v: u16) -> u16 {
        self.set(C, false);
        let lo = self.adc(ya as u8, v as u8);
        let hi = self.adc((ya >> 8) as u8, (v >> 8) as u8);
        let r = u16::from_le_bytes([lo, hi]);
        self.set(Z, r == 0);
        r
    }

    fn subw(&mut self, ya: u16, v: u16) -> u16 {
        self.set(C, true);
        let lo = self.sbc(ya as u8, v as u8);
        let hi = self.sbc((ya >> 8) as u8, (v >> 8) as u8);
        let r = u16::from_le_bytes([lo, hi]);
        self.set(Z, r == 0);
        r
    }

    #[inline(always)]
    fn asl(&mut self, v: u8) -> u8 {
        self.set(C, v & 0x80 != 0);
        let r = v << 1;
        self.nz(r);
        r
    }

    #[inline(always)]
    fn lsr(&mut self, v: u8) -> u8 {
        self.set(C, v & 1 != 0);
        let r = v >> 1;
        self.nz(r);
        r
    }

    #[inline(always)]
    fn rol(&mut self, v: u8) -> u8 {
        let r = v << 1 | u8::from(self.flag(C));
        self.set(C, v & 0x80 != 0);
        self.nz(r);
        r
    }

    #[inline(always)]
    fn ror(&mut self, v: u8) -> u8 {
        let r = v >> 1 | u8::from(self.flag(C)) << 7;
        self.set(C, v & 1 != 0);
        self.nz(r);
        r
    }

    #[inline(always)]
    fn inc(&mut self, v: u8) -> u8 {
        let r = v.wrapping_add(1);
        self.nz(r);
        r
    }

    #[inline(always)]
    fn dec(&mut self, v: u8) -> u8 {
        let r = v.wrapping_sub(1);
        self.nz(r);
        r
    }

    /// DIV YA, X: the quotient in A and the remainder in Y, with the S-SMP's results where
    /// the quotient does not fit in 9 bits.
    fn divide(&mut self) {
        let (x, y) = (u32::from(self.x), u32::from(self.y));
        let ya = u32::from(u16::from_le_bytes([self.a, self.y]));
        self.set(H, y & 15 >= x & 15);
        self.set(V, y >= x);
        if y < x << 1 {
            // The quotient fits in 9 bits (V and A).
            self.a = (ya / x) as u8;
            self.y = (ya % x) as u8;
        } else {
            self.a = (255 - (ya - (x << 9)) / (256 - x)) as u8;
            self.y = (x + (ya - (x << 9)) % (256 - x)) as u8;
        }
        self.nz(self.a);
    }
}

/// The register an instruction reads into.
#[derive(Debug, Clone, Copy)]
enum Reg {
    A,
    X,
    Y,
}

fn is_cmp(op: u8) -> bool {
    op >> 5 == 3
}
