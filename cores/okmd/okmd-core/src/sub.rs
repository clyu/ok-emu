//! The Z80 and its bus: 8 KiB of RAM, the YM2612, and a window of 32 KiB to the 68000's bus.
//!
//! The Z80 runs behind the 68000 and is brought up to it ([`Bus::catch_up_sub`]) before the 68000
//! reaches for anything that both can, and at every line, or more often while it uses the window:
//! so what that takes from the 68000 comes close to when it does.
//!
//! The interpreter runs it, or an [`Engine`] that leaves some of its instructions to that
//! ([`Bus::sub_engine`]).
//!
//! Reference: "The bus system" in Kabuto's notes on the hardware
//! (<https://plutiedev.com/mirror/kabuto-hardware-notes>), for the time that the window takes, and that the
//! 68000 is off the bus until the Z80's access ends; <http://gendev.spritesmind.net/forum/viewtopic.php?t=1842>
//! for the VDP, which does not end a write before its FIFO has room.

pub mod ahead;
mod wait;

use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::bus::Bus;
use crate::clock::{CPU_DIVIDER, Z80_DIVIDER};
use crate::vdp::timing::LINE;
use crate::z80;
use wait::Wait;

/// Bytes of its RAM.
pub const RAM_SIZE: usize = 0x2000;

/// Bytes that a jump goes back at most in a loop that is looked at for one that only waits.
pub const LONGEST_LOOP: u16 = 32;

/// What an access through the window to the 68000's bus takes from either on average: master
/// clocks of the Z80, and cycles of the 68000.
const WINDOW_DELAY: u64 = 50;
const WINDOW_STALL: u64 = 11;

/// Where the addresses begin that are not the Z80's alone: the VDP's and the window's.
const SHARED: u16 = 0x7F00;

/// Cycles of the 68000 after which the Z80 is brought up to it: longer than a line, at whose end it
/// is in any case, or while it reads much through the window, and for some time after, less.
const STEP: u64 = 512;
const BUSY_STEP: u64 = 64;
const BUSY_TIME: u64 = 0x8000;

/// What runs the Z80's code compiled, where it can, in place of the interpreter. It must leave the
/// processor, the time and all that the Z80 reaches as the interpreter would.
pub trait Engine: std::any::Any + std::fmt::Debug + Send {
    /// Runs instructions of `cpu`, which is not halted and which no interrupt is requested from, on
    /// `bus`: each that starts before the master clock `end`, which is ahead, up to the first that it
    /// leaves to the interpreter, or after one that has it leave ([`Sub::leave`]). It reaches the bus
    /// through [`Bus::read_from_sub`], [`Bus::write_from_sub`] and [`Ram`] alone.
    fn run(&mut self, cpu: &mut z80::Cpu, bus: &mut Bus, end: u64) -> Stop;

    /// The loop at `head`, for which [`Engine::run`] stopped with [`Stop::Loop`], was gone past iterations
    /// of (`waits`), or was not found to do nothing but wait.
    fn looked(&mut self, head: u16, waits: bool);
}

/// Why an [`Engine`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The next instruction starts at the end or after it, or the last one had it leave.
    End,
    /// The next instruction is the interpreter's.
    Interpret,
    /// It came to the start of a loop of [`LONGEST_LOOP`] at most, which may only wait.
    Loop,
}

/// The Z80's RAM, and of which of its bytes an [`Engine`] has compiled code: whatever changes one
/// tells it ([`Sub::code_changed`]).
#[derive(Debug, Clone)]
#[repr(C)]
pub struct Ram {
    pub bytes: [u8; RAM_SIZE],
    /// Not 0 for each byte that compiled code rests on.
    pub code: [u8; RAM_SIZE],
}

impl Ram {
    /// Nothing is known of what an engine compiled from it.
    fn new(bytes: [u8; RAM_SIZE]) -> Box<Self> {
        Box::new(Self { bytes, code: [0; RAM_SIZE] })
    }
}

/// How save states hold the RAM.
mod ram {
    use serde::{Deserializer, Serializer};

    use super::Ram;
    use crate::arrays::bytes;

    pub fn serialize<S: Serializer>(ram: &Ram, s: S) -> Result<S::Ok, S::Error> {
        bytes::serialize(&ram.bytes, s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Box<Ram>, D::Error> {
        Ok(Ram::new(*bytes::deserialize(d)?))
    }
}

fn yes() -> bool {
    true
}

/// The Z80's side.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sub {
    pub cpu: z80::Cpu,
    #[serde(with = "ram")]
    ram: Box<Ram>,
    /// A byte of RAM that compiled code rests on ([`Ram::code`]) has changed, or may have: any if the
    /// RAM is another. The engine takes it back.
    #[serde(skip, default = "yes")]
    pub code_changed: bool,
    /// The upper 9 bits of the addresses that the window shows.
    pub bank: u16,
    /// The 68000 asks for the bus,
    pub requested: bool,
    /// and keeps the Z80 in reset.
    pub reset: bool,
    /// The master clock up to which it has run.
    pub(crate) time: u64,
    /// How far the VDP was ahead of the Z80, which is brought up after it, when that wrote the first word
    /// to it since the last time.
    #[serde(skip)]
    pub(crate) ahead: Option<u64>,
    /// It is to stop after the instruction that runs ([`Bus::join`]).
    #[serde(skip)]
    pub leave: bool,
    /// Accesses through the window that the 68000 has not waited for yet.
    window: u64,
    /// Those since [`Sub::adapt`] was called, and those before that since the last time.
    recent: [u64; 2],
    /// The cycle of the 68000 until which the Z80 is to be brought up more often, and how often now.
    busy: u64,
    pub(crate) step: u64,
    #[serde(skip)]
    wait: Wait,
}

impl Default for Sub {
    fn default() -> Self {
        Self {
            cpu: z80::Cpu { sp: 0xFFFF, ..z80::Cpu::default() },
            ram: Ram::new([0; RAM_SIZE]),
            code_changed: true,
            bank: 0,
            requested: false,
            reset: true,
            time: 0,
            ahead: None,
            leave: false,
            window: 0,
            recent: [0; 2],
            busy: 0,
            step: STEP,
            wait: Wait::default(),
        }
    }
}

impl Sub {
    /// The 68000 has the bus.
    pub fn stopped(&self) -> bool {
        self.requested && !self.reset
    }

    pub fn ram(&self) -> &[u8; RAM_SIZE] {
        &self.ram.bytes
    }

    /// For a change from outside: the loop that the Z80 waits in may be no more, nor the code that was
    /// compiled.
    pub fn ram_mut(&mut self) -> &mut [u8; RAM_SIZE] {
        self.wait.forget();
        self.code_changed = true;
        &mut self.ram.bytes
    }

    /// The RAM for an engine: to mark what it compiles, and for the code that it compiles to reach. What
    /// writes to a byte that is marked sets [`Sub::code_changed`].
    pub fn ram_of_engine(&mut self) -> &mut Ram {
        &mut self.ram
    }

    #[inline(always)]
    fn store(&mut self, addr: u16, v: u8) {
        self.wait.forget();
        let at = usize::from(addr) % RAM_SIZE;
        if self.ram.code[at] != 0 && self.ram.bytes[at] != v {
            self.code_changed = true;
        }
        self.ram.bytes[at] = v;
    }

    /// The master clock up to which the Z80 has run.
    pub fn time(&self) -> u64 {
        self.time
    }

    /// For an engine, which has run it up to `time`.
    pub fn ran_to(&mut self, time: u64) {
        self.time = time;
    }

    /// Chooses at the 68000's cycle `clock` when to bring the Z80 up next, so that the 68000 loses the
    /// time of a few accesses at once and not of a whole line's.
    pub(crate) fn adapt(&mut self, clock: u64) {
        if self.recent[0] + self.recent[1] > 2 {
            self.busy = clock + BUSY_TIME;
        }
        self.recent = [0, self.recent[0]];
        self.step = if clock < self.busy { BUSY_STEP } else { STEP };
    }

    /// The cycles that the 68000 loses for the accesses through the window that it has not waited for yet.
    #[inline]
    fn lose_for_window(&mut self) -> u64 {
        let accesses = std::mem::take(&mut self.window);
        self.recent[0] += accesses;
        accesses * WINDOW_STALL
    }

    pub(crate) fn reset(&mut self) {
        self.cpu.reset();
        self.reset = true;
        self.bank = 0;
    }
}

impl Bus {
    /// Runs the Z80 up to the master clock `until`, by whole instructions.
    pub fn catch_up_sub(&mut self, until: u64) {
        self.sub.ahead = None;
        self.go_on_sub(until);
    }

    /// The same after some of its instructions have run in the event that brings it up.
    pub(crate) fn go_on_sub(&mut self, until: u64) {
        self.run_sub(until);
        self.clock += self.sub.lose_for_window();
    }

    /// Runs the Z80 up to `until`, or to an instruction that has it leave ([`Sub::leave`]).
    fn run_sub(&mut self, until: u64) {
        if self.sub.time >= until {
            return;
        }
        if self.sub.requested || self.sub.reset {
            self.sub.time = until;
            return;
        }
        // Taken out, as its accesses need all of the bus.
        let mut cpu = std::mem::take(&mut self.sub.cpu);
        let mut engine = self.sub_engine.take();
        let interrupt = self.vdp.z80_interrupt();
        let interrupt = interrupt..interrupt + LINE;
        self.go_on_waiting(&mut cpu, until, &interrupt);
        while self.sub.time < until && !self.sub.leave {
            let requested = interrupt.contains(&self.sub.time);
            if cpu.halted && !(requested && cpu.iff1) {
                // Nothing but time and the refresh counter goes on.
                let end = if self.sub.time < interrupt.start { until.min(interrupt.start) } else { until };
                let times = (end - self.sub.time).div_ceil(4 * Z80_DIVIDER);
                self.sub.time += times * 4 * Z80_DIVIDER;
                cpu.refresh = wait::refreshed(cpu.refresh, times as u8);
                cpu.hold = false;
                continue;
            }
            if requested && cpu.takes_interrupts() {
                self.pass_events(self.sub.time);
                cpu.interrupt(self, 0xFF);
                continue;
            }
            // As long as no interrupt comes, nothing else needs a look.
            let end = if self.sub.time < interrupt.start { until.min(interrupt.start) } else { until };
            if !requested && let Some(engine) = engine.as_deref_mut() {
                self.run_engine(engine, &mut cpu, end, until, &interrupt);
                continue;
            }
            loop {
                self.step_sub(&mut cpu, until, &interrupt);
                if requested || cpu.halted || self.sub.time >= end || self.sub.leave {
                    break;
                }
            }
        }
        self.sub_engine = engine;
        self.sub.cpu = cpu;
    }

    /// Runs an instruction in the interpreter, and goes past the iterations of the loop that it jumps
    /// back in, if that only waits.
    #[inline(always)]
    fn step_sub(&mut self, cpu: &mut z80::Cpu, until: u64, interrupt: &Range<u64>) {
        let from = cpu.pc;
        self.pass_events(self.sub.time);
        cpu.step(self);
        if from.wrapping_sub(cpu.pc) < LONGEST_LOOP && !self.sub.leave {
            self.wait_in_loop(cpu, until, interrupt);
        }
    }

    /// Runs the Z80, which no interrupt is requested from, up to `end` or a HALT with `engine`, and in the
    /// interpreter what that leaves to it.
    fn run_engine(
        &mut self,
        engine: &mut dyn Engine,
        cpu: &mut z80::Cpu,
        end: u64,
        until: u64,
        interrupt: &Range<u64>,
    ) {
        while self.sub.time < end && !cpu.halted && !self.sub.leave {
            // Compiled code does not tell what it writes.
            self.sub.wait.forget_steps();
            match engine.run(cpu, self, end) {
                Stop::End => {}
                Stop::Loop => {
                    let (head, time) = (cpu.pc, self.sub.time);
                    self.wait_in_loop(cpu, until, interrupt);
                    engine.looked(head, self.sub.time != time);
                }
                Stop::Interpret => self.step_sub(cpu, until, interrupt),
            }
        }
    }

    /// What the Z80 reads at `addr`, for an [`Engine`]: as an access `clocks` after the master clock `start`,
    /// which is that of its instruction, later by what that has waited for other accesses. Gives the clock
    /// after it too, which is later if the Z80 had to wait.
    pub fn read_from_sub(&mut self, addr: u16, start: u64, clocks: u32) -> (u8, u64) {
        self.sub.time = start + u64::from(clocks);
        if addr >= SHARED {
            self.pass_events_before_access(start);
        }
        let v = self.read_at(addr);
        if addr >= SHARED {
            self.accessed();
        }
        (v, self.sub.time)
    }

    /// The same for a write.
    pub fn write_from_sub(&mut self, addr: u16, value: u8, start: u64, clocks: u32) -> u64 {
        self.sub.time = start + u64::from(clocks);
        if addr >= SHARED {
            self.pass_events_before_access(start);
        }
        self.write_at(addr, value);
        if addr >= SHARED {
            self.accessed();
        }
        self.sub.time
    }

    /// Reads the Z80's space at the master clock `time`.
    pub(crate) fn read_sub(&mut self, addr: u16, time: u64) -> u8 {
        match addr >> 12 {
            0..=3 => self.sub.ram.bytes[usize::from(addr) % RAM_SIZE],
            4 | 5 => self.sound.read_fm(time),
            7 if addr & 0xFFE0 == 0x7F00 => self.read_vdp_for_sub(addr, time),
            _ => 0xFF,
        }
    }

    /// Writes to it at the master clock `time`; gives when the processor that does goes on.
    pub(crate) fn write_sub(&mut self, addr: u16, v: u8, time: u64) -> u64 {
        self.sub.wait.forget();
        match addr >> 12 {
            0..=3 => self.sub.store(addr, v),
            4 | 5 => self.sound.write_fm(time, addr as u8 & 3, v),
            6 if addr < 0x6100 => self.sub.bank = self.sub.bank >> 1 | u16::from(v & 1) << 8,
            7 if addr & 0xFFE0 == 0x7F00 => {
                return self.write8_for_sub(0xC0_0000 | u32::from(addr & 0x1F), v, time);
            }
            _ => {}
        }
        time
    }

    fn window_addr(&self, addr: u16) -> u32 {
        u32::from(self.sub.bank) << 15 | u32::from(addr & 0x7FFF)
    }

    /// What the Z80 reads.
    #[inline(always)]
    fn read_at(&mut self, addr: u16) -> u8 {
        if addr < 0x4000 { self.sub.ram.bytes[usize::from(addr) % RAM_SIZE] } else { self.read_outside(addr) }
    }

    /// What the Z80 writes.
    #[inline(always)]
    fn write_at(&mut self, addr: u16, value: u8) {
        if addr < 0x4000 {
            self.sub.store(addr, value);
        } else {
            self.write_outside(addr, value);
        }
    }

    /// What it reads outside of its RAM.
    #[inline(never)]
    fn read_outside(&mut self, addr: u16) -> u8 {
        if addr < 0x8000 {
            self.sub.wait.forget();
            return self.read_sub(addr, self.sub.time);
        }
        self.window();
        let from = self.window_addr(addr);
        self.read16_for_sub(from & !1).to_be_bytes()[(from & 1) as usize]
    }

    #[inline(never)]
    fn write_outside(&mut self, addr: u16, value: u8) {
        let until = if addr < 0x8000 {
            self.write_sub(addr, value, self.sub.time)
        } else {
            self.window();
            let to = self.window_addr(addr);
            self.write8_for_sub(to, value, self.sub.time)
        };
        if until != self.sub.time {
            // The Z80 keeps the 68000's bus while it waits.
            self.lose((until - self.sub.time).div_ceil(CPU_DIVIDER));
            self.sub.time = until;
        }
    }

    /// Has the Z80 wait for the 68000's bus.
    fn window(&mut self) {
        self.sub.wait.forget();
        let (from, until) = self.held;
        if (from..until).contains(&self.sub.time) {
            self.sub.time = until;
        }
        self.sub.time += WINDOW_DELAY;
        self.sub.window += 1;
    }
}

/// The bus as the Z80 sees it. Most accesses are to its RAM.
impl z80::Bus for Bus {
    #[inline(always)]
    fn fetch(&mut self, addr: u16) -> u8 {
        let v = self.read_at(addr);
        self.sub.time += 4 * Z80_DIVIDER;
        v
    }

    #[inline(always)]
    fn read(&mut self, addr: u16) -> u8 {
        self.sub.time += 3 * Z80_DIVIDER;
        self.read_at(addr)
    }

    #[inline(always)]
    fn write(&mut self, addr: u16, value: u8) {
        self.sub.time += 3 * Z80_DIVIDER;
        self.write_at(addr, value);
    }

    /// Nothing is connected to the ports.
    fn input(&mut self, _: u16) -> u8 {
        self.sub.time += 4 * Z80_DIVIDER;
        0xFF
    }

    fn output(&mut self, _: u16, _: u8) {
        self.sub.time += 4 * Z80_DIVIDER;
    }

    fn idle(&mut self, cycles: u32) {
        self.sub.time += u64::from(cycles) * Z80_DIVIDER;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::{Cartridge, Region};
    use crate::io::Pad;
    use crate::m68k::Bus as _;

    /// A console's bus whose Z80 writes to `addr`, where its window shows $C00000, `blocks` times 16 bytes,
    /// and stops. The VDP puts what it gets into VRAM, with the display on or off.
    fn writing(addr: u16, blocks: u8, display: bool) -> Bus {
        crate::vdp::prepare();
        crate::fm::prepare();
        let cart = Cartridge::parse(&[0; 0x1_0000]).unwrap();
        let mut bus = Bus::new(&cart, Region::Americas, [Pad::ThreeButtons; 2]).unwrap();
        // ld hl,$6000; xor a; 7 times ld (hl),a; inc a; ld (hl),a twice
        let mut code = [&[0x21, 0x00, 0x60, 0xAF][..], &[0x77; 7], &[0x3C, 0x77, 0x77]].concat();
        // ld hl,`addr`; ld b,`blocks`; ld a,$40; 16 times ld (hl),a; djnz to the first; halt
        let [low, high] = addr.to_le_bytes();
        code.extend([0x21, low, high, 0x06, blocks, 0x3E, 0x40]);
        code.extend([0x77; 16]);
        code.extend([0x10, 0xEE, 0x76]);
        bus.sub.ram_mut()[..code.len()].copy_from_slice(&code);
        bus.sub.reset = false;
        for word in [if display { 0x8144 } else { 0x8104 }, 0x8C81, 0x8F02, 0x4000, 0x0000] {
            bus.write16(0xC0_0004, word);
        }
        bus
    }

    /// Runs `bus`, whose 68000 does nothing, until the Z80 stops, and gives the cycles that took.
    fn cycles_of_writes(bus: &mut Bus) -> u64 {
        let from = bus.clock;
        while !bus.sub.cpu.halted {
            bus.clock = bus.clock.max(bus.deadline);
            bus.events();
            let ahead = bus.vdp.due().saturating_sub(bus.now());
            assert!(ahead < 2 * LINE, "the VDP is {ahead} master clocks ahead of the 68000 at cycle {}", bus.clock);
        }
        bus.clock - from
    }

    #[test]
    fn the_z80_waits_while_the_fifo_is_full() {
        // In the window, and where the Z80 has the VDP itself; what is at offset 8 takes no writes.
        for addr in [0x8000, 0x7F00] {
            let [on, off] = [true, false].map(|display| cycles_of_writes(&mut writing(addr, 100, display)));
            let ignored = cycles_of_writes(&mut writing(addr + 8, 100, true));
            // A line of 488.6 cycles has 18 slots while the display is on, of which each word takes two.
            let least = 100 * 16 * LINE / CPU_DIVIDER / 9;
            assert!((least - least / 100..least + least / 50).contains(&on), "{addr:X}: {on} cycles, not {least}");
            assert_eq!(off, ignored, "{addr:X}: there is always room");
        }
    }

    #[test]
    fn the_68000_does_not_have_the_bus_while_the_z80_waits_with_it() {
        let mut bus = writing(0x8000, 1, true);
        // NOPs, and the window shows $C00000.
        bus.sub.ram_mut().fill(0);
        bus.sub.bank = 0x180;
        let (from, steal, mut time) = (bus.clock, bus.steal, bus.now());
        let mut waited = 0;
        for _ in 0..20 {
            let until = bus.write_from_sub(0x8000, 0x40, time, 0);
            waited += (until - time - WINDOW_DELAY).div_ceil(CPU_DIVIDER);
            time = until;
        }
        assert!(waited > LINE / CPU_DIVIDER, "{waited}");
        bus.catch_up_sub(time + 1);
        assert_eq!(bus.clock - from, 20 * WINDOW_STALL + waited);
        assert_eq!(bus.steal - steal, waited, "nothing steals cycles meanwhile");
    }

    #[test]
    fn the_68000_waits_for_the_fifo_on_the_z80_s_bus_too() {
        let mut bus = writing(0x8000, 1, true);
        bus.write16(0xA1_1100, 0x100);
        let from = bus.clock;
        for _ in 0..100 {
            bus.write8(0xA0_7F00, 0x40);
            assert!(bus.vdp.due() <= bus.now(), "the VDP is ahead at cycle {}", bus.clock);
        }
        // Each word takes a ninth of a line.
        assert!(bus.clock - from > 90 * LINE / CPU_DIVIDER / 9, "{}", bus.clock - from);
    }

    #[test]
    fn the_z80_is_brought_up_more_often_while_it_uses_the_window() {
        let mut sub = Sub::default();
        let mut adapt = |clock: u64, accesses: u64| {
            sub.recent[0] = accesses;
            sub.adapt(clock);
            sub.step
        };
        assert_eq!([adapt(0, 2), adapt(500, 0), adapt(1000, 2)], [STEP; 3], "few accesses");
        assert_eq!(adapt(1500, 12), BUSY_STEP);
        assert_eq!([adapt(1564, 0), adapt(1628, 0), adapt(1564 + BUSY_TIME, 0)], [BUSY_STEP, BUSY_STEP, STEP]);
        assert_eq!([adapt(100_000, 1), adapt(100_064, 2)], [STEP, BUSY_STEP]);
    }
}
