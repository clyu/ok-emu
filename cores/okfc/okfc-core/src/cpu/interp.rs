//! Cycle-exact 6502 interpreter.
//!
//! Bus access sequences follow "6502_cpu.txt" (John West & Marko Mäkelä) and the nesdev wiki.

use super::opcodes::{Access, AddrMode, Mnemonic, OPCODES};
use super::{Cpu, CpuBus, FLAG_C, FLAG_D, FLAG_I, FLAG_N, FLAG_V, FLAG_Z, VECTOR_IRQ, VECTOR_NMI};

/// Magic constant used by the unstable XAA (ANE) opcode.
const XAA_MAGIC: u8 = 0xEE;
/// Magic constant used by the unstable LXA (ATX) opcode.
const LXA_MAGIC: u8 = 0xFF;

#[inline(always)]
const fn page_crossed(a: u16, b: u16) -> bool {
    a & 0xFF00 != b & 0xFF00
}

impl Cpu {
    /// Execute one instruction (and the interrupt sequence that follows it, if any).
    pub fn step<B: CpuBus>(&mut self, bus: &mut B) {
        if self.jammed {
            // A jammed CPU keeps the bus busy; only reset recovers.
            self.read(bus, 0xFFFF);
            return;
        }
        self.execute_instruction(bus);
        if self.interrupt_pending() {
            self.interrupt(bus);
        }
    }

    /// Execute one instruction without checking for interrupts afterwards.
    pub fn execute_instruction<B: CpuBus>(&mut self, bus: &mut B) {
        let opcode = self.fetch(bus);
        let info = &OPCODES[usize::from(opcode)];
        match info.access {
            Access::Read => {
                let v = self.load_operand(bus, info.mode);
                self.exec_read(info.mnemonic, v);
            }
            Access::Write => self.exec_write(bus, info.mnemonic, info.mode),
            Access::Rmw => {
                if info.mode == AddrMode::Acc {
                    self.dummy_read_pc(bus);
                    self.a = self.rmw_apply(info.mnemonic, self.a);
                } else {
                    let addr = self.store_address(bus, info.mode).0;
                    let v = self.read(bus, addr);
                    self.write(bus, addr, v); // dummy write of the unmodified value
                    let r = self.rmw_apply(info.mnemonic, v);
                    self.write(bus, addr, r);
                }
            }
            Access::None => self.exec_other(bus, info.mnemonic, info.mode),
        }
    }

    /// Hardware interrupt sequence (NMI or IRQ), 7 cycles.
    pub fn interrupt<B: CpuBus>(&mut self, bus: &mut B) {
        // The opcode fetch and the operand read, with the PC increments suppressed.
        self.dummy_read_pc(bus);
        self.dummy_read_pc(bus);
        self.enter_handler(bus, false);
    }

    /// Cycles 3 to 7 of BRK and of the hardware interrupts, which only differ in the B bit
    /// pushed. The vector is chosen after the push of PCL, so an NMI detected by then hijacks
    /// a BRK or an IRQ (nesdev, "Interrupt hijacking"; cpu_interrupts_v2, 2-nmi_and_brk and
    /// 3-nmi_and_irq). An IRQ polled before the hijack is forgotten with the poll.
    fn enter_handler<B: CpuBus>(&mut self, bus: &mut B, brk: bool) {
        self.push(bus, (self.pc >> 8) as u8);
        self.push(bus, self.pc as u8);
        let vector = if self.nmi_detected { VECTOR_NMI } else { VECTOR_IRQ };
        if vector == VECTOR_NMI {
            self.nmi_detected = false;
        }
        let p = self.p_for_push(brk);
        self.push(bus, p);
        self.p |= FLAG_I;
        let lo = self.read_vector(bus, vector);
        let hi = self.read_vector(bus, vector + 1);
        self.pc = u16::from_le_bytes([lo, hi]);
        self.forget_polls();
    }

    // ---------------------------------------------------------------- fetch helpers

    #[inline(always)]
    fn fetch<B: CpuBus>(&mut self, bus: &mut B) -> u8 {
        let v = self.read(bus, self.pc);
        self.pc = self.pc.wrapping_add(1);
        v
    }

    #[inline(always)]
    fn fetch_word<B: CpuBus>(&mut self, bus: &mut B) -> u16 {
        let lo = self.fetch(bus);
        let hi = self.fetch(bus);
        u16::from_le_bytes([lo, hi])
    }

    #[inline(always)]
    fn dummy_read_pc<B: CpuBus>(&mut self, bus: &mut B) {
        self.read(bus, self.pc);
    }

    #[inline(always)]
    fn push<B: CpuBus>(&mut self, bus: &mut B, v: u8) {
        self.write(bus, 0x0100 | u16::from(self.s), v);
        self.s = self.s.wrapping_sub(1);
    }

    #[inline(always)]
    fn pull<B: CpuBus>(&mut self, bus: &mut B) -> u8 {
        self.s = self.s.wrapping_add(1);
        self.read(bus, 0x0100 | u16::from(self.s))
    }

    #[inline(always)]
    fn dummy_read_stack<B: CpuBus>(&mut self, bus: &mut B) {
        self.read(bus, 0x0100 | u16::from(self.s));
    }

    /// Read a 16-bit pointer from zero page (wrapping inside page 0).
    #[inline(always)]
    fn read_zp_pointer<B: CpuBus>(&mut self, bus: &mut B, zp: u8) -> u16 {
        let lo = self.read(bus, u16::from(zp));
        let hi = self.read(bus, u16::from(zp.wrapping_add(1)));
        u16::from_le_bytes([lo, hi])
    }

    // ---------------------------------------------------------------- addressing

    /// Fetch the operand of a read-class instruction, including page-cross dummy reads.
    #[inline(always)]
    fn load_operand<B: CpuBus>(&mut self, bus: &mut B, mode: AddrMode) -> u8 {
        match mode {
            AddrMode::Imm => self.fetch(bus),
            AddrMode::Zp => {
                let a = self.fetch(bus);
                self.read(bus, u16::from(a))
            }
            AddrMode::Zpx | AddrMode::Zpy => {
                let base = self.fetch(bus);
                self.read(bus, u16::from(base));
                let idx = if mode == AddrMode::Zpx { self.x } else { self.y };
                self.read(bus, u16::from(base.wrapping_add(idx)))
            }
            AddrMode::Abs => {
                let a = self.fetch_word(bus);
                self.read(bus, a)
            }
            AddrMode::Abx | AddrMode::Aby => {
                let base = self.fetch_word(bus);
                let idx = if mode == AddrMode::Abx { self.x } else { self.y };
                let eff = base.wrapping_add(u16::from(idx));
                if page_crossed(base, eff) {
                    self.read(bus, (base & 0xFF00) | (eff & 0x00FF));
                }
                self.read(bus, eff)
            }
            AddrMode::Izx => {
                let zp = self.fetch(bus);
                self.read(bus, u16::from(zp));
                let addr = self.read_zp_pointer(bus, zp.wrapping_add(self.x));
                self.read(bus, addr)
            }
            AddrMode::Izy => {
                let zp = self.fetch(bus);
                let base = self.read_zp_pointer(bus, zp);
                let eff = base.wrapping_add(u16::from(self.y));
                if page_crossed(base, eff) {
                    self.read(bus, (base & 0xFF00) | (eff & 0x00FF));
                }
                self.read(bus, eff)
            }
            AddrMode::Imp | AddrMode::Acc | AddrMode::Ind | AddrMode::Rel => {
                unreachable!("read-class instruction with mode {mode:?}")
            }
        }
    }

    /// Compute the effective address of a write/RMW instruction. Indexed modes always perform
    /// the dummy read of the un-fixed address. Returns `(effective, base)`.
    #[inline(always)]
    fn store_address<B: CpuBus>(&mut self, bus: &mut B, mode: AddrMode) -> (u16, u16) {
        match mode {
            AddrMode::Zp => {
                let a = u16::from(self.fetch(bus));
                (a, a)
            }
            AddrMode::Zpx | AddrMode::Zpy => {
                let base = self.fetch(bus);
                self.read(bus, u16::from(base));
                let idx = if mode == AddrMode::Zpx { self.x } else { self.y };
                (u16::from(base.wrapping_add(idx)), u16::from(base))
            }
            AddrMode::Abs => {
                let a = self.fetch_word(bus);
                (a, a)
            }
            AddrMode::Abx | AddrMode::Aby => {
                let base = self.fetch_word(bus);
                let idx = if mode == AddrMode::Abx { self.x } else { self.y };
                let eff = base.wrapping_add(u16::from(idx));
                self.read(bus, (base & 0xFF00) | (eff & 0x00FF));
                (eff, base)
            }
            AddrMode::Izx => {
                let zp = self.fetch(bus);
                self.read(bus, u16::from(zp));
                let addr = self.read_zp_pointer(bus, zp.wrapping_add(self.x));
                (addr, addr)
            }
            AddrMode::Izy => {
                let zp = self.fetch(bus);
                let base = self.read_zp_pointer(bus, zp);
                let eff = base.wrapping_add(u16::from(self.y));
                self.read(bus, (base & 0xFF00) | (eff & 0x00FF));
                (eff, base)
            }
            AddrMode::Imp | AddrMode::Acc | AddrMode::Imm | AddrMode::Ind | AddrMode::Rel => {
                unreachable!("store-class instruction with mode {mode:?}")
            }
        }
    }

    // ---------------------------------------------------------------- ALU

    #[inline(always)]
    fn set_nz(&mut self, v: u8) {
        self.p = (self.p & !(FLAG_N | FLAG_Z)) | (v & FLAG_N) | if v == 0 { FLAG_Z } else { 0 };
    }

    #[inline(always)]
    fn adc(&mut self, m: u8) {
        let a = self.a;
        let sum = u16::from(a) + u16::from(m) + u16::from(self.p & FLAG_C);
        let r = sum as u8;
        self.set_flag(FLAG_C, sum > 0xFF);
        self.set_flag(FLAG_V, (!(a ^ m) & (a ^ r) & 0x80) != 0);
        self.a = r;
        self.set_nz(r);
    }

    #[inline(always)]
    fn sbc(&mut self, m: u8) {
        self.adc(!m);
    }

    #[inline(always)]
    fn compare(&mut self, reg: u8, m: u8) {
        self.set_flag(FLAG_C, reg >= m);
        self.set_nz(reg.wrapping_sub(m));
    }

    #[inline(always)]
    fn asl(&mut self, v: u8) -> u8 {
        self.set_flag(FLAG_C, v & 0x80 != 0);
        let r = v << 1;
        self.set_nz(r);
        r
    }

    #[inline(always)]
    fn lsr(&mut self, v: u8) -> u8 {
        self.set_flag(FLAG_C, v & 0x01 != 0);
        let r = v >> 1;
        self.set_nz(r);
        r
    }

    #[inline(always)]
    fn rol(&mut self, v: u8) -> u8 {
        let c = self.p & FLAG_C;
        self.set_flag(FLAG_C, v & 0x80 != 0);
        let r = (v << 1) | c;
        self.set_nz(r);
        r
    }

    #[inline(always)]
    fn ror(&mut self, v: u8) -> u8 {
        let c = self.p & FLAG_C;
        self.set_flag(FLAG_C, v & 0x01 != 0);
        let r = (v >> 1) | (c << 7);
        self.set_nz(r);
        r
    }

    fn exec_read(&mut self, m: Mnemonic, v: u8) {
        use Mnemonic::*;
        match m {
            LDA => {
                self.a = v;
                self.set_nz(v);
            }
            LDX => {
                self.x = v;
                self.set_nz(v);
            }
            LDY => {
                self.y = v;
                self.set_nz(v);
            }
            LAX => {
                self.a = v;
                self.x = v;
                self.set_nz(v);
            }
            AND => {
                self.a &= v;
                self.set_nz(self.a);
            }
            ORA => {
                self.a |= v;
                self.set_nz(self.a);
            }
            EOR => {
                self.a ^= v;
                self.set_nz(self.a);
            }
            ADC => self.adc(v),
            SBC => self.sbc(v),
            CMP => self.compare(self.a, v),
            CPX => self.compare(self.x, v),
            CPY => self.compare(self.y, v),
            BIT => {
                self.p = (self.p & !(FLAG_N | FLAG_V | FLAG_Z))
                    | (v & (FLAG_N | FLAG_V))
                    | if self.a & v == 0 { FLAG_Z } else { 0 };
            }
            NOP => {}
            LAS => {
                let r = v & self.s;
                self.a = r;
                self.x = r;
                self.s = r;
                self.set_nz(r);
            }
            ANC => {
                self.a &= v;
                self.set_nz(self.a);
                self.set_flag(FLAG_C, self.a & 0x80 != 0);
            }
            ALR => {
                self.a &= v;
                self.a = self.lsr(self.a);
            }
            ARR => {
                let t = self.a & v;
                let r = (t >> 1) | ((self.p & FLAG_C) << 7);
                self.a = r;
                self.set_nz(r);
                self.set_flag(FLAG_C, r & 0x40 != 0);
                self.set_flag(FLAG_V, ((r >> 6) ^ (r >> 5)) & 1 != 0);
            }
            XAA => {
                self.a = (self.a | XAA_MAGIC) & self.x & v;
                self.set_nz(self.a);
            }
            LXA => {
                let r = (self.a | LXA_MAGIC) & v;
                self.a = r;
                self.x = r;
                self.set_nz(r);
            }
            AXS => {
                let t = self.a & self.x;
                self.set_flag(FLAG_C, t >= v);
                self.x = t.wrapping_sub(v);
                self.set_nz(self.x);
            }
            _ => unreachable!("{m:?} is not a read-class instruction"),
        }
    }

    fn exec_write<B: CpuBus>(&mut self, bus: &mut B, m: Mnemonic, mode: AddrMode) {
        use Mnemonic::*;
        let (addr, base) = self.store_address(bus, mode);
        let (addr, value) = match m {
            STA => (addr, self.a),
            STX => (addr, self.x),
            STY => (addr, self.y),
            SAX => (addr, self.a & self.x),
            SHA => sh_store(addr, base, self.a & self.x),
            SHX => sh_store(addr, base, self.x),
            SHY => sh_store(addr, base, self.y),
            TAS => {
                self.s = self.a & self.x;
                sh_store(addr, base, self.s)
            }
            _ => unreachable!("{m:?} is not a write-class instruction"),
        };
        self.write(bus, addr, value);
    }

    fn rmw_apply(&mut self, m: Mnemonic, v: u8) -> u8 {
        use Mnemonic::*;
        match m {
            ASL => self.asl(v),
            LSR => self.lsr(v),
            ROL => self.rol(v),
            ROR => self.ror(v),
            INC => {
                let r = v.wrapping_add(1);
                self.set_nz(r);
                r
            }
            DEC => {
                let r = v.wrapping_sub(1);
                self.set_nz(r);
                r
            }
            SLO => {
                let r = self.asl(v);
                self.a |= r;
                self.set_nz(self.a);
                r
            }
            RLA => {
                let r = self.rol(v);
                self.a &= r;
                self.set_nz(self.a);
                r
            }
            SRE => {
                let r = self.lsr(v);
                self.a ^= r;
                self.set_nz(self.a);
                r
            }
            RRA => {
                let r = self.ror(v);
                self.adc(r);
                r
            }
            DCP => {
                let r = v.wrapping_sub(1);
                self.compare(self.a, r);
                r
            }
            ISB => {
                let r = v.wrapping_add(1);
                self.sbc(r);
                r
            }
            _ => unreachable!("{m:?} is not an RMW instruction"),
        }
    }

    // ---------------------------------------------------------------- control flow & implied

    fn branch<B: CpuBus>(&mut self, bus: &mut B, taken: bool) {
        let offset = self.fetch(bus) as i8;
        if !taken {
            return;
        }
        // Polled before the operand fetch, "but not before the third CPU cycle on a taken
        // branch", and again before a PCH fixup; "either of these polling points (including
        // only being detected at the first one)" triggers the interrupt (nesdev, "Branch
        // instructions and interrupts"; cpu_interrupts_v2, 5-branch_delays_irq).
        let (nmi, irq) = (self.nmi_polled, self.irq_polled);
        self.dummy_read_pc(bus);
        let target = self.pc.wrapping_add_signed(i16::from(offset));
        if page_crossed(self.pc, target) {
            self.read(bus, (self.pc & 0xFF00) | (target & 0x00FF));
            self.nmi_polled |= nmi;
            self.irq_polled |= irq;
        } else {
            self.nmi_polled = nmi;
            self.irq_polled = irq;
        }
        self.pc = target;
    }

    fn exec_other<B: CpuBus>(&mut self, bus: &mut B, m: Mnemonic, mode: AddrMode) {
        use Mnemonic::*;
        match m {
            BPL => self.branch(bus, self.p & FLAG_N == 0),
            BMI => self.branch(bus, self.p & FLAG_N != 0),
            BVC => self.branch(bus, self.p & FLAG_V == 0),
            BVS => self.branch(bus, self.p & FLAG_V != 0),
            BCC => self.branch(bus, self.p & FLAG_C == 0),
            BCS => self.branch(bus, self.p & FLAG_C != 0),
            BNE => self.branch(bus, self.p & FLAG_Z == 0),
            BEQ => self.branch(bus, self.p & FLAG_Z != 0),
            JMP => {
                if mode == AddrMode::Abs {
                    self.pc = self.fetch_word(bus);
                } else {
                    let ptr = self.fetch_word(bus);
                    let lo = self.read(bus, ptr);
                    // The high byte is fetched without carrying into the pointer's page.
                    let hi = self.read(bus, (ptr & 0xFF00) | (ptr.wrapping_add(1) & 0x00FF));
                    self.pc = u16::from_le_bytes([lo, hi]);
                }
            }
            JSR => {
                let lo = self.fetch(bus);
                self.dummy_read_stack(bus);
                self.push(bus, (self.pc >> 8) as u8);
                self.push(bus, self.pc as u8);
                let hi = self.read(bus, self.pc);
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            RTS => {
                self.dummy_read_pc(bus);
                self.dummy_read_stack(bus);
                let lo = self.pull(bus);
                let hi = self.pull(bus);
                self.pc = u16::from_le_bytes([lo, hi]);
                self.dummy_read_pc(bus);
                self.pc = self.pc.wrapping_add(1);
            }
            RTI => {
                self.dummy_read_pc(bus);
                self.dummy_read_stack(bus);
                let p = self.pull(bus);
                self.set_p_from_stack(p);
                let lo = self.pull(bus);
                let hi = self.pull(bus);
                self.pc = u16::from_le_bytes([lo, hi]);
            }
            BRK => {
                // The padding byte is read and skipped.
                self.fetch(bus);
                self.enter_handler(bus, true);
            }
            PHA => {
                self.dummy_read_pc(bus);
                self.push(bus, self.a);
            }
            PHP => {
                self.dummy_read_pc(bus);
                let p = self.p_for_push(true);
                self.push(bus, p);
            }
            PLA => {
                self.dummy_read_pc(bus);
                self.dummy_read_stack(bus);
                self.a = self.pull(bus);
                self.set_nz(self.a);
            }
            PLP => {
                self.dummy_read_pc(bus);
                self.dummy_read_stack(bus);
                let p = self.pull(bus);
                self.set_p_from_stack(p);
            }
            JAM => {
                self.jammed = true;
                // The CPU never reaches another instruction boundary, where a poll is acted on.
                self.forget_polls();
            }
            _ => {
                // Two-cycle implied instructions: the second cycle is a dummy read of PC, and
                // the register effect happens after it (so CLI/SEI change I after polling).
                self.dummy_read_pc(bus);
                match m {
                    CLC => self.p &= !FLAG_C,
                    SEC => self.p |= FLAG_C,
                    CLI => self.p &= !FLAG_I,
                    SEI => self.p |= FLAG_I,
                    CLD => self.p &= !FLAG_D,
                    SED => self.p |= FLAG_D,
                    CLV => self.p &= !FLAG_V,
                    TAX => {
                        self.x = self.a;
                        self.set_nz(self.x);
                    }
                    TAY => {
                        self.y = self.a;
                        self.set_nz(self.y);
                    }
                    TXA => {
                        self.a = self.x;
                        self.set_nz(self.a);
                    }
                    TYA => {
                        self.a = self.y;
                        self.set_nz(self.a);
                    }
                    TSX => {
                        self.x = self.s;
                        self.set_nz(self.x);
                    }
                    TXS => self.s = self.x,
                    INX => {
                        self.x = self.x.wrapping_add(1);
                        self.set_nz(self.x);
                    }
                    INY => {
                        self.y = self.y.wrapping_add(1);
                        self.set_nz(self.y);
                    }
                    DEX => {
                        self.x = self.x.wrapping_sub(1);
                        self.set_nz(self.x);
                    }
                    DEY => {
                        self.y = self.y.wrapping_sub(1);
                        self.set_nz(self.y);
                    }
                    NOP => {}
                    _ => unreachable!("unhandled implied instruction {m:?}"),
                }
            }
        }
    }
}

/// Address/value glitch of the SHA/SHX/SHY/TAS family: the stored value is ANDed with the
/// high byte of the base address plus one, and on a page crossing the high byte of the
/// target address is replaced by that same AND.
#[inline(always)]
fn sh_store(eff: u16, base: u16, reg: u8) -> (u16, u8) {
    let hi_plus_1 = ((base >> 8) as u8).wrapping_add(1);
    let value = reg & hi_plus_1;
    let addr = if page_crossed(base, eff) { (u16::from((eff >> 8) as u8 & reg) << 8) | (eff & 0x00FF) } else { eff };
    (addr, value)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::super::{Cpu, CpuBus, FLAG_I};

    /// 64 KiB flat RAM that records every bus cycle.
    struct LogBus {
        mem: Vec<u8>,
        log: Vec<(char, u16, u8)>,
        nmi: bool,
        irq: bool,
        /// The NMI line is also high from the end of this bus cycle (counted from 1) on.
        nmi_from: usize,
        /// The IRQ line is also high at the end of these bus cycles.
        irq_during: Range<usize>,
    }

    impl LogBus {
        fn new(program_at: u16, program: &[u8]) -> Self {
            let mut mem = vec![0u8; 0x10000];
            mem[usize::from(program_at)..usize::from(program_at) + program.len()].copy_from_slice(program);
            Self { mem, log: Vec::new(), nmi: false, irq: false, nmi_from: usize::MAX, irq_during: 0..0 }
        }
    }

    impl CpuBus for LogBus {
        fn read(&mut self, addr: u16) -> u8 {
            let v = self.mem[usize::from(addr)];
            self.log.push(('R', addr, v));
            v
        }
        fn write(&mut self, addr: u16, value: u8) {
            self.mem[usize::from(addr)] = value;
            self.log.push(('W', addr, value));
        }
        fn peek(&self, addr: u16) -> u8 {
            self.mem[usize::from(addr)]
        }
        fn nmi_line(&self) -> bool {
            self.nmi || self.log.len() >= self.nmi_from
        }
        fn irq_line(&self) -> bool {
            self.irq || self.irq_during.contains(&self.log.len())
        }
    }

    fn cpu_at(pc: u16) -> Cpu {
        Cpu { pc, s: 0xFD, ..Cpu::new() }
    }

    const NMI_HANDLER: u16 = 0x9000;
    const IRQ_HANDLER: u16 = 0xA000;
    /// A BNE at $8000 taken to $8012, in its page.
    const SAME_PAGE: (u16, u16) = (0x8000, 0x8012);
    /// A BNE at $80FC taken to $810E, over a page.
    const OVER_A_PAGE: (u16, u16) = (0x80FC, 0x810E);

    /// The PC after one [`Cpu::step`] of a taken branch, with the lines raised as given.
    fn pc_after_branch((at, _): (u16, u16), nmi_from: usize, irq_during: Range<usize>) -> u16 {
        let mut bus = LogBus::new(at, &[0xD0, 0x10]);
        bus.mem[0xFFFA..=0xFFFB].copy_from_slice(&NMI_HANDLER.to_le_bytes());
        bus.mem[0xFFFE..=0xFFFF].copy_from_slice(&IRQ_HANDLER.to_le_bytes());
        bus.nmi_from = nmi_from;
        bus.irq_during = irq_during;
        let mut cpu = Cpu { p: 0x20, ..cpu_at(at) };
        cpu.step(&mut bus);
        cpu.pc
    }

    #[test]
    fn a_branch_in_its_page_polls_only_before_its_operand() {
        let (never, none) = (usize::MAX, 0..0);
        assert_eq!(pc_after_branch(SAME_PAGE, never, none.clone()), SAME_PAGE.1);
        assert_eq!(pc_after_branch(SAME_PAGE, 1, none.clone()), NMI_HANDLER);
        assert_eq!(pc_after_branch(SAME_PAGE, 2, none), SAME_PAGE.1);
        assert_eq!(pc_after_branch(SAME_PAGE, never, 1..2), IRQ_HANDLER);
        assert_eq!(pc_after_branch(SAME_PAGE, never, 2..4), SAME_PAGE.1);
    }

    #[test]
    fn a_branch_over_a_page_polls_again_before_the_fixup() {
        let (never, none) = (usize::MAX, 0..0);
        assert_eq!(pc_after_branch(OVER_A_PAGE, 1, none.clone()), NMI_HANDLER);
        assert_eq!(pc_after_branch(OVER_A_PAGE, 3, none.clone()), NMI_HANDLER);
        assert_eq!(pc_after_branch(OVER_A_PAGE, 4, none), OVER_A_PAGE.1);
        assert_eq!(pc_after_branch(OVER_A_PAGE, never, 1..2), IRQ_HANDLER);
        assert_eq!(pc_after_branch(OVER_A_PAGE, never, 2..3), OVER_A_PAGE.1);
        assert_eq!(pc_after_branch(OVER_A_PAGE, never, 3..4), IRQ_HANDLER);
        assert_eq!(pc_after_branch(OVER_A_PAGE, never, 4..5), OVER_A_PAGE.1);
    }

    #[test]
    fn lda_abs_x_page_cross_does_dummy_read() {
        // LDA $12F0,X with X=$20 → dummy read $1210, real read $1310.
        let mut bus = LogBus::new(0x8000, &[0xBD, 0xF0, 0x12]);
        bus.mem[0x1310] = 0x42;
        let mut cpu = Cpu { x: 0x20, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(cpu.a, 0x42);
        let addrs: Vec<_> = bus.log.iter().map(|&(k, a, _)| (k, a)).collect();
        assert_eq!(addrs, [('R', 0x8000), ('R', 0x8001), ('R', 0x8002), ('R', 0x1210), ('R', 0x1310)]);
    }

    #[test]
    fn inc_abs_x_bus_pattern() {
        // INC $0200,X (X=1): fetch×3, dummy read, read, dummy write old, write new.
        let mut bus = LogBus::new(0x8000, &[0xFE, 0x00, 0x02]);
        bus.mem[0x0201] = 0x7F;
        let mut cpu = Cpu { x: 1, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(
            bus.log,
            [
                ('R', 0x8000, 0xFE),
                ('R', 0x8001, 0x00),
                ('R', 0x8002, 0x02),
                ('R', 0x0201, 0x7F),
                ('R', 0x0201, 0x7F),
                ('W', 0x0201, 0x7F),
                ('W', 0x0201, 0x80),
            ]
        );
    }

    #[test]
    fn jsr_rts_round_trip() {
        // $8000: JSR $9000 ; $9000: RTS
        let mut bus = LogBus::new(0x8000, &[0x20, 0x00, 0x90]);
        bus.mem[0x9000] = 0x60;
        let mut cpu = cpu_at(0x8000);
        cpu.execute_instruction(&mut bus);
        assert_eq!((cpu.pc, cpu.s), (0x9000, 0xFB));
        assert_eq!(&bus.mem[0x01FC..=0x01FD], &[0x02, 0x80]);
        cpu.execute_instruction(&mut bus);
        assert_eq!((cpu.pc, cpu.s), (0x8003, 0xFD));
        assert_eq!(bus.log.len(), 12);
    }

    #[test]
    fn nmi_edge_is_taken_once() {
        // NOP; NOP; NOP with NMI asserted from the start; NMI vector → $9000.
        let mut bus = LogBus::new(0x8000, &[0xEA, 0xEA, 0xEA]);
        bus.mem[0xFFFA] = 0x00;
        bus.mem[0xFFFB] = 0x90;
        bus.mem[0x9000] = 0xEA;
        bus.nmi = true;
        let mut cpu = cpu_at(0x8000);
        cpu.step(&mut bus);
        assert_eq!(cpu.pc, 0x9000);
        assert!(cpu.flag(FLAG_I));
        // The line stays high: no new edge, no second NMI.
        cpu.step(&mut bus);
        assert_eq!(cpu.pc, 0x9001);
    }

    #[test]
    fn cli_delays_irq_by_one_instruction() {
        // CLI; NOP; NOP with IRQ asserted. The IRQ is taken after the NOP that follows CLI.
        let mut bus = LogBus::new(0x8000, &[0x58, 0xEA, 0xEA]);
        bus.mem[0xFFFE] = 0x00;
        bus.mem[0xFFFF] = 0xA0;
        bus.irq = true;
        let mut cpu = Cpu { p: 0x24, ..cpu_at(0x8000) };
        cpu.step(&mut bus); // CLI
        assert_eq!(cpu.pc, 0x8001);
        cpu.step(&mut bus); // NOP, then IRQ
        assert_eq!(cpu.pc, 0xA000);
        // Pushed P has B clear and I clear.
        assert_eq!(bus.mem[0x01FB] & 0x14, 0x00);
    }

    #[test]
    fn sei_still_takes_pending_irq() {
        let mut bus = LogBus::new(0x8000, &[0x78, 0xEA]);
        bus.mem[0xFFFE] = 0x00;
        bus.mem[0xFFFF] = 0xA0;
        bus.irq = true;
        let mut cpu = Cpu { p: 0x20, ..cpu_at(0x8000) };
        cpu.step(&mut bus); // SEI, IRQ was polled before I got set
        assert_eq!(cpu.pc, 0xA000);
        // The pushed copy of P already has I set.
        assert_eq!(bus.mem[0x01FB] & FLAG_I, FLAG_I);
    }

    #[test]
    fn jmp_indirect_page_wrap_bug() {
        let mut bus = LogBus::new(0x8000, &[0x6C, 0xFF, 0x02]);
        bus.mem[0x02FF] = 0x34;
        bus.mem[0x0200] = 0x12;
        bus.mem[0x0300] = 0x99;
        let mut cpu = cpu_at(0x8000);
        cpu.execute_instruction(&mut bus);
        assert_eq!(cpu.pc, 0x1234);
    }

    #[test]
    fn branch_cycle_counts() {
        // BNE +2 (taken, same page) = 3 cycles; BNE to another page = 4 cycles; not taken = 2.
        let mut bus = LogBus::new(0x80F0, &[0xD0, 0x02]);
        let mut cpu = cpu_at(0x80F0);
        cpu.execute_instruction(&mut bus);
        assert_eq!((cpu.pc, bus.log.len()), (0x80F4, 3));

        let mut bus = LogBus::new(0x80F0, &[0xD0, 0x20]);
        let mut cpu = cpu_at(0x80F0);
        cpu.execute_instruction(&mut bus);
        assert_eq!((cpu.pc, bus.log.len()), (0x8112, 4));

        let mut bus = LogBus::new(0x80F0, &[0xF0, 0x20]);
        let mut cpu = cpu_at(0x80F0);
        cpu.execute_instruction(&mut bus);
        assert_eq!((cpu.pc, bus.log.len()), (0x80F2, 2));
    }

    #[test]
    fn reset_sequence() {
        let mut bus = LogBus::new(0xFFFC, &[0x04, 0xC0]);
        let mut cpu = Cpu::new();
        cpu.reset(&mut bus);
        assert_eq!((cpu.pc, cpu.s, cpu.p), (0xC004, 0xFD, 0x24));
        assert_eq!(bus.log.len(), 7);
        assert!(bus.log.iter().all(|&(k, _, _)| k == 'R'));
    }

    #[test]
    fn unofficial_arr_flags() {
        use super::super::{FLAG_C, FLAG_N, FLAG_V, FLAG_Z};
        // A=$FF, C=1: result $FF, C=bit6=1, V=bit6^bit5=0.
        let mut bus = LogBus::new(0x8000, &[0x6B, 0xFF]);
        let mut cpu = Cpu { a: 0xFF, p: 0x21, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(cpu.a, 0xFF);
        assert_eq!(cpu.p & (FLAG_N | FLAG_Z | FLAG_C | FLAG_V), FLAG_N | FLAG_C);
        // A=$40, C=0: result $20, C=0, V=0^1=1.
        let mut bus = LogBus::new(0x8000, &[0x6B, 0xFF]);
        let mut cpu = Cpu { a: 0x40, p: 0x20, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(cpu.a, 0x20);
        assert_eq!(cpu.p & (FLAG_N | FLAG_Z | FLAG_C | FLAG_V), FLAG_V);
    }

    #[test]
    fn unofficial_axs_and_las() {
        use super::super::FLAG_C;
        let mut bus = LogBus::new(0x8000, &[0xCB, 0x10]);
        let mut cpu = Cpu { a: 0xF0, x: 0x3C, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(cpu.x, 0x20);
        assert!(cpu.flag(FLAG_C));

        let mut bus = LogBus::new(0x8000, &[0xBB, 0x00, 0x03]);
        bus.mem[0x0300] = 0xF3;
        let mut cpu = cpu_at(0x8000);
        cpu.execute_instruction(&mut bus);
        assert_eq!((cpu.a, cpu.x, cpu.s), (0xF1, 0xF1, 0xF1));
    }

    #[test]
    fn unofficial_shx_address_glitch() {
        // SHX $12F0,Y with Y=$20 crosses a page: value = X & $13, target high byte = $13 & X.
        let mut bus = LogBus::new(0x8000, &[0x9E, 0xF0, 0x12]);
        let mut cpu = Cpu { x: 0x05, y: 0x20, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(bus.log.last(), Some(&('W', 0x0110, 0x01)));
        // Without a page crossing the address is untouched.
        let mut bus = LogBus::new(0x8000, &[0x9E, 0xF0, 0x12]);
        let mut cpu = Cpu { x: 0x05, y: 0x05, ..cpu_at(0x8000) };
        cpu.execute_instruction(&mut bus);
        assert_eq!(bus.log.last(), Some(&('W', 0x12F5, 0x01)));
    }

    #[test]
    fn jam_halts_until_reset() {
        let mut bus = LogBus::new(0x8000, &[0x02, 0xEA]);
        let mut cpu = cpu_at(0x8000);
        cpu.step(&mut bus);
        assert!(cpu.jammed);
        cpu.step(&mut bus);
        assert_eq!(cpu.pc, 0x8001);
    }

    #[test]
    fn jam_takes_no_interrupt_polled_in_its_cycle() {
        for latched in
            [Cpu { nmi_detected: true, ..cpu_at(0x8000) }, Cpu { irq_asserted: true, p: 0x20, ..cpu_at(0x8000) }]
        {
            let mut bus = LogBus::new(0x8000, &[0x02, 0xEA]);
            bus.mem[0xFFFA..=0xFFFB].copy_from_slice(&NMI_HANDLER.to_le_bytes());
            bus.mem[0xFFFE..=0xFFFF].copy_from_slice(&IRQ_HANDLER.to_le_bytes());
            let mut cpu = latched;
            cpu.step(&mut bus);
            assert!(cpu.jammed);
            assert_eq!((cpu.pc, cpu.s, bus.log.len()), (0x8001, 0xFD, 1));
        }
    }

    #[test]
    fn cycle_counts_match_table() {
        use super::super::opcodes::{AddrMode, Mnemonic, OPCODES};
        // Every non-control-flow opcode, without page crossings, must take exactly the
        // number of cycles listed in the opcode table.
        for info in OPCODES.iter() {
            if info.mnemonic.is_branch()
                || matches!(info.mnemonic, Mnemonic::JAM | Mnemonic::BRK)
                || matches!(info.mode, AddrMode::Ind)
            {
                continue;
            }
            let mut bus = LogBus::new(0x8000, &[info.opcode, 0x10, 0x02]);
            // Pointers in zero page for the indirect modes.
            bus.mem[0x0010] = 0x00;
            bus.mem[0x0011] = 0x03;
            let mut cpu = cpu_at(0x8000);
            cpu.execute_instruction(&mut bus);
            assert_eq!(bus.log.len(), usize::from(info.cycles), "opcode {:02X} {:?}", info.opcode, info.mnemonic);
        }
    }
}
