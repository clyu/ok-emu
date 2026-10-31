//! The whole console: CPU + system bus (fastmem arena, mapper, scheduler, I/O).

use std::io;

use thiserror::Error;

use crate::arena::{ATTR_READ, ATTR_WRITE, Access, Arena, ArenaLayout, Region};
use crate::cart::Cartridge;
use crate::clock::{Clock, ConsoleRegion, TimingParams};
use crate::cpu::disasm::nestest_line;
use crate::cpu::{Cpu, CpuBus};
use crate::mapper::{Mapper, MapperError};
use crate::sched::{EventKind, Scheduler};

/// Size of the internal work RAM.
pub const RAM_SIZE: usize = 0x800;

/// Errors creating a console.
#[derive(Debug, Error)]
pub enum NesError {
    #[error(transparent)]
    Mapper(#[from] MapperError),
    #[error("fastmem arena: {0}")]
    Arena(#[from] io::Error),
}

/// The system bus as seen by the CPU.
///
/// Time is owned by the bus: every [`CpuBus::read`]/[`CpuBus::write`] advances the clock by
/// one CPU cycle and services due events. The access itself is split out
/// ([`SysBus::read_access`], [`SysBus::write_access`]) so the JIT can call the slow paths
/// after advancing the clock in bulk.
#[derive(Debug)]
pub struct SysBus {
    pub arena: Arena,
    pub mapper: Mapper,
    pub clock: Clock,
    pub sched: Scheduler,
    pub timing: TimingParams,
    pub region: ConsoleRegion,
    /// Last value driven on the CPU data bus.
    pub open_bus: u8,
    /// Completed frames.
    pub frame: u64,
    /// Set when a frame ends; cleared by [`Nes::run_frame`].
    pub frame_done: bool,
    /// CPU cycle at which the next scheduled event is due (cached from the scheduler).
    next_event_cycle: u64,
    /// SHA-1 of the loaded cartridge.
    pub cart_sha1: [u8; 20],
}

impl SysBus {
    /// Advance the clock by one CPU cycle and service any events that became due.
    #[inline(always)]
    pub fn tick(&mut self) {
        self.clock.cpu_cycles += 1;
        if self.clock.cpu_cycles >= self.next_event_cycle {
            self.service_events();
        }
    }

    /// Recompute the cached event deadline after the scheduler changed.
    pub fn refresh_deadline(&mut self) {
        let t = self.sched.next_time();
        self.next_event_cycle = if t == crate::sched::NEVER { u64::MAX } else { self.clock.cycle_at_or_after(t) };
    }

    /// CPU cycle at which the next event is due.
    pub fn next_event_cycle(&self) -> u64 {
        self.next_event_cycle
    }

    fn service_events(&mut self) {
        let now = self.clock.master();
        while let Some((kind, at)) = self.sched.pop_due(now) {
            match kind {
                EventKind::FrameEnd => {
                    self.frame += 1;
                    self.frame_done = true;
                    self.sched.schedule(EventKind::FrameEnd, at + self.timing.master_per_frame());
                }
            }
        }
        self.refresh_deadline();
    }

    /// Bus read without advancing time.
    #[inline(always)]
    pub fn read_access(&mut self, addr: u16) -> u8 {
        if self.arena.attr(addr) & ATTR_READ != 0 {
            // SAFETY: the attribute check guarantees the page is mapped readable.
            unsafe { self.arena.read_unchecked(addr) }
        } else {
            self.read_slow(addr)
        }
    }

    /// Bus write without advancing time.
    #[inline(always)]
    pub fn write_access(&mut self, addr: u16, value: u8) {
        if self.arena.attr(addr) & ATTR_WRITE != 0 {
            // SAFETY: the attribute check guarantees the page is mapped writable.
            unsafe { self.arena.write_unchecked(addr, value) }
        } else {
            self.write_slow(addr, value);
        }
    }

    /// Slow-path read: MMIO, expansion area, unbacked or read-protected pages.
    #[cold]
    pub fn read_slow(&mut self, addr: u16) -> u8 {
        match addr {
            // PPU registers and APU/IO registers arrive with the PPU/APU milestone.
            0x2000..=0x401F => self.open_bus,
            _ => match self.mapper.cpu_read(addr) {
                Some(v) => v,
                // A backed page that is read-protected (e.g. cheat patching) still reads its
                // backing memory here.
                None => self.arena.peek(addr).unwrap_or(self.open_bus),
            },
        }
    }

    /// Slow-path write: MMIO, mapper registers, write-protected pages.
    #[cold]
    pub fn write_slow(&mut self, addr: u16, value: u8) {
        match addr {
            0x2000..=0x401F => {}
            _ => self.mapper.cpu_write(&mut self.arena, addr, value),
        }
    }

    /// Side-effect-free read for debuggers and tracers.
    pub fn peek(&self, addr: u16) -> u8 {
        match addr {
            // Shown as $FF until the PPU/APU registers exist (matches the nestest log).
            0x2000..=0x401F => 0xFF,
            _ => self.arena.peek(addr).or_else(|| self.mapper.cpu_peek(addr)).unwrap_or(0xFF),
        }
    }
}

impl CpuBus for SysBus {
    #[inline(always)]
    fn read(&mut self, addr: u16) -> u8 {
        self.tick();
        let v = self.read_access(addr);
        self.open_bus = v;
        v
    }

    #[inline(always)]
    fn write(&mut self, addr: u16, value: u8) {
        self.tick();
        self.open_bus = value;
        self.write_access(addr, value);
    }

    fn peek(&self, addr: u16) -> u8 {
        SysBus::peek(self, addr)
    }
}

/// A complete console.
#[derive(Debug)]
pub struct Nes {
    pub cpu: Cpu,
    pub bus: SysBus,
}

impl Nes {
    /// Build a console around a cartridge and power it on.
    pub fn new(cart: &Cartridge) -> Result<Self, NesError> {
        let mapper = Mapper::new(cart)?;
        let mut arena = Arena::new(ArenaLayout {
            ram: RAM_SIZE,
            prg_ram: cart.header.total_prg_ram(),
            prg_rom: cart.prg_rom.len(),
        })?;
        arena.region_load(Region::PrgRom, &cart.prg_rom);
        let region = ConsoleRegion::from_timing(cart.header.timing);
        let timing = region.params();
        let mut nes = Self {
            cpu: Cpu::new(),
            bus: SysBus {
                arena,
                mapper,
                clock: Clock::new(timing.cpu_divider),
                sched: Scheduler::new(),
                timing,
                region,
                open_bus: 0,
                frame: 0,
                frame_done: false,
                next_event_cycle: u64::MAX,
                cart_sha1: cart.sha1,
            },
        };
        nes.apply_mappings()?;
        nes.power_on();
        Ok(nes)
    }

    /// Map RAM and unmap the register area, then let the mapper map $6000–$FFFF.
    pub fn apply_mappings(&mut self) -> io::Result<()> {
        let arena = &mut self.bus.arena;
        for page in 0..4 {
            arena.map(page, 1, Region::Ram, 0, Access::ReadWrite)?;
        }
        arena.unmap(4, 8)?;
        self.bus.mapper.apply_mappings(arena)
    }

    /// Cold boot: clear RAM, reset the clock and scheduler, run the CPU reset sequence.
    pub fn power_on(&mut self) {
        self.bus.arena.region_fill(Region::Ram, 0);
        self.bus.clock.cpu_cycles = 0;
        self.bus.frame = 0;
        self.bus.frame_done = false;
        self.bus.open_bus = 0;
        self.bus.sched = Scheduler::new();
        self.bus.sched.schedule(EventKind::FrameEnd, self.bus.timing.master_per_frame());
        self.bus.refresh_deadline();
        self.cpu = Cpu::new();
        self.cpu.reset(&mut self.bus);
    }

    /// Warm reset (the reset button): only the CPU reset sequence runs.
    pub fn reset(&mut self) {
        self.cpu.reset(&mut self.bus);
    }

    /// Execute one instruction (and a following interrupt sequence, if any).
    #[inline]
    pub fn step(&mut self) {
        self.cpu.step(&mut self.bus);
    }

    /// Run until the end of the current frame. Returns early if the CPU jams.
    pub fn run_frame(&mut self) {
        self.bus.frame_done = false;
        while !self.bus.frame_done {
            if self.cpu.jammed {
                // Keep time moving so the frame still ends.
                self.bus.tick();
                continue;
            }
            self.step();
        }
    }

    /// CPU cycles since power-on.
    pub fn cycles(&self) -> u64 {
        self.bus.clock.cpu_cycles
    }

    /// PPU position `(scanline, dot)`, derived from the clock until the PPU exists.
    pub fn ppu_position(&self) -> (u32, u32) {
        let dots = self.bus.clock.master() / self.bus.timing.ppu_divider;
        let per_line = TimingParams::DOTS_PER_SCANLINE;
        (((dots / per_line) % u64::from(self.bus.timing.scanlines)) as u32, (dots % per_line) as u32)
    }

    /// nestest-format trace line for the next instruction.
    pub fn trace_line(&self) -> String {
        nestest_line(&self.cpu, |a| self.bus.peek(a), self.ppu_position(), self.cycles())
    }
}
