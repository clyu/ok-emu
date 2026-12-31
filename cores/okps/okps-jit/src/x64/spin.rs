//! Loops of a few instructions that do nothing but read a device's register until it gives something else, or
//! until a register has counted down: how programs wait for a byte of a controller, or for the GPU.
//!
//! [`super::wait`] looks for loops only where an event comes, and has the interpreter run them. Most of these are
//! over with the first event that comes, a hundred iterations after they began. So they are found as they are
//! compiled ([`Spin::of`]): each iteration does what the one before did if the device gives the same. Where the
//! clock says that just one iteration lies between two reads ([`Spins::skip`]), those that follow are skipped, up
//! to where the device may give something else or an event comes.

use okps_core::bus::Board;

use super::wait::equal;
use crate::frontend::{Alu, Block, Cond, End, Op, Operand, Part};

/// Such a loop, which is a block that leads to itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spin {
    pub pc: u32,
    /// Its instructions. Each takes a cycle, but for the time of the one read.
    pub insns: u32,
    /// The register that counts iterations, or 0,
    pub count: u8,
    /// and what each adds to it.
    pub step: u32,
}

impl Spin {
    pub fn of(block: &Block) -> Option<Self> {
        let [.., last, slot] = &block.insns[..] else { return None };
        let (Op::Branch { to, .. } | Op::Jump { to, .. }) = last.op else { return None };
        // What the last instruction loads would be on its way as the next iteration begins.
        if block.end != End::Jump || to != block.pc || slot.op.is_load() {
            return None;
        }
        let mut reads = 0;
        // The registers that an iteration has from the one before, and those that it changes, by their bits,
        let (mut taken, mut changed) = (0u32, 0u32);
        // and the one that a value is on its way to.
        let mut loading = 0;
        for insn in &block.insns {
            match insn.op {
                Op::Alu { .. } | Op::Shift { .. } | Op::Branch { .. } | Op::Jump { .. } => {}
                Op::Load { part: Part::Byte | Part::Half | Part::Word, .. } => reads += 1,
                _ => return None,
            }
            for r in 1..32 {
                taken |= u32::from(insn.op.takes(r)) << r & !changed;
            }
            changed |= std::mem::take(&mut loading);
            let to = 1 << insn.op.changes() & !1;
            *(if insn.op.is_load() { &mut loading } else { &mut changed }) |= to;
        }
        let kept = taken & changed;
        let count = if kept == 0 { 0 } else { kept.trailing_zeros() as u8 };
        let mut step = 0;
        for insn in block.insns.iter().filter(|insn| count != 0 && (insn.op.takes(count) || insn.op.changes() == count))
        {
            match insn.op {
                Op::Alu { op: Alu::Add, d, s, t: Operand::Imm(by), overflows: false }
                    if (d, s) == (count, count) && step == 0 =>
                {
                    step = by;
                }
                Op::Branch { cond: Cond::Equal | Cond::NotEqual, s, t, .. } if s == 0 || t == 0 => {}
                _ => return None,
            }
        }
        let known = reads == 1 && kept & (kept.wrapping_sub(1)) == 0;
        known.then_some(Self { pc: block.pc, insns: block.insns.len() as u32, count, step })
    }
}

/// Where no loop starts.
pub const NOWHERE: u32 = 1;

/// A read of a device in such a loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Read {
    /// Where the loop starts,
    pc: u32,
    /// what was read,
    value: u32,
    /// and the clock after that.
    clock: u64,
}

/// What the read of such a loop is told, and what is known of the one before.
#[derive(Debug, Default)]
pub struct Spins {
    /// [`Spin::pc`],
    pub pc: u32,
    /// [`Spin::insns`]
    pub insns: u32,
    /// and [`Spin::step`].
    pub step: u32,
    /// The value of [`Spin::count`] at the read, and after it that with the iterations that were skipped.
    pub count: u32,
    /// The last read since the dispatcher entered compiled code.
    last: Read,
    /// The loop that iterations were skipped of last: where it starts, and its instructions.
    known: (u32, u32),
    /// The instructions of all iterations that were skipped.
    pub skipped: u64,
}

impl Spins {
    /// The offset of [`Read::pc`] of the last one, which compiled code makes [`NOWHERE`] where a branch leaves
    /// such a loop before its end.
    pub const LAST: usize = std::mem::offset_of!(Self, last) + std::mem::offset_of!(Read, pc);

    /// The dispatcher enters compiled code. What came before may have been anything, such as the instructions
    /// that the cache has in place of a loop's.
    pub fn enter(&mut self) {
        self.last.pc = NOWHERE;
    }

    /// Whether the instruction at `pc` is one of the loop that iterations were skipped of last.
    pub fn has(&self, pc: u32) -> bool {
        pc.wrapping_sub(self.known.0) < 4 * self.known.1
    }

    /// The loop has read `value` at `addr`, which began at `before`: for how many cycles it goes on with nothing but
    /// iterations that do the same, the last of which ends its read `need` cycles before an event at least. These
    /// are skipped if the program goes on from that read.
    #[inline]
    pub fn skip(&mut self, bus: &Board, addr: u32, value: u32, before: u64, need: u64) -> u64 {
        let (pc, clock, insns) = (self.pc, bus.clock, u64::from(self.insns));
        let last = std::mem::replace(&mut self.last, Read { pc, value, clock });
        // Any other way from there to here takes longer than those instructions: with a line of the cache to be
        // filled, DMA, a handler, or code past the loop that leads back. Only what a branch out of it leads to may
        // not, for which compiled code forgets the read.
        if last != (Read { pc, value, clock: before.wrapping_sub(insns) }) {
            return 0;
        }
        let Some(steady) = bus.steady_until(addr & 0x1FFF_FFFF) else { return 0 };
        let end = steady.min(bus.sched.deadline().saturating_sub(need));
        let cycles = clock - before + insns;
        let mut times = end.saturating_sub(clock + 1) / cycles;
        if self.step != 0 {
            // From the iteration before this one on, no branch may find that it is 0.
            let before = self.count.wrapping_sub(self.step);
            times = times.min(equal((before, self.step), (0, 0)).saturating_sub(1));
            self.count = self.count.wrapping_add(self.step.wrapping_mul(times as u32));
        }
        if times > 0 {
            self.known = (pc, self.insns);
        }
        self.skipped += times * insns;
        self.last.clock += times * cycles;
        times * cycles
    }
}

#[cfg(test)]
mod tests {
    use okps_core::asm::{Asm, reg::*};
    use okps_core::system::{PlayStation, Setup};

    use super::*;
    use crate::frontend::decode_block;

    /// The register that counts and what each iteration adds to it, for a loop that `build` makes from the label
    /// "again" on.
    fn spin(build: impl FnOnce(&mut Asm)) -> Option<(u32, i32)> {
        let mut console = PlayStation::new(Setup::default()).unwrap();
        let mut a = Asm::new(0x8001_0000);
        build(a.label("again"));
        a.label("out").jr(RA).nop();
        for (i, w) in a.finish().0.into_iter().enumerate() {
            console.bus.set_ram_word(0x1_0000 + 4 * i as u32, w);
        }
        let block = decode_block(&console.bus, 0x8001_0000);
        Spin::of(&block).map(|spin| {
            assert_eq!((spin.pc, spin.insns as usize), (block.pc, block.insns.len()));
            (spin.count.into(), spin.step as i32)
        })
    }

    #[test]
    fn loops_whose_iterations_are_alike_are_found() {
        // As programs have them: for a byte of a controller, and for the GPU, up to a count.
        assert_eq!(spin(|a| _ = a.lhu(V0, 4, V1).nop().andi(V0, V0, 2).beq(V0, ZERO, "again").nop()), Some((0, 0)));
        let gpu = |a: &mut Asm| {
            a.lw(V0, 4, A0).nop().and(V0, V0, A1).bne(V0, ZERO, "out").addiu(V1, V1, -1).bne(V1, ZERO, "again").nop();
        };
        assert_eq!(spin(gpu), Some((V1, -1)));
        // The address computed in each, and a jump.
        let jump = |a: &mut Asm| _ = a.lui(V0, 0x1F80).lw(V0, 0x1814, V0).nop().bltz(V0, "out").nop().j("again").nop();
        assert_eq!(spin(jump), Some((0, 0)));
        assert_eq!(spin(|a| _ = a.lw(V0, 0, A0).jal("again").addiu(T0, T0, 2)), Some((T0, 2)));
        // What takes the register before what is loaded arrives has what the iteration before loaded.
        assert_eq!(spin(|a| _ = a.lw(V0, 0, A0).beq(V0, ZERO, "again").nop()), None);
        assert_eq!(spin(|a| _ = a.lui(V0, 1).lw(V0, 0, A0).beq(V0, ZERO, "again").nop()), Some((0, 0)));
    }

    #[test]
    fn other_loops_are_not() {
        type Build = fn(&mut Asm);
        let loops: [(&str, Build); 15] = [
            ("one without a read", |a| _ = a.addiu(T0, T0, -1).bne(T0, ZERO, "again").nop()),
            ("two reads", |a| _ = a.lw(V0, 0, A0).lw(V1, 0, A0).nop().bne(V0, V1, "again").nop()),
            ("a read as it ends", |a| _ = a.b("again").lw(V0, 0, A0)),
            ("a part of a word", |a| _ = a.lwl(V0, 0, A0).nop().beq(V0, ZERO, "again").nop()),
            ("a store", |a| _ = a.lw(V0, 0, A0).nop().sw(V0, 0, A1).beq(V0, ZERO, "again").nop()),
            ("a jump by a register", |a| _ = a.lw(V0, 0, A0).nop().jr(RA).nop()),
            ("one that leads elsewhere", |a| _ = a.nop().label("in").lw(V0, 0, A0).nop().beq(V0, ZERO, "in").nop()),
            ("a product", |a| _ = a.lw(V0, 0, A0).nop().mult(V0, V0).b("again").nop()),
            ("two counts", |a| _ = a.lw(V0, 0, A0).addiu(T0, T0, 1).bne(T0, ZERO, "again").addiu(T1, T1, 1)),
            ("a count that is added to twice", |a| {
                a.lw(V0, 0, A0).addiu(T0, T0, 1).bne(T0, ZERO, "again").addiu(T0, T0, 1);
            }),
            ("a count that changes otherwise", |a| _ = a.lw(V0, 0, A0).sll(T0, T0, 1).bne(T0, ZERO, "again").nop()),
            ("a count that overflows", |a| _ = a.lw(V0, 0, A0).addi(T0, T0, 1).bne(T0, ZERO, "again").nop()),
            ("a count up to a value", |a| _ = a.lw(V0, 0, A0).addiu(T0, T0, 1).bne(T0, T1, "again").nop()),
            ("a count by its sign", |a| _ = a.lw(V0, 0, A0).addiu(T0, T0, -1).bgtz(T0, "again").nop()),
            ("a count that something takes", |a| {
                a.lw(V0, 0, A0).addiu(T0, T0, -1).andi(T2, T0, 1).bne(T0, ZERO, "again").nop();
            }),
        ];
        for (what, build) in loops {
            assert_eq!(spin(build), None, "{what}");
        }
    }
}
