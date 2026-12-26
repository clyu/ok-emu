//! The whole console: CPU + system bus (fastmem arena, mapper, PPU, APU, controllers,
//! scheduler).

use std::io;
use std::ops::Range;

use thiserror::Error;

use crate::apu::Apu;
use crate::arena::{ATTR_READ, ATTR_WRITE, Access, Arena, ArenaLayout, GUEST_PAGE_SHIFT, Region};
use crate::cart::Cartridge;
use crate::clock::{Clock, ConsoleRegion, TimingParams};
use crate::counters::{BusCounters, Counters};
use crate::cpu::disasm::nestest_line;
use crate::cpu::{Cpu, CpuBus, VECTOR_NMI};
use crate::input::Controllers;
use crate::mapper::barcode::{BarcodeError, Swipe};
use crate::mapper::{IrqForecast, Mapper, MapperError};
use crate::ppu::{A12Inputs, Ppu, StatusReadState};
use crate::sched::{EventKind, NEVER, Scheduler};

/// Size of the internal work RAM.
pub const RAM_SIZE: usize = 0x800;
/// Default audio sample rate.
pub const DEFAULT_SAMPLE_RATE: u32 = 48_000;
/// CPU cycles stolen by a DMC sample fetch.
const DMC_DMA_STALL: u64 = 4;
/// Phase of the PPU clock against the CPU clock, in master ticks: the PPU sees time
/// `master - PPU_OFFSET`, so its dot edges fall 1, 5 and 9 ticks into an NTSC CPU cycle (1, 6
/// and 11 on Dendy; on PAL, at 3.2 dots per cycle, a tick earlier in each cycle).
///
/// On hardware the phase is random at power-on and reset: blargg counted 4 alignments on NTSC
/// and 8 on PAL (nesdev forum, "CPU - PPU clock alignment"), and his test ROMs assume the NTSC
/// one with the fewest special cases, in which a read sees a flag change if and only if it
/// starts at or after the PPU tick that makes it (nesdev wiki, PPU frame timing). The CPU only
/// tells which edges its reads, writes and interrupt samples meet (see [`SysBus`]): with reads
/// at tick 5, the tests need an edge on that tick, which leaves 1, 5 or 9 (Dendy, with reads at
/// 6: 1, 6 or 11). These differ only in where the PPU stands at power-on, by whole dots, which
/// games' hashes show; the CPU and PPU of an NTSC NES leave reset together (nesdev wiki, PPU
/// power up state), so the smallest. On PAL any offset is one of its 8 alignments: 1 as well.
const PPU_OFFSET: u64 = 1;

/// Errors creating a console.
#[derive(Debug, Error)]
pub enum NesError {
    #[error(transparent)]
    Mapper(#[from] MapperError),
    #[error("fastmem arena: {0}")]
    Arena(#[from] io::Error),
}

/// The bus state that a loop polling $2002 can change (see [`SysBus::poll_mark`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollMark {
    ppu: StatusReadState,
    open_bus: u8,
    cpu_wrote: bool,
}

/// A memory watchpoint hit recorded by the bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchHit {
    pub addr: u16,
    pub value: u8,
    pub write: bool,
    /// Where the PPU was at the access.
    pub ppu: PpuPosition,
}

/// A position of the PPU: the next dot it processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct PpuPosition {
    /// Frames completed since power-on.
    pub frame: u64,
    pub scanline: u16,
    pub dot: u16,
}

/// Addresses whose CPU reads/writes are reported (used with `Arena::set_force_slow`).
#[derive(Debug, Clone)]
pub struct BusWatch {
    read: Box<[u64; 1024]>,
    write: Box<[u64; 1024]>,
    /// Most recent hit since the last time it was taken (the debugger takes it after every
    /// instruction, so this is the instruction's last matching access, e.g. the final write of
    /// a read-modify-write rather than its dummy write).
    pub hit: Option<WatchHit>,
}

impl Default for BusWatch {
    fn default() -> Self {
        Self { read: Box::new([0; 1024]), write: Box::new([0; 1024]), hit: None }
    }
}

impl BusWatch {
    /// Watch `[first, last]` for reads and/or writes.
    pub fn add(&mut self, first: u16, last: u16, read: bool, write: bool) {
        for a in first..=last {
            let (i, b) = (usize::from(a) / 64, 1u64 << (a % 64));
            if read {
                self.read[i] |= b;
            }
            if write {
                self.write[i] |= b;
            }
        }
    }

    /// Whether reads of `addr`, or writes if `write`, are watched.
    #[inline]
    fn watches(&self, addr: u16, write: bool) -> bool {
        let set = if write { &self.write } else { &self.read };
        set[usize::from(addr) / 64] & (1 << (addr % 64)) != 0
    }
}

/// An active Game Genie patch: reads of `addr` return `value` (if the original byte equals
/// `compare`, when given).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RomPatch {
    pub addr: u16,
    pub value: u8,
    pub compare: Option<u8>,
}

/// What a cached A12 IRQ forecast depends on besides the board, whose state follows it as
/// the PPU runs (see [`SysBus::mapper_irq_time`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IrqForecastKey {
    ppu: A12Inputs,
    horizon: u64,
}

/// Console construction options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NesConfig {
    pub sample_rate: u32,
    /// Override the region from the cartridge header.
    pub region: Option<ConsoleRegion>,
}

impl Default for NesConfig {
    fn default() -> Self {
        Self { sample_rate: DEFAULT_SAMPLE_RATE, region: None }
    }
}

/// The system bus as seen by the CPU.
///
/// Time is owned by the bus: every [`CpuBus::read`]/[`CpuBus::write`] performs the access and
/// then ends the CPU cycle ([`SysBus::end_cycle`]), which advances the clock and services due
/// events before the CPU samples its interrupt lines. Compiled code passes its cycles in bulk
/// and puts the bus where it is ([`SysBus::resume_at`]) for the accesses that it leaves to it.
///
/// Within a CPU cycle, reads meet the PPU `read_offset` master ticks after its start and writes
/// `write_offset` ticks after it (NTSC 5 and 8 of 12, PAL 7 and 10 of 16, Dendy 6 and 9 of 15);
/// the interrupt lines are sampled at its end. Of the PPU's dot edges e1 < e2 < e3 in an NTSC
/// cycle (see [`PPU_OFFSET`]), ppu_vbl_nmi's 05 to 08, mmc3_test_2's 4-scanline_timing and
/// cpu_interrupts_v2's 2-nmi_and_brk and 3-nmi_and_irq pass only if reads meet e2 but not e3.
/// A $2002 read in the cycle whose sample first sees the vblank flag then meets the flag's dot
/// one dot early, on it or one dot late, as the frame phase moves, which the hardware's
/// suppression rules tell apart (nesdev wiki, PPU frame timing). 10-even_odd_timing ($2001
/// writes against the odd-frame skip) passes only if writes meet the same edges. Of the 12^3
/// combinations of the three offsets on NTSC, against the 69 single test ROMs, the 192 that do
/// both pass all and no other does; games hash the same with all of them that keep
/// `PPU_OFFSET` rounded up to whole dots, the PPU's power-on position.
///
/// - `read_offset`: the first whole tick at or after M2 rises, when the PPU's /CS asserts and it
///   holds the value it returns (a read gets the vblank flag as it is when M2's high phase
///   starts: Visual 2C02, nesdev forum "CPU/PPU timing"). M2 is high for 15/24 of the cycle on
///   the 2A03G and 19/32 on the 2A07 (nesdev wiki, CPU pinout), so it rises 4.5 ticks into an
///   NTSC cycle and 6.5 into a PAL one; Dendy's UA6527P, whose duty is undocumented, takes the
///   same `cpu_divider / 2 - 1`. No phase lets an NTSC read meet e2 earlier than tick 5.
/// - `write_offset`: 3 ticks after the read. Writes put their data on the bus from the start of
///   φ2, half the cycle, "and no sooner" (CPU pinout), and NTSC needs them before e3: ticks 6
///   to 8, all alike. On PAL the edges move a tick per cycle, so each tick counts: nmi_sync's
///   demo_pal, whose readme gives the pixel of its timed $2001 write on hardware as
///   `(N*16 - 1444 + extra) / 5` (`extra` random from 0 to 7 at reset, 8 more on alternate
///   frames), draws those pixels over the 16 values of `PPU_OFFSET`, shifted by whole pixels,
///   only if writes follow reads by 3 ticks modulo 5 (by 3: one pixel to the right). 3 is the
///   one distance that both allow; Dendy, like NTSC, allows 2 to 4. (demo_ntsc draws two dots
///   to the right with every offset that passes the tests: the PPU's own delays for $2001
///   account for that pixel or two.)
#[derive(Debug)]
pub struct SysBus {
    pub arena: Arena,
    pub mapper: Mapper,
    pub ppu: Ppu,
    pub apu: Apu,
    pub pads: Controllers,
    pub clock: Clock,
    pub sched: Scheduler,
    pub timing: TimingParams,
    pub region: ConsoleRegion,
    /// Last value driven on the CPU data bus.
    pub open_bus: u8,
    /// The CPU's previous bus cycle was a write (set by [`CpuBus::write`], cleared by
    /// [`CpuBus::read`]). The MMC1 ignores serial writes that directly follow another write.
    ///
    /// DMA cycles leave it alone: on hardware, DMA only halts the CPU on read cycles, so it
    /// cannot separate the two writes of a read-modify-write instruction. Every instruction
    /// starts with a read, so a stale value never reaches the mapper.
    cpu_wrote: bool,
    /// Set when a frame completes; cleared by [`Nes::run_frame`].
    pub frame_done: bool,
    /// CPU cycle at which the next scheduled event is due (cached from the scheduler).
    next_event_cycle: u64,
    /// OAM DMA requested by a $4014 write, run after the write cycle ends.
    oam_dma_page: Option<u8>,
    read_offset: u64,
    write_offset: u64,
    /// SHA-1 of the loaded cartridge.
    pub cart_sha1: [u8; 20],
    /// Bytes of the PRG-RAM region backed by the cartridge battery.
    battery_ram: Range<usize>,
    /// Memory watchpoints (debugger).
    pub watch: Option<Box<BusWatch>>,
    /// Game Genie patches and the guest pages they read-protect.
    patches: Vec<RomPatch>,
    patch_pages: u32,
    /// Last A12 IRQ forecast: its inputs and the PPU time it gave.
    irq_forecast: Option<(IrqForecastKey, Option<u64>)>,
    /// What the bus did since the console was built, in builds that keep counters (see
    /// [`Nes::counters`]).
    #[cfg(any(feature = "counters", debug_assertions))]
    counters: BusCounters,
    /// Debugging: catch the PPU up at every dot instead of relying on its event forecasts
    /// (tests use it to check the forecasts).
    ppu_lockstep: bool,
}

impl SysBus {
    // ------------------------------------------------------------------ time

    /// End the current CPU cycle: advance the clock and service due events.
    #[inline(always)]
    pub fn end_cycle(&mut self) {
        self.clock.cpu_cycles += 1;
        if self.clock.cpu_cycles >= self.next_event_cycle {
            self.service_events();
        }
    }

    /// PPU time at which an access in the current (unfinished) CPU cycle happens.
    #[inline]
    fn access_time(&self, write: bool) -> u64 {
        self.clock.master() + if write { self.write_offset } else { self.read_offset } - PPU_OFFSET
    }

    /// Recompute the cached event deadline after the scheduler changed.
    pub fn refresh_deadline(&mut self) {
        let t = self.sched.next_time();
        self.next_event_cycle = if t == NEVER { u64::MAX } else { self.clock.cycle_at_or_after(t) };
    }

    /// Go to the start of CPU cycle `cycle`, after a cycle that read `value`: where compiled
    /// code, which passes cycles without the bus, is when it has the bus do an access.
    #[inline]
    pub fn resume_at(&mut self, cycle: u64, value: u8) {
        self.clock.cpu_cycles = cycle;
        self.open_bus = value;
        self.cpu_wrote = false;
    }

    /// CPU cycle at which the next event is due.
    pub fn next_event_cycle(&self) -> u64 {
        self.next_event_cycle
    }

    /// What reads of $2002, of side-effect-free memory and of the board's CPU-cycle counter
    /// can change on the bus. An iteration of a polling loop that leaves it (and the CPU) as it
    /// was changed nothing but the time, and so do the iterations after it until
    /// [`SysBus::read_steady_until`]: the JIT skips those.
    pub fn poll_mark(&self) -> PollMark {
        PollMark { ppu: self.ppu.status_read_state(), open_bus: self.open_bus, cpu_wrote: self.cpu_wrote }
    }

    /// The first CPU cycle in which a $2002 read may see other flags than a read now, if only
    /// such reads touch the PPU until then; `None` if the PPU keeps no forecast for it.
    pub fn status_steady_until(&self) -> Option<u64> {
        let until = self.ppu.kept_status_forecast()?;
        // A read in cycle q happens at master time q * divider + read_offset - PPU_OFFSET.
        Some(self.clock.cycle_at_or_after((until + PPU_OFFSET).saturating_sub(self.read_offset)))
    }

    /// Can [`SysBus::read_steady_until`] tell how long reads of `addr` see the same value:
    /// a $2002 mirror, or a register of the board that shows its CPU-cycle counter alone
    /// ([`Mapper::reads_counter_alone`])?
    pub fn forecasts_reads(&self, addr: u16) -> bool {
        Self::is_status(addr) || addr >= 0x4020 && self.mapper.reads_counter_alone(addr)
    }

    /// Is `addr` a mirror of $2002?
    fn is_status(addr: u16) -> bool {
        (0x2000..0x4000).contains(&addr) && addr & 7 == 2
    }

    /// The first CPU cycle in which a read of `addr` may see another value than the read of it
    /// in cycle `read`, the last thing that touched the console, if only such reads touch it
    /// until then: [`SysBus::status_steady_until`] for $2002, the next change of what the
    /// board's counter shows for its registers ([`Mapper::counter_steady_until`]). `None` for
    /// addresses that [`SysBus::forecasts_reads`] leaves out, and for $2002 while the PPU keeps
    /// no forecast.
    pub fn read_steady_until(&self, addr: u16, read: u64) -> Option<u64> {
        if Self::is_status(addr) {
            self.status_steady_until()
        } else if addr >= 0x4020 {
            self.mapper.counter_steady_until(addr, read)
        } else {
            None
        }
    }

    /// Account for reads of `addr` that the JIT skipped after [`SysBus::read_steady_until`]
    /// found them to see what the read before them saw, the last of them in cycle `last`: a
    /// lazily clocked counter goes where that read would have left it, so the console saves
    /// the same state as after the interpreter's reads. Reads of $2002 leave nothing behind.
    pub fn skipped_reads(&mut self, addr: u16, last: u64) {
        if addr >= 0x4020 && self.mapper.read_sees_cpu_counter(addr) {
            self.mapper.run_cpu_for_read(last + 1);
        }
    }

    /// After a write of `value` to $2007 in the last cycle, repeat it every `period` cycles, up to `n`
    /// times, as long as nothing but the PPU's memory and address notices, and return how often: the
    /// time is then the end of the last write's cycle, and the cycles between the writes, in which the
    /// CPU may not have done anything that the console notices, have passed.
    pub fn repeat_data_write(&mut self, value: u8, n: u64, period: u64) -> u64 {
        // As `write_can_go_first` has it for a write in the cycle before the one that starts now.
        let n = n.min((self.next_event_cycle - self.clock.cpu_cycles).saturating_sub(2) / period);
        let n = self.ppu.repeat_data_write(value, n, &mut self.mapper);
        crate::count!(self.counters.ppu_writes += n);
        self.clock.cpu_cycles += n * period;
        n
    }

    /// Schedule the next PPU event: vblank start/end, or the dot at which the mapper's
    /// PPU-clocked IRQ will fire if that comes first.
    fn schedule_ppu(&mut self) {
        crate::count!(self.counters.ppu_schedules += 1);
        // A catch-up for a CPU access in this cycle may have passed vblank start before its
        // event was serviced: keep an event due now, so the frame still completes at the end
        // of this cycle instead of at the next PPU event.
        let mut t = if self.ppu.frame_ready { self.ppu.master } else { self.ppu.next_event_time() };
        if let Some(irq) = self.mapper_irq_time(t) {
            t = t.min(irq);
        }
        if self.ppu_lockstep {
            t = t.min(self.ppu.master + self.timing.ppu_divider);
        }
        self.sched.schedule(EventKind::Ppu, t + PPU_OFFSET);
    }

    /// PPU time at which the mapper's PPU-clocked IRQ will fire, if before `horizon`. A board
    /// that asserts it some dots after the A12 rise that raises it (TC0690) gives the time of
    /// the rise first, and the dot of the IRQ once the PPU has got there.
    ///
    /// Forecasting an A12-clocked counter replays up to a frame of fetches, while schedule
    /// requests are frequent (writes to $2000 and $2001, which some games make on every line),
    /// so the result is cached. It is an absolute time, and as the PPU runs, the board's
    /// counter and A12 state go through the very changes the replay counted: so it stays
    /// valid until the PPU reaches it, as long as the board keeps forecasting, the relevant
    /// PPU registers and the horizon are unchanged, and no CPU access changes the board's
    /// forecast ([`SysBus::board_irq_changed`]). Keyed on the board's state as well, it was
    /// replayed again after every line in games that write a PPU register on every line,
    /// which took a third of the time of High Speed. A line counter's forecast is a few
    /// comparisons.
    fn mapper_irq_time(&mut self, horizon: u64) -> Option<u64> {
        let board = match self.mapper.irq_forecast() {
            Some(IrqForecast::A12(board)) => board,
            other => {
                self.irq_forecast = None;
                return match other {
                    Some(IrqForecast::Scanline(f)) => self.ppu.scanline_irq_time(&f, horizon),
                    Some(IrqForecast::Due(dot)) => {
                        let t = dot * self.timing.ppu_divider;
                        (t <= horizon).then_some(t)
                    }
                    _ => None,
                };
            }
        };
        let key = IrqForecastKey { ppu: self.ppu.a12_forecast_inputs(), horizon };
        if let Some((cached, t)) = self.irq_forecast
            && cached == key
            && t.is_none_or(|t| t > self.ppu.master)
        {
            crate::count!(self.counters.a12_forecasts_kept += 1);
            return t;
        }
        let t = self.ppu.a12_irq_time(&board, horizon);
        self.irq_forecast = Some((key, t));
        crate::count!(self.counters.a12_forecasts += 1);
        crate::count!(if key.ppu.rendering {
            let replayed = t.unwrap_or(horizon).saturating_sub(self.ppu.master);
            self.counters.a12_forecast_dots += replayed / self.timing.ppu_divider;
        });
        t
    }

    /// Whether a CPU access changed the board's IRQ forecast from `before` (taken with the PPU
    /// caught up to the access). The board then no longer follows the fetches a cached A12
    /// forecast counted, so that is forgotten; the caller schedules the PPU event again.
    fn board_irq_changed(&mut self, before: Option<IrqForecast>) -> bool {
        let changed = self.mapper.irq_forecast() != before;
        if changed {
            self.irq_forecast = None;
        }
        changed
    }

    /// Recompute the PPU event after something changed that a mapper IRQ forecast depends on.
    fn reschedule_for_mapper(&mut self) {
        if self.mapper.forecasts_irq() {
            self.schedule_ppu();
            self.refresh_deadline();
        }
    }

    /// Debugging: catch the PPU up at every dot, and clock a board's CPU-cycle counter in
    /// every cycle, instead of relying on their event forecasts. Much slower; the CPU-visible
    /// behaviour must not change. Tests also use it to see that state between steps (see
    /// [`Nes::step`]).
    pub fn set_ppu_lockstep(&mut self, on: bool) {
        self.ppu_lockstep = on;
        self.schedule_ppu();
        self.schedule_mapper();
        self.refresh_deadline();
    }

    /// Forget the cached mapper IRQ forecast (the PPU or the mapper state was replaced).
    pub(crate) fn invalidate_irq_forecast(&mut self) {
        self.irq_forecast = None;
    }

    /// Run the APU and the cartridge's audio channels up to `target` CPU cycles. The
    /// cartridge goes first: the APU may close an audio frame on the way, and the cartridge's
    /// changes before that point belong in it.
    fn run_audio(&mut self, target: u64) {
        if let Some(audio) = self.mapper.audio() {
            audio.run_until(target, &mut self.apu);
        }
        self.apu.run_until(target);
    }

    fn schedule_apu(&mut self) {
        match self.apu.next_event_cycle() {
            Some(c) => self.sched.schedule(EventKind::Apu, c * self.clock.cpu_divider),
            None => self.sched.cancel(EventKind::Apu),
        }
    }

    /// Schedule the IRQ of the board's CPU-cycle counter (in lockstep mode, every cycle).
    pub(crate) fn schedule_mapper(&mut self) {
        let mut at = self.mapper.cpu_irq_cycle();
        if self.ppu_lockstep && self.mapper.counts_cpu_cycles() {
            let next = self.clock.cpu_cycles + 1;
            at = Some(at.map_or(next, |c| c.min(next)));
        }
        match at {
            Some(c) => self.sched.schedule(EventKind::Mapper, c * self.clock.cpu_divider),
            None => self.sched.cancel(EventKind::Mapper),
        }
    }

    /// Bring the PPU up to the current cycle boundary (used by tracing and reset; running the
    /// PPU slightly ahead of `PPU_OFFSET` is harmless because no PPU access can precede it).
    pub fn sync_ppu(&mut self) {
        let t = self.clock.master();
        self.ppu.run_until(t, &mut self.mapper);
    }

    /// Bring the PPU, and what runs lazily with it, up to the current cycle boundary, for a
    /// debugger, which reads memory as it is now, or writes it, which would otherwise land in
    /// the PPU's past: the PPU and what it drives on the board (the MMC2's latches, the MMC5's
    /// frame detection), and the board's CPU-cycle counter. Between instructions, everything
    /// they raise by then has been raised by its event, so the game runs as it would have; a
    /// raised IRQ that the board asserts later (the TC0690's) still waits for its event.
    ///
    /// The audio is left alone, as running it at other cycles than the console does changes
    /// the order in which the APU's output and the cartridge's are summed, and so the last bits
    /// of the samples. The APU and the cartridge's channels read as they are now through
    /// copies run up to it ([`SysBus::apu_now`], [`crate::apu::ExpansionAudio::peek_at`],
    /// [`SysBus::mapper_now`]).
    pub fn catch_up(&mut self) {
        self.sync_ppu();
        self.mapper.sync_ppu_bus(self.ppu.dot_clock());
        self.mapper.run_cpu(self.clock.cpu_cycles);
    }

    /// The APU as it is at the current cycle boundary, for a debugger: a copy that makes no
    /// sound, run up to it. The APU itself runs lazily, at accesses to its registers, at its
    /// events (IRQs, DMC fetches) and at the end of each frame.
    pub fn apu_now(&self) -> Apu {
        let mut apu = self.apu.silent_copy();
        apu.run_until(self.clock.cpu_cycles);
        apu
    }

    /// The board as it is at the current cycle boundary, for a debugger: a copy whose sound
    /// channels, which run lazily as the APU does, have run up to it, reporting their output
    /// to a copy of the APU that makes no sound (see [`crate::apu::ExpansionAudio::peek_at`]).
    /// Only the channels run: the counters that the board clocks lazily read as of now through
    /// their `_at` methods, given the cycle count.
    pub fn mapper_now(&self) -> Mapper {
        let mut mapper = self.mapper.clone();
        if let Some(audio) = mapper.audio() {
            audio.run_until(self.clock.cpu_cycles, &mut self.apu.silent_copy());
        }
        mapper
    }

    /// Service every event due at the current time.
    pub fn service_events(&mut self) {
        loop {
            let now = self.clock.master();
            let Some((kind, _)) = self.sched.pop_due(now) else { break };
            match kind {
                EventKind::Ppu => {
                    crate::count!(self.counters.ppu_events += 1);
                    self.ppu.run_until(now - PPU_OFFSET, &mut self.mapper);
                    self.mapper.ppu_caught_up(self.ppu.dot_clock());
                    if self.ppu.frame_ready {
                        self.ppu.frame_ready = false;
                        self.frame_done = true;
                        self.run_audio(self.clock.cpu_cycles);
                        self.apu.end_audio_frame();
                    }
                    self.schedule_ppu();
                }
                EventKind::Apu => {
                    self.apu.run_until(self.clock.cpu_cycles);
                    if let Some(addr) = self.apu.dmc_dma_request() {
                        // The DMC steals the bus: one fetch plus halt/alignment cycles.
                        let byte = self.read_access(addr);
                        self.apu.dmc_dma_complete(byte);
                        self.clock.cpu_cycles += DMC_DMA_STALL;
                    }
                    self.schedule_apu();
                }
                EventKind::Mapper => {
                    self.mapper.run_cpu(self.clock.cpu_cycles);
                    self.schedule_mapper();
                }
            }
        }
        self.refresh_deadline();
    }

    fn run_oam_dma(&mut self, page: u8) {
        // One halt cycle, plus one alignment cycle when the DMA would start on an odd cycle.
        self.end_cycle();
        if self.clock.cpu_cycles & 1 == 1 {
            self.end_cycle();
        }
        let base = u16::from(page) << 8;
        for i in 0..256u16 {
            let v = self.read_access(base | i);
            self.open_bus = v;
            self.end_cycle();
            if !self.write_can_go_first(4, v) {
                let t = self.access_time(true);
                self.ppu.run_until(t, &mut self.mapper);
            }
            self.ppu.write_register(4, v, &mut self.mapper);
            self.end_cycle();
        }
        // New sprites can move A12 rises (8x16 sprites).
        self.reschedule_for_mapper();
    }

    // ------------------------------------------------------------------ accesses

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
        let value = match addr {
            0x2000..=0x3FFF => {
                crate::count!(self.counters.ppu_reads += 1);
                let t = self.access_time(false);
                if addr & 7 == 2 {
                    // Polling loops read it over and over: the PPU only catches up when the
                    // flags may have changed.
                    self.ppu.run_for_status_read(t, &mut self.mapper);
                } else {
                    self.ppu.run_until(t, &mut self.mapper);
                }
                if addr & 7 != 7 {
                    self.ppu.read_register(addr, &mut self.mapper)
                } else {
                    // $2007 moves the PPU address bus.
                    let before = self.mapper.irq_forecast();
                    let v = self.ppu.read_register(addr, &mut self.mapper);
                    if self.board_irq_changed(before) {
                        self.schedule_ppu();
                        self.refresh_deadline();
                    }
                    v
                }
            }
            0x4015 => {
                // The APU is clocked at the start of each CPU cycle, so register accesses see
                // the current cycle already processed.
                self.apu.run_until(self.clock.cpu_cycles + 1);
                let v = self.apu.read_status();
                self.schedule_apu();
                self.refresh_deadline();
                v | (self.open_bus & 0x20)
            }
            0x4016 | 0x4017 => self.pads.read(usize::from(addr & 1)) | (self.open_bus & 0xE0),
            0x4000..=0x401F => self.open_bus,
            _ => self.read_backed(addr),
        };
        self.note_watched(addr, value, false);
        value
    }

    /// Memory (RAM, PRG-RAM, PRG-ROM, mapper areas) reached through the slow path.
    fn read_backed(&mut self, addr: u16) -> u8 {
        if addr >= 0x4020
            && let Some(v) = self.mapper_read(addr)
        {
            return v;
        }
        let patched_page = self.patch_pages & (1 << (addr >> GUEST_PAGE_SHIFT)) != 0;
        if self.arena.access(addr) == Access::None && !patched_page {
            return self.open_bus;
        }
        let Some(v) = self.arena.peek(addr) else { return self.open_bus };
        if patched_page { self.apply_patches(addr, v) } else { v }
    }

    /// CPU read of the board's registers or memory ($4020-$FFFF) that fastmem did not serve;
    /// `None` for open bus or memory behind the arena.
    fn mapper_read(&mut self, addr: u16) -> Option<u8> {
        if let Some(audio) = self.mapper.audio()
            && audio.decodes(addr, false)
        {
            // Like the APU's: the current cycle is processed before the access.
            audio.run_until(self.clock.cpu_cycles + 1, &mut self.apu);
            return audio.read(addr);
        }
        if self.mapper.read_sees_cpu_counter(addr) {
            // As for writes, the counter has been clocked by this cycle. Any IRQ this raises
            // is the one already scheduled for the end of it.
            self.mapper.run_cpu_for_read(self.clock.cpu_cycles + 1);
        }
        if !self.mapper.read_reaches_ppu(addr) {
            return self.mapper.cpu_read(addr, self.open_bus);
        }
        let t = self.access_time(false);
        self.ppu.run_until(t, &mut self.mapper);
        self.mapper.sync_ppu_bus(self.ppu.dot_clock());
        let before = self.mapper.irq_forecast();
        let v = self.mapper.cpu_read(addr, self.open_bus);
        if self.board_irq_changed(before) {
            self.schedule_ppu();
            self.refresh_deadline();
        }
        v
    }

    fn apply_patches(&self, addr: u16, v: u8) -> u8 {
        self.patches.iter().find(|p| p.addr == addr && p.compare.is_none_or(|c| c == v)).map_or(v, |p| p.value)
    }

    /// Can a write of `value` to the PPU register at `addr` in this cycle go before the PPU is
    /// caught up to it ([`Ppu::write_can_go_first`])?
    ///
    /// The PPU's events come at the end of dot 1 of a line. With a whole cycle between this one and
    /// the one at whose end the event is serviced, the write comes before that line.
    #[inline]
    fn write_can_go_first(&self, addr: u16, value: u8) -> bool {
        self.clock.cpu_cycles + 2 < self.next_event_cycle && self.ppu.write_can_go_first(addr, value, &self.mapper)
    }

    /// Slow-path write: MMIO, mapper registers, write-protected pages.
    #[cold]
    pub fn write_slow(&mut self, addr: u16, value: u8) {
        match addr {
            0x2000..=0x3FFF if self.write_can_go_first(addr, value) => {
                crate::count!(self.counters.ppu_writes += 1);
                self.ppu.write_register(addr, value, &mut self.mapper);
            }
            0x2000..=0x3FFF => {
                crate::count!(self.counters.ppu_writes += 1);
                let t = self.access_time(true);
                self.ppu.run_until(t, &mut self.mapper);
                let before = self.mapper.irq_forecast();
                self.ppu.write_register(addr, value, &mut self.mapper);
                if addr <= 0x2001 {
                    // The MMC5 listens to $2000 and $2001 (not their mirrors) on the CPU bus.
                    self.mapper.ppu_register_write(addr, value);
                }
                // The PPU event stays where it is, also if this write comes after it, in the same
                // cycle, unless the write changes what it follows from. In the PPU, $2000 and $2001
                // do. $2004 does not, though the pattern table of 8x16 sprites is in OAM: OAM only
                // takes writes with rendering off or in vblank, when an event comes before the next
                // sprite is fetched. $2006 and $2007 move the PPU address bus, whose A12 the board
                // may count. Most writes are to $2007: Crisis Force makes over 2000 in some frames,
                // which took 7 to 14% longer when each of them had the event scheduled again.
                let board = self.board_irq_changed(before);
                if board || matches!(addr & 7, 0 | 1) {
                    self.schedule_ppu();
                    self.refresh_deadline();
                }
            }
            0x4014 => self.oam_dma_page = Some(value),
            0x4016 => self.pads.write(value),
            0x4000..=0x4013 | 0x4015 | 0x4017 => {
                self.apu.run_until(self.clock.cpu_cycles + 1);
                self.apu.write(addr, value);
                self.schedule_apu();
                self.refresh_deadline();
            }
            0x4018..=0x401F => {}
            _ => {
                if self.arena.access(addr) == Access::ReadWrite {
                    self.arena.poke(addr, value);
                } else {
                    if let Some(audio) = self.mapper.audio()
                        && audio.decodes(addr, true)
                    {
                        audio.run_until(self.clock.cpu_cycles + 1, &mut self.apu);
                        audio.write(addr, value, &mut self.apu);
                    }
                    // The board too: the Namco 163 shares registers between its audio and its
                    // banking. Boards ignore writes to audio-only registers.
                    self.mapper_write(addr, value);
                }
            }
        }
        self.note_watched(addr, value, true);
    }

    /// Record an access if it is watched, with where the PPU is at it.
    #[inline]
    fn note_watched(&mut self, addr: u16, value: u8, write: bool) {
        if !self.watch.as_deref().is_some_and(|w| w.watches(addr, write)) {
            return;
        }
        // The PPU runs lazily: unless the access reached it, it is as of the last time
        // something needed it.
        self.ppu.run_until(self.access_time(write), &mut self.mapper);
        let p = &self.ppu;
        let ppu = PpuPosition { frame: p.frame, scanline: p.scanline, dot: p.dot };
        if let Some(w) = self.watch.as_deref_mut() {
            w.hit = Some(WatchHit { addr, value, write, ppu });
        }
    }

    /// CPU write to the board's registers (or to its protected memory).
    fn mapper_write(&mut self, addr: u16, value: u8) {
        crate::count!(self.counters.board_writes += 1);
        // A CPU-cycle counter has been clocked by this cycle when the write lands.
        let timer = self.mapper.counts_cpu_cycles().then(|| {
            self.mapper.run_cpu(self.clock.cpu_cycles + 1);
            self.mapper.cpu_irq_cycle()
        });
        if self.mapper.write_reaches_ppu(addr, value) {
            // CHR banks, mirroring and the IRQ counter act on the PPU side: bring the PPU up
            // to this write under the old register values first.
            let t = self.access_time(true);
            self.ppu.run_until(t, &mut self.mapper);
            self.mapper.sync_ppu_bus(self.ppu.dot_clock());
            let before = self.mapper.irq_forecast();
            self.mapper.cpu_write(&mut self.arena, addr, value, self.cpu_wrote);
            // A $2002 forecast may have looked at sprite 0's pattern in the old CHR banks.
            self.ppu.forget_status_forecast();
            // The scheduled IRQ forecast stays valid unless the write changed its inputs (bank
            // and mirroring writes do not).
            if self.board_irq_changed(before) {
                self.schedule_ppu();
                self.refresh_deadline();
            }
        } else {
            self.mapper.cpu_write(&mut self.arena, addr, value, self.cpu_wrote);
        }
        if let Some(before) = timer
            && self.mapper.cpu_irq_cycle() != before
        {
            self.schedule_mapper();
            self.refresh_deadline();
        }
    }

    /// Run a pending OAM DMA (after a $4014 write). Returns true if one ran.
    pub fn run_pending_dma(&mut self) -> bool {
        match self.oam_dma_page.take() {
            Some(page) => {
                self.run_oam_dma(page);
                true
            }
            None => false,
        }
    }

    /// Side-effect-free read for debuggers.
    pub fn peek(&self, addr: u16) -> u8 {
        match addr {
            0x2000..=0x3FFF => self.ppu.peek_register(addr),
            0x4015 => self.apu_now().peek_status(),
            0x4016 | 0x4017 => self.pads.peek(usize::from(addr & 1)) | (self.open_bus & 0xE0),
            0x4000..=0x401F => self.open_bus,
            _ => match self.arena.peek(addr) {
                Some(v) if self.patch_pages & (1 << (addr >> GUEST_PAGE_SHIFT)) != 0 => self.apply_patches(addr, v),
                Some(v) => v,
                None => match self.mapper.audio_ref() {
                    Some(audio) if audio.decodes(addr, false) => {
                        audio.peek_at(addr, self.clock.cpu_cycles, &mut self.apu.silent_copy())
                    }
                    _ => self.mapper.cpu_peek(addr, self.open_bus),
                }
                .unwrap_or(self.open_bus),
            },
        }
    }

    /// Active Game Genie patches.
    pub fn rom_patches(&self) -> &[RomPatch] {
        &self.patches
    }
}

impl CpuBus for SysBus {
    #[inline(always)]
    fn read(&mut self, addr: u16) -> u8 {
        let v = self.read_access(addr);
        // $4015 is internal to the 2A03 and does not drive the external data bus.
        if addr != 0x4015 {
            self.open_bus = v;
        }
        self.cpu_wrote = false;
        self.end_cycle();
        v
    }

    #[inline(always)]
    fn write(&mut self, addr: u16, value: u8) {
        self.open_bus = value;
        self.write_access(addr, value);
        self.cpu_wrote = true;
        self.end_cycle();
        if self.oam_dma_page.is_some() {
            self.run_pending_dma();
        }
    }

    fn read_vector(&mut self, addr: u16) -> u8 {
        if addr & !1 == VECTOR_NMI && self.mapper.watches_nmi_vector() {
            // The board resets its frame state; its reads before this belong to the old one.
            let t = self.access_time(false);
            self.ppu.run_until(t, &mut self.mapper);
            self.mapper.nmi_vector_read();
            self.schedule_ppu();
            self.refresh_deadline();
        }
        self.read(addr)
    }

    fn peek(&self, addr: u16) -> u8 {
        SysBus::peek(self, addr)
    }

    #[inline(always)]
    fn nmi_line(&self) -> bool {
        self.ppu.nmi_output
    }

    #[inline(always)]
    fn irq_line(&self) -> bool {
        self.apu.irq() || self.mapper.irq_line()
    }
}

/// A complete console.
#[derive(Debug)]
pub struct Nes {
    pub cpu: Cpu,
    pub bus: SysBus,
}

impl Nes {
    /// Build a console around a cartridge with default options and power it on.
    pub fn new(cart: &Cartridge) -> Result<Self, NesError> {
        Self::with_config(cart, NesConfig::default())
    }

    /// Build a console around a cartridge and power it on.
    pub fn with_config(cart: &Cartridge, config: NesConfig) -> Result<Self, NesError> {
        let mapper = Mapper::new(cart)?;
        let battery_ram = mapper.battery_prg_ram(cart.header.prg_nvram_size);
        let mut arena = Arena::new(ArenaLayout {
            ram: RAM_SIZE,
            prg_ram: mapper.prg_ram_size(cart.header.total_prg_ram()),
            prg_rom: cart.prg_rom.len(),
            board_view: mapper.board_view_size(),
        })?;
        arena.region_load(Region::PrgRom, &cart.prg_rom);
        // A new cartridge's battery RAM, until a save file replaces it.
        let fill = mapper.new_battery_prg_ram_fill();
        for i in battery_ram.clone() {
            arena.region_write(Region::PrgRam, i, fill);
        }
        let region = config.region.unwrap_or_else(|| ConsoleRegion::from_timing(cart.header.timing));
        let timing = region.params();
        // Where accesses meet the PPU in a CPU cycle (see `SysBus`).
        let read_offset = timing.cpu_divider / 2 - 1;
        let mut nes = Self {
            cpu: Cpu::new(),
            bus: SysBus {
                arena,
                mapper,
                ppu: Ppu::new(&timing),
                apu: Apu::new(region, config.sample_rate),
                pads: Controllers::default(),
                clock: Clock::new(timing.cpu_divider),
                sched: Scheduler::new(),
                timing,
                region,
                open_bus: 0,
                cpu_wrote: false,
                frame_done: false,
                next_event_cycle: u64::MAX,
                oam_dma_page: None,
                read_offset,
                write_offset: read_offset + 3,
                cart_sha1: cart.sha1,
                battery_ram,
                watch: None,
                patches: Vec::new(),
                patch_pages: 0,
                irq_forecast: None,
                #[cfg(any(feature = "counters", debug_assertions))]
                counters: BusCounters::default(),
                ppu_lockstep: false,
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
        self.bus.mapper.apply_mappings(arena)?;
        // Game Genie: read-protect patched pages so every read (including opcode fetches and
        // JIT fastmem accesses) takes the slow path, where the patch is applied. The arena
        // keeps the protection across bank switches.
        arena.set_read_protect(self.bus.patch_pages)
    }

    /// Battery-backed PRG-RAM, followed by the board's EEPROM: what the cartridge keeps while
    /// switched off, i.e. the game's saves (empty if it has none).
    pub fn battery_ram(&self) -> Vec<u8> {
        let b = &self.bus;
        let mut data: Vec<u8> = b.battery_ram.clone().map(|i| b.arena.region_read(Region::PrgRam, i)).collect();
        data.extend(b.mapper.board_nvram().concat());
        data
    }

    /// Restore the battery data of [`Nes::battery_ram`], e.g. from a save file, before running
    /// the game. Bytes beyond its size are ignored; a shorter `data` leaves the rest as it was.
    pub fn load_battery_ram(&mut self, data: &[u8]) {
        let b = &mut self.bus;
        for (i, &v) in b.battery_ram.clone().zip(data) {
            b.arena.region_write(Region::PrgRam, i, v);
        }
        let rest = data.get(b.battery_ram.len()..).unwrap_or_default();
        let board = b.mapper.board_nvram_mut();
        for (dst, &v) in board.into_iter().flatten().zip(rest) {
            *dst = v;
        }
        // The arena may show that memory too (the MMC6's RAM).
        // Only fails if the host refuses to mmap; nothing sensible to recover.
        b.mapper.apply_mappings(&mut b.arena).expect("remapping the cartridge after loading its battery failed");
    }

    /// Replace the active Game Genie patches (addresses must be $8000–$FFFF).
    pub fn set_rom_patches(&mut self, patches: Vec<RomPatch>) -> io::Result<()> {
        self.bus.patch_pages = patches.iter().fold(0, |m, p| m | (1u32 << (p.addr >> GUEST_PAGE_SHIFT)));
        self.bus.patches = patches;
        self.bus.arena.set_read_protect(self.bus.patch_pages)
    }

    /// Enable or disable memory watchpoints (all accesses go through the slow path while set).
    pub fn set_watch(&mut self, watch: Option<BusWatch>) {
        self.bus.arena.set_force_slow(watch.is_some());
        self.bus.watch = watch.map(Box::new);
    }

    /// Cold boot: clear RAM, and PRG-RAM but what the battery keeps (as a new console has
    /// them), reset all chips and the clock, run the CPU reset sequence. The counters of work
    /// ([`Self::counters`]) go on.
    pub fn power_on(&mut self) {
        let b = &mut self.bus;
        b.mapper.power_on();
        // Only fails if the host refuses to mmap; nothing sensible to recover.
        b.mapper.apply_mappings(&mut b.arena).expect("remapping the cartridge at power-on failed");
        b.invalidate_irq_forecast();
        b.arena.region_fill(Region::Ram, 0);
        for i in (0..b.arena.region_len(Region::PrgRam)).filter(|i| !b.battery_ram.contains(i)) {
            b.arena.region_write(Region::PrgRam, i, 0);
        }
        b.clock.cpu_cycles = 0;
        b.frame_done = false;
        b.open_bus = 0;
        b.cpu_wrote = false;
        b.oam_dma_page = None;
        crate::count!(let counters = b.ppu.counters);
        b.ppu = Ppu::new(&b.timing);
        crate::count!(b.ppu.counters = counters);
        b.apu = Apu::new(b.region, b.apu.sample_rate());
        b.pads = Controllers::default();
        b.sched = Scheduler::new();
        b.schedule_ppu();
        b.schedule_apu();
        b.schedule_mapper();
        b.refresh_deadline();
        self.cpu = Cpu::new();
        self.cpu.reset(&mut self.bus);
    }

    /// Warm reset (the reset button).
    pub fn reset(&mut self) {
        let b = &mut self.bus;
        b.sync_ppu();
        b.mapper.reset();
        // Only fails if the host refuses to mmap; nothing sensible to recover.
        b.mapper.apply_mappings(&mut b.arena).expect("remapping the cartridge at reset failed");
        b.invalidate_irq_forecast();
        b.ppu.reset();
        b.apu.run_until(b.clock.cpu_cycles);
        b.apu.reset();
        b.schedule_ppu();
        b.schedule_apu();
        b.schedule_mapper();
        b.refresh_deadline();
        self.cpu.reset(&mut self.bus);
    }

    /// Execute one instruction (and a following interrupt sequence, if any).
    ///
    /// The PPU runs lazily, and with it what it drives on the board (A12 and line counters, the
    /// MMC2's latches): between steps they are as of the last moment something needed them, a
    /// CPU access to the PPU or to a board register that acts on it, or a scheduled event
    /// (vblank, a mapper IRQ), not as of the CPU's cycle. The CPU-cycle counters of boards are
    /// clocked lazily too, at their IRQ and at accesses to their registers. A loop that steps
    /// until such a state has some value can thus wait forever: in a program that does not
    /// touch the PPU, `bus.ppu.scanline` reads 0, 241 or 261 between steps.
    /// [`SysBus::sync_ppu`] after each step catches the PPU up to it, [`SysBus::catch_up`] the
    /// board's counter as well, and [`SysBus::set_ppu_lockstep`] catches the PPU and the
    /// counters up at every dot and cycle.
    /// Either way a step runs a whole instruction, so a state shorter than one (the 12 dots
    /// between a TC0690 raising its IRQ and asserting it) can begin and end within a step.
    #[inline]
    pub fn step(&mut self) {
        if self.cpu.jammed {
            // A jammed CPU still lets time pass.
            self.bus.end_cycle();
        } else {
            self.cpu.step(&mut self.bus);
        }
    }

    /// Run until the PPU completes the current frame.
    pub fn run_frame(&mut self) {
        self.bus.frame_done = false;
        while !self.bus.frame_done {
            self.step();
        }
    }

    /// Completed frames.
    pub fn frame_count(&self) -> u64 {
        self.bus.ppu.frame
    }

    /// Counts of the PPU's and the bus's work since the console was built: only the fastmem
    /// remaps in builds that keep no counters ([`crate::counters::ENABLED`]).
    pub fn counters(&self) -> Counters {
        #[cfg(any(feature = "counters", debug_assertions))]
        let counters = Counters { ppu: self.bus.ppu.counters, bus: self.bus.counters };
        #[cfg(not(any(feature = "counters", debug_assertions)))]
        let counters = Counters::default();
        let bus = BusCounters { remaps: self.bus.arena.remap_count(), ..counters.bus };
        Counters { bus, ..counters }
    }

    /// CPU cycles since power-on.
    pub fn cycles(&self) -> u64 {
        self.bus.clock.cpu_cycles
    }

    /// Swipe a card past the barcode reader of the Datach (mapper 157), from this cycle on;
    /// `code` is its number (see [`BarcodeReader::swipe`](crate::mapper::barcode::BarcodeReader::swipe)).
    pub fn swipe_barcode(&mut self, code: &str) -> Result<Swipe, BarcodeError> {
        let cycles = self.bus.clock.cpu_cycles;
        self.bus.mapper.swipe_barcode(code, cycles).cloned()
    }

    /// Most recently completed frame (256×240 9-bit pixels).
    pub fn frame_buffer(&self) -> &[u16] {
        self.bus.ppu.frame_buffer()
    }

    /// Take the audio samples produced so far.
    pub fn take_audio(&mut self) -> Vec<f32> {
        self.bus.apu.take_samples()
    }

    /// Set the buttons held on a controller port (0 or 1).
    pub fn set_buttons(&mut self, port: usize, buttons: u8) {
        self.bus.pads.state[port] = buttons;
    }

    /// nestest-format trace line for the next instruction.
    ///
    /// Register addresses are shown as `$FF`, as in nestest.log: tracing must not
    /// depend on (or disturb) I/O state.
    pub fn trace_line(&mut self) -> String {
        self.bus.sync_ppu();
        let bus = &self.bus;
        let peek = |a: u16| if (0x2000..0x4020).contains(&a) { 0xFF } else { bus.peek(a) };
        let ppu = (u32::from(bus.ppu.scanline), u32::from(bus.ppu.dot));
        nestest_line(&self.cpu, peek, ppu, bus.clock.cpu_cycles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64* generator, so that the cases are the same in every run.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 16
        }

        fn pick<T: Copy>(&mut self, from: &[T]) -> T {
            from[self.next() as usize % from.len()]
        }
    }

    /// A console with a board of 32 KiB of PRG-ROM and 8 KiB of CHR-ROM, whose tiles differ, from
    /// a NES 2.0 image.
    /// `region` is the header's.
    fn console(mapper: u8, submapper: u8, region: u8) -> Nes {
        let mut image = b"NES\x1A\x02\x01".to_vec();
        image.extend([mapper << 4, mapper & 0xF0 | 0x08, submapper << 4, 0, 0, 0, region]);
        image.resize(16, 0);
        image.resize(16 + 0x8000, 0xEA);
        image.extend((0..0x2000u32).map(|i| (i.wrapping_mul(0x9E37_79B1) >> 24) as u8));
        Nes::new(&Cartridge::from_bytes(&image).unwrap()).unwrap()
    }

    /// Whatever the CPU writes to the registers of the PPU, and to those of the IRQ of boards that
    /// count A12 rises or falls, or lines, and wherever in a line: the interrupt lines change, and
    /// frames end, in the cycles in which they do with the PPU caught up at every dot.
    #[test]
    fn ppu_events_come_in_time_after_any_writes() {
        /// The registers of a board's IRQ, with what to write there, or 0 for anything small.
        type Irq = &'static [(u16, u8)];
        const MMC3: Irq = &[(0xC000, 0), (0xC001, 0), (0xE000, 0), (0xE001, 0)];
        // The mapper and submapper of each board.
        let boards: [(&str, u8, u8, Irq); 5] = [
            ("NROM", 0, 0, &[]),
            ("MMC3", 4, 0, MMC3),
            ("MC-ACC", 4, 3, MMC3),
            ("TC0690", 48, 0, &[(0xC000, 0xF8), (0xC001, 0), (0xC002, 0), (0xC002, 0), (0xC003, 0)]),
            ("MMC5", 5, 0, &[(0x5203, 0), (0x5204, 0x80), (0x5204, 0x80), (0x5204, 0)]),
        ];
        for (name, mapper, submapper, irq) in boards {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            let (mut nes, mut lockstep) = (console(mapper, submapper, 0), console(mapper, submapper, 0));
            lockstep.bus.set_ppu_lockstep(true);
            for nes in [&mut nes, &mut lockstep] {
                // The APU's frame IRQ, off here, would hide the board's.
                CpuBus::write(&mut nes.bus, 0x4017, 0x40);
            }
            let (mut irqs, mut line) = (0, false);
            for step in 0..20_000 {
                let (a, b) = (&mut nes.bus, &mut lockstep.bus);
                // The game may acknowledge an IRQ, the MMC5's by a read.
                let acknowledge = line && rng.pick(&[true, false]);
                if acknowledge {
                    assert_eq!(CpuBus::read(a, 0x5204), CpuBus::read(b, 0x5204), "{name}, step {step}: $5204");
                }
                let (addr, value) = match if acknowledge { 6 } else { rng.next() % 100 } {
                    // Rendering is mostly on, and changes at any dot, as do the pattern tables.
                    0..3 => (0x2001, rng.pick(&[0x00, 0x08, 0x10, 0x18, 0x1E, 0x1E, 0x1E])),
                    3..6 => (0x2000, rng.pick(&[0x00, 0x08, 0x10, 0x20, 0x28, 0x88, 0xA0])),
                    6..18 if !irq.is_empty() => {
                        let (addr, value) = rng.pick(irq);
                        (addr, if value == 0 { rng.next() as u8 % 8 } else { value })
                    }
                    _ => (0x2000 + rng.pick(&[2, 3, 4, 5, 6, 6, 7, 7, 7, 10, 13, 14, 15]), rng.next() as u8),
                };
                CpuBus::write(a, addr, value);
                CpuBus::write(b, addr, value);
                // Mostly a few cycles, and now and then enough for events long after a write.
                let cycles = match rng.next() % 32 {
                    0 => 2000,
                    _ => rng.pick(&[1, 2, 4, 13, 14, 41, 113, 114]),
                };
                for cycle in 0..cycles {
                    let at = |bus: &SysBus| (bus.nmi_line(), bus.irq_line(), bus.frame_done);
                    assert_eq!(at(a), at(b), "{name}, step {step}: {cycle} cycles after ${addr:04X} = ${value:02X}");
                    irqs += u32::from(a.irq_line() && !line);
                    line = a.irq_line();
                    a.end_cycle();
                    b.end_cycle();
                }
                (a.frame_done, b.frame_done) = (false, false);
            }
            assert_eq!(irqs > 100, !irq.is_empty(), "{name}: {irqs} IRQs");
        }
    }

    /// Writes to the PPU's registers and OAM DMA wherever in a frame, most of which go before the
    /// PPU has caught up to them, and those to $2007 that are repeated at once, leave the picture,
    /// the board and the interrupt lines as a PPU does that is stepped dot by dot to each of them.
    #[test]
    fn writes_before_the_ppu_has_caught_up_change_nothing() {
        const NTSC: u8 = 0;
        const PAL: u8 = 1;
        const DENDY: u8 = 3;
        // The mapper and submapper of each board, and its IRQ's registers that arm it.
        let consoles: [(&str, u8, u8, u8, &[u16]); 7] = [
            ("NROM", 0, 0, NTSC, &[]),
            ("NROM, PAL", 0, 0, PAL, &[]),
            ("NROM, Dendy", 0, 0, DENDY, &[]),
            ("MMC3", 4, 0, NTSC, &[0xC000, 0xC001, 0xE000, 0xE001]),
            ("MC-ACC, PAL", 4, 3, PAL, &[0xC000, 0xC001, 0xE000, 0xE001]),
            ("TC0690", 48, 0, NTSC, &[0xC000, 0xC001, 0xC002, 0xC003]),
            ("MMC5", 5, 0, NTSC, &[0x5203, 0x5204]),
        ];
        for (name, mapper, submapper, region, irq) in consoles {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            let (mut nes, mut dots) = (console(mapper, submapper, region), console(mapper, submapper, region));
            dots.bus.ppu.fast_path = false;
            for bus in [&mut nes.bus, &mut dots.bus] {
                let mut rng = Rng(1);
                (0..0x800).for_each(|addr| assert!(bus.arena.poke(addr, rng.next() as u8)));
                (0x2000..0x3F20).for_each(|addr| bus.ppu.poke_vram(&mut bus.mapper, addr, rng.next() as u8));
            }
            let (mut first, mut repeated, mut frames) = (0, 0, 0);
            // Writes to make next, the last one first.
            let mut script: Vec<(u16, u8)> = Vec::new();
            for step in 0..40_000 {
                let (a, b) = (&mut nes.bus, &mut dots.bus);
                let rendering = a.ppu.mask & 0x18 != 0;
                if script.is_empty() && rendering && !a.ppu.w && rng.next().is_multiple_of(8) {
                    // The board last saw A12 as a fetch left it, not as `v` has it, which $2007 then
                    // moves on to where A12 is as the board saw it.
                    script.extend([(0x2007, 0), (0x2001, 0), (0x2006, 0xFF), (0x2006, rng.pick(&[0x0F, 0x1F]))]);
                }
                let (addr, value) = match rng.next() % 100 {
                    _ if !script.is_empty() => script.pop().unwrap(),
                    // Rendering goes on for a while and off for longer.
                    0..2 => (0x2001, rng.pick(&[0x00, 0x00, 0x01, 0xE0])),
                    2 if !rendering => (0x2001, rng.pick(&[0x08, 0x18, 0x1E])),
                    3..6 => (0x2000, rng.pick(&[0x00, 0x04, 0x08, 0x10, 0x20, 0x94])),
                    6..12 if !irq.is_empty() => (rng.pick(irq), rng.next() as u8 % 4),
                    12 => (0x4014, rng.next() as u8 % 8),
                    // Addresses where the palette and the pattern tables begin and end.
                    13..40 if a.ppu.w => (0x2006, rng.pick(&[0x00, 0xE0, 0xFE, 0xFF])),
                    13..40 => (0x2006, rng.pick(&[0x00, 0x0F, 0x1F, 0x2F, 0x3E, 0x3F])),
                    _ => (0x2000 + rng.pick(&[2, 3, 4, 5, 7, 7, 7, 7]), rng.next() as u8),
                };
                first += u32::from((0x2002..0x4000).contains(&addr) && a.write_can_go_first(addr, value));
                CpuBus::write(a, addr, value);
                CpuBus::write(b, addr, value);
                if addr == 0x2007 && rng.next().is_multiple_of(4) {
                    let (n, period) = (rng.pick(&[1, 5, 40, 255]), rng.pick(&[1, 3, 9, 10]));
                    let lines = |bus: &SysBus| (bus.nmi_line(), bus.irq_line(), bus.frame_done);
                    let before = lines(b);
                    let made = a.repeat_data_write(value, n, period);
                    assert!(made <= n, "{name}, step {step}: {made} of {n} writes");
                    for _ in 0..made {
                        (1..period).for_each(|_| b.end_cycle());
                        CpuBus::write(b, addr, value);
                        assert_eq!(lines(b), before, "{name}, step {step}: a line moves during the writes");
                    }
                    repeated += made;
                }
                // Mostly a few cycles, and now and then up to an event or some time before it.
                let cycles = match rng.next() % 32 {
                    0 => (a.next_event_cycle - a.clock.cpu_cycles).saturating_sub(rng.next() % 8),
                    1 => {
                        // For a DMA that runs into it.
                        script.push((0x4014, rng.next() as u8 % 8));
                        (a.next_event_cycle - a.clock.cpu_cycles).saturating_sub(rng.next() % 600)
                    }
                    _ => rng.pick(&[0, 1, 2, 5, 13, 40, 113]),
                };
                for cycle in 0..=cycles {
                    let at = |bus: &SysBus| (bus.nmi_line(), bus.irq_line(), bus.frame_done);
                    assert_eq!(at(a), at(b), "{name}, step {step}: {cycle} cycles after ${addr:04X} = ${value:02X}");
                    if cycle < cycles {
                        a.end_cycle();
                        b.end_cycle();
                    }
                }
                let frame = std::mem::take(&mut a.frame_done);
                b.frame_done = false;
                frames += u32::from(frame);
                if frame || addr == 0x4014 {
                    a.sync_ppu();
                    b.sync_ppu();
                    assert!(nes.frame_buffer() == dots.frame_buffer(), "{name}, step {step}: the pictures differ");
                    assert!(nes.save_state() == dots.save_state(), "{name}, step {step}: the states differ");
                }
            }
            assert!(first > 15_000 && frames > 50, "{name}: {first} writes went first in {frames} frames");
            assert!(repeated > 20_000, "{name}: {repeated} writes repeated");
        }
    }
}
