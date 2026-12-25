//! The interpreter: each instruction as the machine cycles that it consists of.
//!
//! [`Cpu::execute`] tells the opcodes apart by their bits, which are known when it is compiled:
//! there is one of it for each opcode, in a table ([`Opcodes`]). To look at the bits as the program
//! runs took most of an instruction's time.

use std::marker::PhantomData;

use super::{A, B, Bus, C, Cpu, D, E, F, H, L};

const CF: u8 = 0x01;
const NF: u8 = 0x02;
const PF: u8 = 0x04;
/// The two flags without a name, which mostly copy the bits of a result.
const XF: u8 = 0x08;
const HF: u8 = 0x10;
const YF: u8 = 0x20;
const ZF: u8 = 0x40;
const SF: u8 = 0x80;

/// What HL stands for: a DD or FD prefix makes it IX or IY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Index {
    Hl,
    Ix,
    Iy,
}

/// Runs an opcode, given what `Cpu::q` was.
type Execute<B> = fn(&mut Cpu, &mut B, u8);

struct Opcodes<B>(PhantomData<B>);

/// [`Cpu::execute`] for each opcode.
macro_rules! opcodes {
    ($index:literal) => {
        opcodes!($index:
            0x00 0x01 0x02 0x03 0x04 0x05 0x06 0x07 0x08 0x09 0x0A 0x0B 0x0C 0x0D 0x0E 0x0F
            0x10 0x11 0x12 0x13 0x14 0x15 0x16 0x17 0x18 0x19 0x1A 0x1B 0x1C 0x1D 0x1E 0x1F
            0x20 0x21 0x22 0x23 0x24 0x25 0x26 0x27 0x28 0x29 0x2A 0x2B 0x2C 0x2D 0x2E 0x2F
            0x30 0x31 0x32 0x33 0x34 0x35 0x36 0x37 0x38 0x39 0x3A 0x3B 0x3C 0x3D 0x3E 0x3F
            0x40 0x41 0x42 0x43 0x44 0x45 0x46 0x47 0x48 0x49 0x4A 0x4B 0x4C 0x4D 0x4E 0x4F
            0x50 0x51 0x52 0x53 0x54 0x55 0x56 0x57 0x58 0x59 0x5A 0x5B 0x5C 0x5D 0x5E 0x5F
            0x60 0x61 0x62 0x63 0x64 0x65 0x66 0x67 0x68 0x69 0x6A 0x6B 0x6C 0x6D 0x6E 0x6F
            0x70 0x71 0x72 0x73 0x74 0x75 0x76 0x77 0x78 0x79 0x7A 0x7B 0x7C 0x7D 0x7E 0x7F
            0x80 0x81 0x82 0x83 0x84 0x85 0x86 0x87 0x88 0x89 0x8A 0x8B 0x8C 0x8D 0x8E 0x8F
            0x90 0x91 0x92 0x93 0x94 0x95 0x96 0x97 0x98 0x99 0x9A 0x9B 0x9C 0x9D 0x9E 0x9F
            0xA0 0xA1 0xA2 0xA3 0xA4 0xA5 0xA6 0xA7 0xA8 0xA9 0xAA 0xAB 0xAC 0xAD 0xAE 0xAF
            0xB0 0xB1 0xB2 0xB3 0xB4 0xB5 0xB6 0xB7 0xB8 0xB9 0xBA 0xBB 0xBC 0xBD 0xBE 0xBF
            0xC0 0xC1 0xC2 0xC3 0xC4 0xC5 0xC6 0xC7 0xC8 0xC9 0xCA 0xCB 0xCC 0xCD 0xCE 0xCF
            0xD0 0xD1 0xD2 0xD3 0xD4 0xD5 0xD6 0xD7 0xD8 0xD9 0xDA 0xDB 0xDC 0xDD 0xDE 0xDF
            0xE0 0xE1 0xE2 0xE3 0xE4 0xE5 0xE6 0xE7 0xE8 0xE9 0xEA 0xEB 0xEC 0xED 0xEE 0xEF
            0xF0 0xF1 0xF2 0xF3 0xF4 0xF5 0xF6 0xF7 0xF8 0xF9 0xFA 0xFB 0xFC 0xFD 0xFE 0xFF
        )
    };
    ($index:literal: $($op:literal)*) => {
        [$(Cpu::execute::<B, $op, $index>),*]
    };
}

impl<B: Bus> Opcodes<B> {
    /// By what HL stands for, as in `INDEXES`.
    const ALL: [[Execute<B>; 0x100]; 3] = [opcodes!(0), opcodes!(1), opcodes!(2)];
}

const INDEXES: [Index; 3] = [Index::Hl, Index::Ix, Index::Iy];

fn flag(on: bool, flag: u8) -> u8 {
    if on { flag } else { 0 }
}

/// S, Z and the unnamed flags of `v`.
fn szxy(v: u8) -> u8 {
    v & (SF | YF | XF) | flag(v == 0, ZF)
}

fn parity(v: u8) -> u8 {
    flag(v.count_ones() & 1 == 0, PF)
}

fn signed(v: u8) -> u16 {
    v as i8 as u16
}

impl Cpu {
    /// Runs an instruction.
    #[inline(always)]
    pub fn step<B: Bus>(&mut self, bus: &mut B) {
        self.hold = false;
        self.iff_read = false;
        let q = std::mem::take(&mut self.q);
        if self.halted {
            // It fetches the byte after HALT, and does nothing with it.
            bus.fetch(self.pc);
            self.count_refresh();
            return;
        }
        let op = self.fetch(bus);
        Opcodes::<B>::ALL[0][usize::from(op)](self, bus, q);
    }

    /// The instructions of the DD and FD prefixes, for which HL stands for `INDEXES[index]`.
    #[inline(always)]
    fn indexed<B: Bus>(&mut self, bus: &mut B, index: usize) {
        let op = self.fetch(bus);
        if matches!(op, 0xDD | 0xFD | 0xED) {
            // Another prefix takes the place of this one.
            self.pc = self.pc.wrapping_sub(1);
            self.refresh = self.refresh & 0x80 | self.refresh.wrapping_sub(1) & 0x7F;
            self.hold = true;
            return;
        }
        Opcodes::<B>::ALL[index][usize::from(op)](self, bus, 0);
    }

    /// Takes the maskable interrupt, with `data` on the data bus.
    pub fn interrupt(&mut self, bus: &mut impl Bus, data: u8) {
        self.halted = false;
        self.iff1 = false;
        self.iff2 = false;
        self.q = 0;
        if std::mem::take(&mut self.iff_read) {
            self.r[F] &= !PF;
        }
        self.count_refresh();
        bus.idle(7);
        self.push(bus, self.pc);
        self.pc = if self.im == 2 {
            let table = u16::from_be_bytes([self.i, data]);
            self.read16(bus, table)
        } else {
            // In mode 0 the byte is an instruction, RST $38 where nothing drives the bus.
            0x38
        };
        self.wz = self.pc;
    }

    #[inline(always)]
    fn count_refresh(&mut self) {
        self.refresh = self.refresh & 0x80 | self.refresh.wrapping_add(1) & 0x7F;
    }

    #[inline(always)]
    fn fetch(&mut self, bus: &mut impl Bus) -> u8 {
        let op = bus.fetch(self.pc);
        self.pc = self.pc.wrapping_add(1);
        self.count_refresh();
        op
    }

    #[inline(always)]
    fn operand(&mut self, bus: &mut impl Bus) -> u8 {
        let v = bus.read(self.pc);
        self.pc = self.pc.wrapping_add(1);
        v
    }

    #[inline(always)]
    fn operand16(&mut self, bus: &mut impl Bus) -> u16 {
        let low = self.operand(bus);
        u16::from_le_bytes([low, self.operand(bus)])
    }

    #[expect(clippy::unused_self, reason = "reads like the other accesses")]
    #[inline(always)]
    fn read16(&self, bus: &mut impl Bus, addr: u16) -> u16 {
        let low = bus.read(addr);
        u16::from_le_bytes([low, bus.read(addr.wrapping_add(1))])
    }

    #[expect(clippy::unused_self, reason = "reads like the other accesses")]
    #[inline(always)]
    fn write16(&self, bus: &mut impl Bus, addr: u16, v: u16) {
        let [low, high] = v.to_le_bytes();
        bus.write(addr, low);
        bus.write(addr.wrapping_add(1), high);
    }

    #[inline(always)]
    fn push(&mut self, bus: &mut impl Bus, v: u16) {
        let [low, high] = v.to_le_bytes();
        self.sp = self.sp.wrapping_sub(1);
        bus.write(self.sp, high);
        self.sp = self.sp.wrapping_sub(1);
        bus.write(self.sp, low);
    }

    #[inline(always)]
    fn pop(&mut self, bus: &mut impl Bus) -> u16 {
        let v = self.read16(bus, self.sp);
        self.sp = self.sp.wrapping_add(2);
        v
    }

    fn set_f(&mut self, f: u8) {
        self.r[F] = f;
        self.q = f;
    }

    #[inline(always)]
    fn hl(&self, index: Index) -> u16 {
        match index {
            Index::Hl => self.pair(H),
            Index::Ix => self.ix,
            Index::Iy => self.iy,
        }
    }

    #[inline(always)]
    fn set_hl(&mut self, index: Index, v: u16) {
        match index {
            Index::Hl => self.set_pair(H, v),
            Index::Ix => self.ix = v,
            Index::Iy => self.iy = v,
        }
    }

    /// The address of (HL), or of (IX+d) with the byte `d` and `idle` cycles to add it.
    #[inline(always)]
    fn address(&mut self, bus: &mut impl Bus, index: Index, idle: u32) -> u16 {
        if index == Index::Hl {
            return self.pair(H);
        }
        let d = self.operand(bus);
        bus.idle(idle);
        self.wz = self.hl(index).wrapping_add(signed(d));
        self.wz
    }

    /// Register `n` of an opcode other than (HL): H and L are halves of the index register.
    #[inline(always)]
    fn reg(&self, n: u8, index: Index) -> u8 {
        match (n, index) {
            (4, Index::Ix) => (self.ix >> 8) as u8,
            (5, Index::Ix) => self.ix as u8,
            (4, Index::Iy) => (self.iy >> 8) as u8,
            (5, Index::Iy) => self.iy as u8,
            _ => self.r[usize::from(n)],
        }
    }

    #[inline(always)]
    fn set_reg(&mut self, n: u8, index: Index, v: u8) {
        let half = |old: u16| if n == 4 { old & 0xFF | u16::from(v) << 8 } else { old & 0xFF00 | u16::from(v) };
        match (n, index) {
            (4 | 5, Index::Ix) => self.ix = half(self.ix),
            (4 | 5, Index::Iy) => self.iy = half(self.iy),
            _ => self.r[usize::from(n)] = v,
        }
    }

    /// The register pair `n` of an opcode: BC, DE, HL, SP.
    #[inline(always)]
    fn wide(&self, n: u8, index: Index) -> u16 {
        match n {
            0 => self.pair(B),
            1 => self.pair(D),
            2 => self.hl(index),
            _ => self.sp,
        }
    }

    #[inline(always)]
    fn set_wide(&mut self, n: u8, index: Index, v: u16) {
        match n {
            0 => self.set_pair(B, v),
            1 => self.set_pair(D, v),
            2 => self.set_hl(index, v),
            _ => self.sp = v,
        }
    }

    /// Condition `n` of an opcode: NZ, Z, NC, C, PO, PE, P, M.
    #[inline(always)]
    fn holds(&self, n: u8) -> bool {
        let mask = [ZF, CF, PF, SF][usize::from(n >> 1)];
        (self.r[F] & mask != 0) == (n & 1 != 0)
    }

    fn execute<B: Bus, const OP: u8, const INDEX: usize>(&mut self, bus: &mut B, q: u8) {
        let (op, index) = (OP, INDEXES[INDEX]);
        let (y, z) = (op >> 3 & 7, op & 7);
        let (p, odd) = (y >> 1, y & 1 != 0);
        match op >> 6 {
            0 => match z {
                0 => match y {
                    0 => {}
                    1 => {
                        let (f, a) = (self.r[F], self.r[A]);
                        self.r[F] = self.alt[F];
                        self.r[A] = self.alt[A];
                        self.alt[F] = f;
                        self.alt[A] = a;
                    }
                    2 => {
                        bus.idle(1);
                        self.r[B] = self.r[B].wrapping_sub(1);
                        self.relative(bus, self.r[B] != 0);
                    }
                    3 => self.relative(bus, true),
                    _ => self.relative(bus, self.holds(y - 4)),
                },
                1 if !odd => {
                    let v = self.operand16(bus);
                    self.set_wide(p, index, v);
                }
                1 => {
                    let (a, b) = (self.hl(index), self.wide(p, index));
                    bus.idle(7);
                    self.wz = a.wrapping_add(1);
                    let sum = u32::from(a) + u32::from(b);
                    let half = (a & 0xFFF) + (b & 0xFFF) > 0xFFF;
                    let f = self.r[F] & (SF | ZF | PF)
                        | (sum >> 8) as u8 & (YF | XF)
                        | flag(half, HF)
                        | flag(sum > 0xFFFF, CF);
                    self.set_f(f);
                    self.set_hl(index, sum as u16);
                }
                2 => self.load_accumulator(bus, y, index),
                3 => {
                    bus.idle(2);
                    let v = self.wide(p, index);
                    self.set_wide(p, index, if odd { v.wrapping_sub(1) } else { v.wrapping_add(1) });
                }
                4 | 5 => {
                    let down = z == 5;
                    if y == 6 {
                        let addr = self.address(bus, index, 5);
                        let v = bus.read(addr);
                        bus.idle(1);
                        let v = self.count(v, down);
                        bus.write(addr, v);
                    } else {
                        let v = self.count(self.reg(y, index), down);
                        self.set_reg(y, index, v);
                    }
                }
                6 if y == 6 => {
                    // The immediate byte is read while the displacement is added.
                    let addr = self.address(bus, index, 0);
                    let v = self.operand(bus);
                    if index != Index::Hl {
                        bus.idle(2);
                    }
                    bus.write(addr, v);
                }
                6 => {
                    let v = self.operand(bus);
                    self.set_reg(y, index, v);
                }
                _ => self.accumulator(y, q),
            },
            1 if op == 0x76 => self.halted = true,
            1 => match (y, z) {
                (6, _) => {
                    let addr = self.address(bus, index, 5);
                    bus.write(addr, self.r[usize::from(z)]);
                }
                (_, 6) => {
                    let addr = self.address(bus, index, 5);
                    self.r[usize::from(y)] = bus.read(addr);
                }
                _ => {
                    let v = self.reg(z, index);
                    self.set_reg(y, index, v);
                }
            },
            2 => {
                let v = if z == 6 {
                    let addr = self.address(bus, index, 5);
                    bus.read(addr)
                } else {
                    self.reg(z, index)
                };
                self.alu(y, v);
            }
            _ => self.control(bus, op, index),
        }
    }

    /// The opcodes from $C0 on.
    #[inline(always)]
    fn control(&mut self, bus: &mut impl Bus, op: u8, index: Index) {
        let y = op >> 3 & 7;
        match op {
            0xCB if index == Index::Hl => self.bits(bus),
            0xCB => self.indexed_bits(bus, index),
            0xDD => self.indexed(bus, 1),
            0xED => self.extended(bus),
            0xFD => self.indexed(bus, 2),
            // RET cc
            _ if op & 7 == 0 => {
                bus.idle(1);
                if self.holds(y) {
                    self.pc = self.pop(bus);
                    self.wz = self.pc;
                }
            }
            0xC9 => {
                self.pc = self.pop(bus);
                self.wz = self.pc;
            }
            0xD9 => {
                for n in [B, C, D, E, H, L] {
                    std::mem::swap(&mut self.r[n], &mut self.alt[n]);
                }
            }
            0xE9 => self.pc = self.hl(index),
            0xF9 => {
                bus.idle(2);
                self.sp = self.hl(index);
            }
            0xF1 => {
                let v = self.pop(bus);
                self.set_af(v);
            }
            _ if op & 0xF == 1 => {
                let v = self.pop(bus);
                self.set_wide(op >> 4 & 3, index, v);
            }
            // JP cc,nn
            _ if op & 7 == 2 => {
                self.wz = self.operand16(bus);
                if self.holds(y) {
                    self.pc = self.wz;
                }
            }
            0xC3 => {
                self.wz = self.operand16(bus);
                self.pc = self.wz;
            }
            0xD3 => {
                let n = self.operand(bus);
                let a = self.r[A];
                bus.output(u16::from_be_bytes([a, n]), a);
                self.wz = u16::from_be_bytes([a, n.wrapping_add(1)]);
            }
            0xDB => {
                let port = u16::from_be_bytes([self.r[A], self.operand(bus)]);
                self.r[A] = bus.input(port);
                self.wz = port.wrapping_add(1);
            }
            0xE3 => {
                let low = bus.read(self.sp);
                let high = bus.read(self.sp.wrapping_add(1));
                bus.idle(1);
                let [old_low, old_high] = self.hl(index).to_le_bytes();
                bus.write(self.sp.wrapping_add(1), old_high);
                bus.write(self.sp, old_low);
                bus.idle(2);
                self.wz = u16::from_le_bytes([low, high]);
                self.set_hl(index, self.wz);
            }
            0xEB => {
                let (de, hl) = (self.pair(D), self.pair(H));
                self.set_pair(D, hl);
                self.set_pair(H, de);
            }
            0xF3 | 0xFB => {
                let on = op == 0xFB;
                self.iff1 = on;
                self.iff2 = on;
                self.hold = on;
            }
            // CALL cc,nn
            _ if op & 7 == 4 => self.call(bus, self.holds(y)),
            0xCD => self.call(bus, true),
            _ if op & 0xF == 5 => {
                let v = if op == 0xF5 { self.af() } else { self.wide(op >> 4 & 3, index) };
                bus.idle(1);
                self.push(bus, v);
            }
            _ if op & 7 == 6 => {
                let v = self.operand(bus);
                self.alu(y, v);
            }
            _ => {
                bus.idle(1);
                self.push(bus, self.pc);
                self.pc = u16::from(op & 0x38);
                self.wz = self.pc;
            }
        }
    }

    #[inline(always)]
    fn relative(&mut self, bus: &mut impl Bus, taken: bool) {
        let d = self.operand(bus);
        if taken {
            bus.idle(5);
            self.pc = self.pc.wrapping_add(signed(d));
            self.wz = self.pc;
        }
    }

    #[inline(always)]
    fn call(&mut self, bus: &mut impl Bus, taken: bool) {
        self.wz = self.operand16(bus);
        if taken {
            bus.idle(1);
            self.push(bus, self.pc);
            self.pc = self.wz;
        }
    }

    /// LD between A or HL and memory at BC, DE or a 16-bit address.
    #[inline(always)]
    fn load_accumulator(&mut self, bus: &mut impl Bus, y: u8, index: Index) {
        match y {
            0 | 2 => {
                let addr = self.pair(if y == 0 { B } else { D });
                bus.write(addr, self.r[A]);
                self.wz = u16::from_be_bytes([self.r[A], (addr as u8).wrapping_add(1)]);
            }
            1 | 3 => {
                let addr = self.pair(if y == 1 { B } else { D });
                self.r[A] = bus.read(addr);
                self.wz = addr.wrapping_add(1);
            }
            _ => {
                let addr = self.operand16(bus);
                self.wz = addr.wrapping_add(1);
                match y {
                    4 => self.write16(bus, addr, self.hl(index)),
                    5 => {
                        let v = self.read16(bus, addr);
                        self.set_hl(index, v);
                    }
                    6 => {
                        bus.write(addr, self.r[A]);
                        self.wz = u16::from_be_bytes([self.r[A], self.wz as u8]);
                    }
                    _ => self.r[A] = bus.read(addr),
                }
            }
        }
    }

    /// RLCA, RRCA, RLA, RRA, DAA, CPL, SCF, CCF
    #[inline(always)]
    fn accumulator(&mut self, y: u8, q: u8) {
        let (a, f) = (self.r[A], self.r[F]);
        let kept = f & (SF | ZF | PF);
        match y {
            0..=3 => {
                let carry = f & CF;
                let (v, out) = match y {
                    0 => (a.rotate_left(1), a >> 7),
                    1 => (a.rotate_right(1), a & 1),
                    2 => (a << 1 | carry, a >> 7),
                    _ => (a >> 1 | carry << 7, a & 1),
                };
                self.r[A] = v;
                self.set_f(kept | v & (YF | XF) | out);
            }
            4 => {
                let mut by = 0;
                let mut carry = f & CF;
                if f & HF != 0 || a & 0xF > 9 {
                    by = 6;
                }
                if carry != 0 || a > 0x99 {
                    by |= 0x60;
                    carry = CF;
                }
                let v = if f & NF != 0 { a.wrapping_sub(by) } else { a.wrapping_add(by) };
                self.r[A] = v;
                self.set_f(szxy(v) | parity(v) | (a ^ v) & HF | f & NF | carry);
            }
            5 => {
                self.r[A] = !a;
                self.set_f(kept | !a & (YF | XF) | HF | NF | f & CF);
            }
            // The unnamed flags also come from F where the instruction before did not set it.
            6 => self.set_f(kept | ((q ^ f) | a) & (YF | XF) | CF),
            _ => self.set_f(kept | ((q ^ f) | a) & (YF | XF) | flag(f & CF != 0, HF) | (f ^ CF) & CF),
        }
    }

    #[inline(always)]
    fn count(&mut self, v: u8, down: bool) -> u8 {
        let r = if down { v.wrapping_sub(1) } else { v.wrapping_add(1) };
        let half = v & 0xF == if down { 0 } else { 0xF };
        let overflow = v == if down { 0x80 } else { 0x7F };
        let f = self.r[F] & CF | szxy(r) | flag(half, HF) | flag(overflow, PF) | flag(down, NF);
        self.set_f(f);
        r
    }

    /// `a + b + carry`, with its flags.
    fn add(a: u8, b: u8, carry: u8) -> (u8, u8) {
        let sum = u16::from(a) + u16::from(b) + u16::from(carry);
        let r = sum as u8;
        let f = szxy(r) | (a ^ b ^ r) & HF | flag((a ^ r) & (b ^ r) & 0x80 != 0, PF) | flag(sum > 0xFF, CF);
        (r, f)
    }

    fn sub(a: u8, b: u8, carry: u8) -> (u8, u8) {
        let r = a.wrapping_sub(b).wrapping_sub(carry);
        let borrow = u16::from(a) < u16::from(b) + u16::from(carry);
        let f = szxy(r) | (a ^ b ^ r) & HF | flag((a ^ b) & (a ^ r) & 0x80 != 0, PF) | NF | flag(borrow, CF);
        (r, f)
    }

    /// ADD, ADC, SUB, SBC, AND, XOR, OR, CP
    #[inline(always)]
    fn alu(&mut self, op: u8, v: u8) {
        let a = self.r[A];
        let carry = self.r[F] & CF;
        let (r, f) = match op {
            0 => Self::add(a, v, 0),
            1 => Self::add(a, v, carry),
            2 => Self::sub(a, v, 0),
            3 => Self::sub(a, v, carry),
            4 => (a & v, szxy(a & v) | parity(a & v) | HF),
            5 => (a ^ v, szxy(a ^ v) | parity(a ^ v)),
            6 => (a | v, szxy(a | v) | parity(a | v)),
            _ => {
                let (_, f) = Self::sub(a, v, 0);
                (a, f & !(YF | XF) | v & (YF | XF))
            }
        };
        self.r[A] = r;
        self.set_f(f);
    }

    /// The rotations, shifts and bit instructions of the CB prefix on a value: `None` for
    /// BIT, whose unnamed flags come from `shown`.
    fn bit_op(&mut self, op: u8, v: u8, shown: u8) -> Option<u8> {
        let y = op >> 3 & 7;
        let mask = 1 << y;
        match op >> 6 {
            0 => {
                let carry = self.r[F] & CF;
                let (r, out) = match y {
                    0 => (v.rotate_left(1), v >> 7),
                    1 => (v.rotate_right(1), v & 1),
                    2 => (v << 1 | carry, v >> 7),
                    3 => (v >> 1 | carry << 7, v & 1),
                    4 => (v << 1, v >> 7),
                    5 => (v >> 1 | v & 0x80, v & 1),
                    6 => (v << 1 | 1, v >> 7),
                    _ => (v >> 1, v & 1),
                };
                self.set_f(szxy(r) | parity(r) | out);
                Some(r)
            }
            1 => {
                let r = v & mask;
                let f = r & SF | flag(r == 0, ZF | PF) | shown & (YF | XF) | HF | self.r[F] & CF;
                self.set_f(f);
                None
            }
            2 => Some(v & !mask),
            _ => Some(v | mask),
        }
    }

    fn bits(&mut self, bus: &mut impl Bus) {
        let op = self.fetch(bus);
        let z = op & 7;
        if z != 6 {
            let v = self.r[usize::from(z)];
            if let Some(r) = self.bit_op(op, v, v) {
                self.r[usize::from(z)] = r;
            }
            return;
        }
        let addr = self.pair(H);
        let v = bus.read(addr);
        bus.idle(1);
        if let Some(r) = self.bit_op(op, v, (self.wz >> 8) as u8) {
            bus.write(addr, r);
        }
    }

    /// DD CB d op: on (IX+d), and the result also in the register that the opcode names.
    fn indexed_bits(&mut self, bus: &mut impl Bus, index: Index) {
        let addr = self.address(bus, index, 0);
        let op = self.operand(bus);
        bus.idle(2);
        let v = bus.read(addr);
        bus.idle(1);
        if let Some(r) = self.bit_op(op, v, (addr >> 8) as u8) {
            bus.write(addr, r);
            if op & 7 != 6 {
                self.r[usize::from(op & 7)] = r;
            }
        }
    }

    /// The instructions of the ED prefix. Those without a function do nothing.
    fn extended(&mut self, bus: &mut impl Bus) {
        let op = self.fetch(bus);
        let (y, z) = (op >> 3 & 7, op & 7);
        match (op >> 6, z) {
            (1, 0) => {
                let port = self.pair(B);
                let v = bus.input(port);
                self.wz = port.wrapping_add(1);
                if y != 6 {
                    self.r[usize::from(y)] = v;
                }
                self.set_f(szxy(v) | parity(v) | self.r[F] & CF);
            }
            (1, 1) => {
                let port = self.pair(B);
                bus.output(port, if y == 6 { 0 } else { self.r[usize::from(y)] });
                self.wz = port.wrapping_add(1);
            }
            (1, 2) => self.add_with_carry(bus, y & 1 == 0, y >> 1),
            (1, 3) => {
                let addr = self.operand16(bus);
                self.wz = addr.wrapping_add(1);
                if y & 1 == 0 {
                    self.write16(bus, addr, self.wide(y >> 1, Index::Hl));
                } else {
                    let v = self.read16(bus, addr);
                    self.set_wide(y >> 1, Index::Hl, v);
                }
            }
            (1, 4) => {
                let (r, f) = Self::sub(0, self.r[A], 0);
                self.r[A] = r;
                self.set_f(f);
            }
            (1, 5) => {
                self.iff1 = self.iff2;
                self.pc = self.pop(bus);
                self.wz = self.pc;
            }
            (1, 6) => self.im = [0, 0, 1, 2][usize::from(y & 3)],
            (1, 7) => self.accumulator_extended(bus, y),
            (2, 0..=3) if y >= 4 => self.block(bus, z, y & 1 != 0, y >= 6),
            _ => {}
        }
    }

    fn add_with_carry(&mut self, bus: &mut impl Bus, subtract: bool, pair: u8) {
        let (a, b, carry) = (self.pair(H), self.wide(pair, Index::Hl), u32::from(self.r[F] & CF));
        bus.idle(7);
        self.wz = a.wrapping_add(1);
        let (wide_a, wide_b) = (u32::from(a), u32::from(b));
        let whole = if subtract { wide_a.wrapping_sub(wide_b).wrapping_sub(carry) } else { wide_a + wide_b + carry };
        let r = whole as u16;
        let against = if subtract { a ^ b } else { !(a ^ b) };
        let f = (r >> 8) as u8 & (SF | YF | XF)
            | flag(r == 0, ZF)
            | ((a ^ b ^ r) >> 8) as u8 & HF
            | flag(against & (a ^ r) & 0x8000 != 0, PF)
            | flag(subtract, NF)
            | flag(whole > 0xFFFF, CF);
        self.set_f(f);
        self.set_pair(H, r);
    }

    /// LD between A and I or R, RRD and RLD.
    fn accumulator_extended(&mut self, bus: &mut impl Bus, y: u8) {
        match y {
            0..=3 => {
                bus.idle(1);
                match y {
                    0 => self.i = self.r[A],
                    1 => self.refresh = self.r[A],
                    _ => {
                        let v = if y == 2 { self.i } else { self.refresh };
                        self.r[A] = v;
                        self.set_f(szxy(v) | flag(self.iff2, PF) | self.r[F] & CF);
                        self.iff_read = true;
                    }
                }
            }
            4 | 5 => {
                let addr = self.pair(H);
                let v = bus.read(addr);
                bus.idle(4);
                let a = self.r[A];
                let (stored, low) = if y == 4 { (a << 4 | v >> 4, v & 0xF) } else { (v << 4 | a & 0xF, v >> 4) };
                bus.write(addr, stored);
                self.r[A] = a & 0xF0 | low;
                self.wz = addr.wrapping_add(1);
                self.set_f(szxy(self.r[A]) | parity(self.r[A]) | self.r[F] & CF);
            }
            _ => {}
        }
    }

    /// LDI, CPI, INI and OUTI (`kind` 0-3), going `down` or up, and again until done with
    /// `repeat`.
    fn block(&mut self, bus: &mut impl Bus, kind: u8, down: bool, repeat: bool) {
        let step = if down { 0xFFFF } else { 1 };
        let hl = self.pair(H);
        let again;
        match kind {
            0 => {
                let v = bus.read(hl);
                let de = self.pair(D);
                bus.write(de, v);
                bus.idle(2);
                self.set_pair(D, de.wrapping_add(step));
                let bc = self.pair(B).wrapping_sub(1);
                self.set_pair(B, bc);
                let shown = v.wrapping_add(self.r[A]);
                let f = self.r[F] & (SF | ZF | CF) | shown & XF | shown << 4 & YF | flag(bc != 0, PF);
                self.set_f(f);
                again = bc != 0;
            }
            1 => {
                let v = bus.read(hl);
                bus.idle(5);
                self.wz = self.wz.wrapping_add(step);
                let bc = self.pair(B).wrapping_sub(1);
                self.set_pair(B, bc);
                let (r, f) = Self::sub(self.r[A], v, 0);
                let shown = r.wrapping_sub(u8::from(f & HF != 0));
                self.set_f(f & (SF | ZF | HF | NF) | shown & XF | shown << 4 & YF | flag(bc != 0, PF) | self.r[F] & CF);
                again = bc != 0 && r != 0;
            }
            _ => {
                bus.idle(1);
                let v;
                let sum;
                if kind == 2 {
                    let port = self.pair(B);
                    v = bus.input(port);
                    self.wz = port.wrapping_add(step);
                    self.r[B] = self.r[B].wrapping_sub(1);
                    bus.write(hl, v);
                    sum = u16::from(v) + u16::from(self.r[C].wrapping_add(step as u8));
                } else {
                    v = bus.read(hl);
                    self.r[B] = self.r[B].wrapping_sub(1);
                    let port = self.pair(B);
                    bus.output(port, v);
                    self.wz = port.wrapping_add(step);
                    sum = u16::from(v) + u16::from(hl.wrapping_add(step) as u8);
                }
                let b = self.r[B];
                let f = szxy(b) | flag(v & 0x80 != 0, NF) | flag(sum > 0xFF, HF | CF) | parity(sum as u8 & 7 ^ b);
                self.set_f(f);
                again = b != 0;
            }
        }
        self.set_pair(H, hl.wrapping_add(step));
        if !(repeat && again) {
            return;
        }
        bus.idle(5);
        self.pc = self.pc.wrapping_sub(2);
        self.wz = self.pc.wrapping_add(1);
        // The unnamed flags show the program counter's high byte.
        let mut f = self.r[F] & !(YF | XF) | (self.pc >> 8) as u8 & (YF | XF);
        if kind >= 2 {
            // B goes through the adder once more, for the next round.
            let b = self.r[B];
            let next = match (f & CF != 0, f & NF != 0) {
                (false, _) => b,
                (true, true) => b.wrapping_sub(1),
                (true, false) => b.wrapping_add(1),
            };
            f ^= parity(next & 7) ^ PF;
            if f & CF != 0 {
                let half = b & 0xF == if f & NF != 0 { 0 } else { 0xF };
                f = f & !HF | flag(half, HF);
            }
        }
        self.set_f(f);
    }
}
