//! The Z80 and its bus: 8 KiB of RAM, the YM2612, and a window of 32 KiB to the 68000's bus.
//!
//! The Z80 runs behind the 68000 and is brought up to it ([`Bus::catch_up_sub`]) before the 68000
//! reaches for anything that both can, and at every line, or more often while it uses the window:
//! so what that takes from the 68000 comes close to when it does.
//!
//! Reference: "The bus system" in Kabuto's notes on the hardware
//! (<https://plutiedev.com/mirror/kabuto-hardware-notes>), for the time that the window takes

mod wait;

use serde::{Deserialize, Serialize};

use crate::bus::Bus;
use crate::clock::Z80_DIVIDER;
use crate::vdp::timing::LINE;
use crate::z80;
use wait::Wait;

/// What an access through the window to the 68000's bus takes from either on average: master
/// clocks of the Z80, and cycles of the 68000.
const WINDOW_DELAY: u64 = 50;
const WINDOW_STALL: u64 = 11;

/// Cycles of the 68000 after which the Z80 is brought up to it: longer than a line, at whose end it
/// is in any case, or while it reads much through the window, and for some time after, less.
const STEP: u64 = 512;
const BUSY_STEP: u64 = 64;
const BUSY_TIME: u64 = 0x8000;

/// The Z80's side.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sub {
    pub cpu: z80::Cpu,
    #[serde(with = "crate::arrays::bytes")]
    ram: Box<[u8; 0x2000]>,
    /// The upper 9 bits of the addresses that the window shows.
    pub bank: u16,
    /// The 68000 asks for the bus,
    pub requested: bool,
    /// and keeps the Z80 in reset.
    pub reset: bool,
    /// The master clock up to which it has run.
    pub(crate) time: u64,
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
            ram: Box::new([0; 0x2000]),
            bank: 0,
            requested: false,
            reset: true,
            time: 0,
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

    pub fn ram(&self) -> &[u8; 0x2000] {
        &self.ram
    }

    /// For a change from outside: the loop that the Z80 waits in may be no more.
    pub fn ram_mut(&mut self) -> &mut [u8; 0x2000] {
        self.wait.forget();
        &mut self.ram
    }

    /// The master clock up to which the Z80 has run.
    pub fn time(&self) -> u64 {
        self.time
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

    pub(crate) fn reset(&mut self) {
        self.cpu.reset();
        self.reset = true;
        self.bank = 0;
    }
}

impl Bus {
    /// Runs the Z80 up to the master clock `until`, by whole instructions.
    pub fn catch_up_sub(&mut self, until: u64) {
        if self.sub.time >= until {
            return;
        }
        if self.sub.requested || self.sub.reset {
            self.sub.time = until;
            return;
        }
        // Taken out, as its accesses need all of the bus.
        let mut cpu = std::mem::take(&mut self.sub.cpu);
        let interrupt = self.vdp.z80_interrupt();
        let interrupt = interrupt..interrupt + LINE;
        self.go_on_waiting(&mut cpu, until, &interrupt);
        while self.sub.time < until {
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
                cpu.interrupt(self, 0xFF);
                continue;
            }
            // As long as no interrupt comes, nothing else needs a look.
            let end = if self.sub.time < interrupt.start { until.min(interrupt.start) } else { until };
            loop {
                let from = cpu.pc;
                cpu.step(self);
                if from.wrapping_sub(cpu.pc) < wait::LONGEST {
                    self.wait_in_loop(&mut cpu, until, &interrupt);
                }
                if requested || cpu.halted || self.sub.time >= end {
                    break;
                }
            }
        }
        self.sub.cpu = cpu;
        let accesses = std::mem::take(&mut self.sub.window);
        self.sub.recent[0] += accesses;
        self.clock += accesses * WINDOW_STALL;
    }

    /// Reads the Z80's space at the master clock `time`.
    pub(crate) fn read_sub(&mut self, addr: u16, time: u64) -> u8 {
        match addr >> 12 {
            0..=3 => self.sub.ram[usize::from(addr & 0x1FFF)],
            4 | 5 => self.sound.read_fm(time),
            7 if addr & 0xFFE0 == 0x7F00 => self.read_vdp_for_sub(addr, time),
            _ => 0xFF,
        }
    }

    pub(crate) fn write_sub(&mut self, addr: u16, v: u8, time: u64) {
        self.sub.wait.forget();
        match addr >> 12 {
            0..=3 => self.sub.ram[usize::from(addr & 0x1FFF)] = v,
            4 | 5 => self.sound.write_fm(time, addr as u8 & 3, v),
            6 if addr < 0x6100 => self.sub.bank = self.sub.bank >> 1 | u16::from(v & 1) << 8,
            7 if addr & 0xFFE0 == 0x7F00 => self.write8_for_sub(0xC0_0000 | u32::from(addr & 0x1F), v, time),
            _ => {}
        }
    }

    fn window_addr(&self, addr: u16) -> u32 {
        u32::from(self.sub.bank) << 15 | u32::from(addr & 0x7FFF)
    }

    /// What the Z80 reads.
    #[inline(always)]
    fn read_at(&mut self, addr: u16) -> u8 {
        if addr < 0x4000 { self.sub.ram[usize::from(addr & 0x1FFF)] } else { self.read_outside(addr) }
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
        if addr < 0x8000 {
            self.write_sub(addr, value, self.sub.time);
        } else {
            self.window();
            let to = self.window_addr(addr);
            self.write8_for_sub(to, value, self.sub.time);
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
        if addr < 0x4000 {
            self.sub.wait.forget();
            self.sub.ram[usize::from(addr & 0x1FFF)] = value;
        } else {
            self.write_outside(addr, value);
        }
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
