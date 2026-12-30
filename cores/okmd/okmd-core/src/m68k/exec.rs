//! The interpreter: each instruction as the accesses and idle cycles that it consists of.

use super::alu::{self, C, N, V, X, Z};
use super::decode::{self, Alu, BitOp, Count, Ea, Op, Size, Unary};
use super::{Bus, Cpu, SUPERVISOR, State, TRACE};

/// An access of a word at an odd address, which the processor does not make but takes the
/// address error exception for.
#[derive(Debug, Clone, Copy)]
struct Fault {
    addr: u32,
    /// Of a read rather than a write.
    read: bool,
    /// Of an instruction rather than data.
    program: bool,
}

type Access<T> = Result<T, Fault>;

/// The vectors of the exceptions.
const ADDRESS_ERROR: u8 = 3;
const ILLEGAL: u8 = 4;
const DIVISION_BY_ZERO: u8 = 5;
const CHK: u8 = 6;
const TRAPV: u8 = 7;
const PRIVILEGE: u8 = 8;
const TRACED: u8 = 9;
const LINE_A: u8 = 10;
const LINE_F: u8 = 11;
const TRAP: u8 = 32;

impl Cpu {
    /// Takes the reset exception: loads the stack pointer and the program counter from the
    /// first two vectors.
    pub fn reset(&mut self, bus: &mut impl Bus) {
        self.regs.set_sr(0x2700);
        self.regs.state = State::Running;
        bus.idle(14);
        let read32 = |bus: &mut dyn FnMut(u32) -> u16, addr| u32::from(bus(addr)) << 16 | u32::from(bus(addr + 2));
        self.regs.a[7] = read32(&mut |a| bus.fetch(a), 0);
        let pc = read32(&mut |a| bus.fetch(a), 4);
        if let Err(fault) = self.enter(bus, pc) {
            self.address_error(bus, fault, self.regs.ir);
        }
    }

    /// Runs an instruction, or 4 cycles when the processor is stopped.
    ///
    /// Interrupts and exceptions have functions of their own: inlined, they had each instruction save
    /// all registers of the host.
    pub fn step(&mut self, bus: &mut impl Bus) {
        self.step_inlined(bus);
    }

    /// [`Cpu::step`] as a part of its caller, for a loop that runs many instructions: it is large.
    #[inline(always)]
    pub fn step_inlined(&mut self, bus: &mut impl Bus) {
        if self.regs.state != State::Running {
            bus.idle(4);
            return;
        }
        let (opcode, system) = (self.regs.ir, self.regs.system);
        if let Err(fault) = self.execute(bus, decode::decode(opcode)) {
            self.address_error(bus, fault, opcode);
        } else if system & TRACE != 0 {
            self.trace(bus, opcode, system);
        }
    }

    /// Takes the trace exception after the instruction `opcode`, before which the upper byte of the
    /// status register was `system`.
    #[cold]
    #[inline(never)]
    fn trace(&mut self, bus: &mut impl Bus, opcode: u16, system: u8) {
        let op = decode::decode(opcode);
        if op.unknown() || op.privileged() && system & SUPERVISOR == 0 {
            // An instruction that is not executed is not traced.
            return;
        }
        self.regs.state = State::Running;
        bus.idle(4);
        if let Err(fault) = self.exception(bus, TRACED, self.regs.pc) {
            self.address_error(bus, fault, opcode);
        }
    }

    /// Takes the interrupt of `level`.
    #[cold]
    #[inline(never)]
    pub fn interrupt(&mut self, bus: &mut impl Bus, level: u8) {
        self.regs.state = State::Running;
        bus.idle(6);
        let sr = self.regs.sr();
        self.regs.set_system(self.regs.system & !(TRACE | 7) | SUPERVISOR | level);
        let pc = self.regs.pc;
        let mut take = || {
            let sp = self.regs.a[7].wrapping_sub(6);
            self.regs.a[7] = sp;
            write16(bus, sp.wrapping_add(4), pc as u16)?;
            let vector = bus.acknowledge(level);
            bus.idle(4);
            write16(bus, sp, sr)?;
            write16(bus, sp.wrapping_add(2), (pc >> 16) as u16)?;
            self.vector(bus, vector)
        };
        if let Err(fault) = take() {
            self.address_error(bus, fault, self.regs.ir);
        }
    }

    /// Pushes `pc` and the status register, and goes to where `vector` points.
    #[cold]
    #[inline(never)]
    fn exception(&mut self, bus: &mut impl Bus, vector: u8, pc: u32) -> Access<()> {
        let sr = self.regs.sr();
        self.regs.set_system(self.regs.system & !TRACE | SUPERVISOR);
        let sp = self.regs.a[7].wrapping_sub(6);
        self.regs.a[7] = sp;
        write16(bus, sp.wrapping_add(4), pc as u16)?;
        write16(bus, sp, sr)?;
        write16(bus, sp.wrapping_add(2), (pc >> 16) as u16)?;
        self.vector(bus, vector)
    }

    fn vector(&mut self, bus: &mut impl Bus, vector: u8) -> Access<()> {
        let pc = read32(bus, u32::from(vector) * 4)?;
        self.enter(bus, pc)
    }

    /// Fetches the first words of a routine of an exception.
    fn enter(&mut self, bus: &mut impl Bus, pc: u32) -> Access<()> {
        self.regs.pc = pc;
        self.regs.ir = fetch(bus, pc)?;
        bus.idle(2);
        self.regs.irc = fetch(bus, pc.wrapping_add(2))?;
        Ok(())
    }

    /// Takes the address error exception, for an access of the instruction `opcode`.
    #[cold]
    #[inline(never)]
    fn address_error(&mut self, bus: &mut impl Bus, fault: Fault, opcode: u16) {
        bus.idle(4);
        let sr = self.regs.sr();
        let space = match (self.regs.supervisor(), fault.program) {
            (false, false) => 1,
            (false, true) => 0xA,
            (true, false) => 5,
            (true, true) => 0xE,
        };
        let status = opcode & 0xFFE0 | u16::from(fault.read) << 4 | space;
        self.regs.set_system(self.regs.system & !TRACE | SUPERVISOR);
        let pc = self.regs.pc;
        let sp = self.regs.a[7].wrapping_sub(14);
        self.regs.a[7] = sp;
        let mut take = || {
            write16(bus, sp.wrapping_add(12), pc as u16)?;
            write16(bus, sp.wrapping_add(8), sr)?;
            write16(bus, sp.wrapping_add(10), (pc >> 16) as u16)?;
            write16(bus, sp.wrapping_add(6), opcode)?;
            write16(bus, sp.wrapping_add(4), fault.addr as u16)?;
            write16(bus, sp, status)?;
            write16(bus, sp.wrapping_add(2), (fault.addr >> 16) as u16)?;
            self.vector(bus, ADDRESS_ERROR)
        };
        if take().is_err() {
            self.regs.state = State::Halted;
        }
    }

    /// Takes the second prefetched word, and fetches the one after it.
    fn extension(&mut self, bus: &mut impl Bus) -> Access<u16> {
        let word = self.regs.irc;
        self.regs.pc = self.regs.pc.wrapping_add(2);
        self.regs.irc = fetch(bus, self.regs.pc.wrapping_add(2))?;
        Ok(word)
    }

    /// The last prefetch of an instruction, which makes the next word its successor's opcode.
    fn prefetch(&mut self, bus: &mut impl Bus) -> Access<()> {
        self.regs.ir = self.extension(bus)?;
        Ok(())
    }

    /// Goes to `pc`, and fetches two words there.
    fn jump(&mut self, bus: &mut impl Bus, pc: u32) -> Access<()> {
        self.regs.ir = self.fetch_target(bus, pc)?;
        self.regs.pc = pc;
        self.regs.irc = fetch(bus, pc.wrapping_add(2))?;
        Ok(())
    }

    /// Fetches the word that a jump goes to.
    fn fetch_target(&mut self, bus: &mut impl Bus, pc: u32) -> Access<u16> {
        if pc & 1 != 0 {
            // The program counter has not yet gone on to the words that it prefetches.
            self.regs.pc = pc.wrapping_sub(4);
        }
        fetch(bus, pc)
    }

    fn immediate(&mut self, bus: &mut impl Bus, sz: Size) -> Access<u32> {
        let word = u32::from(self.extension(bus)?);
        Ok(match sz {
            Size::B => word & 0xFF,
            Size::W => word,
            Size::L => word << 16 | u32::from(self.extension(bus)?),
        })
    }

    /// What a word after the opcode adds to a base: the index register it names and its low
    /// byte.
    fn index(&self, base: u32, word: u16) -> u32 {
        let r = usize::from(word >> 12 & 7);
        let x = if word & 0x8000 != 0 { self.regs.a[r] } else { self.regs.d[r] };
        let x = if word & 0x800 != 0 { x } else { Size::W.extend(x) };
        base.wrapping_add(x).wrapping_add(Size::B.extend(u32::from(word)))
    }

    /// How far an operand of `sz` moves the address register `r`.
    fn stride(r: u8, sz: Size) -> u32 {
        if r == 7 && sz == Size::B { 2 } else { sz.bytes() }
    }

    /// The address of an operand in memory, with the accesses that reading its words takes.
    /// (An)+ and -(An) change their register.
    fn address(&mut self, bus: &mut impl Bus, ea: Ea, sz: Size) -> Access<u32> {
        Ok(match ea {
            Ea::D(_) | Ea::A(_) | Ea::Imm => unreachable!("not in memory"),
            Ea::Ind(r) => self.regs.a[usize::from(r)],
            Ea::Inc(r) => {
                let a = &mut self.regs.a[usize::from(r)];
                let addr = *a;
                *a = addr.wrapping_add(Self::stride(r, sz));
                addr
            }
            Ea::Dec(r) => {
                bus.idle(2);
                let a = &mut self.regs.a[usize::from(r)];
                *a = a.wrapping_sub(Self::stride(r, sz));
                *a
            }
            Ea::Disp(r) => {
                let base = self.regs.a[usize::from(r)];
                base.wrapping_add(Size::W.extend(u32::from(self.extension(bus)?)))
            }
            Ea::Index(r) => {
                bus.idle(2);
                let addr = self.index(self.regs.a[usize::from(r)], self.regs.irc);
                self.extension(bus)?;
                addr
            }
            Ea::AbsW => Size::W.extend(u32::from(self.extension(bus)?)),
            Ea::AbsL => self.immediate(bus, Size::L)?,
            Ea::PcDisp => {
                let base = self.regs.pc.wrapping_add(2);
                base.wrapping_add(Size::W.extend(u32::from(self.extension(bus)?)))
            }
            Ea::PcIndex => {
                bus.idle(2);
                let addr = self.index(self.regs.pc.wrapping_add(2), self.regs.irc);
                self.extension(bus)?;
                addr
            }
        })
    }

    /// Reads an operand from wherever it is.
    fn operand(&mut self, bus: &mut impl Bus, ea: Ea, sz: Size) -> Access<u32> {
        match ea {
            Ea::D(r) => Ok(self.regs.d[usize::from(r)] & sz.mask()),
            Ea::A(r) => Ok(self.regs.a[usize::from(r)] & sz.mask()),
            Ea::Imm => self.immediate(bus, sz),
            _ => {
                let addr = self.address(bus, ea, sz)?;
                read(bus, addr, sz)
            }
        }
    }

    /// Sets the low bits of a data register that an operand of `sz` takes.
    fn set_d(&mut self, r: u8, sz: Size, value: u32) {
        let d = &mut self.regs.d[usize::from(r)];
        *d = *d & !sz.mask() | value & sz.mask();
    }

    /// Changes an operand: reads it, prefetches, and writes what `f` makes of it and the
    /// condition codes. `long` cycles pass when it is a long in a data register, `short` when
    /// it is a smaller one.
    fn modify(
        &mut self,
        bus: &mut impl Bus,
        ea: Ea,
        sz: Size,
        (short, long): (u32, u32),
        f: impl FnOnce(u32, u8) -> (u32, u8),
    ) -> Access<()> {
        if let Ea::D(r) = ea {
            let (v, ccr) = f(self.regs.d[usize::from(r)] & sz.mask(), self.regs.ccr);
            self.set_d(r, sz, v);
            self.regs.ccr = ccr;
            self.prefetch(bus)?;
            let idle = if sz == Size::L { long } else { short };
            if idle != 0 {
                bus.idle(idle);
            }
            return Ok(());
        }
        let addr = self.address(bus, ea, sz)?;
        let (v, ccr) = f(read(bus, addr, sz)?, self.regs.ccr);
        self.regs.ccr = ccr;
        self.prefetch(bus)?;
        write_back(bus, addr, sz, v)
    }

    /// Does what `op` does, or takes the exception that comes instead. Only the instructions that may be
    /// refused look whether they are: with a look at each before, and a call of this, the interpreter ran
    /// a tenth more of the host's instructions.
    #[inline(always)]
    fn execute(&mut self, bus: &mut impl Bus, op: Op) -> Access<()> {
        match op {
            // Those of [`Op::privileged`].
            Op::ImmSr { sz: Size::W, .. }
            | Op::MoveToSr { .. }
            | Op::MoveUsp { .. }
            | Op::Rte
            | Op::Reset
            | Op::Stop
                if !self.regs.supervisor() =>
            {
                self.refuse(bus, PRIVILEGE)?;
            }
            Op::Move { sz, src, dst } => self.move_to(bus, sz, src, dst)?,
            Op::Movea { sz, src, an } => {
                let v = self.operand(bus, src, sz)?;
                self.regs.a[usize::from(an)] = sz.extend(v);
                self.prefetch(bus)?;
            }
            Op::Moveq { dn } => {
                let v = Size::B.extend(u32::from(self.regs.ir));
                self.regs.d[usize::from(dn)] = v;
                self.regs.ccr = self.regs.ccr & X | alu::nz(Size::L, v);
                self.prefetch(bus)?;
            }
            Op::AluReg { op, sz, src, dn } => {
                let s = self.operand(bus, src, sz)?;
                let (v, ccr) = alu::alu(op, sz, self.regs.d[usize::from(dn)] & sz.mask(), s, self.regs.ccr);
                self.regs.ccr = ccr;
                if op != Alu::Cmp {
                    self.set_d(dn, sz, v);
                }
                self.prefetch(bus)?;
                if sz == Size::L {
                    bus.idle(if src.memory() || op == Alu::Cmp { 2 } else { 4 });
                }
            }
            Op::AluEa { op, sz, dn, dst } => {
                let s = self.regs.d[usize::from(dn)] & sz.mask();
                self.modify(bus, dst, sz, (0, 4), |d, ccr| alu::alu(op, sz, d, s, ccr))?;
            }
            Op::AluAddr { op, sz, src, an } => {
                let s = sz.extend(self.operand(bus, src, sz)?);
                let a = &mut self.regs.a[usize::from(an)];
                match op {
                    Alu::Add => *a = a.wrapping_add(s),
                    Alu::Sub => *a = a.wrapping_sub(s),
                    _ => self.regs.ccr = alu::alu(op, Size::L, *a, s, self.regs.ccr).1,
                }
                self.prefetch(bus)?;
                let short = op == Alu::Cmp || sz == Size::L && src.memory();
                bus.idle(if short { 2 } else { 4 });
            }
            Op::AluImm { op, sz, dst } => {
                let s = self.immediate(bus, sz)?;
                if op == Alu::Cmp {
                    let d = self.operand(bus, dst, sz)?;
                    self.regs.ccr = alu::alu(op, sz, d, s, self.regs.ccr).1;
                    self.prefetch(bus)?;
                    if sz == Size::L && !dst.memory() {
                        bus.idle(2);
                    }
                } else {
                    self.modify(bus, dst, sz, (0, 4), |d, ccr| alu::alu(op, sz, d, s, ccr))?;
                }
            }
            Op::ImmSr { op, sz } => {
                let s = self.extension(bus)?;
                bus.idle(8);
                let sr = self.regs.sr();
                let s = if sz == Size::W { s } else { s & 0xFF | if op == Alu::And { 0xFF00 } else { 0 } };
                self.regs.set_sr(match op {
                    Alu::And => sr & s,
                    Alu::Or => sr | s,
                    _ => sr ^ s,
                });
                self.refetch(bus)?;
            }
            Op::Quick { op, n, sz, dst } => {
                if let Ea::A(r) = dst {
                    let a = &mut self.regs.a[usize::from(r)];
                    let n = u32::from(n);
                    *a = if op == Alu::Add { a.wrapping_add(n) } else { a.wrapping_sub(n) };
                    self.prefetch(bus)?;
                    bus.idle(4);
                } else {
                    self.modify(bus, dst, sz, (0, 4), |d, ccr| alu::alu(op, sz, d, u32::from(n), ccr))?;
                }
            }
            Op::Extended { op, sz, mem, x, y } => {
                if !mem {
                    let s = self.regs.d[usize::from(y)] & sz.mask();
                    return self.modify(bus, Ea::D(x), sz, (0, 4), |d, ccr| alu::extended(op, sz, d, s, ccr));
                }
                bus.idle(2);
                let (_, s) = self.read_below(bus, y, sz)?;
                let (addr, d) = self.read_below(bus, x, sz)?;
                let (v, ccr) = alu::extended(op, sz, d, s, self.regs.ccr);
                self.regs.ccr = ccr;
                if sz == Size::L {
                    write16(bus, addr.wrapping_add(2), v as u16)?;
                    self.prefetch(bus)?;
                    write16(bus, addr, (v >> 16) as u16)?;
                } else {
                    self.prefetch(bus)?;
                    write(bus, addr, sz, v)?;
                }
            }
            Op::Cmpm { sz, x, y } => {
                let s = self.operand(bus, Ea::Inc(y), sz)?;
                let d = self.operand(bus, Ea::Inc(x), sz)?;
                self.regs.ccr = alu::alu(Alu::Cmp, sz, d, s, self.regs.ccr).1;
                self.prefetch(bus)?;
            }
            Op::Bcd { op, mem, x, y } => {
                if !mem {
                    let s = self.regs.d[usize::from(y)] & 0xFF;
                    return self.modify(bus, Ea::D(x), Size::B, (2, 0), |d, ccr| alu::bcd(op, d, s, ccr));
                }
                bus.idle(2);
                let (_, s) = self.read_below(bus, y, Size::B)?;
                let (addr, d) = self.read_below(bus, x, Size::B)?;
                let (v, ccr) = alu::bcd(op, d, s, self.regs.ccr);
                self.regs.ccr = ccr;
                self.prefetch(bus)?;
                bus.write8(addr, v as u8);
            }
            Op::Nbcd { ea } => self.modify(bus, ea, Size::B, (2, 0), |v, ccr| alu::bcd(Alu::Sub, 0, v, ccr))?,
            Op::Unary { op: Unary::Tst, sz, ea } => {
                let v = self.operand(bus, ea, sz)?;
                self.regs.ccr = self.regs.ccr & X | alu::nz(sz, v);
                self.prefetch(bus)?;
            }
            Op::Unary { op, sz, ea } => self.modify(bus, ea, sz, (0, 2), |v, ccr| match op {
                Unary::Negx => alu::extended(Alu::Sub, sz, 0, v, ccr),
                Unary::Neg => alu::sub(sz, 0, v, 0),
                Unary::Not => (!v & sz.mask(), ccr & X | alu::nz(sz, !v & sz.mask())),
                Unary::Clr | Unary::Tst => (0, ccr & X | Z),
            })?,
            Op::Tas { ea } => {
                let v = if let Ea::D(r) = ea {
                    let v = self.regs.d[usize::from(r)] & 0xFF;
                    self.regs.d[usize::from(r)] |= 0x80;
                    v
                } else {
                    let addr = self.address(bus, ea, Size::B)?;
                    u32::from(bus.read_modify_write(addr))
                };
                self.regs.ccr = self.regs.ccr & X | alu::nz(Size::B, v);
                self.prefetch(bus)?;
            }
            Op::Scc { cond, ea } => {
                let set = alu::holds(cond, self.regs.ccr);
                let idle = if set { 2 } else { 0 };
                self.modify(bus, ea, Size::B, (idle, 0), |_, ccr| (if set { 0xFF } else { 0 }, ccr))?;
            }
            Op::Dbcc { cond, dn } => {
                if alu::holds(cond, self.regs.ccr) {
                    bus.idle(4);
                    self.extension(bus)?;
                    return self.prefetch(bus);
                }
                bus.idle(2);
                let target = self.regs.pc.wrapping_add(2).wrapping_add(Size::W.extend(u32::from(self.regs.irc)));
                let count = (self.regs.d[usize::from(dn)] as u16).wrapping_sub(1);
                self.set_d(dn, Size::W, u32::from(count));
                if count != 0xFFFF {
                    return self.jump(bus, target);
                }
                // It has fetched where the branch goes before it knows that it does not.
                self.fetch_target(bus, target)?;
                self.extension(bus)?;
                self.prefetch(bus)?;
            }
            Op::Bcc { cond } => {
                let short = self.regs.ir as u8;
                if alu::holds(cond, self.regs.ccr) {
                    bus.idle(2);
                    return self.jump(bus, self.branch_target());
                }
                bus.idle(4);
                if short == 0 {
                    self.extension(bus)?;
                }
                self.prefetch(bus)?;
            }
            Op::Bsr => {
                bus.idle(2);
                let target = self.branch_target();
                let next = self.regs.pc.wrapping_add(if self.regs.ir as u8 == 0 { 4 } else { 2 });
                self.push32(bus, next)?;
                self.jump(bus, target)?;
            }
            Op::Jmp { ea } => {
                let target = self.jump_target(bus, ea)?;
                self.jump(bus, target)?;
            }
            Op::Jsr { ea } => {
                let target = self.jump_target(bus, ea)?;
                let next = self.regs.pc.wrapping_add(if ea.words(Size::W) == 0 { 2 } else { 4 });
                let ir = self.fetch_target(bus, target)?;
                self.regs.pc = target;
                self.push32(bus, next)?;
                self.regs.ir = ir;
                self.regs.irc = fetch(bus, target.wrapping_add(2))?;
            }
            Op::Lea { ea, an } => {
                let addr = self.address(bus, ea, Size::L)?;
                if matches!(ea, Ea::Index(_) | Ea::PcIndex) {
                    bus.idle(2);
                }
                self.regs.a[usize::from(an)] = addr;
                self.prefetch(bus)?;
            }
            Op::Pea { ea } => {
                let addr = self.address(bus, ea, Size::L)?;
                match ea {
                    Ea::AbsW | Ea::AbsL => {
                        self.push32(bus, addr)?;
                        self.prefetch(bus)?;
                    }
                    _ => {
                        if matches!(ea, Ea::Index(_) | Ea::PcIndex) {
                            bus.idle(2);
                        }
                        self.prefetch(bus)?;
                        self.push32(bus, addr)?;
                    }
                }
            }
            Op::Link { an } => {
                let size = Size::W.extend(u32::from(self.extension(bus)?));
                let an = usize::from(an);
                let sp = self.regs.a[7].wrapping_sub(4);
                self.regs.a[7] = sp;
                // With A7, what it pushes is already less by 4.
                write(bus, sp, Size::L, self.regs.a[an])?;
                self.regs.a[an] = sp;
                self.regs.a[7] = sp.wrapping_add(size);
                self.prefetch(bus)?;
            }
            Op::Unlk { an } => {
                let sp = self.regs.a[usize::from(an)];
                let v = read32(bus, sp)?;
                self.regs.a[7] = sp.wrapping_add(4);
                self.regs.a[usize::from(an)] = v;
                self.prefetch(bus)?;
            }
            Op::MovemStore { sz, ea } => self.movem_store(bus, sz, ea)?,
            Op::MovemLoad { sz, ea } => self.movem_load(bus, sz, ea)?,
            Op::Movep { sz, store, dn, an } => {
                let base = self.regs.a[usize::from(an)];
                let mut addr = base.wrapping_add(Size::W.extend(u32::from(self.extension(bus)?)));
                let bytes = sz.bytes();
                let mut v = self.regs.d[usize::from(dn)];
                for i in (0..bytes).rev() {
                    let shift = 8 * i;
                    if store {
                        bus.write8(addr, (v >> shift) as u8);
                    } else {
                        v = v & !(0xFF << shift) | u32::from(bus.read8(addr)) << shift;
                    }
                    addr = addr.wrapping_add(2);
                }
                self.regs.d[usize::from(dn)] = v;
                self.prefetch(bus)?;
            }
            Op::Mul { signed, src, dn } => {
                let s = self.operand(bus, src, Size::W)?;
                self.prefetch(bus)?;
                bus.idle(alu::mul_cycles(signed, s));
                let d = self.regs.d[usize::from(dn)] & 0xFFFF;
                let v = if signed { Size::W.extend(d).wrapping_mul(Size::W.extend(s)) } else { d * s };
                self.regs.d[usize::from(dn)] = v;
                self.regs.ccr = self.regs.ccr & X | alu::nz(Size::L, v);
            }
            Op::Div { signed, src, dn } => {
                let s = self.operand(bus, src, Size::W)?;
                let d = self.regs.d[usize::from(dn)];
                if s == 0 {
                    self.regs.ccr &= X;
                    bus.idle(8);
                    return self.exception(bus, DIVISION_BY_ZERO, self.regs.pc.wrapping_add(2));
                }
                bus.idle(alu::div_cycles(signed, d, s));
                if let Some(v) = alu::div(signed, d, s) {
                    self.regs.d[usize::from(dn)] = v;
                    self.regs.ccr = self.regs.ccr & X | alu::nz(Size::W, v & 0xFFFF);
                } else {
                    self.regs.ccr = self.regs.ccr & !C | V;
                }
                self.prefetch(bus)?;
            }
            Op::Chk { src, dn } => {
                let bound = Size::W.extend(self.operand(bus, src, Size::W)?) as i32;
                let v = Size::W.extend(self.regs.d[usize::from(dn)]) as i32;
                self.prefetch(bus)?;
                self.regs.ccr &= X | N;
                bus.idle(4);
                if v > bound {
                    self.regs.ccr = self.regs.ccr & X | alu::nz(Size::W, v as u32 & 0xFFFF) & N;
                    return self.exception(bus, CHK, self.regs.pc);
                }
                bus.idle(2);
                if v < 0 {
                    self.regs.ccr |= N;
                    return self.exception(bus, CHK, self.regs.pc);
                }
            }
            Op::ShiftReg { op, left, sz, count, dn } => {
                let n = match count {
                    Count::Imm(n) => u32::from(n),
                    Count::D(r) => self.regs.d[usize::from(r)] & 63,
                };
                let (v, ccr) = alu::shift(op, left, sz, self.regs.d[usize::from(dn)], n, self.regs.ccr);
                self.set_d(dn, sz, v);
                self.regs.ccr = ccr;
                self.prefetch(bus)?;
                bus.idle(if sz == Size::L { 4 } else { 2 } + 2 * n);
            }
            Op::ShiftMem { op, left, ea } => {
                self.modify(bus, ea, Size::W, (0, 0), |v, ccr| alu::shift(op, left, Size::W, v, 1, ccr))?;
            }
            Op::Bit { op, dn, ea } => {
                let n = match dn {
                    Some(r) => self.regs.d[usize::from(r)],
                    None => u32::from(self.extension(bus)?),
                };
                self.bit(bus, op, n, ea)?;
            }
            Op::Swap { dn } => {
                let d = &mut self.regs.d[usize::from(dn)];
                *d = d.rotate_left(16);
                self.regs.ccr = self.regs.ccr & X | alu::nz(Size::L, *d);
                self.prefetch(bus)?;
            }
            Op::Ext { sz, dn } => {
                let from = if sz == Size::L { Size::W } else { Size::B };
                let v = from.extend(self.regs.d[usize::from(dn)]) & sz.mask();
                self.set_d(dn, sz, v);
                self.regs.ccr = self.regs.ccr & X | alu::nz(sz, v);
                self.prefetch(bus)?;
            }
            Op::Exg { x, y } => {
                let (a, b) = (self.reg(x), self.reg(y));
                self.set_reg(x, b);
                self.set_reg(y, a);
                self.prefetch(bus)?;
                bus.idle(2);
            }
            Op::MoveUsp { store, an } => {
                if store {
                    self.regs.other_sp = self.regs.a[usize::from(an)];
                } else {
                    self.regs.a[usize::from(an)] = self.regs.other_sp;
                }
                self.prefetch(bus)?;
            }
            Op::MoveFromSr { ea } => {
                let sr = u32::from(self.regs.sr());
                self.modify(bus, ea, Size::W, (2, 0), |_, ccr| (sr, ccr))?;
            }
            Op::MoveToCcr { ea } => {
                let v = self.operand(bus, ea, Size::W)?;
                bus.idle(4);
                self.regs.ccr = v as u8 & 0x1F;
                self.refetch(bus)?;
            }
            Op::MoveToSr { ea } => {
                let v = self.operand(bus, ea, Size::W)?;
                bus.idle(4);
                self.regs.set_sr(v as u16);
                self.refetch(bus)?;
            }
            Op::Trap { n } => {
                bus.idle(4);
                self.exception(bus, TRAP + n, self.regs.pc.wrapping_add(2))?;
            }
            Op::Trapv => {
                self.prefetch(bus)?;
                if self.regs.ccr & V != 0 {
                    self.exception(bus, TRAPV, self.regs.pc)?;
                }
            }
            Op::Rte => {
                let (sr, pc) = self.pop_frame(bus)?;
                self.regs.set_sr(sr);
                self.jump(bus, pc)?;
            }
            Op::Rtr => {
                let (sr, pc) = self.pop_frame(bus)?;
                self.regs.ccr = sr as u8 & 0x1F;
                self.jump(bus, pc)?;
            }
            Op::Rts => {
                let sp = self.regs.a[7];
                let pc = read32(bus, sp)?;
                self.regs.a[7] = sp.wrapping_add(4);
                self.jump(bus, pc)?;
            }
            Op::Nop => self.prefetch(bus)?,
            Op::Stop => {
                bus.idle(4);
                self.regs.set_sr(self.regs.irc);
                self.regs.pc = self.regs.pc.wrapping_add(4);
                self.regs.state = State::Stopped;
            }
            Op::Reset => {
                bus.idle(4);
                bus.reset_devices();
                bus.idle(124);
                self.prefetch(bus)?;
            }
            Op::Illegal => self.refuse(bus, ILLEGAL)?,
            Op::LineA => self.refuse(bus, LINE_A)?,
            Op::LineF => self.refuse(bus, LINE_F)?,
        }
        Ok(())
    }

    /// Takes an exception instead of the instruction.
    #[cold]
    #[inline(never)]
    fn refuse(&mut self, bus: &mut impl Bus, vector: u8) -> Access<()> {
        bus.idle(4);
        self.exception(bus, vector, self.regs.pc)
    }

    /// The end of an instruction that changes the status register: fetches both words of the
    /// next again, as they may come from the other mode's memory.
    fn refetch(&mut self, bus: &mut impl Bus) -> Access<()> {
        self.regs.pc = self.regs.pc.wrapping_add(2);
        self.regs.ir = fetch(bus, self.regs.pc)?;
        self.regs.irc = fetch(bus, self.regs.pc.wrapping_add(2))?;
        Ok(())
    }

    fn reg(&self, r: u8) -> u32 {
        let r = usize::from(r);
        if r < 8 { self.regs.d[r] } else { self.regs.a[r - 8] }
    }

    fn set_reg(&mut self, r: u8, v: u32) {
        let r = usize::from(r);
        *(if r < 8 { &mut self.regs.d[r] } else { &mut self.regs.a[r - 8] }) = v;
    }

    fn move_to(&mut self, bus: &mut impl Bus, sz: Size, src: Ea, dst: Ea) -> Access<()> {
        let v = self.operand(bus, src, sz)?;
        let ccr = self.regs.ccr & X | alu::nz(sz, v);
        match dst {
            Ea::D(r) => {
                self.set_d(r, sz, v);
                self.regs.ccr = ccr;
                self.prefetch(bus)
            }
            Ea::Dec(r) => {
                self.regs.ccr = ccr;
                self.prefetch(bus)?;
                let a = &mut self.regs.a[usize::from(r)];
                if sz == Size::L {
                    *a = a.wrapping_sub(2);
                    write16(bus, *a, v as u16)?;
                    *a = a.wrapping_sub(2);
                    return write16(bus, *a, (v >> 16) as u16);
                }
                *a = a.wrapping_sub(Self::stride(r, sz));
                write(bus, *a, sz, v)
            }
            // The low word of the address is used while it is still the prefetched word.
            Ea::AbsL if src.memory() => {
                let high = u32::from(self.extension(bus)?);
                self.regs.ccr = ccr;
                write(bus, high << 16 | u32::from(self.regs.irc), sz, v)?;
                self.extension(bus)?;
                self.prefetch(bus)
            }
            Ea::Inc(r) => {
                self.regs.ccr = ccr;
                write(bus, self.regs.a[usize::from(r)], sz, v)?;
                let a = &mut self.regs.a[usize::from(r)];
                *a = a.wrapping_add(Self::stride(r, sz));
                self.prefetch(bus)
            }
            _ => {
                let addr = self.address(bus, dst, sz)?;
                self.regs.ccr = ccr;
                write(bus, addr, sz, v)?;
                self.prefetch(bus)
            }
        }
    }

    /// The operand below an address register, for ADDX and its like: a long's low word comes
    /// first.
    fn read_below(&mut self, bus: &mut impl Bus, r: u8, sz: Size) -> Access<(u32, u32)> {
        let a = &mut self.regs.a[usize::from(r)];
        if sz == Size::L {
            *a = a.wrapping_sub(2);
            let low = read16(bus, *a)?;
            *a = a.wrapping_sub(2);
            let high = read16(bus, *a)?;
            return Ok((*a, u32::from(high) << 16 | u32::from(low)));
        }
        *a = a.wrapping_sub(Self::stride(r, sz));
        Ok((*a, read(bus, *a, sz)?))
    }

    fn bit(&mut self, bus: &mut impl Bus, op: BitOp, n: u32, ea: Ea) -> Access<()> {
        let change = |v: u32, mask: u32| match op {
            BitOp::Tst => v,
            BitOp::Chg => v ^ mask,
            BitOp::Clr => v & !mask,
            BitOp::Set => v | mask,
        };
        let z = |ccr: u8, v: u32, mask: u32| ccr & !Z | if v & mask == 0 { Z } else { 0 };
        if let Ea::D(r) = ea {
            let (d, mask) = (self.regs.d[usize::from(r)], 1 << (n & 31));
            self.regs.ccr = z(self.regs.ccr, d, mask);
            self.regs.d[usize::from(r)] = change(d, mask);
            self.prefetch(bus)?;
            let high = if n & 16 != 0 { 2 } else { 0 };
            bus.idle(match op {
                BitOp::Tst => 2,
                BitOp::Clr => 4 + high,
                BitOp::Chg | BitOp::Set => 2 + high,
            });
            return Ok(());
        }
        let mask = 1 << (n & 7);
        if op == BitOp::Tst {
            let v = self.operand(bus, ea, Size::B)?;
            self.regs.ccr = z(self.regs.ccr, v, mask);
            self.prefetch(bus)?;
            if ea == Ea::Imm {
                bus.idle(2);
            }
            return Ok(());
        }
        self.modify(bus, ea, Size::B, (0, 0), |v, ccr| (change(v, mask), z(ccr, v, mask)))
    }

    fn branch_target(&self) -> u32 {
        let offset = match self.regs.ir as u8 {
            0 => Size::W.extend(u32::from(self.regs.irc)),
            short => Size::B.extend(u32::from(short)),
        };
        self.regs.pc.wrapping_add(2).wrapping_add(offset)
    }

    /// Where JMP and JSR go. They do not fetch the word after the last of theirs.
    fn jump_target(&mut self, bus: &mut impl Bus, ea: Ea) -> Access<u32> {
        let word = u32::from(self.regs.irc);
        let here = self.regs.pc.wrapping_add(2);
        Ok(match ea {
            Ea::Ind(r) => self.regs.a[usize::from(r)],
            Ea::AbsL => {
                let high = u32::from(self.extension(bus)?);
                high << 16 | u32::from(self.regs.irc)
            }
            Ea::Index(_) | Ea::PcIndex => {
                bus.idle(6);
                let base = if let Ea::Index(r) = ea { self.regs.a[usize::from(r)] } else { here };
                self.index(base, word as u16)
            }
            _ => {
                bus.idle(2);
                let base = match ea {
                    Ea::Disp(r) => self.regs.a[usize::from(r)],
                    Ea::PcDisp => here,
                    _ => 0,
                };
                base.wrapping_add(Size::W.extend(word))
            }
        })
    }

    fn push32(&mut self, bus: &mut impl Bus, v: u32) -> Access<()> {
        let sp = self.regs.a[7].wrapping_sub(4);
        self.regs.a[7] = sp;
        write(bus, sp, Size::L, v)
    }

    /// The status register and the program counter that an exception pushed.
    fn pop_frame(&mut self, bus: &mut impl Bus) -> Access<(u16, u32)> {
        let sp = self.regs.a[7];
        let high = read16(bus, sp.wrapping_add(2))?;
        let sr = read16(bus, sp)?;
        let low = read16(bus, sp.wrapping_add(4))?;
        self.regs.a[7] = sp.wrapping_add(6);
        Ok((sr, u32::from(high) << 16 | u32::from(low)))
    }

    fn movem_store(&mut self, bus: &mut impl Bus, sz: Size, ea: Ea) -> Access<()> {
        let list = self.extension(bus)?;
        if let Ea::Dec(r) = ea {
            // From A7 down to D0, which the lowest bit is A7 for.
            let r = usize::from(r);
            let mut addr = self.regs.a[r];
            for i in (0..16).filter(|i| list >> i & 1 != 0) {
                let v = self.reg(15 - i);
                addr = addr.wrapping_sub(2);
                write16(bus, addr, v as u16)?;
                if sz == Size::L {
                    addr = addr.wrapping_sub(2);
                    write16(bus, addr, (v >> 16) as u16)?;
                }
            }
            self.regs.a[r] = addr;
            return self.prefetch(bus);
        }
        let mut addr = self.address(bus, ea, sz)?;
        for i in (0..16).filter(|i| list >> i & 1 != 0) {
            write(bus, addr, sz, self.reg(i))?;
            addr = addr.wrapping_add(sz.bytes());
        }
        self.prefetch(bus)
    }

    fn movem_load(&mut self, bus: &mut impl Bus, sz: Size, ea: Ea) -> Access<()> {
        let list = self.extension(bus)?;
        let mut addr = match ea {
            Ea::Inc(r) => {
                // The register is ahead of the access, should that fail.
                let a = &mut self.regs.a[usize::from(r)];
                *a = a.wrapping_add(2);
                a.wrapping_sub(2)
            }
            _ => self.address(bus, ea, sz)?,
        };
        for i in (0..16).filter(|i| list >> i & 1 != 0) {
            let v = read(bus, addr, sz)?;
            self.set_reg(i, sz.extend(v));
            addr = addr.wrapping_add(sz.bytes());
        }
        // It reads one word more than it needs.
        read16(bus, addr)?;
        if let Ea::Inc(r) = ea {
            self.regs.a[usize::from(r)] = addr;
        }
        self.prefetch(bus)
    }
}

fn fetch(bus: &mut impl Bus, addr: u32) -> Access<u16> {
    if addr & 1 != 0 {
        return Err(Fault { addr, read: true, program: true });
    }
    Ok(bus.fetch(addr))
}

fn read16(bus: &mut impl Bus, addr: u32) -> Access<u16> {
    if addr & 1 != 0 {
        return Err(Fault { addr, read: true, program: false });
    }
    Ok(bus.read16(addr))
}

fn write16(bus: &mut impl Bus, addr: u32, v: u16) -> Access<()> {
    if addr & 1 != 0 {
        return Err(Fault { addr, read: false, program: false });
    }
    bus.write16(addr, v);
    Ok(())
}

fn read32(bus: &mut impl Bus, addr: u32) -> Access<u32> {
    let high = read16(bus, addr)?;
    Ok(u32::from(high) << 16 | u32::from(read16(bus, addr.wrapping_add(2))?))
}

fn read(bus: &mut impl Bus, addr: u32, sz: Size) -> Access<u32> {
    match sz {
        Size::B => Ok(u32::from(bus.read8(addr))),
        Size::W => read16(bus, addr).map(u32::from),
        Size::L => read32(bus, addr),
    }
}

fn write(bus: &mut impl Bus, addr: u32, sz: Size, v: u32) -> Access<()> {
    match sz {
        Size::B => bus.write8(addr, v as u8),
        Size::W => write16(bus, addr, v as u16)?,
        Size::L => {
            write16(bus, addr, (v >> 16) as u16)?;
            write16(bus, addr.wrapping_add(2), v as u16)?;
        }
    }
    Ok(())
}

/// Writes a changed operand, a long's low word first.
fn write_back(bus: &mut impl Bus, addr: u32, sz: Size, v: u32) -> Access<()> {
    if sz == Size::L {
        write16(bus, addr.wrapping_add(2), v as u16)?;
        return write16(bus, addr, (v >> 16) as u16);
    }
    write(bus, addr, sz, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bus with something else at each address, which hashes what the processor does.
    #[derive(Default, PartialEq, Debug)]
    struct Hashing(u64);

    impl Hashing {
        fn note(&mut self, kind: u64, a: u32, b: u32) -> u32 {
            for v in [kind, a.into(), b.into()] {
                self.0 = (self.0 ^ v).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
            }
            // Even, for most addresses that come from it to be.
            (a.wrapping_mul(0x9E37_79B1) >> 15) & !1
        }
    }

    impl Bus for Hashing {
        fn idle(&mut self, cycles: u32) {
            self.note(0, cycles, 0);
        }

        fn read16(&mut self, addr: u32) -> u16 {
            self.note(1, addr, 0) as u16
        }

        fn read8(&mut self, addr: u32) -> u8 {
            self.note(2, addr, 0) as u8
        }

        fn write16(&mut self, addr: u32, value: u16) {
            self.note(3, addr, value.into());
        }

        fn write8(&mut self, addr: u32, value: u8) {
            self.note(4, addr, value.into());
        }

        fn fetch(&mut self, addr: u32) -> u16 {
            self.note(5, addr, 0) as u16
        }

        fn read_modify_write(&mut self, addr: u32) -> u8 {
            self.note(6, addr, 0) as u8
        }

        fn reset_devices(&mut self) {
            self.note(7, 0, 0);
        }

        fn acknowledge(&mut self, level: u8) -> u8 {
            self.note(8, level.into(), 0) as u8
        }
    }

    /// [`Cpu::step`] as it was with a look at each instruction before it, whether it is refused.
    fn step_after_a_look(cpu: &mut Cpu, bus: &mut Hashing) {
        let traced = cpu.regs.system & TRACE != 0;
        let opcode = cpu.regs.ir;
        let op = decode::decode(opcode);
        let refused = if op.unknown() {
            Some(match op {
                Op::LineA => LINE_A,
                Op::LineF => LINE_F,
                _ => ILLEGAL,
            })
        } else {
            (!cpu.regs.supervisor() && op.privileged()).then_some(PRIVILEGE)
        };
        let done = if let Some(vector) = refused { cpu.refuse(bus, vector) } else { cpu.execute(bus, op) };
        let done = done.and_then(|()| {
            if traced && refused.is_none() {
                cpu.regs.state = State::Running;
                bus.idle(4);
                cpu.exception(bus, TRACED, cpu.regs.pc)?;
            }
            Ok(())
        });
        if let Err(fault) = done {
            cpu.address_error(bus, fault, opcode);
        }
    }

    #[test]
    fn instructions_are_refused_and_traced_as_with_a_look_at_each_before() {
        for system in [0, SUPERVISOR, TRACE, TRACE | SUPERVISOR] {
            for opcode in 0..=0xFFFF_u16 {
                let seed = u32::from(opcode).wrapping_mul(0x85EB_CA6B);
                // Some are odd, but not the stack pointer: with that, all ends with the processor halted.
                let register = |i: usize| seed.rotate_left(5 * i as u32) & !u32::from(i % 8 != 3);
                let mut cpu = Cpu::default();
                cpu.regs.d = std::array::from_fn(register);
                cpu.regs.a = std::array::from_fn(|i| register(8 + i));
                (cpu.regs.pc, cpu.regs.ir, cpu.regs.irc) = (0x1000, opcode, (seed >> 7) as u16);
                (cpu.regs.ccr, cpu.regs.system) = ((seed >> 25) as u8 & 0x1F, system);
                let (mut old, mut new) = ((cpu.clone(), Hashing::default()), (cpu, Hashing::default()));
                // The second is the first of an exception's routine, or what follows the instruction.
                for _ in 0..2 {
                    step_after_a_look(&mut old.0, &mut old.1);
                    new.0.step(&mut new.1);
                    assert_eq!(new, old, "{opcode:04X} with the system byte {system:02X}");
                    if old.0.regs.state != State::Running {
                        break;
                    }
                }
            }
        }
    }
}
