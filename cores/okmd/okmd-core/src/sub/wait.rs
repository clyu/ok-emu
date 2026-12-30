//! The loops in which the Z80 waits: iterations of them that change nothing but the time are gone
//! past at once.
//!
//! A sound driver waits for most of a frame, in a few instructions, for an interrupt or for the
//! time of the next sample. Two kinds of loops are gone past:
//!
//! - DJNZ to itself, which counts B down;
//! - those that leave the registers as they found them, of instructions that only look at registers
//!   and at RAM ([`Wait`]). While the Z80 is brought up to the 68000 nothing else writes to its RAM,
//!   so that each iteration does what the one before did, in the same time.
//!
//! Both end at the instruction before which an interrupt is taken, or the Z80 has caught up: the
//! same as without any of this.

use std::ops::Range;

use super::Sub;
use crate::clock::Z80_DIVIDER;
use crate::z80::{B, Cpu};

/// The instructions of a loop looked at, at most.
const MOST: usize = 16;

/// DJNZ to itself, and the time of one that jumps.
const COUNT_DOWN: [u8; 2] = [0x10, 0xFE];
const COUNT_TIME: u64 = 13 * Z80_DIVIDER;

/// The prefix of instructions that no loop to go past has: some reach the refresh counter.
const EXTENDED: u8 = 0xED;

/// The processor before an instruction of a loop, but for its refresh counter.
#[derive(Debug, Clone, Default)]
struct Step {
    cpu: Cpu,
    /// The time from the start of the iteration, and how far the refresh counter went in it.
    time: u64,
    refreshes: u8,
}

/// What is known of the loop that runs. It holds until something else than reads of RAM happens
/// ([`Wait::forget`]).
#[derive(Debug, Clone, Default)]
pub(super) struct Wait {
    /// The processor as the last jump back left it, if it is known.
    head: Option<Cpu>,
    /// The instructions of an iteration that leaves all as it was, `count` of them and the end, or
    /// none yet.
    steps: [Step; MOST + 1],
    count: usize,
    /// Which of them is next, if the loop is what goes on.
    at: usize,
}

impl Wait {
    /// The Z80 wrote something, or read what may change, or its RAM may be another.
    #[inline]
    pub(super) fn forget(&mut self) {
        self.head = None;
        self.count = 0;
    }

    /// The Z80 may have written something, but the loop that it last came to the start of may still wait:
    /// an iteration that is noted tells.
    #[inline]
    pub(super) fn forget_steps(&mut self) {
        self.count = 0;
    }

    /// The processor `cpu` is where it left the loop.
    fn goes_on(&self, cpu: &Cpu) -> bool {
        self.count != 0 && same(cpu, &self.steps[self.at].cpu)
    }

    /// The jump back came to `cpu`. Gives whether the iteration that it ended left all as it was, and
    /// the next is to be noted.
    fn repeats(&mut self, cpu: &Cpu) -> bool {
        if self.count != 0 && same(cpu, &self.steps[0].cpu) {
            self.at = 0;
            return false;
        }
        if self.head.as_ref().is_some_and(|head| same(cpu, head)) {
            return true;
        }
        self.head = Some(cpu.clone());
        self.count = 0;
        false
    }

    /// Goes from the instruction that is next, at `time`, to the first one from `until` on.
    fn pass(&mut self, cpu: &mut Cpu, time: &mut u64, until: u64) {
        if until <= *time {
            return;
        }
        let (from, end) = (&self.steps[self.at], &self.steps[self.count]);
        let start = *time - from.time;
        let (mut times, rest) = ((until - start) / end.time, (until - start) % end.time);
        self.at = (0..self.count).find(|&i| self.steps[i].time >= rest).unwrap_or_else(|| {
            times += 1;
            0
        });
        let to = &self.steps[self.at];
        let refreshes = (times as u8).wrapping_mul(end.refreshes).wrapping_add(to.refreshes);
        let refresh = refreshed(cpu.refresh, refreshes.wrapping_sub(from.refreshes));
        *cpu = Cpu { refresh, ..to.cpu.clone() };
        *time = start + times * end.time + to.time;
    }
}

/// The refresh counter `n` opcodes later.
pub(super) fn refreshed(refresh: u8, n: u8) -> u8 {
    refresh & 0x80 | refresh.wrapping_add(n) & 0x7F
}

/// The registers are alike, but for the refresh counter.
fn same(a: &Cpu, b: &Cpu) -> bool {
    a.pc == b.pc && Cpu { refresh: b.refresh, ..a.clone() } == *b
}

impl super::Bus {
    /// Goes on in the loop that the Z80 waited in as it was brought up last, if `cpu` is still there.
    #[inline]
    pub(super) fn go_on_waiting(&mut self, cpu: &mut Cpu, until: u64, interrupt: &Range<u64>) {
        let Sub { wait, time, .. } = &mut self.sub;
        if wait.goes_on(cpu) {
            wait.pass(cpu, time, undisturbed(cpu, *time, until, interrupt));
        }
    }

    /// After a jump back to `cpu.pc`: if a loop starts there that only waits, goes on to the end of
    /// the wait.
    #[inline(never)]
    pub(super) fn wait_in_loop(&mut self, cpu: &mut Cpu, until: u64, interrupt: &Range<u64>) {
        let sub = &mut self.sub;
        let until = undisturbed(cpu, sub.time, until, interrupt);
        if until <= sub.time {
            return;
        }
        let Some(code) = sub.ram.bytes.get(usize::from(cpu.pc)..).and_then(|c| c.first_chunk()) else { return };
        if *code == COUNT_DOWN {
            // The last one goes on behind the loop.
            let times = (until - sub.time).div_ceil(COUNT_TIME).min(u64::from(cpu.r[B].wrapping_sub(1)));
            if times != 0 {
                cpu.r[B] = cpu.r[B].wrapping_sub(times as u8);
                cpu.refresh = refreshed(cpu.refresh, times as u8);
                cpu.wz = cpu.pc;
                sub.time += times * COUNT_TIME;
            }
            return;
        }
        if sub.wait.repeats(cpu) && !self.note_loop(cpu, until) {
            return;
        }
        let Sub { wait, time, .. } = &mut self.sub;
        if wait.goes_on(cpu) {
            wait.pass(cpu, time, until);
        }
    }

    /// Runs an iteration, noting the state before each instruction, up to `until` at most. Gives
    /// whether the loop is known then.
    fn note_loop(&mut self, cpu: &mut Cpu, until: u64) -> bool {
        let (start, refresh, enabled) = (self.sub.time, cpu.refresh, cpu.iff1);
        for i in 0..=MOST {
            let step = &mut self.sub.wait.steps[i];
            step.cpu.clone_from(cpu);
            step.time = self.sub.time - start;
            step.refreshes = cpu.refresh.wrapping_sub(refresh) & 0x7F;
            if i != 0 && same(cpu, &self.sub.wait.steps[0].cpu) {
                (self.sub.wait.count, self.sub.wait.at) = (i, 0);
                return true;
            }
            let extended = self.sub.ram.bytes.get(usize::from(cpu.pc)).is_none_or(|&op| op == EXTENDED);
            if extended || cpu.iff1 != enabled || self.sub.time >= until {
                break;
            }
            self.pass_events(self.sub.time);
            cpu.step(self);
            if self.sub.wait.head.is_none() {
                break;
            }
        }
        self.sub.wait.head = None;
        false
    }
}

/// How long from `time` on, up to `until`, no interrupt is taken from `cpu`, one that leaves the
/// flag IFF1 alone.
fn undisturbed(cpu: &Cpu, time: u64, until: u64, interrupt: &Range<u64>) -> u64 {
    match cpu.iff1 {
        true if time < interrupt.start => until.min(interrupt.start),
        true if time < interrupt.end => time,
        _ => until,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::Bus;
    use crate::cart::{Cartridge, Region};
    use crate::io::Pad;
    use crate::vdp::timing::LINE;

    /// A console's bus whose Z80 is to run `code`, with `handler` at the interrupts' address.
    fn bus(code: &[u8], handler: &[u8]) -> Bus {
        crate::vdp::prepare();
        crate::fm::prepare();
        let rom: Vec<u8> = (0..0x1_0000_u32).map(|i| ((i * 7) >> 3) as u8).collect();
        let mut bus = Bus::new(&Cartridge::parse(&rom).unwrap(), Region::Americas, [Pad::ThreeButtons; 2]).unwrap();
        // im 1; ld sp,$1F00; jp $0080
        bus.sub.ram.bytes[..8].copy_from_slice(&[0xED, 0x56, 0x31, 0x00, 0x1F, 0xC3, 0x80, 0x00]);
        bus.sub.ram.bytes[0x38..0x38 + handler.len()].copy_from_slice(handler);
        bus.sub.ram.bytes[0x80..0x80 + code.len()].copy_from_slice(code);
        bus.sub.reset = false;
        bus
    }

    /// Brings the Z80 up to `until` an instruction at a time, none of them gone past.
    fn catch_up_slowly(bus: &mut Bus, until: u64) {
        while bus.sub.time < until {
            bus.sub.wait.forget();
            bus.catch_up_sub(bus.sub.time + 1);
        }
    }

    /// Pieces of programs, each of which ends some time as long as interrupts come: the handler puts 1
    /// into E and at $1000.
    const PIECES: [&[u8]; 21] = [
        &[0x7A, 0xB3, 0x28, 0xFC],                   // ld a,d; or e; jr z,-4
        &[0x3A, 0x00, 0x10, 0xB7, 0x28, 0xFA],       // ld a,($1000); or a; jr z,-6
        &[0xDD, 0xCB, 0x01, 0x46, 0x28, 0xFA],       // bit 0,(ix+1); jr z,-6
        &[0x06, 0xB3, 0x10, 0xFE],                   // ld b,$B3; djnz to itself
        &[0x04, 0x10, 0xFE, 0x05, 0x10, 0xFE],       // inc b; djnz to itself; dec b; djnz to itself
        &[0x06, 0x03, 0x0D, 0x20, 0xFD, 0x10, 0xFE], // ld b,3; dec c; jr nz,-3; djnz to itself
        &[0xFB, 0x7B, 0xB7, 0xF3, 0x28, 0xFA],       // ei; ld a,e; or a; di; jr z,-6
        &[0xFB, 0x7B, 0xB7, 0x28, 0xFB],             // ei; ld a,e; or a; jr z,-5
        &[0xED, 0x5F, 0xE6, 0x40, 0x28, 0xFA],       // ld a,r; and $40; jr z,-6
        &[0xED, 0x5F, 0xE6, 0x40, 0x20, 0xFA],       // ld a,r; and $40; jr nz,-6
        // The YM2612 is busy after a write: ld ($4001),a; ld a,($4000); and $80; jr nz,-7
        &[0x32, 0x01, 0x40, 0x3A, 0x00, 0x40, 0xE6, 0x80, 0x20, 0xF9],
        &[0x3E, 0x80, 0x3A, 0x55, 0x80, 0x7B, 0xB7, 0x28, 0xF9], // ld a,($8055); ld a,e; or a; jr z,-7
        &[0x7B, 0x32, 0x00, 0x11, 0xB7, 0x28, 0xF9],             // ld a,e; ld ($1100),a; or a; jr z,-7
        &[0xAF, 0x32, 0x02, 0x10, 0x3A, 0x02, 0x10, 0x3C, 0x32, 0x02, 0x10, 0x20, 0xF7], // counts at $1002
        &[0x3E, 0x05, 0xEE, 0x01, 0x1C, 0x1D, 0x28, 0xFA],       // ld a,5; xor 1; inc e; dec e; jr z,-6
        &[0xFB, 0x76],                                           // ei; halt
        &[0x76, 0x7B, 0xB7, 0x28, 0xFB],                         // halt; ld a,e; or a; jr z,-5
        &[0xDD, 0x7D, 0xFD, 0x23, 0x7B, 0xB7, 0x28, 0xF8],       // ld a,ixl; inc iy; ld a,e; or a; jr z,-8
        &[0xDB, 0x00, 0x7B, 0xB7, 0x28, 0xFA],                   // in a,(0); ld a,e; or a; jr z,-6
        // ld a,($1000); or a; exx; ld a,b; or c; exx; ld a,e; or a; jr z,-12
        &[0x3A, 0x00, 0x10, 0xB7, 0xD9, 0x78, 0xB1, 0xD9, 0x7B, 0xB7, 0x28, 0xF4],
        // More than are noted: ld a,e; sixteen times nop; or a; jr z,-20
        &[0x7B, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xB7, 0x28, 0xEC],
    ];

    #[test]
    fn iterations_gone_past_change_what_they_would() {
        let mut state = 1_u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(0x915F_77F5).wrapping_add(1);
            ((u64::from(state) * u64::from(below)) >> 32) as u32
        };
        let mut known = 0;
        for round in 0..150 {
            let mut code = Vec::new();
            for _ in 0..=random(4) {
                // ld ix,$0FFF; xor a; ld e,a; ld d,a; ld ($1000),a, and mostly ei.
                code.extend([0xDD, 0x21, 0xFF, 0x0F, 0xAF, 0x5F, 0x57, 0x32, 0x00, 0x10]);
                code.push(if random(8) == 0 { 0 } else { 0xFB });
                code.extend(PIECES[random(PIECES.len() as u32) as usize]);
            }
            // ei; jp to the first.
            code.extend([0xFB, 0xC3, 0x80, 0x00]);
            // push af; ld a,1; ld ($1000),a; ld e,a; pop af; ei; ret: or it leaves E, or interrupts off.
            let mut handler = [0xF5, 0x3E, 0x01, 0x32, 0x00, 0x10, 0x5F, 0xF1, 0xFB, 0xC9];
            handler[6] = [0x5F, 0x5F, 0x5F, 0x00][random(4) as usize];
            handler[8] = [0xFB, 0xFB, 0xFB, 0x00][random(4) as usize];
            let (mut fast, mut slow) = (bus(&code, &handler), bus(&code, &handler));
            let refresh = random(0x100) as u8;
            (fast.sub.cpu.refresh, slow.sub.cpu.refresh) = (refresh, refresh);
            // Three frames, in steps of any length up to a line.
            let most = [20, 64, 300, LINE as u32 / 7][random(4) as usize];
            while fast.clock < 3 * 128_000 {
                let clock = fast.clock + 1 + u64::from(random(most));
                // The 68000 writes to its RAM.
                let poked = (random(4000) == 0).then(|| (0x1000 + random(3) as usize, random(3) as u8));
                for bus in [&mut fast, &mut slow] {
                    bus.clock = clock;
                    bus.catch_up_vdp();
                    if let Some((at, v)) = poked {
                        bus.sub.ram_mut()[at] = v;
                    }
                }
                fast.catch_up_sub(clock * 7);
                catch_up_slowly(&mut slow, clock * 7);
                known += usize::from(fast.sub.wait.count != 0);
                let seen = |b: &Bus| (b.sub.cpu.clone(), b.sub.time, b.clock, b.sub.recent);
                assert_eq!(seen(&fast), seen(&slow), "round {round}, cycle {clock}, {code:02X?}");
            }
            assert_eq!(fast.sub.ram.bytes, slow.sub.ram.bytes);
        }
        assert!(known > 10_000, "{known}");
    }

    #[test]
    fn a_count_that_a_jump_leads_to_leaves_what_it_would() {
        // ld b,9; ld hl,$0088; jr to the end; djnz to itself; jr to itself; jp (hl), which leaves WZ.
        let code = [0x06, 0x09, 0x21, 0x88, 0x00, 0x18, 0x05, 0x00, 0x10, 0xFE, 0x18, 0xFE, 0xE9];
        let (mut fast, mut slow) = (bus(&code, &[]), bus(&code, &[]));
        for cycles in (50..250).step_by(20) {
            fast.catch_up_sub(cycles * Z80_DIVIDER);
            catch_up_slowly(&mut slow, cycles * Z80_DIVIDER);
            assert_eq!((&fast.sub.cpu, fast.sub.time), (&slow.sub.cpu, slow.sub.time));
        }
        assert_eq!(fast.sub.cpu.pc, 0x8A);
    }

    #[test]
    fn a_wait_is_gone_past_at_once() {
        // Hours of the console's time, which no test could wait for: ld a,d; or e; jr z to it.
        let until = 1 << 50;
        let mut bus = bus(&[0x7A, 0xB3, 0x28, 0xFC], &[]);
        bus.catch_up_sub(until);
        assert!((until..until + 12 * Z80_DIVIDER).contains(&bus.sub.time));
        assert!((0x80..=0x82).contains(&bus.sub.cpu.pc));
        assert_eq!(bus.sub.wait.count, 3);
    }

    #[test]
    fn a_count_ends_as_it_would() {
        // ld b,0; djnz to itself; jr to itself: 256 of them, the last without a jump.
        let mut bus = bus(&[0x06, 0x00, 0x10, 0xFE, 0x18, 0xFE], &[]);
        // im 1; ld sp; jp; ld b
        let start = 8 + 10 + 10 + 7;
        bus.catch_up_sub((start + 255 * 13) * Z80_DIVIDER);
        assert_eq!((bus.sub.cpu.pc, bus.sub.cpu.r[B], bus.sub.time), (0x82, 1, (start + 255 * 13) * Z80_DIVIDER));
        bus.catch_up_sub(bus.sub.time + 1);
        assert_eq!((bus.sub.cpu.pc, bus.sub.cpu.r[B], bus.sub.time), (0x84, 0, (start + 255 * 13 + 8) * Z80_DIVIDER));
    }
}
