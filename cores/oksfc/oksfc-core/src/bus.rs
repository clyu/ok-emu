//! The S-CPU's bus (A-bus and B-bus) and its time: every access of the 65816 takes the
//! master cycles of the region it reaches, the lines and frames go by, and the events of a
//! line happen at their master cycle.
//!
//! Access times (fullsnes, "SNES Memory Map"): 8 master cycles for WRAM, SRAM and ROM, 6 for
//! ROM in banks $80-$FF with MEMSEL set, 6 for the B-bus ($2000-$3FFF) and most of the
//! S-CPU's registers ($4200-$5FFF), 12 for the joypad registers ($4000-$41FF); a cycle
//! without an access is 6. A read takes the data 4 master cycles before the end of its
//! cycle, a write at its end.

use serde::{Deserialize, Serialize};

use crate::apu::Apu;
use crate::arena::{ATTR_READ, ATTR_WRITE, Arena, BANK_PAGES, PAGE_SHIFT, PAGE_SIZE, PAGES, Region, WRAM_SIZE};
use crate::cart::{Board, CartTarget, Cartridge, MapMode, Region as VideoRegion, sdd1_bank_register};
use crate::clock::Timing;
use crate::cpu::{self, Interrupt};
use crate::cx4::{Activity, Cx4, Cx4Engine};
use crate::dma::{B_BUS, Channel, WRAM_PORT, a_bus_reachable, a_bus_reaches_wram};
use crate::gsu::{Gsu, GsuEngine};
use crate::io::{AUTO_JOYPAD_AT, AUTO_JOYPAD_CYCLES, CPU_VERSION, CpuIo, IRQ_DELAY, IRQ_LINE_DELAY, NMI_AT, NMI_DELAY};
use crate::obc1;
use crate::patch::RomPatch;
use crate::ppu::{OVERSCAN_VBLANK, Ppu};
use crate::sa1::{self, IRAM_SIZE, Sa1, Sa1Engine, Sa1Step, Sa1Watch};
use crate::scope::{ScopeInput, SuperScope};
use crate::sdd1::{Decompressor, Sdd1};
use crate::spc7110::{PROGRAM_ROM, Rtc4513, Spc7110};
use crate::srtc::{BATTERY as SRTC_BATTERY, Srtc};
use crate::upd77c25::Upd77c25;
use crate::watch::{BusWatch, WatchHit};

/// Master cycles of an access, by region.
pub const FAST: u64 = 6;
pub const SLOW: u64 = 8;
pub const XSLOW: u64 = 12;

/// Master cycle of a line at which the S-CPU stops for the DRAM refresh (5A22 version 2).
pub const REFRESH_AT: u64 = 538;
/// Master cycles the refresh takes.
pub const REFRESH_CYCLES: u64 = 40;
/// Master cycle of line 0 at which the HDMA channels load their tables, dot 6: it stops the
/// processor at the start of the first of its cycles from then on ([`SysBus::edge`]).
pub const HDMA_INIT_AT: u64 = 24;
/// Master cycle of a line at which the PPU has drawn it and HDMA comes due for the horizontal
/// blanking: it stops the processor at the start of the second of its cycles from then on
/// ([`SysBus::edge`]).
pub const HDMA_AT: u64 = 1104;
/// Master cycle of a line at which the PPU draws its first dot, and the next every 4 cycles
/// (fullsnes, "SNES Timings": H=22-277 draw picture).
pub const DRAW_AT: u64 = 88;
/// Master cycles that a DMA or HDMA run takes before its channels, and each channel more:
/// general DMA; HDMA, both its table loads at the start of a frame and its transfers of a line.
pub const DMA_OVERHEAD: u64 = 8;
pub const HDMA_OVERHEAD: u64 = 10;
pub const DMA_CHANNEL: u64 = 8;
/// Master cycles that HDMA takes more in the middle of general DMA than when it stops the
/// processor.
pub const HDMA_IN_DMA: u64 = 8;
/// The most bytes that the HDMA of a line reads of a channel's table: a direct transfer's 4 and
/// the next line count.
const HDMA_TABLE_BYTES: u16 = 5;
/// The most that it reads of a channel's indirect data.
const HDMA_DATA_BYTES: u16 = 4;
/// DMA's clock ticks every 8 master cycles, at those (counted from power-on) that leave this
/// remainder: DMA and HDMA start at a tick.
pub const DMA_CLOCK_PHASE: u64 = 6;
/// Master cycles of a byte that DMA moves.
pub const DMA_BYTE: u64 = 8;
/// Master cycles of a line at which $4212's hblank flag clears (dot 1) and sets (dot 274).
pub const HBLANK_END: u64 = 4;
pub const HBLANK_START: u64 = 1096;

/// What a save state keeps of the bus but its memories, the S-SMP and the PPU.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BusState {
    clock: u64,
    v: u16,
    line_start: u64,
    line_cycles: u64,
    field: bool,
    interlace: bool,
    vblank: bool,
    frame: u64,
    mdr: u8,
    memsel: bool,
    wram_port: u32,
    io: CpuIo,
    pads: [u16; 2],
    dma: [Channel; 8],
    dma_pending: u8,
    hdma_enable: u8,
    hdma_init_due: bool,
    hdma_line_due: bool,
    edge_due: bool,
    dma_wait: bool,
    hdma_wait: bool,
    poll_nmi: bool,
    poll_irq: bool,
    /// The events to come, as in [`SysBus`] (but the SA-1's, which its own state keeps).
    events: [u64; 9],
}

/// What [`SysBus::poll_mark`] compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollMark {
    mdr: u8,
    flags: [bool; 4],
}

/// How the iterations of a polling loop of $4212 go on through the changes of its hblank flag
/// ([`SysBus::hblank_poll`]).
#[derive(Debug, Clone)]
pub struct HblankPoll {
    /// The ticks of an iteration, the same whatever the flag.
    ticks: PollTicks,
    /// The processor after an iteration that reads the flag clear, and set.
    after: [cpu::Cpu; 2],
    /// What else the iterations' reads depended on: the byte on the bus as they start and the
    /// flags of $4210 and $4211 ([`SysBus::poll_mark`]), $4212's other flags.
    mark: PollMark,
    flags: u8,
}

impl HblankPoll {
    /// These are still the iterations of the loop that they were found for, if its code
    /// stayed the same, run by `cpu` on `bus`: [`SysBus::hblank_poll`] would find them again,
    /// as `cpu` is in one of their states, from which it found both, and the bus has what
    /// else their reads depended on as it was.
    pub fn holds(&self, bus: &SysBus, cpu: &cpu::Cpu) -> bool {
        self.after.contains(cpu) && bus.poll_mark() == self.mark && bus.hvbjoy() & !0x40 == self.flags
    }
}

/// The chip whose SFR a polling loop of the S-CPU reads, which runs ahead of it to tell how
/// long the loop reads the same ([`SysBus::skip_polling_through`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ahead {
    /// [`SysBus::sa1_polled`].
    Sa1,
    /// [`SysBus::gsu_polled`].
    Gsu,
    /// The S-SMP, whose ports $2140-$2143 the loop reads ([`SysBus::apu_polled`]).
    Apu,
    /// The Cx4, whose busy flag the loop reads ([`SysBus::cx4_polled`]).
    Cx4,
}

/// The bus and everything on it but the processor.
#[derive(Debug)]
pub struct SysBus {
    pub timing: Timing,
    pub board: Board,
    pub arena: Arena,
    /// Master cycles since power-on.
    pub clock: u64,
    /// The line and the master cycle at which it started.
    pub v: u16,
    pub line_start: u64,
    /// Master cycles of the line.
    pub line_cycles: u64,
    /// The field bit, which flips every frame.
    pub field: bool,
    /// Interlaced video: the PPU's SETINI as the frame started.
    pub interlace: bool,
    /// Vertical blanking: from the line after the picture's last to the end of the frame.
    pub vblank: bool,
    /// Frames finished since power-on.
    pub frame: u64,
    /// The last line of the picture is done: a frame ends.
    pub frame_done: bool,
    /// The S-CPU's open bus: the last byte on the data bus.
    pub mdr: u8,
    /// ROM in banks $80-$FF takes 6 master cycles ($420D bit 0).
    pub memsel: bool,
    /// The WRAM port's address ($2181-$2183), 17 bits.
    pub wram_port: u32,
    /// The S-CPU's registers.
    pub io: CpuIo,
    /// What the controllers in the two ports hold (see [`crate::io::buttons`]).
    pub pads: [u16; 2],
    /// The Super Scope, in port 2 in place of a controller.
    pub scope: Option<SuperScope>,
    pub dma: [Channel; 8],
    /// The S-SMP, which runs behind the S-CPU until an access to the ports between them
    /// (or the end of a frame, or a debugger reading or writing memory) has it catch up.
    pub apu: Apu,
    pub ppu: Ppu,
    /// What a debugger watches, and the pages that go the slow way for it.
    pub watch: Option<Box<BusWatch>>,
    watch_pages: Vec<usize>,
    /// The pages that show ROM with a cheat's bytes ([`crate::patch`]), and what they
    /// showed before; and the cheats' bytes.
    pub(crate) patched: Vec<(usize, (Region, usize))>,
    pub(crate) rom_patches: Vec<RomPatch>,
    /// The SA-1, on a cartridge that has one.
    pub sa1: Option<Box<Sa1>>,
    /// The instructions that the SA-1 has run since a debugger last took them, while it
    /// traces them; `None` when it does not.
    pub sa1_trace: Option<Vec<Sa1Step>>,
    /// What a debugger's breakpoints on the SA-1 watch for, while it has any.
    pub sa1_watch: Option<Box<Sa1Watch>>,
    /// The µPD77C25 of a DSP-n cartridge. It runs behind the S-CPU and catches up with it as
    /// the S-CPU reaches its registers, the only way either sees the other.
    pub upd77c25: Option<Box<Upd77c25>>,
    /// The SPC7110, on a cartridge that has one.
    pub spc7110: Option<Box<Spc7110>>,
    /// The S-DD1, on a cartridge that has one.
    pub sdd1: Option<Box<Sdd1>>,
    /// The S-RTC, on a cartridge that has one.
    pub srtc: Option<Box<Srtc>>,
    /// The Super FX's GSU, on a cartridge that has one.
    pub gsu: Option<Box<Gsu>>,
    /// The Cx4, on a cartridge that has one. It runs behind the S-CPU and catches up with it
    /// as the S-CPU reaches its space, and as its IRQ comes (`cx4_sync`).
    pub cx4: Option<Box<Cx4>>,
    /// What runs the GSU's code compiled, if anything; the interpreter otherwise.
    pub gsu_engine: Option<Box<dyn GsuEngine>>,
    /// What runs the SA-1's code compiled, if anything; the interpreter otherwise.
    pub sa1_engine: Option<Box<dyn Sa1Engine>>,
    /// What runs the Cx4's program compiled, if anything; the interpreter otherwise.
    pub cx4_engine: Option<Box<dyn Cx4Engine>>,
    /// The IRQ line from the cartridge (the SA-1's, the GSU's or the Cx4's), as of its last
    /// catching up.
    pub cart_irq: bool,
    /// The master cycle the SA-1 last caught up to (0 after a state is loaded).
    pub(crate) sa1_caught_up: u64,
    /// The master cycle of the S-CPU's last read of the S-SMP's ports (0 after a state is
    /// loaded).
    apu_read: u64,
    /// The S-SMP's ports as that read found them, and the master cycle of the last read that
    /// found them otherwise than the read before it (0 after a state is loaded).
    apu_ports: [u8; 4],
    apu_changed: u64,
    /// The master cycle of the S-CPU's last read of the Cx4's space (0 after a state is
    /// loaded).
    pub(crate) cx4_read_at: u64,
    /// [`SysBus::sa1_quiet_until`] (0 for none) as the SA-1 and what it sees are now, if known:
    /// its catching up finds it, and anything else that may change it (a write of the S-CPU to
    /// the chip, character conversion of type 1, a debugger, a reset, a state loaded) forgets
    /// it ([`SysBus::sa1_quiet_now`], [`SysBus::forget_sa1_quiet`]).
    pub(crate) sa1_quiet: Option<u64>,
    /// Counts the times that the pages of ROM were mapped otherwise as the game runs (by the
    /// SA-1's Super MMC, the SPC7110's banks or the S-DD1's): code compiled from them before is
    /// stale.
    pub map_generation: u64,
    /// The banks of [`Board::banks`] that the pages of ROM are mapped by
    /// ([`SysBus::rom_put_off`]).
    mapped_banks: [u8; 4],
    /// $420B: channels whose general DMA is to run; $420C: channels that do HDMA.
    pub dma_pending: u8,
    pub hdma_enable: u8,
    /// HDMA's tables are to be loaded, or its line's transfers done.
    hdma_init_due: bool,
    hdma_line_due: bool,
    /// DMA or HDMA waits for the start of the processor's next cycle.
    edge_due: bool,
    /// A write of $420B started general DMA, which does not start at the cycle that follows
    /// the write, but at the next one: the cycle in between runs before it, and polls the
    /// interrupts as they were.
    dma_wait: bool,
    /// The HDMA of a line came due in the processor's last cycle: the next one runs before it.
    hdma_wait: bool,
    /// The interrupts that the processor would take, as of the start of the last cycle: the
    /// NMI, the timer's IRQ. The cartridge's IRQ, which changes only where the SA-1 catches
    /// up, is taken as of the instruction's end.
    poll_nmi: bool,
    poll_irq: bool,
    /// Master cycles of the events of the line still to come, `u64::MAX` for none: the DRAM
    /// refresh, the NMI flag set and cleared, HDMA's table loads, the line drawn by the PPU
    /// and HDMA's transfers in its horizontal blanking, the counters matching the timer's and
    /// the IRQ that follows, the automatic controller read's start and end, the SA-1's, the
    /// GSU's and the Cx4's catching up.
    refresh: u64,
    /// With the NMI flag clear, its setting as vblank starts; with it set, the NMI line going
    /// active ([`NMI_DELAY`]), which a clearing of the flag calls off.
    nmi_set: u64,
    nmi_clear: u64,
    hdma_init: u64,
    hblank: u64,
    irq_match: u64,
    /// The flag's latching, which has the IRQ line go active ([`IRQ_LINE_DELAY`]); reads see
    /// it set from that many master cycles before ([`SysBus::timeup`]).
    irq_fire: u64,
    joy_start: u64,
    joy_end: u64,
    pub(crate) sa1_sync: u64,
    pub(crate) gsu_sync: u64,
    /// The Cx4's: where it catches up for the IRQ that its program requests as it stops.
    pub cx4_sync: u64,
    /// The master cycle the S-CPU last had the GSU catch up to for an access (0 after a state
    /// is loaded).
    pub(crate) gsu_caught_up: u64,
    /// The master cycle from which the S-CPU's access to the GSU sees the chip as it is, which
    /// may have run ahead past there; one before goes back to `gsu_back`, which holds the chip
    /// as it was before if `gsu_backed` ([`SysBus::catch_up_gsu`]).
    pub(crate) gsu_from: u64,
    pub(crate) gsu_back: Option<Box<Gsu>>,
    pub(crate) gsu_backed: bool,
    /// The S-CPU's last two reads of each of the GSU's SFR's bytes, at master cycles less
    /// `stalled` then ([`SysBus::gsu_span`]).
    pub(crate) gsu_reads: [[u64; 2]; 2],
    /// Master cycles that the S-CPU has spent stopped while DRAM refreshes and for DMA and
    /// HDMA, which hold up the reads of a polling loop.
    pub(crate) stalled: u64,
    /// Master cycle of the next event: the earliest of the line's end and the above.
    next_event: u64,
    /// [`SysBus::pass_until`] once found, until what it depends on may change: as events are
    /// scheduled ([`SysBus::update_next_event`], which writes to the timer's registers call
    /// too) or happen, but for those that leave it as it was ([`SysBus::events`]), as HDMA
    /// channels are enabled ($420C), as DMA and HDMA run, which end HDMA channels and may write
    /// $2133, and as overscan is set or cleared ($2133).
    pass_until: Option<u64>,
    /// Where [`SysBus::pass_until`] is the HDMA of a line, the master cycle before which an
    /// instruction must end, the time that the HDMA takes aside, for compiled code to run it
    /// though the HDMA comes in it ([`SysBus::pass_hdma`]); else 0.
    hdma_limit: u64,
    hdma_reach: HdmaReach,
}

/// What the HDMA of a line reaches. Once found, it holds for the lines that follow, until the
/// channels or their registers change, a channel comes to read another page, or a page goes the
/// slow way or no longer ([`SysBus::forget_hdma_reach`]): it takes longer to find than the
/// HDMA of a line to run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HdmaReach {
    /// The channels that do HDMA; 0 if what they reach is to be found.
    channels: u8,
    /// The most master cycles by which it puts off the end of the instruction that it comes in,
    /// with a refresh's stop; `u64::MAX` if it does more than write registers that compiled
    /// code does not see ([`Channel::quiet`]) with what plain loads read.
    most: u64,
    /// The writes that may change what it reads: [`WRITES`], [`WRITES_LOW`].
    written_by: u64,
}

/// What an instruction writes ([`SysBus::pass_hdma`]): memory at any address,
pub const WRITES: u64 = 1 << 63;
/// or in bank 0, which shows no more of WRAM than its first 8 KiB.
pub const WRITES_LOW: u64 = 1 << 62;

/// A cycle of [`SysBus::replay`] accesses memory.
pub const ACCESS: u64 = 8;

impl SysBus {
    pub fn new(cart: &Cartridge, region: VideoRegion) -> std::io::Result<Self> {
        let board = cart.board();
        let mut arena = crate::arena::new(cart.rom.len(), board.sram_size)?;
        arena.region_mut(Region::Wram).fill(crate::arena::WRAM_POWER_ON);
        arena.region_mut(Region::Rom).copy_from_slice(&cart.rom);
        map_memories(&mut arena, &board)?;
        let timing = Timing::new(region);
        let sa1 = (board.map == MapMode::Sa1).then(|| Box::new(Sa1::new(cart.rom.len(), timing.lines(false, false))));
        let upd77c25 =
            cart.dsp.as_ref().and_then(|d| d.firmware.as_ref()).map(|(_, fw)| Box::new(Upd77c25::new(fw.clone())));
        let mut bus = Self {
            timing,
            board,
            arena,
            clock: 0,
            v: 0,
            line_start: 0,
            line_cycles: timing.line_cycles(0, false, false),
            field: false,
            interlace: false,
            vblank: false,
            frame: 0,
            frame_done: false,
            mdr: 0,
            memsel: false,
            wram_port: 0,
            io: CpuIo::default(),
            pads: [0; 2],
            scope: None,
            dma: [Channel::default(); 8],
            apu: Apu::new(),
            ppu: Ppu::new(region == VideoRegion::Pal),
            watch: None,
            watch_pages: Vec::new(),
            patched: Vec::new(),
            rom_patches: Vec::new(),
            sa1_sync: if sa1.is_some() { sa1::SYNC_PERIOD } else { u64::MAX },
            sa1_caught_up: 0,
            apu_read: 0,
            apu_ports: [0; 4],
            apu_changed: 0,
            cx4_read_at: 0,
            sa1_quiet: None,
            sa1,
            sa1_trace: None,
            sa1_watch: None,
            upd77c25,
            spc7110: (board.map == MapMode::Spc7110).then(|| Box::new(Spc7110::new(cart.has_rtc()))),
            sdd1: (board.map == MapMode::Sdd1).then(|| Box::new(Sdd1::default())),
            srtc: cart.has_srtc().then(|| Box::new(Srtc::default())),
            gsu: (board.map == MapMode::SuperFx).then(|| Box::new(Gsu::new(cart.gsu_version()))),
            cx4: (board.map == MapMode::Cx4).then(|| Box::new(Cx4::new())),
            cx4_sync: u64::MAX,
            gsu_engine: None,
            sa1_engine: None,
            cx4_engine: None,
            gsu_sync: u64::MAX,
            gsu_caught_up: 0,
            gsu_from: 0,
            gsu_back: None,
            gsu_backed: false,
            gsu_reads: [[0; 2]; 2],
            stalled: 0,
            cart_irq: false,
            map_generation: 0,
            mapped_banks: board.banks,
            dma_pending: 0,
            hdma_enable: 0,
            hdma_init_due: false,
            hdma_line_due: false,
            edge_due: false,
            dma_wait: false,
            hdma_wait: false,
            poll_nmi: false,
            poll_irq: false,
            refresh: REFRESH_AT,
            nmi_set: u64::MAX,
            nmi_clear: NMI_AT,
            hdma_init: HDMA_INIT_AT,
            hblank: HDMA_AT,
            irq_match: u64::MAX,
            irq_fire: u64::MAX,
            joy_start: u64::MAX,
            joy_end: u64::MAX,
            next_event: 0,
            pass_until: None,
            hdma_limit: 0,
            hdma_reach: HdmaReach::default(),
        };
        bus.io.reset();
        bus.update_next_event();
        Ok(bus)
    }

    /// What a save state keeps of the bus (see [`BusState`]).
    pub fn state(&self) -> BusState {
        // All the fields, so that a new one is not left out unnoticed.
        let &Self {
            timing: _,
            board: _,
            arena: _,
            apu: _,
            ppu: _,
            watch: _,
            watch_pages: _,
            patched: _,
            rom_patches: _,
            map_generation: _,
            mapped_banks: _,
            // The SA-1's own state keeps these ([`SysBus::sa1_state`]), so that the states of
            // consoles without one are as before.
            sa1: _,
            sa1_trace: _,
            sa1_watch: _,
            cart_irq: _,
            sa1_sync: _,
            sa1_caught_up: _,
            sa1_quiet: _,
            apu_read: _,
            apu_ports: _,
            apu_changed: _,
            cx4_read_at: _,
            // As are the µPD77C25's ([`SysBus::upd77c25_state`]), the SPC7110's
            // ([`SysBus::spc7110_state`]), the S-DD1's ([`SysBus::sdd1_state`]), the GSU's
            // ([`SysBus::gsu_state`]), the Cx4's ([`SysBus::cx4_state`]) and the S-RTC's
            // ([`SysBus::srtc_state`]).
            upd77c25: _,
            cx4: _,
            cx4_sync: _,
            spc7110: _,
            sdd1: _,
            srtc: _,
            // What versions 23 on added to the save states keeps it.
            scope: _,
            gsu: _,
            gsu_engine: _,
            sa1_engine: _,
            cx4_engine: _,
            gsu_sync: _,
            gsu_caught_up: _,
            gsu_from: _,
            gsu_back: _,
            gsu_backed: _,
            gsu_reads: _,
            stalled: _,
            frame_done: _,
            next_event: _,
            pass_until: _,
            hdma_limit: _,
            hdma_reach: _,
            clock,
            v,
            line_start,
            line_cycles,
            field,
            interlace,
            vblank,
            frame,
            mdr,
            memsel,
            wram_port,
            ref io,
            pads,
            dma,
            dma_pending,
            hdma_enable,
            hdma_init_due,
            hdma_line_due,
            edge_due,
            dma_wait,
            hdma_wait,
            poll_nmi,
            poll_irq,
            refresh,
            nmi_set,
            nmi_clear,
            hdma_init,
            hblank,
            irq_match,
            irq_fire,
            joy_start,
            joy_end,
        } = self;
        BusState {
            clock,
            v,
            line_start,
            line_cycles,
            field,
            interlace,
            vblank,
            frame,
            mdr,
            memsel,
            wram_port,
            io: io.clone(),
            pads,
            dma,
            dma_pending,
            hdma_enable,
            hdma_init_due,
            hdma_line_due,
            edge_due,
            dma_wait,
            hdma_wait,
            poll_nmi,
            poll_irq,
            events: [refresh, nmi_set, nmi_clear, hdma_init, hblank, irq_match, irq_fire, joy_start, joy_end],
        }
    }

    /// Go back to `state`, in the middle of no frame's end.
    pub fn restore(&mut self, state: BusState) {
        let BusState {
            clock,
            v,
            line_start,
            line_cycles,
            field,
            interlace,
            vblank,
            frame,
            mdr,
            memsel,
            wram_port,
            io,
            pads,
            dma,
            dma_pending,
            hdma_enable,
            hdma_init_due,
            hdma_line_due,
            edge_due,
            dma_wait,
            hdma_wait,
            poll_nmi,
            poll_irq,
            events,
        } = state;
        (self.clock, self.v, self.line_start, self.line_cycles) = (clock, v, line_start, line_cycles);
        (self.field, self.interlace, self.vblank, self.frame) = (field, interlace, vblank, frame);
        (self.mdr, self.memsel, self.wram_port, self.io, self.pads) = (mdr, memsel, wram_port, io, pads);
        (self.dma, self.dma_pending, self.hdma_enable) = (dma, dma_pending, hdma_enable);
        (self.hdma_init_due, self.hdma_line_due, self.edge_due) = (hdma_init_due, hdma_line_due, edge_due);
        (self.dma_wait, self.hdma_wait) = (dma_wait, hdma_wait);
        (self.poll_nmi, self.poll_irq) = (poll_nmi, poll_irq);
        (self.sa1_caught_up, self.sa1_quiet, self.gsu_caught_up, self.apu_read) = (0, None, 0, 0);
        (self.apu_ports, self.apu_changed, self.cx4_read_at) = ([0; 4], 0, 0);
        (self.gsu_from, self.gsu_backed, self.gsu_reads, self.stalled) = (0, false, [[0; 2]; 2], 0);
        [
            self.refresh,
            self.nmi_set,
            self.nmi_clear,
            self.hdma_init,
            self.hblank,
            self.irq_match,
            self.irq_fire,
            self.joy_start,
            self.joy_end,
        ] = events;
        self.frame_done = false;
        self.update_next_event();
        self.forget_hdma_reach();
    }

    /// The reset button: the S-CPU's registers go back to their state at power-on.
    pub fn reset(&mut self) {
        if self.io.nmi_flag {
            self.nmi_set = u64::MAX;
        }
        self.catch_up_scope();
        self.io.reset();
        self.memsel = false;
        self.dma_pending = 0;
        self.dma_wait = false;
        self.hdma_enable = 0;
        self.sync_apu();
        self.apu.reset();
        self.reset_sa1();
        if let Some(dsp) = self.catch_up_upd77c25() {
            dsp.reset();
        }
        self.reset_spc7110();
        self.reset_sdd1();
        self.reset_gsu();
        self.reset_cx4();
        self.irq_fire = u64::MAX;
        self.schedule_irq(self.clock, false);
        self.update_next_event();
    }

    /// The line on which vblank starts: 225, or 240 with the PPU's overscan.
    pub fn vblank_line(&self) -> u16 {
        self.ppu.vblank_line()
    }

    /// Vblank starts with line `v`, which starts next, or now: at its line, or at line 240 if
    /// overscan was cleared past line 225, which would leave the frame without vblank, and so
    /// without an end.
    fn vblank_starts(&self, v: u16) -> bool {
        !self.vblank && (v == self.vblank_line() || v == OVERSCAN_VBLANK)
    }

    /// Master cycle of the next event: compiled code runs only up to before it.
    pub fn next_event(&self) -> u64 {
        self.next_event
    }

    /// Master cycle of the next event at which HDMA comes due: its table loads or its transfers
    /// of a line, which may read the SA-1's memories and so have it catch up.
    pub(crate) fn next_hdma_event(&self) -> u64 {
        self.hdma_init.min(self.hblank)
    }

    /// Master cycle at which the line's DRAM refresh stops the S-CPU, `u64::MAX` once it has.
    pub(crate) fn refresh_at(&self) -> u64 {
        self.refresh
    }

    /// Go past the idle cycles of a processor that waits for an interrupt, or with `stopped`
    /// has stopped, that end before the next event, when only an event could change what they
    /// do: no DMA or HDMA is due, no multiplication or division runs, the interrupts polled
    /// are those requested, and the waiting processor has none to wake it. They change nothing
    /// but the clock, a fast cycle each.
    pub fn skip_idle(&mut self, stopped: bool) {
        let polled = (self.poll_nmi, self.poll_irq);
        if self.edge_due
            || self.io.alu_busy()
            || polled != (self.io.nmi_pending, self.io.irq_flag)
            || !stopped && (polled != (false, false) || self.cart_irq)
        {
            return;
        }
        let cycles = self.next_event.saturating_sub(self.clock + 1) / FAST;
        self.clock += cycles * FAST;
    }

    /// The processor's IRQ line: the timer's IRQ ($4211) or the cartridge's.
    #[inline(always)]
    pub fn irq_line(&self) -> bool {
        self.io.irq_flag || self.cart_irq
    }

    /// DMA or HDMA waits for the processor's next cycle, or general DMA or the HDMA of a line
    /// for the one after it.
    pub fn dma_due(&self) -> bool {
        self.edge_due
    }

    /// Master cycles since the line started.
    pub fn hcycle(&self) -> u64 {
        self.clock - self.line_start
    }

    /// Where the picture is at master cycle `t`, in this line or one near it: the line, and
    /// the master cycle in it. For what runs behind the S-CPU or a little past it; lines of
    /// another frame are taken to be interlaced as this one is.
    pub fn position(&self, t: u64) -> (u16, u64) {
        let (mut v, mut start, mut cycles, mut field) = (self.v, self.line_start, self.line_cycles, self.field);
        let interlace = self.interlace;
        while t >= start + cycles {
            start += cycles;
            v += 1;
            if v == self.timing.lines(interlace, field) {
                (v, field) = (0, !field);
            }
            cycles = self.timing.line_cycles(v, interlace, field);
        }
        while t < start {
            if v == 0 {
                field = !field;
                v = self.timing.lines(interlace, field);
            }
            v -= 1;
            start = start.saturating_sub(self.timing.line_cycles(v, interlace, field));
        }
        (v, t - start)
    }

    /// Master cycles that an access to `addr` takes.
    pub fn speed(&self, addr: u32) -> u64 {
        speed(addr, self.memsel)
    }

    /// Let `cycles` master cycles pass.
    #[inline(always)]
    pub fn tick(&mut self, cycles: u64) {
        self.clock += cycles;
        if self.clock >= self.next_event {
            self.events();
        }
    }

    /// Whatever has come due.
    fn events(&mut self) {
        let (until, line) = (self.pass_until, self.line_start);
        loop {
            if self.clock >= self.refresh {
                // The S-CPU stops while the DRAM refreshes, from the moment it is due.
                self.refresh = u64::MAX;
                self.clock += REFRESH_CYCLES;
                self.stalled += REFRESH_CYCLES;
            }
            if self.clock >= self.nmi_set {
                // The flag is set, and the event stays for the NMI line, whose master cycle
                // may have come too.
                if !self.io.nmi_flag {
                    self.io.nmi_flag = true;
                    self.nmi_set += NMI_DELAY;
                }
                if self.clock >= self.nmi_set {
                    self.nmi_set = u64::MAX;
                    if self.io.nmi_enabled() {
                        self.io.nmi_pending = true;
                    }
                }
            }
            if self.clock >= self.nmi_clear {
                self.nmi_clear = u64::MAX;
                self.io.nmi_flag = false;
                self.nmi_set = u64::MAX;
            }
            if self.clock >= self.hdma_init {
                self.hdma_init = u64::MAX;
                // A channel enabled later in the frame runs from the table address and the
                // line counter its registers hold, without a transfer at its first line.
                // (fullsnes reports one there when another channel already ran in the frame,
                // a case it leaves to more research.)
                for c in &mut self.dma {
                    c.hdma_done = false;
                    c.do_transfer = false;
                }
                if self.hdma_enable != 0 {
                    self.hdma_init_due = true;
                    self.edge_due = true;
                }
            }
            if self.clock >= self.hblank {
                self.hblank = u64::MAX;
                if self.v > 0 {
                    self.ppu.render_line(self.v);
                }
                if self.hdma_active() != 0 {
                    self.hdma_line_due = true;
                    self.hdma_wait = true;
                    self.edge_due = true;
                }
            }
            if self.clock >= self.irq_match {
                self.irq_fire = self.irq_fire.min(self.irq_match + IRQ_DELAY + IRQ_LINE_DELAY);
                self.irq_match = u64::MAX;
            }
            if self.clock >= self.irq_fire {
                // The timer was enabled as the flag came to read set: a write of $4200 that
                // disabled it by then called this off.
                self.irq_fire = u64::MAX;
                self.io.irq_flag = true;
            }
            if self.clock >= self.joy_start {
                self.joy_start = u64::MAX;
                if self.io.auto_joypad() {
                    self.io.joy_busy = true;
                    self.joy_end = self.line_start + AUTO_JOYPAD_AT + AUTO_JOYPAD_CYCLES;
                }
            }
            if self.clock >= self.joy_end {
                self.joy_end = u64::MAX;
                self.io.joy_busy = false;
                // The two ports' controllers; the other two are on a multitap.
                let [one, two] = self.strobe_ports();
                self.io.joy = [one, two, 0, 0];
                self.io.latch([0xFFFF; 2]);
            }
            if self.clock >= self.sa1_sync {
                self.sa1_event();
            }
            if self.clock >= self.gsu_sync {
                self.gsu_event();
            }
            if self.clock >= self.cx4_sync {
                self.cx4_event();
            }
            if self.clock >= self.line_start + self.line_cycles {
                self.next_line();
                continue;
            }
            break;
        }
        self.update_next_event();
        // The refresh and the line drawn in a horizontal blanking without HDMA, before the
        // first event that compiled code may not run through, leave it as it was; and so does
        // the HDMA of a line until it runs, that event itself.
        if until.is_some_and(|until| self.clock < until || self.hdma_line_due) && self.line_start == line {
            self.pass_until = until;
        }
    }

    /// The master cycle at which the counters match the timer's HTIME and VTIME in this line,
    /// if they still will after master cycle `from`; `matched`: whether they matched VTIME
    /// alone ([`SysBus::matches_vtime`]) before a change of the timer's settings at `from`.
    fn schedule_irq(&mut self, from: u64, matched: bool) {
        let io = &self.io;
        let h = io.htime_cycles();
        // The timer's H counter, a dot every 4 master cycles, reaches 340 in most lines, but
        // neither in the short one nor in the last line of a frame: HTIME 339, which matches
        // as it does, matches in neither.
        let last = self.v + 1 == self.timing.lines(self.interlace, self.field);
        let end = self.line_cycles - if last { 4 } else { 0 };
        let at = match io.irq_mode() {
            1 if h < end => self.line_start + h,
            2 if self.v == io.vtime => self.line_start,
            3 if self.v == io.vtime && h < end => self.line_start + h,
            _ => u64::MAX,
        };
        // A match already past in this line does not count again. VTIME alone matches through
        // the whole line, and the IRQ comes as it starts to: a timer set in a line at VTIME
        // matches as it is set, unless it matched already.
        self.irq_match = match io.irq_mode() {
            2 if at != u64::MAX && !matched => at.max(from),
            _ if at >= from => at,
            _ => u64::MAX,
        };
    }

    /// Whether the timer, set to VTIME alone, matches: through the whole line at VTIME.
    fn matches_vtime(&self) -> bool {
        self.io.irq_mode() == 2 && self.v == self.io.vtime
    }

    /// $4211's flag as a read sees it at the current master cycle: latched, or to latch
    /// within [`IRQ_LINE_DELAY`].
    fn timeup(&self) -> bool {
        self.io.irq_flag || self.clock >= self.irq_fire.saturating_sub(IRQ_LINE_DELAY)
    }

    /// The SA-1's periodic event.
    fn sa1_event(&mut self) {
        // While it leaves the S-CPU alone, the SA-1 may stay behind.
        if self.clock >= self.sa1_quiet_now() {
            self.sync_sa1();
        }
        self.sa1_sync = self.next_sa1_sync();
    }

    fn next_line(&mut self) {
        self.line_start += self.line_cycles;
        self.v += 1;
        if self.v == self.timing.lines(self.interlace, self.field) {
            self.v = 0;
            self.field = !self.field;
        }
        if self.v == 0 {
            self.vblank = false;
            self.interlace = self.ppu.interlace();
            self.ppu.frame_start(self.interlace, self.field);
        }
        // Overscan set after vblank started at line 225 does not start it again at 240.
        if self.vblank_starts(self.v) {
            self.vblank = true;
            self.ppu.vblank();
            self.frame += 1;
            self.frame_done = true;
            self.nmi_set = self.line_start + NMI_AT;
            self.joy_start = self.line_start + AUTO_JOYPAD_AT;
        }
        if self.v == 0 {
            self.nmi_clear = self.line_start + NMI_AT;
            self.hdma_init = self.line_start + HDMA_INIT_AT;
        }
        if !self.vblank {
            self.hblank = self.line_start + HDMA_AT;
        }
        self.line_cycles = self.timing.line_cycles(self.v, self.interlace, self.field);
        self.refresh = self.line_start + REFRESH_AT;
        self.schedule_irq(self.line_start, false);
        if self.scope.is_some() {
            self.scope_line();
        }
    }

    pub(crate) fn update_next_event(&mut self) {
        self.next_event = self.next_event_but_gsu().min(self.gsu_sync);
        self.pass_until = None;
    }

    /// The master cycle of the next event but the GSU's.
    pub fn next_event_but_gsu(&self) -> u64 {
        self.next_event_but_sa1().min(self.sa1_sync)
    }

    /// The master cycle of the next event but the GSU's and the SA-1's, of which a cartridge has
    /// one at most.
    fn next_event_but_sa1(&self) -> u64 {
        [
            self.refresh,
            self.nmi_set,
            self.nmi_clear,
            self.hdma_init,
            self.hblank,
            self.irq_match,
            self.irq_fire,
            self.joy_start,
            self.joy_end,
            self.cx4_sync,
            self.line_start + self.line_cycles,
        ]
        .into_iter()
        .min()
        .unwrap_or(u64::MAX)
    }

    /// $4212: vblank (bit 7), hblank (bit 6) and the automatic controller read (bit 0).
    fn hvbjoy(&self) -> u8 {
        u8::from(self.vblank) << 7 | u8::from(self.hblank_at(self.clock)) << 6 | u8::from(self.io.joy_busy)
    }

    /// $4212's hblank flag at master cycle `at` of this line.
    fn hblank_at(&self, at: u64) -> bool {
        !(HBLANK_END..HBLANK_START).contains(&(at - self.line_start))
    }

    /// The master cycle up to which reads of `addr` from master cycle `from` on read the same
    /// and change nothing, if none of them clears a flag and no event comes first: `None` where
    /// it cannot tell, and for reads that a debugger watches. The JIT skips the polling loops
    /// that read these registers, and the SA-1's registers and memories
    /// ([`SysBus::sa1_poll_steady`]).
    ///
    /// Only events change $4210-$4212, but $4212's hblank flag, which changes at two points of
    /// each line (a loop that goes on alike whatever it reads there goes past them:
    /// [`SysBus::hblank_poll`]), $4211's flag, which reads set before its event latches it
    /// ([`SysBus::timeup`]), and the flags that reading $4210 and $4211 clears. Their bits
    /// of open bus are the byte on the bus before the read, the same for the same instruction.
    /// The S-SMP's ports read the same only as far as the S-SMP, running ahead, tells
    /// ([`SysBus::apu_ahead`]): up to `from` here.
    pub fn poll_steady(&self, addr: u32, from: u64) -> Option<u64> {
        if self.watch.is_some() {
            return None;
        }
        if self.sa1.is_some() && self.reaches_sa1(addr) {
            return self.sa1_poll_steady(addr, from);
        }
        if addr & 0x40_0000 != 0 {
            return None;
        }
        match addr & 0xFFFF {
            0x4210 => Some(u64::MAX),
            0x4211 => {
                let set = self.irq_fire.saturating_sub(IRQ_LINE_DELAY);
                Some(if from < set { set } else { u64::MAX })
            }
            0x4212 => {
                let changes = [HBLANK_END, HBLANK_START].map(|h| self.line_start + h);
                Some(changes.into_iter().find(|&at| at > from).unwrap_or(u64::MAX))
            }
            0x2140..=0x217F => Some(from),
            _ => None,
        }
    }

    /// Go past `cycles` master cycles of iterations of a polling loop like the one that has
    /// just run from master cycle `from`, whose reads [`SysBus::poll_steady`] forecast: where
    /// that one had the SA-1 catch up, which a read does some cycles after `from`, the last of
    /// them would have had it catch up as much later, or count as caught up there while it
    /// leaves the S-CPU alone ([`SysBus::sa1_read`]), up to where `poll_steady` keeps them.
    pub fn skip_polling(&mut self, cycles: u64, from: u64) {
        self.clock += cycles;
        if cycles > 0 && self.sa1.is_some() && self.sa1_caught_up > from {
            let last = self.sa1_caught_up + cycles;
            if last < self.sa1_quiet_now() {
                self.sa1_caught_up = last;
            } else {
                self.sync_sa1_to(last);
            }
        }
    }

    /// Whether the reads of `addr` by a polling loop that [`SysBus::poll_steady`] forecasts
    /// read the same through the events that [`SysBus::skip_polling_through`] goes past: those
    /// of the SA-1's registers and memories, of the S-SMP's ports, and of $4210 and $4211,
    /// whose flags only the NMI's and the timer's events change; but not $4212, whose hblank
    /// flag changes in every line ([`SysBus::polls_hblank`]).
    pub fn poll_through_events(&self, addr: u32) -> bool {
        let system = addr & 0x40_0000 == 0 && matches!(addr & 0xFFFF, 0x4210 | 0x4211);
        system || Self::reaches_apu(addr) || self.sa1.is_some() && self.reaches_sa1(addr)
    }

    /// `addr` is $4212, which reads the same through the events that
    /// [`SysBus::skip_polling_through`] goes past but for the hblank flag (bit 6): vblank's
    /// flag (bit 7) changes only at the start of vblank's line and of the frame's first, and
    /// the automatic controller read's (bit 0) at its own events, none of them among those;
    /// the other bits are open bus.
    pub fn polls_hblank(addr: u32) -> bool {
        addr & 0x40_0000 == 0 && addr & 0xFFFF == 0x4212
    }

    /// For a polling loop of $4212 of `insns` instructions that the processor, as `cpu`, has
    /// just run, changing nothing but the clock: the states in which an iteration leaves it,
    /// if it goes on alike whatever the hblank flag that its read sees ([`SysBus::polls_hblank`]),
    /// as a loop waiting for vblank does, its value going into A or V. Run on a copy of the
    /// processor with each flag from `cpu` and from both states that this gives, an iteration
    /// has to read and idle in the same ticks, end with the same byte on the bus as it started
    /// and leave the processor in the state of its flag. The iterations that follow then end
    /// in the state of the flag that the last of them read, whatever the others read, and
    /// [`SysBus::skip_polling_through`] goes past the flag's changes.
    pub fn hblank_poll(&self, cpu: &cpu::Cpu, insns: u8) -> Option<HblankPoll> {
        let run = |c: &cpu::Cpu, hblank| PollTicks::probe(self, c, insns, None, Some(hblank));
        let (ticks, clear, _) = run(cpu, false)?;
        let (set_ticks, set, _) = run(cpu, true)?;
        if set_ticks != ticks || ticks.flag.is_none() {
            return None;
        }
        let after = [clear, set];
        for from in after.iter().filter(|&c| c != cpu) {
            for (hblank, to) in [false, true].into_iter().zip(&after) {
                let (p, c, _) = run(from, hblank)?;
                if p != ticks || c != *to {
                    return None;
                }
            }
        }
        Some(HblankPoll { ticks, after, mark: self.poll_mark(), flags: self.hvbjoy() & !0x40 })
    }

    /// [`SysBus::skip_polling`] through events, for a loop whose reads read the same through
    /// them ([`SysBus::poll_through_events`]) up to master cycle `steady`: the processor, as
    /// `cpu`, has just run an iteration of `insns` instructions from master cycle `from` that
    /// met no event and changed nothing but the clock. Of the iterations that follow it alike,
    /// it goes past those that end before the next event, then through it if it changes
    /// nothing that the loop sees or does, and so on: the DRAM refresh (which stops the
    /// processor), the line drawn in a horizontal blanking without HDMA, the start of a line
    /// other than vblank's and the frame's first one, without a match of the timer's counters,
    /// and the SA-1's periodic catching up while it leaves the S-CPU alone
    /// ([`SysBus::sa1_quiet_until`]), which leaves it behind. It goes through the iteration
    /// that meets one in the ticks in which the bus takes the cycles of its instructions
    /// ([`PollTicks`]), so that each comes at the master cycle it would have: at the end of the
    /// tick that meets it. Up to `steady`, the loop's reads of the SA-1's memories and
    /// registers leave it behind too, counting as catching it up ([`SysBus::sa1_read`]).
    /// Returns the iterations gone past.
    ///
    /// With `ahead`, for a loop of SFR, the chip runs ahead instead, an SA-1 that does not
    /// leave the S-CPU alone ([`SysBus::sa1_ahead`]) or the GSU ([`SysBus::gsu_ahead`]), for
    /// a loop of the ports, the S-SMP ([`SysBus::apu_ahead`]), or for one of the Cx4's busy
    /// flag, the Cx4 ([`SysBus::cx4_ahead`]): to the end of the iterations to go past before
    /// each event, or if the loop may go through the event, of the one that meets it, the GSU
    /// and the Cx4 to its read (below for the GSU), `steady` being where it stopped.
    /// The iterations go up to the last whose read comes by then, and through an event only if
    /// the chip ran that far. The next iteration's first instruction reads SFR or the ports
    /// past there (but for the GSU's stop below), and so has the chip catch up from there
    /// before an event can end the frame or interrupt the S-CPU, and before any other access
    /// to the chip.
    ///
    /// The loop uses only bits of the GSU's SFR that change as it stops, but loads the others
    /// too, which the iteration that the interpreter runs next must see as they are at its
    /// read, not as the GSU has them further on. The GSU's event, at which it may request its
    /// IRQ ([`SysBus::schedule_gsu_sync`]), moves on as it runs ahead: the iterations go up to
    /// the last that ends before it, and through the event that one meets only if the GSU,
    /// running on, gets past the iteration's end. The interpreter runs the iteration in which
    /// the IRQ comes, whose read, if it comes before the STOP, has the GSU go back to before
    /// ([`SysBus::gsu_ahead`]): to where it was when the iterations last got past where the
    /// S-CPU sees it ([`SysBus::gsu_seen_past`]).
    ///
    /// A loop of the GSU's SFR also goes through the HDMA of a line, which stops the S-CPU in
    /// the iteration that meets the horizontal blanking or in the next, if it
    /// reaches nothing that the loop or the chip sees ([`SysBus::through_hdma`]): those
    /// iterations go a tick at a time, HDMA running at the start of the processor's cycle as
    /// it would, and the GSU runs ahead past the end that they foresee.
    ///
    /// With `hblank`, for a loop of $4212 that goes on alike whatever hblank flag it reads
    /// ([`SysBus::hblank_poll`]), and whose reads read the same up to `steady` but for that
    /// flag, the iterations go past its changes too, and leave the processor in the state of
    /// the flag that the last of them read, at the moment of its access.
    pub fn skip_polling_through(
        &mut self,
        cpu: &mut cpu::Cpu,
        insns: u8,
        from: u64,
        steady: u64,
        ahead: Option<Ahead>,
        hblank: Option<&HblankPoll>,
    ) -> u64 {
        let period = self.clock - from;
        // Master cycles from the start of an iteration to the access by which it has the chip
        // catch up, if it does: as an iteration has it catch up only at accesses, the last
        // catch-up came from that iteration if it came after its start.
        let caught_up = match ahead {
            Some(Ahead::Gsu) => self.gsu.is_some().then_some(self.gsu_caught_up),
            Some(Ahead::Apu) => Some(self.apu_read),
            Some(Ahead::Cx4) => self.cx4.is_some().then_some(self.cx4_read_at),
            _ => self.sa1.is_some().then_some(self.sa1_caught_up),
        };
        let read_at = caught_up.filter(|&at| at > from).map(|at| at - from);
        // An iteration of a loop of the S-SMP's ports whose reads may not all have found them
        // as they are now: the S-SMP, catching up at one, may have written one that a read
        // before read (Doom: the port that a 16-bit read reads first).
        if ahead == Some(Ahead::Apu) && self.apu_changed > from {
            return 0;
        }
        let (mut ticks, mut cycles, mut quiet) = (None, None, None);
        let ahead = ahead.filter(|_| read_at.is_some() && steady < self.clock);
        // The S-SMP has run no further than the iteration's read had it, which reads the ports
        // as they are, or the rest of its instruction, which does not write them: the ticks are
        // found only to go through an event, as for a loop without a chip ahead.
        if matches!(ahead, Some(Ahead::Sa1 | Ahead::Gsu)) {
            // The iteration may have had the SA-1 change SFR after reading it: one that reads
            // it as it is now ends as it started.
            let fits = |p: &PollTicks| p.fits(period, read_at);
            if ahead == Some(Ahead::Gsu) {
                (ticks, cycles) = PollTicks::with_cycles(self, cpu, insns).filter(|(p, _)| fits(p)).unzip();
            } else {
                ticks = PollTicks::of(self, cpu, insns).filter(fits);
            }
            if ticks.is_none() {
                return 0;
            }
        }
        if let Some(h) = hblank {
            ticks = Some(h.ticks.clone()).filter(|p| p.fits(period, read_at));
            if ticks.is_none() {
                return 0;
            }
        }
        // The hblank flag that the last iteration gone past read, for a loop of $4212.
        let mut flag = None;
        let mut steady = steady;
        let (mut t, mut skipped, mut read) = (self.clock, 0, None);
        // On the bus as each iteration ends, which HDMA that the last one went through may
        // have left otherwise.
        let mdr = self.mdr;
        loop {
            if ahead == Some(Ahead::Gsu) {
                // A read that goes back to before the run ahead in a later iteration then
                // runs the GSU again from here on, not from where the iterations started.
                self.gsu_seen_past(t);
            }
            // The GSU's event moves as it runs ahead, below.
            let next = if ahead == Some(Ahead::Gsu) { self.next_event_but_gsu() } else { self.next_event };
            // The bounds that `steady` and the GSU's event put on these below divide only if
            // they lower them: often far off, they would take a division of 64 bits, several
            // times as slow as this one.
            let mut whole = next.saturating_sub(t + 1) / period;
            // The iteration after those meets the event: from `meet` to `end`, which the
            // refresh puts off if it comes in it, by `until` at the latest, its read that has
            // the chip catch up at `at`. The events of a line that starts in it come after.
            let meet = t + whole * period;
            let mut until = meet + period + REFRESH_CYCLES;
            let mut end = meet + period + if self.refresh <= meet + period { REFRESH_CYCLES } else { 0 };
            let at = meet + read_at.unwrap_or(0);
            let mut at = at + if self.refresh <= at { REFRESH_CYCLES } else { 0 };
            // A loop of the GSU's SFR goes through the HDMA of a line, for as many iterations
            // as end its edge, if the chip runs ahead past their end.
            let mut iterations = 1;
            let mut hdma = false;
            if ahead == Some(Ahead::Gsu)
                && self.hblank <= until
                && self.hdma_active() != 0
                && let (Some(p), Some(c)) = (&ticks, &cycles)
                && let Some((n, last_read, last_end)) = self.through_hdma(p, c, meet)
            {
                (iterations, at, end, until, hdma) = (n, last_read, last_end, last_end, true);
            }
            let mut through = until - meet < REFRESH_AT && self.events_pass(until, ahead == Some(Ahead::Gsu), hdma);
            if let Some(chip) = ahead {
                match chip {
                    Ahead::Sa1 => {
                        let to = if through { end } else { meet };
                        if to > t {
                            steady = self.sa1_ahead(to);
                        }
                        through &= steady >= end;
                    }
                    Ahead::Apu => {
                        let to = if through { end } else { meet };
                        if to > t {
                            steady = self.apu_ahead(to);
                        }
                        // The SA-1's periodic event as the loop's without a chip ahead.
                        through = through
                            && steady >= end
                            && (self.sa1_sync > until || *quiet.get_or_insert_with(|| self.sa1_quiet_now()) >= until);
                    }
                    Ahead::Gsu => {
                        // Past the iteration's read, and with its IRQ enabled, in one go past
                        // its end, so that the IRQ, which comes as the chip stops, does not
                        // come in it. A read before where it stops then has it go back.
                        let to = match (through, self.gsu_sync) {
                            (false, _) => meet,
                            (true, u64::MAX) => at,
                            (true, _) => end,
                        };
                        if to > t {
                            steady = self.gsu_ahead(to);
                        }
                        through &= steady >= at && self.gsu_sync > end;
                    }
                    Ahead::Cx4 => {
                        // No further than the read of the iteration that meets the event, the
                        // next that the S-CPU makes if the chip stops before: one before where
                        // it stops must find it running.
                        let to = if through { at } else { meet };
                        if to > t {
                            steady = self.cx4_ahead(to);
                        }
                        through &= steady >= at;
                    }
                }
                // Up to the last iteration whose read comes by `steady`.
                let first = t + read_at.unwrap_or(0);
                if whole > 0 && first + (whole - 1) * period > steady {
                    whole = if steady >= first { (steady - first) / period + 1 } else { 0 };
                }
                // Up to the last that ends before the GSU's event.
                if chip == Ahead::Gsu && t + whole * period >= self.gsu_sync {
                    whole = self.gsu_sync.saturating_sub(t + 1) / period;
                }
            } else {
                // Up to the last that ends by `steady`.
                if meet > steady {
                    whole = steady.saturating_sub(t) / period;
                }
                through = through
                    && until <= steady
                    && (self.sa1_sync > until || *quiet.get_or_insert_with(|| self.sa1_quiet_now()) >= until);
            }
            if whole > 0 {
                t += whole * period;
                skipped += whole;
                read = read_at.map(|at| t - period + at);
                self.mdr = mdr;
                // The last one's read comes before the event, and so in this line.
                if let Some(h) = hblank
                    && let Some(i) = h.ticks.flag
                {
                    flag = Some(self.hblank_at(t - period + h.ticks.until(i + 1)));
                }
            }
            if !through {
                break;
            }
            if ticks.is_none() {
                ticks = PollTicks::of(self, cpu, insns).filter(|p| p.fits(period, read_at));
            }
            let Some(p) = &ticks else { break };
            debug_assert_eq!(t, meet, "the start of the iteration that meets the event");
            self.clock = t;
            if hdma && let Some(c) = &cycles {
                // HDMA leaves its last byte on the bus, which the reads after it replace.
                for _ in 0..iterations {
                    for i in 0..p.len {
                        if self.edge_due
                            && let Some(cycle) = c.cycle(p, i)
                        {
                            self.edge(cycle);
                        }
                        self.clock += p.tick(i);
                        if self.clock >= self.next_event {
                            self.events();
                        }
                        if c.reads & 1 << i != 0 {
                            self.mdr = c.values[i];
                        }
                        if p.sync == Some(i) {
                            read = Some(self.clock);
                        }
                    }
                }
            } else {
                // Up to the tick that meets the next event, at whose end it comes, and on, for
                // each event that the iteration meets: the ticks from `from` end where `p` has
                // them after `base`, the iteration's start, later by the refresh's cycles once
                // it has come.
                let (sync, flag_tick) = (p.sync.unwrap_or(usize::MAX), p.flag.unwrap_or(usize::MAX));
                let (mut from, mut base) = (0, t);
                loop {
                    let i = p.ending_by(self.next_event.saturating_sub(base));
                    debug_assert!(i >= from, "an event before the clock");
                    if (from..i).contains(&sync) {
                        read = Some(base + p.until(sync + 1));
                    }
                    if (from..i).contains(&flag_tick) {
                        flag = Some(self.hblank_at(base + p.until(flag_tick + 1)));
                    }
                    if i == p.len {
                        self.clock = base + p.until(i);
                        break;
                    }
                    self.clock = base + p.until(i + 1);
                    self.events();
                    base = self.clock - p.until(i + 1);
                    if sync == i {
                        read = Some(self.clock);
                    }
                    if flag_tick == i {
                        flag = Some(self.hblank_at(self.clock));
                    }
                    from = i + 1;
                }
            }
            t = self.clock;
            debug_assert_eq!(t, end, "the iteration's end");
            debug_assert!(!self.edge_due, "HDMA after the iterations");
            skipped += iterations;
        }
        self.clock = t;
        if let Some(read) = read {
            match ahead {
                Some(Ahead::Gsu) => self.gsu_polled_past(read, period),
                // Where the S-SMP or the Cx4 has run to is all their reads leave.
                Some(Ahead::Apu | Ahead::Cx4) => {}
                _ => self.sa1_caught_up = read,
            }
        }
        if let (Some(h), Some(flag)) = (hblank, flag) {
            *cpu = h.after[usize::from(flag)].clone();
        }
        skipped
    }

    /// For a polling loop of bytes of the SA-1's I-RAM or BW-RAM ([`SysBus::sa1_memory_polled`]),
    /// one or two in an iteration, that writes nothing and reads nothing else but memory, as the
    /// SA-1 works: go past the iterations that follow the one of `insns` instructions that the
    /// processor, as `cpu`, has just run from master cycle `from`, which met no event and changed
    /// nothing but the clock. The instructions gone past.
    ///
    /// The SA-1 catches up as each read would have it, and as its periodic event would, one after
    /// another at their master cycles: where it is left depends on each, as once found waiting
    /// quiet, it stays behind those that follow ([`SysBus::sa1_quiet_now`]). The iterations go on
    /// alike while the bytes read hold their values and the S-CPU's IRQ line stays as it was,
    /// through the events that change nothing the loop sees or does ([`SysBus::events_pass`]).
    /// So do they through the HDMA of a line, which runs at the start of a cycle of the processor
    /// in the iteration that meets the horizontal blanking or in the next, if it only writes
    /// registers that the loop does not see, with what plain loads read ([`HdmaReach`]).
    /// The SA-1 cannot be taken back to before the catching up that finds another value or raises
    /// the line, and may have changed by then what the iteration has read before. So the
    /// processor goes on from where it is there, not from the iteration's start: at the end of
    /// the instruction in which the catching up comes, with what its reads have read.
    pub fn skip_sa1_polling(&mut self, cpu: &mut cpu::Cpu, insns: u8, from: u64) -> u64 {
        let period = self.clock - from;
        let Some(l) = Sa1Loop::of(self, cpu, insns)
            .filter(|l| l.ticks.fits(period, self.sa1_caught_up.checked_sub(from).filter(|&at| at > 0)))
        else {
            return 0;
        };
        let mut skipped = 0;
        loop {
            // The iterations that meet no event but the SA-1's, then through those that the next
            // meets; the events of a line that starts in it come after. HDMA that the last one
            // left waiting runs in the next.
            let mut changed = None;
            if !self.edge_due {
                let iterations;
                (iterations, changed) = self.sa1_iterations_alike(&l, self.next_event_but_sa1());
                skipped += iterations * u64::from(insns);
                self.update_next_event();
            }
            let changed = match changed {
                Some(changed) => changed,
                None => {
                    let mut until = self.clock + period + REFRESH_CYCLES;
                    let active = self.hdma_active();
                    let hdma = self.edge_due || self.hblank <= until && active != 0;
                    if hdma {
                        until = until.saturating_add(self.hdma_reach(active).most);
                    }
                    if period + REFRESH_CYCLES >= REFRESH_AT || !self.events_pass(until, false, hdma) {
                        return skipped;
                    }
                    Sa1Change { at: self.clock, line: self.cart_irq }
                }
            };
            match self.run_sa1_iteration(cpu, &l, changed) {
                Some(n) => return skipped + n,
                None => skipped += u64::from(insns),
            }
        }
    }

    /// Have the SA-1 catch up as the iterations of `l` from the clock on would, which end before
    /// master cycle `limit` and meet no event but the SA-1's: at their reads and at that event.
    /// The iterations that go on alike, past which the clock is then, and what has the next go
    /// otherwise, if anything does; the S-CPU's IRQ line is left as it was.
    fn sa1_iterations_alike(&mut self, l: &Sa1Loop, limit: u64) -> (u64, Option<Sa1Change>) {
        let mut syncs = Sa1Syncs::new(l, self, limit);
        while self.sa1_go_on(&mut syncs) {
            self.sync_sa1_through(&mut syncs);
        }
        (self.clock, self.sa1_sync) = (syncs.start, syncs.event);
        (syncs.iterations, syncs.changed)
    }

    /// Run the iteration of `l` that starts now in its ticks, through the events that it meets,
    /// which change nothing it sees or does but for the SA-1's, and through HDMA, which runs
    /// before one of the processor's cycles ([`SysBus::edge`]). The SA-1 has caught up already
    /// as those before `changed` would have it, and as that one, if it is after the start: the
    /// reads before have found their values, and the S-CPU's IRQ line is then as `changed` has
    /// it. Where a read finds another value or the line changes, the processor, `cpu`, is left at
    /// the end of that instruction: the instructions that it has run.
    fn run_sa1_iteration(&mut self, cpu: &mut cpu::Cpu, l: &Sa1Loop, changed: Sa1Change) -> Option<u64> {
        let line = self.cart_irq;
        let (mut ahead, mut i) = (changed.at > self.clock, 0);
        for (n, insn) in (1..).zip(l.insns()) {
            let mut values = l.reads.map(|r| r.value);
            let mut alike = true;
            while i < insn.end {
                if self.edge_due
                    && let Some(cycle) = l.cycles.cycle(&l.ticks, i)
                {
                    debug_assert!(!ahead, "HDMA in an iteration without an event");
                    self.edge(cycle);
                }
                self.clock += l.ticks.tick(i);
                if self.clock >= self.next_event {
                    self.events();
                }
                if ahead && self.clock >= changed.at {
                    (self.cart_irq, ahead) = (changed.line, false);
                }
                // HDMA leaves its last byte on the bus, which the reads after it replace.
                if l.cycles.reads & 1 << i != 0 {
                    self.mdr = l.cycles.values[i];
                }
                if !ahead && let Some(k) = l.reads().iter().position(|r| r.tick == i) {
                    values[k] = self.sa1_read(l.reads[k].addr);
                    alike &= values[k] == l.reads[k].value;
                    self.mdr = values[k];
                }
                i += 1;
            }
            if !alike || self.cart_irq != line {
                let mut probe = Sa1Probe::new(self, insn.mdr, None);
                probe.values = Some((l, values));
                *cpu = insn.cpu.clone();
                cpu.step(&mut probe);
                cpu.poll_interrupts(self);
                return Some(n);
            }
        }
        None
    }

    /// For the S-CPU's compiled code, which runs whole instructions, at one that ends at most
    /// `most` master cycles after the clock: whether it may run it, and the events that the
    /// instructions before met, if any, happen first, as they then do. It may if it can meet no
    /// event, by its end, which the refresh puts off, that it may not run through
    /// ([`SysBus::pass_until`]). If it reaches nothing but memory, the time of its accesses
    /// changes only by the refresh's stop, which adds as much to its end wherever it comes, so
    /// it ends as it would have, and the events, happening after it, leave all as they would
    /// have in it; an access of anything else has the events before it happen first. With
    /// `most` 0, after the last instruction that compiled code ran: the events it met happen.
    pub fn pass_events(&mut self, most: u64) -> bool {
        let stop = |bus: &Self, end: u64| end + if bus.refresh <= end { REFRESH_CYCLES } else { 0 };
        // Those met before, and through the refresh's stop if it is among them.
        if self.clock >= self.next_event {
            let until = self.pass_until();
            if stop(self, self.clock) >= until {
                return false;
            }
            self.events();
        }
        let end = self.clock + most;
        if end < self.next_event {
            return true;
        }
        let until = self.pass_until();
        stop(self, end) < until
    }

    /// The master cycle of the first event that the S-CPU's compiled code may not run through
    /// ([`SysBus::pass_events`]), as long as it runs: those that change something that it sees
    /// or does, or the time of its accesses but for the refresh's stop. It runs through those
    /// that [`SysBus::events_pass`] has a polling loop go past, but the SA-1's periodic event,
    /// which has the SA-1 catch up or moves on from the clock as it comes: the refresh, the
    /// line drawn in a horizontal blanking without HDMA, and the start of a line with nothing
    /// else in it. It may still run most of the instructions that the HDMA of a line comes in
    /// ([`SysBus::pass_hdma`]). Which these events are changes only as events happen and as the
    /// registers and the chips are accessed, after which compiled code asks anew; the events of
    /// a line that starts come later than an instruction and the refresh's stop reach.
    pub fn pass_until(&mut self) -> u64 {
        if let Some(until) = self.pass_until {
            return until;
        }
        let mut until = [
            self.nmi_set,
            self.nmi_clear,
            self.hdma_init,
            self.irq_match,
            self.irq_fire,
            self.joy_start,
            self.joy_end,
            self.sa1_sync,
            self.gsu_sync,
            self.cx4_sync,
        ]
        .into_iter()
        .min()
        .unwrap_or(u64::MAX);
        // The line's end and its HDMA, if they come first.
        let end = self.line_start + self.line_cycles;
        if end < until && !self.plain_line_next() {
            until = end;
        }
        self.hdma_limit = 0;
        if self.hblank < until {
            let active = self.hdma_active();
            if active != 0 {
                self.hdma_limit = until.saturating_sub(self.hdma_reach(active).most);
                until = self.hblank;
            }
        }
        self.pass_until = Some(until);
        until
    }

    /// For the S-CPU's compiled code at an instruction of at most `most` master cycles that
    /// [`SysBus::pass_events`] has it stop before: if nothing but the HDMA of a line keeps it
    /// from running it, the writes ([`WRITES`], [`WRITES_LOW`]) that the instruction may not do
    /// for it to run it all the same. The HDMA stops the processor between two of its cycles
    /// and does nothing that the instruction sees; what it reads is as it was before the
    /// instruction. So compiled code may run the instruction whole and have its cycles pass on
    /// the bus afterwards ([`SysBus::replay`]), and the HDMA with them.
    pub fn pass_hdma(&self, most: u64) -> Option<u64> {
        let end = self.clock + most;
        (end < self.hdma_limit).then(|| {
            // It starts with the second cycle after the one it comes due in at the earliest.
            let after = !self.edge_due && end < self.hblank.saturating_add(2 * FAST);
            if after { 0 } else { self.hdma_reach.written_by }
        })
    }

    /// The HDMA of a line that waits at the start of an instruction ([`SysBus::dma_due`]) runs,
    /// if nothing else comes in the instruction, which takes at most `most` master cycles:
    /// whether it did. It waits for the first cycle, or for the second, which is a fetch as the
    /// first is, of `speed` master cycles, if the instruction is `long`: more than its opcode.
    /// Then it runs before both, which leaves all as the instruction, whatever runs it, would
    /// have it, but for the clock, which goes back by the first cycle.
    pub fn hdma_before(&mut self, most: u64, speed: u64, long: bool) -> bool {
        if self.hdma_wait && !long || self.pass_hdma(most).is_none() {
            return false;
        }
        let first = if std::mem::take(&mut self.hdma_wait) { speed } else { 0 };
        self.tick(first);
        self.edge(speed);
        self.clock -= first;
        true
    }

    /// The cycles of an instruction that compiled code ran whole from master cycle `start` on
    /// ([`SysBus::pass_hdma`]) pass, with the events and the HDMA that come in them: 4 bits of
    /// `cycles` each, the first the lowest, of half its master cycles and [`ACCESS`].
    pub fn replay(&mut self, start: u64, mut cycles: u64) {
        self.clock = start;
        // The open bus after the instruction's last access, unless HDMA comes after it.
        let mdr = self.mdr;
        while cycles != 0 {
            let speed = 2 * (cycles & 7);
            if self.edge_due {
                self.edge(speed);
            }
            self.tick(speed);
            if cycles & ACCESS != 0 {
                self.mdr = mdr;
            }
            cycles >>= 4;
        }
    }

    /// [`HdmaReach`] of the channels `active`: that of an earlier line, if it still holds.
    fn hdma_reach(&mut self, active: u8) -> HdmaReach {
        if self.hdma_reach.channels != active {
            self.hdma_reach = self.find_hdma_reach(active);
        }
        debug_assert_eq!(self.hdma_reach, self.find_hdma_reach(active), "kept from an earlier line");
        self.hdma_reach
    }

    /// [`HdmaReach`] with the channels `active` as they are.
    #[cold]
    fn find_hdma_reach(&self, active: u8) -> HdmaReach {
        // From DMA's clock back to the processor's, at the most, and the refresh.
        let most = HDMA_OVERHEAD + 2 * DMA_BYTE + REFRESH_CYCLES;
        let mut reach = HdmaReach { channels: active, most, written_by: 0 };
        for c in (0..8).filter(|ch| active & 1 << ch != 0).map(|ch| &self.dma[ch]) {
            let table = Some((c.a_bank, c.table, HDMA_TABLE_BYTES));
            let data = c.indirect().then_some((c.indirect_bank, c.count, HDMA_DATA_BYTES));
            for (bank, from, bytes) in [table, data].into_iter().flatten() {
                let to = from.wrapping_add(bytes - 1);
                let [a, b] = [from, to].map(|o| self.arena.attr(u32::from(bank) << 16 | u32::from(o)));
                if a & b & ATTR_READ == 0 || !c.quiet() {
                    return HdmaReach { most: u64::MAX, ..reach };
                }
                if (a | b) & ATTR_WRITE != 0 {
                    let high = matches!(bank, 0x7E | 0x7F) && from.min(to) >= 0x2000;
                    reach.written_by |= if high { WRITES } else { WRITES | WRITES_LOW };
                }
            }
            let bytes = c.pattern().len() as u64 + if c.indirect() { 2 } else { 0 };
            reach.most += DMA_CHANNEL + bytes * DMA_BYTE;
        }
        reach
    }

    /// Find [`HdmaReach`] anew, and [`SysBus::pass_until`] with it.
    fn forget_hdma_reach(&mut self) {
        self.pass_until = None;
        self.hdma_reach.channels = 0;
    }

    /// [`SysBus::pass_until`] if it is known, else 0.
    pub fn known_pass_until(&self) -> u64 {
        self.pass_until.unwrap_or(0)
    }

    /// The events due up to master cycle `until` change nothing that a polling loop which
    /// reads the same through them ([`SysBus::poll_through_events`]) sees or does, nor the time
    /// of its accesses but for the refresh's stop, if the SA-1 is left behind, or with
    /// `gsu_ahead`, the GSU has run ahead past them: those that
    /// [`SysBus::skip_polling_through`] goes past. With `hdma`, the HDMA of the line goes too,
    /// as [`SysBus::through_hdma`] has found or [`HdmaReach`] tells.
    fn events_pass(&self, until: u64, gsu_ahead: bool, hdma: bool) -> bool {
        let others = [
            self.nmi_set,
            self.nmi_clear,
            self.hdma_init,
            self.irq_match,
            self.irq_fire,
            self.joy_start,
            self.joy_end,
            if gsu_ahead { u64::MAX } else { self.gsu_sync },
            self.cx4_sync,
        ];
        others.into_iter().all(|at| at > until)
            && (self.hblank > until || self.hdma_active() == 0 || hdma)
            && (self.line_start + self.line_cycles > until || self.plain_line_next())
    }

    /// The iterations of a polling loop with the ticks `p` and `cycles` from master cycle
    /// `from` that go up to the end of the edge of the HDMA of the line, which comes due in the
    /// first and starts at the second of the processor's cycles from then on: two if that one
    /// starts in the second; as the bus would take their cycles ([`SysBus::edge`]), the master
    /// cycles of the last one's read that has the chip catch up and of its end. None if the
    /// refresh would come in the edge, or the HDMA reaches what the loop or the chip sees
    /// ([`SysBus::hdma_line_quiet`]), or the loop reads the open bus, which the HDMA would leave
    /// with its last byte.
    fn through_hdma(&self, p: &PollTicks, cycles: &PollCycles, from: u64) -> Option<(u64, u64, u64)> {
        if cycles.open || !self.hdma_line_quiet() {
            return None;
        }
        let hdma = self.hdma_line_cycles()?;
        // The processor's cycles to start up to the HDMA's, once it has come due.
        let (mut c, mut refresh, mut hblank, mut due, mut read) = (from, self.refresh, self.hblank, 0, from);
        for n in 1..=2 {
            for i in 0..p.len {
                if due > 0
                    && let Some(cycle) = cycles.cycle(p, i)
                {
                    due -= 1;
                    if due == 0 {
                        let start = c;
                        c += to_dma_clock(c) + hdma;
                        if refresh <= c {
                            return None;
                        }
                        c += cycle - (c - start) % cycle;
                    }
                }
                c += p.tick(i);
                if c >= refresh {
                    c += REFRESH_CYCLES;
                    refresh = u64::MAX;
                }
                if c >= hblank {
                    hblank = u64::MAX;
                    due = 2;
                }
                if p.sync == Some(i) {
                    read = c;
                }
            }
            if due == 0 {
                return Some((n, read, c));
            }
        }
        None
    }

    /// Master cycles of the HDMA of a line ([`SysBus::hdma_line`]), with the channels as they
    /// are; none if they depend on a line count that cannot be known before it is read
    /// ([`SysBus::hdma_next_count`]).
    fn hdma_line_cycles(&self) -> Option<u64> {
        let active = self.hdma_active();
        if active == 0 {
            return Some(0);
        }
        let last = Self::hdma_last(active);
        let mut cycles = HDMA_OVERHEAD;
        for ch in (0..8).filter(|ch| active & 1 << ch != 0) {
            let c = &self.dma[ch];
            let bytes = if c.do_transfer { c.pattern().len() as u64 } else { 0 };
            // A line count loads in the channel's own cycles, an indirect address in more: in
            // the last channel, a byte after a count of 0.
            let loads = if c.indirect() && c.line_counter.wrapping_sub(1) & 0x7F == 0 {
                if ch == last && self.hdma_next_count(active, ch)? == 0 { 1 } else { 2 }
            } else {
                0
            };
            cycles += DMA_CHANNEL + (bytes + loads) * DMA_BYTE;
        }
        Some(cycles)
    }

    /// The line count that channel `ch`'s HDMA reads next, as the HDMA of a line on the
    /// channels `active` will find it; none where the read may find other than the memory
    /// holds now: a register, memory that a chip running ahead may change, or memory that the
    /// line's transfers may write first.
    fn hdma_next_count(&self, active: u8, ch: usize) -> Option<u8> {
        let c = &self.dma[ch];
        let addr = u32::from(c.a_bank) << 16 | u32::from(c.table);
        let in_wram = matches!(self.arena.resolve(addr), Some((Region::Wram, _)));
        let written = (0..8).filter(|ch| active & 1 << ch != 0).any(|ch| {
            let c = &self.dma[ch];
            c.b_to_a() || in_wram && c.pattern().iter().any(|&o| c.b_addr.wrapping_add(o) == 0x80)
        });
        if written || self.reaches_gsu(addr) || self.sa1.is_some() && self.reaches_sa1(addr) {
            return None;
        }
        self.arena.read(addr)
    }

    /// The HDMA of a line reaches nothing that a polling loop or a chip that runs ahead sees:
    /// it reads neither the GSU's nor the SA-1's memories, and writes only to B-bus registers
    /// other than WRAM's port, and SETINI, which may move vblank.
    fn hdma_line_quiet(&self) -> bool {
        let active = self.hdma_active();
        let reach = |bank: u8, addr: u16, n: u16| {
            (0..n).any(|i| {
                let a = u32::from(bank) << 16 | u32::from(addr.wrapping_add(i));
                self.reaches_gsu(a) || self.sa1.is_some() && self.reaches_sa1(a)
            })
        };
        // The table's next bytes: a direct transfer's, up to 4, then the next line count;
        // the line count and the indirect address.
        !(0..8).filter(|ch| active & 1 << ch != 0).any(|ch| {
            let c = &self.dma[ch];
            !c.quiet()
                || reach(c.a_bank, c.table, HDMA_TABLE_BYTES)
                || c.indirect() && reach(c.indirect_bank, c.count, HDMA_DATA_BYTES)
        })
    }

    /// The next line starts as most do: neither vblank nor the frame starts with it, and the
    /// timer's counters do not match in it.
    fn plain_line_next(&self) -> bool {
        let v = self.v + 1;
        let irq = match self.io.irq_mode() {
            0 => false,
            2 | 3 => v == self.io.vtime,
            _ => true,
        };
        v < self.timing.lines(self.interlace, self.field) && !self.vblank_starts(v) && !irq
    }

    /// What a read of `addr` by a polling loop that reads the same through events
    /// ([`SysBus::poll_through_events`]), or the GSU's SFR ([`SysBus::gsu_polled`]), reads, with
    /// `open` on the bus before it, without its effects; for its code, [`SysBus::peek`].
    #[inline]
    fn poll_peek(&self, addr: u32, open: u8) -> u8 {
        if addr & 0x40_0000 == 0 {
            match addr & 0xFFFF {
                0x4210 => return (open & 0x70) | u8::from(self.io.nmi_flag) << 7 | CPU_VERSION,
                0x4211 => return (open & 0x7F) | u8::from(self.timeup()) << 7,
                0x3030 if self.gsu.is_some() => return self.gsu.as_deref().map_or(open, Gsu::sfr_low),
                0x3031 if self.gsu.is_some() => return self.gsu.as_deref().map_or(open, Gsu::sfr_high),
                0x2140..=0x217F => return self.apu.cpu_read(usize::from(addr as u8 & 3)),
                _ => {}
            }
        }
        if self.sa1.is_some() && self.reaches_sa1(addr) {
            return self.sa1_cpu_peek(addr, open);
        }
        self.peek(addr)
    }

    /// What the processor's cycles change on the bus besides the clock, when they come before
    /// the next event, write nothing and read only memory and the registers of
    /// [`SysBus::poll_steady`]: the open bus, the flags that reading $4210 and $4211 clears,
    /// the interrupts polled.
    pub fn poll_mark(&self) -> PollMark {
        PollMark { mdr: self.mdr, flags: [self.io.nmi_flag, self.io.irq_flag, self.poll_nmi, self.poll_irq] }
    }

    // ------------------------------------------------------------------ the bus

    /// Read `addr` without a cycle passing: memory, or the register there.
    pub fn read_access(&mut self, addr: u32) -> u8 {
        if let Some(v) = self.arena.read(addr) {
            return v;
        }
        let v = self.read_slow(addr);
        if self.watch.is_some() {
            self.note_watched(addr, v, false);
        }
        v
    }

    /// Write `addr` without a cycle passing.
    pub fn write_access(&mut self, addr: u32, value: u8) {
        if !self.arena.write(addr, value) {
            self.write_slow(addr, value);
            if self.watch.is_some() {
                self.note_watched(addr, value, true);
            }
        }
    }

    /// The SRAM that an access to `addr` reaches through the OBC1, if it does, and the offset
    /// in it that [`obc1::read`] or [`obc1::write`] is to take. The access changes nothing but
    /// that SRAM, whenever it comes.
    pub fn obc1_sram(&mut self, addr: u32) -> Option<(&mut [u8], usize)> {
        match self.board.target(addr) {
            Some(CartTarget::Sram(o)) if self.board.map == MapMode::Obc1 => {
                Some((self.arena.region_mut(Region::Sram), o))
            }
            _ => None,
        }
    }

    /// Keep an access if it is watched.
    #[cold]
    fn note_watched(&mut self, addr: u32, value: u8, write: bool) {
        let (v, h) = (self.v, self.hcycle());
        if let Some(w) = self.watch.as_deref_mut()
            && w.watches(addr, write)
        {
            w.hit = Some(WatchHit { addr, value, write, v, h });
        }
    }

    /// Watch the accesses that `watch` names, or none. The pages of its ranges go the slow
    /// way, and every other page that shows the same memory (WRAM's in the system banks).
    pub fn set_watch(&mut self, watch: Option<BusWatch>) -> std::io::Result<()> {
        self.map_rom()?;
        self.forget_hdma_reach();
        for page in std::mem::take(&mut self.watch_pages) {
            self.arena.set_slow(page, false)?;
        }
        if let Some(w) = &watch {
            let in_range = |page: usize| {
                let (first, last) = ((page << PAGE_SHIFT) as u32, ((page + 1) << PAGE_SHIFT) as u32 - 1);
                w.ranges().any(|(a, b)| a <= last && b >= first)
            };
            let targets: Vec<_> =
                (0..PAGES).filter(|&p| in_range(p)).filter_map(|p| self.arena.page(p).target).collect();
            for page in 0..PAGES {
                let shows = self.arena.page(page).target.is_some_and(|t| targets.contains(&t));
                if shows || (in_range(page) && self.arena.page(page).target.is_some()) {
                    self.arena.set_slow(page, true)?;
                    self.watch_pages.push(page);
                }
            }
        }
        self.watch = watch.map(Box::new);
        Ok(())
    }

    #[cold]
    fn read_slow(&mut self, addr: u32) -> u8 {
        // Memory that a watchpoint sends this way.
        if let Some((region, o)) = self.arena.resolve(addr) {
            return self.arena.region(region)[o];
        }
        let bank = addr >> 16;
        let a = addr & 0xFFFF;
        if bank & 0x40 == 0 && a < 0x6000 {
            return match a {
                0x2100..=0x21FF => self.b_read(a as u8),
                0x420B => self.dma_pending,
                0x420C => self.hdma_enable,
                0x4300..=0x437F => self.dma[(a as usize >> 4) & 7].read(a as u8),
                // The controller ports: data lines 0 (bits 0 and 1 for a second controller of
                // a multitap, not connected); $4017's bits 2-4 are tied high.
                0x4016 => (self.mdr & 0xFC) | self.io.shift_out(0, self.port_words()),
                0x4017 => (self.mdr & 0xE0) | 0x1C | self.io.shift_out(1, self.port_words()),
                0x4210 => {
                    let v = (self.mdr & 0x70) | u8::from(self.io.nmi_flag) << 7 | CPU_VERSION;
                    // Not while the NMI line is to go active: with the flag set, the NMI's
                    // event to come is that.
                    if self.nmi_set == u64::MAX {
                        self.io.nmi_flag = false;
                    }
                    v
                }
                0x4211 => {
                    // Before the flag latches, it reads set, and the read leaves it to latch.
                    let v = (self.mdr & 0x7F) | u8::from(self.timeup()) << 7;
                    self.io.irq_flag = false;
                    v
                }
                0x4212 => (self.mdr & 0x3E) | self.hvbjoy(),
                0x4213 => self.io.wrio,
                0x4214 => self.io.rddiv as u8,
                0x4215 => (self.io.rddiv >> 8) as u8,
                0x4216 => self.io.rdmpy as u8,
                0x4217 => (self.io.rdmpy >> 8) as u8,
                0x4218..=0x421F => {
                    let pad = self.io.joy[(a as usize - 0x4218) / 2];
                    if a & 1 == 0 { pad as u8 } else { (pad >> 8) as u8 }
                }
                // The SA-1's registers and I-RAM.
                0x2200..=0x23FF | 0x3000..=0x37FF if self.sa1.is_some() => self.sa1_read(addr),
                0x3000..=0x34FF if self.gsu.is_some() => self.gsu_read(addr),
                0x4800..=0x4842 if self.spc7110.is_some() => self.spc7110_read(a as u16),
                0x4800..=0x480F if self.sdd1.is_some() => self.sdd1_read(addr),
                0x2800 if self.srtc.is_some() => self.srtc_read(),
                _ => self.mdr,
            };
        }
        match self.board.target(addr) {
            Some(CartTarget::Rom(o)) => {
                // More reads may follow in the pages whose mapping was put off.
                self.map_rom().expect("the ROM's pages can be mapped");
                self.arena.region(Region::Rom)[o]
            }
            Some(CartTarget::Sram(_)) if self.sa1.is_some() => self.sa1_read(addr),
            // The page of the OBC1's ports.
            Some(CartTarget::Sram(o)) if self.board.map == MapMode::Obc1 => {
                obc1::read(self.arena.region(Region::Sram), o)
            }
            Some(CartTarget::Sram(o)) if self.gsu.is_some() => {
                let reached = self.gsu_before_ram();
                let v = self.arena.region(Region::Sram)[o];
                self.gsu_after_ram(reached, false);
                v
            }
            // Its chip enable ($4830 bit 7) off, the SPC7110's SRAM leaves the bus open.
            Some(CartTarget::Sram(_)) if self.sram_disabled() => self.mdr,
            // SRAM too small to fill a page.
            Some(CartTarget::Sram(o)) => self.arena.region(Region::Sram)[o],
            Some(CartTarget::Dsp(port)) => match self.catch_up_upd77c25() {
                Some(dsp) => dsp.read(port),
                None => self.mdr,
            },
            // As $4800 does.
            Some(CartTarget::Decompressed) => self.spc7110_read(0x4800),
            Some(CartTarget::Cx4) => self.cx4_read(addr),
            None => self.mdr,
        }
    }

    #[cold]
    fn write_slow(&mut self, addr: u32, value: u8) {
        if let Some((region, o)) = self.arena.resolve(addr) {
            if region != Region::Rom && region != Region::Patch {
                self.arena.region_mut(region)[o] = value;
            }
            return;
        }
        let bank = addr >> 16;
        let a = addr & 0xFFFF;
        if bank & 0x40 == 0 && a < 0x6000 {
            match a {
                0x2100..=0x21FF => self.b_write(a as u8, value),
                0x420B => {
                    // The processor's next cycle runs first, and DMA starts at the one after.
                    self.dma_pending = value;
                    self.dma_wait = value != 0;
                    self.edge_due |= value != 0;
                }
                0x420C => {
                    self.hdma_enable = value;
                    self.forget_hdma_reach();
                }
                0x4300..=0x437F => {
                    let ch = (a as usize >> 4) & 7;
                    self.dma[ch].write(a as u8, value);
                    if self.hdma_enable & 1 << ch != 0 {
                        self.forget_hdma_reach();
                    }
                }
                0x4016 => {
                    let strobe = value & 1 != 0;
                    if self.io.strobe && !strobe {
                        let words = self.strobe_ports();
                        self.io.latch(words);
                    }
                    self.io.strobe = strobe;
                }
                0x4200 => {
                    // Enabling NMI in vblank, with the flag still set, requests one as the
                    // setting of the flag does, unless the line is to go active already.
                    if value & 0x80 != 0 && !self.io.nmi_enabled() && self.io.nmi_flag && self.nmi_set == u64::MAX {
                        self.nmi_set = self.clock + NMI_DELAY;
                    }
                    // Disabling the timer clears its flag, and keeps it off up to the master
                    // cycle at which it reads set ([`IRQ_DELAY`]), that one included. Two writes
                    // of $4200 are further apart than that from the match, so none enables it
                    // again before then.
                    if value & 0x30 == 0 {
                        self.io.irq_flag = false;
                        if self.clock <= self.irq_fire.saturating_sub(IRQ_LINE_DELAY) {
                            self.irq_fire = u64::MAX;
                        }
                    }
                    self.set_timer(|io| io.nmitimen = value);
                }
                0x4201 => {
                    self.catch_up_scope();
                    // The I/O port's bit 7 is the PPU's latch input: going low latches.
                    if self.io.wrio & 0x80 != 0 && value & 0x80 == 0 {
                        self.latch_counters();
                    }
                    self.io.wrio = value;
                }
                0x4202 => self.io.wrmpya = value,
                0x4203 => self.io.start_multiply(value),
                0x4204 => self.io.wrdiva = (self.io.wrdiva & 0xFF00) | u16::from(value),
                0x4205 => self.io.wrdiva = (self.io.wrdiva & 0x00FF) | u16::from(value) << 8,
                0x4206 => self.io.start_divide(value),
                0x4207 => self.set_timer(|io| io.htime = (io.htime & 0x100) | u16::from(value)),
                0x4208 => self.set_timer(|io| io.htime = (io.htime & 0xFF) | u16::from(value & 1) << 8),
                0x4209 => self.set_timer(|io| io.vtime = (io.vtime & 0x100) | u16::from(value)),
                0x420A => self.set_timer(|io| io.vtime = (io.vtime & 0xFF) | u16::from(value & 1) << 8),
                0x420D => self.memsel = value & 1 != 0,
                0x2200..=0x23FF | 0x3000..=0x37FF if self.sa1.is_some() => self.sa1_write(addr, value),
                0x3000..=0x34FF if self.gsu.is_some() => self.gsu_write(addr, value),
                0x4800..=0x4842 if self.spc7110.is_some() => self.spc7110_write(a as u16, value),
                0x4800..=0x480F if self.sdd1.is_some() => self.sdd1_write(a as u16, value),
                0x2801 if self.srtc.is_some() => self.srtc_write(value),
                _ => {}
            }
            return;
        }
        match self.board.target(addr) {
            Some(CartTarget::Sram(_)) if self.sa1.is_some() => self.sa1_write(addr, value),
            Some(CartTarget::Sram(o)) if self.board.map == MapMode::Obc1 => {
                obc1::write(self.arena.region_mut(Region::Sram), o, value);
            }
            Some(CartTarget::Sram(o)) if self.gsu.is_some() => {
                let reached = self.gsu_before_ram();
                self.arena.region_mut(Region::Sram)[o] = value;
                self.gsu_after_ram(reached, true);
            }
            Some(CartTarget::Sram(_)) if self.sram_disabled() => {}
            Some(CartTarget::Sram(o)) => self.arena.region_mut(Region::Sram)[o] = value,
            Some(CartTarget::Dsp(port)) => {
                if let Some(dsp) = self.catch_up_upd77c25() {
                    dsp.write(port, value);
                }
            }
            Some(CartTarget::Cx4) => self.cx4_write(addr, value),
            _ => {}
        }
    }

    /// Map the pages of ROM in the S-CPU's space as the board's registers now have them, if
    /// any changed: the pages that cheats patch are patched again, and those of a watch's
    /// ranges go the slow way again. Compiled code of the S-CPU is stale then
    /// ([`SysBus::map_generation`]).
    pub(crate) fn remap_rom(&mut self) -> std::io::Result<()> {
        self.remap_rom_banks(|_| true)
    }

    /// The board's registers changed what some pages of ROM show, and they are yet to be mapped
    /// so: [`SysBus::map_rom`] does it, or the registers change back. Meanwhile, the bus reads
    /// them right, the slow way, but compiled code must not run ([`Arena::put_aside`]).
    pub fn rom_put_off(&self) -> bool {
        self.mapped_banks != self.board.banks
    }

    /// Map the pages of ROM whose mapping was put off, if any.
    pub fn map_rom(&mut self) -> std::io::Result<()> {
        if !self.rom_put_off() {
            return Ok(());
        }
        let (mapped, banks) = (self.mapped_banks, self.board.banks);
        self.remap_rom_banks(|bank| sdd1_bank_register(bank).is_some_and(|r| mapped[r] != banks[r]))
    }

    /// [`SysBus::remap_rom`] for the banks that `banks` holds, those whose pages may show
    /// other ROM.
    fn remap_rom_banks(&mut self, banks: impl Fn(usize) -> bool) -> std::io::Result<()> {
        if self.rom_put_off() {
            self.mapped_banks = self.board.banks;
            self.arena.put_aside(0xC0 * BANK_PAGES, 0x40 * BANK_PAGES, false);
            self.forget_hdma_reach();
        }
        // What each page showed before the cheats patched it.
        let unpatched = |bus: &SysBus, page: usize| {
            bus.patched.iter().find(|&&(p, _)| p == page).map_or(bus.arena.page(page).target, |&(_, t)| Some(t))
        };
        let changed: Vec<(usize, (Region, usize))> = (0..0x100)
            .filter(|&bank| banks(bank))
            .flat_map(|bank| bank * BANK_PAGES..(bank + 1) * BANK_PAGES)
            .filter_map(|page| {
                let addr = (page << PAGE_SHIFT) as u32;
                let bank = addr >> 16;
                // An SPC7110 board also shows the windows on its data ROM in banks $40-$7D.
                let mirrors = self.board.map == MapMode::Spc7110 && (0x40..0x7E).contains(&bank);
                let rom = mirrors || bank >= 0xC0 || addr & 0x40_0000 == 0 && addr & 0x8000 != 0;
                let target = rom.then(|| rom_page(&self.board, addr)).flatten()?;
                (unpatched(self, page) != Some(target)).then_some((page, target))
            })
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        let patches = std::mem::take(&mut self.rom_patches);
        self.set_rom_patches(&[])?;
        // A mapping for each run of pages that show the ROM's pages that follow each other.
        let follows = |&(p, (r, o)): &(usize, (Region, usize)), &(q, (s, u)): &(usize, (Region, usize))| {
            q == p + 1 && s == r && u == o + PAGE_SIZE
        };
        for run in changed.chunk_by(follows) {
            let (first, target) = run[0];
            self.arena.map_run(first, run.len(), Some(target), false)?;
        }
        self.set_rom_patches(&patches)?;
        let watch = self.watch.take().map(|w| *w);
        self.set_watch(watch)?;
        self.map_generation += 1;
        Ok(())
    }

    /// The data ROM and the SPC7110, to read or write one of its registers.
    fn spc7110_parts(&mut self) -> (&[u8], &mut Spc7110) {
        let data = PROGRAM_ROM.min(self.board.rom_size);
        (&self.arena.region(Region::Rom)[data..], self.spc7110.as_deref_mut().expect("an SPC7110"))
    }

    /// Read a register of the SPC7110; an address that holds none is open bus.
    fn spc7110_read(&mut self, reg: u16) -> u8 {
        let now = self.timing.rtc_ticks(self.clock);
        let mdr = self.mdr;
        let (data, chip) = self.spc7110_parts();
        chip.read(reg, data, now).unwrap_or(mdr)
    }

    /// Write a register of the SPC7110. Its data ROM banks change what the pages of banks
    /// $D0-$FF and their mirrors show.
    fn spc7110_write(&mut self, reg: u16, value: u8) {
        let now = self.timing.rtc_ticks(self.clock);
        let (data, chip) = self.spc7110_parts();
        chip.write(reg, value, data, now);
        let banks = chip.banks;
        if self.board.banks[1..] != banks {
            self.board.banks[1..].copy_from_slice(&banks);
            self.remap_rom().expect("the ROM's pages can be mapped");
        }
    }

    /// The reset button, on the SPC7110: its registers and so its banks go back to power-on's.
    fn reset_spc7110(&mut self) {
        let now = self.timing.rtc_ticks(self.clock);
        if let Some(chip) = self.spc7110.as_deref_mut() {
            chip.reset(now);
            let banks = chip.banks;
            self.board.banks[1..].copy_from_slice(&banks);
            self.remap_rom().expect("the ROM's pages can be mapped");
        }
    }

    /// The SPC7110 is there with its SRAM disabled ($4830 bit 7).
    fn sram_disabled(&self) -> bool {
        self.spc7110.as_deref().is_some_and(|chip| !chip.sram_enabled())
    }

    /// What a battery file keeps of the board's clock, counted up to now: the RTC-4513's 16
    /// registers, a byte each ([`Rtc4513::battery`]), or the S-RTC's time, dates and what its
    /// reads give ([`Srtc::battery`]); `None` on a board without one.
    pub fn rtc_battery(&self) -> Option<Vec<u8>> {
        let now = self.timing.rtc_ticks(self.clock);
        if let Some(rtc) = self.spc7110.as_deref().and_then(|chip| chip.rtc.as_ref()) {
            return Some(rtc.battery(now).to_vec());
        }
        self.srtc.as_deref().map(|chip| chip.battery(now).to_vec())
    }

    /// Set the board's clock from what a battery file keeps of it ([`SysBus::rtc_battery`]),
    /// if `kept` starts with all of it, and count the `away` seconds since the file was
    /// written; the clock stays as it is otherwise.
    pub fn load_rtc_battery(&mut self, kept: &[u8], away: u64) {
        let now = self.timing.rtc_ticks(self.clock);
        if let Some(rtc) = self.spc7110.as_deref_mut().and_then(|chip| chip.rtc.as_mut())
            && let Some(regs) = kept.first_chunk::<16>()
        {
            rtc.load_battery(regs, now);
            rtc.elapse(away);
        }
        if let Some(chip) = self.srtc.as_deref_mut()
            && let Some(clock) = kept.first_chunk::<SRTC_BATTERY>()
        {
            chip.load_battery(clock, now);
            chip.elapse(away);
        }
    }

    /// The clock, on the board that has one, for the console that a power cycle makes: it runs
    /// on its battery while the master clock starts over.
    pub(crate) fn rtc_after_power_cycle(&self) -> Option<Rtc4513> {
        let rtc = self.spc7110.as_deref()?.rtc.as_ref()?;
        Some(rtc.after_power_cycle(self.timing.rtc_ticks(self.clock)))
    }

    /// The S-RTC, on a board that has one, for the console that a power cycle makes.
    pub(crate) fn srtc_after_power_cycle(&self) -> Option<Srtc> {
        Some(self.srtc.as_deref()?.after_power_cycle(self.timing.rtc_ticks(self.clock)))
    }

    /// $2800 of the S-RTC: its four bits under open bus.
    fn srtc_read(&mut self) -> u8 {
        let now = self.timing.rtc_ticks(self.clock);
        let chip = self.srtc.as_deref_mut().expect("an S-RTC");
        self.mdr & 0xF0 | chip.read(now)
    }

    /// $2801 of the S-RTC.
    fn srtc_write(&mut self, value: u8) {
        let now = self.timing.rtc_ticks(self.clock);
        self.srtc.as_deref_mut().expect("an S-RTC").write(value, now);
    }

    /// What a save state keeps of the S-RTC, if the cartridge has one.
    pub(crate) fn srtc_state(&self) -> Option<Srtc> {
        self.srtc.as_deref().cloned()
    }

    /// What a save state keeps of the SPC7110, if the cartridge has one.
    pub(crate) fn spc7110_state(&self) -> Option<Spc7110> {
        self.spc7110.as_deref().cloned()
    }

    /// Go back to the SPC7110's `state`, with the banks of ROM that it maps.
    pub(crate) fn restore_spc7110(&mut self, state: Spc7110) -> std::io::Result<()> {
        self.board.banks[1..].copy_from_slice(&state.banks);
        self.spc7110 = Some(Box::new(state));
        self.remap_rom()
    }

    /// Read register $48xx of the S-DD1 at `addr`; the addresses of $4800-$480F that hold none
    /// give the ROM's byte at `addr` with A15 set.
    fn sdd1_read(&self, addr: u32) -> u8 {
        let chip = self.sdd1.as_deref().expect("an S-DD1");
        chip.read(addr as u16).unwrap_or_else(|| match self.board.target(addr | 0x8000) {
            Some(CartTarget::Rom(o)) => self.arena.region(Region::Rom)[o],
            _ => self.mdr,
        })
    }

    /// Write register `reg` of the S-DD1. Its banks change what the pages of banks $C0-$FF
    /// show, and bit 7 of $4805 and $4807 what those of $20-$3F and $A0-$BF do.
    fn sdd1_write(&mut self, reg: u16, value: u8) {
        let chip = self.sdd1.as_deref_mut().expect("an S-DD1");
        chip.write(reg, value);
        let banks = chip.banks;
        self.set_sdd1_banks(banks);
    }

    /// Have ROM show as the S-DD1's `banks` choose. The pages of banks $C0-$FF are mapped only
    /// once something needs them to be ([`SysBus::rom_put_off`]): in every frame, Star Ocean
    /// has two of the registers choose other banks for some 200 master cycles, in which it
    /// seldom reads them, and mapping ROM four times a frame took 14% of its time.
    fn set_sdd1_banks(&mut self, banks: [u8; 4]) {
        let old = std::mem::replace(&mut self.board.banks, banks);
        if old == banks {
            return;
        }
        let mapped = self.mapped_banks;
        // Bit 7 is of banks with other pages than ROM's. The pages that cheats patch and those of
        // a watch are not what the board alone tells.
        let elsewhere = (0..4).any(|r| (banks[r] ^ mapped[r]) & 0x80 != 0);
        if elsewhere || !self.rom_patches.is_empty() || self.watch.is_some() {
            self.map_rom().expect("the ROM's pages can be mapped");
            return;
        }
        for r in (0..4).filter(|&r| old[r] != banks[r]) {
            self.arena.put_aside((0xC0 + 0x10 * r) * BANK_PAGES, 0x10 * BANK_PAGES, banks[r] != mapped[r]);
        }
        self.forget_hdma_reach();
    }

    /// The reset button, on the S-DD1: its registers and so its banks go back to power-on's.
    fn reset_sdd1(&mut self) {
        if let Some(chip) = self.sdd1.as_deref_mut() {
            *chip = Sdd1::default();
            let banks = chip.banks;
            self.set_sdd1_banks(banks);
        }
    }

    /// What a save state keeps of the S-DD1, if the cartridge has one.
    pub(crate) fn sdd1_state(&self) -> Option<Sdd1> {
        self.sdd1.as_deref().cloned()
    }

    /// Go back to the S-DD1's `state`, with the banks of ROM that it maps.
    pub(crate) fn restore_sdd1(&mut self, state: Sdd1) -> std::io::Result<()> {
        self.board.banks = state.banks;
        self.sdd1 = Some(Box::new(state));
        self.remap_rom()
    }

    /// The S-DD1's unpacking of channel `ch`'s transfer about to start, if it unpacks it: of
    /// the data at the channel's A-bus address.
    fn sdd1_unpacking(&self, ch: usize) -> Option<Decompressor> {
        if !self.sdd1.as_deref()?.unpacks(ch) {
            return None;
        }
        let c = &self.dma[ch];
        let (board, rom) = (&self.board, self.arena.region(Region::Rom));
        Some(Decompressor::new(u32::from(c.a_bank) << 16 | u32::from(c.a_addr), |a| sdd1_fetch(board, rom, a)))
    }

    /// Run the DSP-n's µPD77C25, if the cartridge has one, up to the S-CPU's moment.
    pub fn catch_up_upd77c25(&mut self) -> Option<&mut Upd77c25> {
        let cycles = self.timing.upd77c25_cycles(self.clock);
        let dsp = self.upd77c25.as_deref_mut()?;
        dsp.run_until(cycles);
        Some(dsp)
    }

    /// What a save state keeps of the DSP-n's µPD77C25, if the cartridge has one.
    pub(crate) fn upd77c25_state(&self) -> Option<crate::upd77c25::Regs> {
        Some(self.upd77c25.as_deref()?.r.clone())
    }

    /// Run the S-SMP up to the S-CPU's moment. After an access to the ports it may be past
    /// it already, by the rest of an instruction (`SysBus::sync_apu_for_ports`).
    pub fn sync_apu(&mut self) {
        let target = self.timing.smp_cycles(self.clock);
        self.apu.run_until(target);
    }

    /// Run the S-SMP up to the S-CPU's moment for its access to the ports, and on to the end
    /// of the instruction in progress unless that accesses the ports itself
    /// ([`Apu::run_past`]). The rest of an instruction takes less than a line. It does not go
    /// into vblank's line, where the frame ends and the S-SMP stops where the S-CPU is: the
    /// frame's audio ends there, and a reset or a save state between frames finds the S-SMP
    /// as if it had not gone past.
    fn sync_apu_for_ports(&mut self) {
        let target = self.timing.smp_cycles(self.clock);
        let limit = if self.frame_done {
            target
        } else if matches!(self.v + 1, 225 | 240) {
            // The next line may be vblank's, with overscan or without.
            self.timing.smp_cycles(self.line_start + self.line_cycles)
        } else {
            u64::MAX
        };
        self.apu.run_past(target, limit);
    }

    /// Whether the S-CPU's access to `addr` goes to the S-SMP's ports ($2140-$217F of the
    /// system banks, four mirrored), having it catch up.
    pub fn reaches_apu(addr: u32) -> bool {
        addr & 0x40_0000 == 0 && matches!(addr & 0xFFFF, 0x2140..=0x217F)
    }

    /// Whether a polling loop's reads of `addr` are of the S-SMP's ports, which the S-SMP,
    /// running ahead of the S-CPU, tells for as long as the loop runs ([`SysBus::apu_ahead`]).
    /// Not where a debugger watches the S-CPU's accesses.
    pub fn apu_polled(&self, addr: u32) -> bool {
        self.watch.is_none() && Self::reaches_apu(addr)
    }

    /// Run the S-SMP ahead of the S-CPU up to master cycle `to`, while the S-CPU does nothing
    /// but run a polling loop of the ports ([`SysBus::apu_polled`]), as far as it does not
    /// write them ([`Apu::run_ahead`]): the master cycle up to which the S-CPU's reads read the
    /// ports as they are now. A read at a master cycle has the S-SMP run the cycles that end
    /// by then ([`Timing::smp_cycles`]); those before the write's leave them so.
    ///
    /// Up to there, the S-CPU, which runs the loop, writes nothing to the ports, and it may run
    /// nothing else before: it goes on to other code only once it reads them changed, past
    /// there, or at an event that the caller has it stop at, by `to`. So the S-SMP, past the
    /// S-CPU's moment, reads them and writes CONTROL as it would have in step. Nor does it go
    /// into vblank's line, where the frame ends with the S-SMP where the S-CPU is
    /// ([`SysBus::sync_apu_for_ports`]): its start is an event that the caller stops at
    /// ([`SysBus::events_pass`]).
    pub(crate) fn apu_ahead(&mut self, to: u64) -> u64 {
        let ran = self.apu.run_ahead(self.timing.smp_cycles(to));
        self.timing.master_of_smp(ran + 1) - 1
    }

    /// The PPU latches its H and V counters at the current dot.
    fn latch_counters(&mut self) {
        self.ppu.latch_counters(self.v, self.hcycle(), self.line_cycles);
    }

    /// What the controller ports shift out while their latch signal is high: the controllers'
    /// buttons, or the Super Scope's bits in port 2.
    fn port_words(&self) -> [u16; 2] {
        [self.pads[0], self.scope.as_ref().map_or(self.pads[1], SuperScope::peek)]
    }

    /// The latch signal falls: what the ports shift out from now on.
    fn strobe_ports(&mut self) -> [u16; 2] {
        [self.pads[0], self.scope.as_mut().map_or(self.pads[1], SuperScope::strobe)]
    }

    /// Plug the Super Scope with `input` into port 2, or have it hold it there if it is in
    /// already; or with `None`, plug a controller, whose buttons are `pads[1]`.
    pub fn set_scope(&mut self, input: Option<ScopeInput>) {
        self.catch_up_scope();
        match (input, &mut self.scope) {
            (Some(input), Some(scope)) => scope.input = input,
            (input, scope) => *scope = input.map(SuperScope::new),
        }
    }

    /// The Super Scope as a line starts ([`SuperScope::line_starts`]): a latch of the line
    /// before has come, and where the gun aims in this one, another may come.
    #[cold]
    fn scope_line(&mut self) {
        self.catch_up_scope();
        let (v, start, picture) = (self.v, self.line_start, self.v > 0 && !self.vblank);
        if let Some(scope) = &mut self.scope {
            scope.line_starts(v, start, picture);
        }
    }

    /// The latch of the counters that the Super Scope's receiver made, if the beam has passed
    /// where the gun aims by now. Its line's end or the next access that reads or latches the
    /// counters, or changes $4201, calls this: none of them comes between.
    fn catch_up_scope(&mut self) {
        if let Some(scope) = &mut self.scope
            && let Some(latch) = scope.pending
            && self.clock >= latch.at
        {
            scope.pending = None;
            // The receiver pulls the I/O line low, which latches if $4201 holds it high. The
            // dot comes before the long ones, whatever the length of its line.
            if self.io.wrio & 0x80 != 0 {
                self.ppu.latch_counters(latch.v, latch.h, self.line_cycles);
            }
        }
    }

    /// Read B-bus register $21xx.
    pub fn b_read(&mut self, b: u8) -> u8 {
        // What reads or latches the counters.
        if matches!(b, 0x37 | 0x3C | 0x3D | 0x3F) {
            self.catch_up_scope();
        }
        match b {
            0x37 => {
                // Only while the I/O port's bit 7, the PPU's latch input, is high.
                if self.io.wrio & 0x80 != 0 {
                    self.latch_counters();
                }
                self.mdr
            }
            0x00..=0x3F => self.ppu.read(b, self.field).unwrap_or(self.mdr),
            0x40..=0x7F => {
                self.sync_apu_for_ports();
                self.apu_read = self.clock;
                let ports = self.apu.mem.to_cpu;
                if ports != self.apu_ports {
                    (self.apu_ports, self.apu_changed) = (ports, self.clock);
                }
                self.apu.cpu_read(usize::from(b & 3))
            }
            WRAM_PORT => {
                let v = self.arena.region(Region::Wram)[self.wram_port as usize];
                self.wram_port = (self.wram_port + 1) % WRAM_SIZE as u32;
                v
            }
            _ => self.mdr,
        }
    }

    /// Draw the dots of the line that the PPU has drawn by now. Only the lines of the picture
    /// are drawn: no horizontal blanking ends the others, so the dots drawn of one would be
    /// taken for the first dots of line 1 of the next frame.
    fn draw_to_now(&mut self) {
        let h = self.clock.saturating_sub(self.line_start);
        if self.v > 0 && !self.vblank && (DRAW_AT..HDMA_AT).contains(&h) {
            self.ppu.render_until(self.v, ((h - DRAW_AT) / 4) as u16);
        }
    }

    /// Write B-bus register $21xx.
    pub fn b_write(&mut self, b: u8, value: u8) {
        if b == 0x33 {
            // Overscan, which puts off vblank's line ([`SysBus::pass_until`]).
            self.pass_until = None;
        }
        match b {
            0x00..=0x33 => {
                // A write that changes how the PPU draws, in the middle of a line: the dots
                // before it are drawn as they were. Not the memories' ports, which a DMA
                // writes byte after byte.
                if !matches!(b, 0x02..=0x04 | 0x15..=0x19 | 0x21 | 0x22) {
                    self.draw_to_now();
                }
                self.ppu.write(b, value, self.vblank);
            }
            0x40..=0x7F => {
                self.sync_apu_for_ports();
                self.apu.cpu_write(usize::from(b & 3), value);
            }
            WRAM_PORT => {
                self.arena.region_mut(Region::Wram)[self.wram_port as usize] = value;
                self.wram_port = (self.wram_port + 1) % WRAM_SIZE as u32;
            }
            0x81 => self.wram_port = (self.wram_port & 0x1FF00) | u32::from(value),
            0x82 => self.wram_port = (self.wram_port & 0x100FF) | u32::from(value) << 8,
            0x83 => self.wram_port = (self.wram_port & 0x0FFFF) | u32::from(value & 1) << 16,
            _ => {}
        }
    }

    /// Write `bytes`, no more than WRAM holds, to its port at $2180 as [`SysBus::b_write`] would
    /// one after the other.
    fn wram_port_write(&mut self, bytes: &[u8]) {
        let at = self.wram_port as usize;
        let (to_end, from_start) = bytes.split_at(bytes.len().min(WRAM_SIZE - at));
        let wram = self.arena.region_mut(Region::Wram);
        wram[at..at + to_end.len()].copy_from_slice(to_end);
        wram[..from_start.len()].copy_from_slice(from_start);
        self.wram_port = ((at + bytes.len()) % WRAM_SIZE) as u32;
    }

    // ------------------------------------------------------------------ DMA and HDMA

    /// At the start of a processor cycle of `speed` master cycles: HDMA and DMA that wait
    /// for it run, from a tick of DMA's clock, and the processor goes on at a cycle of its own
    /// clock after them. General DMA that a write of $420B started, and the HDMA of a line,
    /// let the first cycle that comes here run and start at the next (the loads of HDMA's
    /// tables do not wait): a cycle that starts before them polls the interrupts without what
    /// comes up during them. The HDMA of a line runs at once if general DMA stops the
    /// processor.
    #[cold]
    fn edge(&mut self, speed: u64) {
        let waits = std::mem::take(&mut self.dma_wait);
        let dma = self.dma_pending != 0 && !waits;
        let holds = std::mem::take(&mut self.hdma_wait) && !dma;
        self.edge_due = waits || holds;
        if holds || (!self.hdma_init_due && !self.hdma_line_due && !dma) {
            return;
        }
        // HDMA's channels end as it runs, and DMA and HDMA may write $2133.
        self.pass_until = None;
        let start = self.clock;
        self.tick(to_dma_clock(self.clock));
        self.run_hdma();
        if dma {
            // It counts in the register of a channel's indirect address.
            self.hdma_reach.channels = 0;
            self.tick(DMA_OVERHEAD);
            for ch in 0..8 {
                if self.dma_pending & 1 << ch != 0 {
                    self.run_dma(ch);
                }
            }
            self.dma_pending = 0;
        }
        // HDMA that came due in the last bytes.
        self.run_hdma();
        let took = self.clock - start;
        self.tick(speed - took % speed);
        self.stalled += self.clock - start;
    }

    /// One channel's general DMA, all its bytes but where HDMA comes in between. The S-DD1 may
    /// give the bytes it reads from ROM.
    fn run_dma(&mut self, ch: usize) {
        self.tick(DMA_CHANNEL);
        let mut unpacking = self.sdd1_unpacking(ch);
        let mut index = 0;
        loop {
            if (self.hdma_init_due || self.hdma_line_due) && self.run_hdma() {
                self.tick(HDMA_IN_DMA);
                // HDMA took this channel: its general DMA ends where it is.
                if self.dma_pending & 1 << ch == 0 {
                    break;
                }
            }
            let moved = match &mut unpacking {
                None => self.quiet_dma(ch, index),
                Some(unpacking) => self.quiet_unpacking(ch, index, unpacking),
            };
            index += moved;
            if moved > 0 && self.dma[ch].count == 0 {
                break;
            }
            let c = self.dma[ch];
            let b = c.b_addr.wrapping_add(c.pattern()[index % c.pattern().len()]);
            self.transfer(u32::from(c.a_bank) << 16 | u32::from(c.a_addr), b, c.b_to_a(), unpacking.as_mut());
            let c = &mut self.dma[ch];
            c.step_a();
            c.count = c.count.wrapping_sub(1);
            index += 1;
            if c.count == 0 {
                break;
            }
        }
        if unpacking.is_some()
            && let Some(chip) = self.sdd1.as_deref_mut()
        {
            chip.transfer_done(ch);
        }
    }

    /// Move the bytes of channel `ch`'s transfer, from the `index`th of its pattern on, that
    /// go before an event comes due, from memory that reads without effects to the data ports
    /// of the PPU's memories (OAM, VRAM, CGRAM) or of WRAM, as [`SysBus::transfer`] would: the
    /// count of bytes moved. Its tests of what each byte's addresses reach, made here once for
    /// those that lie in a row in memory, took 5% of Star Fox's cycles, which moves its picture from
    /// the Super FX's RAM to VRAM, and the PPU's tests of each byte's register 4%; they took 2% of
    /// Yoshi's Island's, which moves 800 bytes a frame to WRAM.
    /// The SA-1's BW-RAM and I-RAM, where its games keep their tiles and sprites, read so
    /// while the SA-1 is quiet ([`SysBus::sa1_read`]): going a byte at a time, they took 13% of
    /// Jumpin' Derby's cycles in play and 5% of Super Mario RPG's. So does the Cx4's RAM while the
    /// chip is idle: the sprites that it lays out there for Mega Man X2 and X3, half a KiB in most
    /// frames, took 4-5% of their cycles.
    fn quiet_dma(&mut self, ch: usize, index: usize) -> usize {
        let mut n = self.quiet_bytes(ch);
        if n == 0 {
            return 0;
        }
        let c = self.dma[ch];
        let pattern = c.pattern();
        let step = match c.params >> 3 & 3 {
            0 => 1u16,
            2 => u16::MAX,
            _ => 0,
        };
        let bank = u32::from(c.a_bank) << 16;
        let first = bank | u32::from(c.a_addr);
        let to_wram = c.b_addr == WRAM_PORT;
        if self.spc7110.is_some() && !to_wram && self.board.target(first) == Some(CartTarget::Decompressed) {
            return self.quiet_decompressed(ch, index, n, step);
        }
        let shown = if self.arena.read(first).is_some() {
            None
        } else {
            match self.quiet_block(first) {
                // Such as the RAM of a busy Cx4, which is tried again for each byte.
                None => return 0,
                shown => shown,
            }
        };
        // Each byte is read halfway through its cycles, the SA-1's while it is quiet.
        let sa1 = shown.is_some() && self.sa1.is_some();
        let cx4 = matches!(shown, Some((Shown::Cx4, ..)));
        if sa1 {
            let quiet = self.sa1_quiet_now();
            n = n.min(quiet.saturating_sub(self.clock + DMA_BYTE / 2).div_ceil(DMA_BYTE) as usize);
        }
        let words = c.b_addr == 0x18 && pattern == [0, 1];
        let mut a = c.a_addr;
        let mut moved = 0;
        while moved < n {
            let addr = bank | u32::from(a);
            if to_wram && a_bus_reaches_wram(addr) {
                break;
            }
            let memory = match shown {
                Some((Shown::Iram, ..)) => self.sa1.as_deref().map_or(&[][..], |sa1| &sa1.iram[..]),
                Some((Shown::Cx4, ..)) => self.cx4.as_deref().map_or(&[][..], |chip| &chip.r.ram[..]),
                _ => self.arena.region(Region::Sram),
            };
            // The bytes from there on, as far as they lie in a row.
            let bytes = match shown {
                None => match self.arena.read_page_from(addr) {
                    Some(bytes) => bytes,
                    None => break,
                },
                Some((_, block, offset)) if addr & !block == first & !block => {
                    let start = offset - (first & block) as usize;
                    &memory[start + (addr & block) as usize..=start + block as usize]
                }
                Some(_) => break,
            };
            let mut bytes = &bytes[..if step == 1 { bytes.len().min(n - moved) } else { 1 }];
            let i = index + moved;
            let mut copy;
            if to_wram {
                // By way of a copy, as the arena, where most of the bytes are, holds WRAM too.
                copy = [0; 256];
                let copy = &mut copy[..bytes.len().min(256)];
                copy.copy_from_slice(&bytes[..copy.len()]);
                bytes = copy;
                self.wram_port_write(bytes);
            } else if words {
                self.ppu.write_vram(i % 2 == 1, bytes, self.vblank);
            } else {
                for (i, &v) in (i..).zip(bytes) {
                    self.ppu.write(c.b_addr.wrapping_add(pattern[i % pattern.len()]), v, self.vblank);
                }
            }
            self.mdr = bytes[bytes.len() - 1];
            a = a.wrapping_add(step.wrapping_mul(bytes.len() as u16));
            moved += bytes.len();
        }
        self.clock += moved as u64 * DMA_BYTE;
        if moved > 0 {
            // As the last byte's read would have left the chips.
            let read_at = self.clock - DMA_BYTE / 2;
            if sa1 {
                self.sa1_caught_up = read_at;
            }
            if cx4 {
                self.cx4_read_idle(read_at);
            }
        }
        let c = &mut self.dma[ch];
        c.a_addr = a;
        c.count = c.count.wrapping_sub(moved as u16);
        moved
    }

    /// [`SysBus::quiet_dma`] for a transfer whose bytes `unpacking` gives, from an address in
    /// ROM that stays: the games leave the data's steps to the S-DD1. Going a byte at a time took a
    /// fifth of Star Ocean's and Street Fighter Zero 2's slowest frames.
    fn quiet_unpacking(&mut self, ch: usize, index: usize, unpacking: &mut Decompressor) -> usize {
        let c = self.dma[ch];
        let stays = c.params & 0x08 != 0;
        let a = u32::from(c.a_bank) << 16 | u32::from(c.a_addr);
        if !stays || !matches!(self.board.target(a), Some(CartTarget::Rom(_))) {
            return 0;
        }
        let pattern = c.pattern();
        // Its port takes them, as the A-bus reaches ROM and not WRAM ([`SysBus::transfer`]).
        let to_wram = c.b_addr == WRAM_PORT;
        let n = self.quiet_bytes(ch);
        let mut bytes = [0; 256];
        let mut i = index;
        while i < index + n {
            let bytes = &mut bytes[..(index + n - i).min(256)];
            let (board, rom) = (&self.board, self.arena.region(Region::Rom));
            unpacking.unpack(bytes, |addr| sdd1_fetch(board, rom, addr));
            self.mdr = bytes[bytes.len() - 1];
            if to_wram {
                self.wram_port_write(bytes);
            } else if c.b_addr == 0x18 && pattern == [0, 1] {
                self.ppu.write_vram(i % 2 == 1, bytes, self.vblank);
            } else {
                for (i, &v) in (i..).zip(&*bytes) {
                    let b = c.b_addr.wrapping_add(pattern[i % pattern.len()]);
                    self.ppu.write(b, v, self.vblank);
                }
            }
            i += bytes.len();
        }
        self.clock += n as u64 * DMA_BYTE;
        self.dma[ch].count = c.count.wrapping_sub(n as u16);
        n
    }

    /// [`SysBus::quiet_dma`] for `n` bytes from bank $50, all of whose addresses read the next
    /// byte of the SPC7110's stream, the A-bus address going on by `step`. Going a byte at a time
    /// took almost a quarter of the slowest frame of Far East of Eden Zero, which moves 25 KB so.
    fn quiet_decompressed(&mut self, ch: usize, index: usize, n: usize, step: u16) -> usize {
        let c = self.dma[ch];
        let pattern = c.pattern();
        let rom = self.arena.region(Region::Rom);
        let data = &rom[PROGRAM_ROM.min(self.board.rom_size)..];
        let Some(chip) = self.spc7110.as_deref_mut() else { return 0 };
        for i in index..index + n {
            self.mdr = chip.stream(data);
            let b = c.b_addr.wrapping_add(pattern[i % pattern.len()]);
            self.ppu.write(b, self.mdr, self.vblank);
        }
        self.clock += n as u64 * DMA_BYTE;
        let c = &mut self.dma[ch];
        c.a_addr = c.a_addr.wrapping_add(step.wrapping_mul(n as u16));
        c.count = c.count.wrapping_sub(n as u16);
        n
    }

    /// The bytes left of channel `ch`'s transfer that go before an event comes due, or 0 if it
    /// goes elsewhere than to the data ports of the PPU's memories or, alone, of WRAM, or a
    /// debugger watches.
    fn quiet_bytes(&self, ch: usize) -> usize {
        let c = &self.dma[ch];
        let to = |port: fn(u8) -> bool| c.pattern().iter().all(|&o| port(c.b_addr.wrapping_add(o)));
        // Writes to the PPU's ports among these draw nothing of the line first ([`SysBus::b_write`]).
        let quiet = to(|b| matches!(b, 0x04 | 0x18 | 0x19 | 0x22)) || to(|b| b == WRAM_PORT);
        if !quiet || c.b_to_a() || self.watch.is_some() {
            return 0;
        }
        // The bytes whose two halves both end before the next event.
        let room = self.next_event.saturating_sub(self.clock + 1) / DMA_BYTE;
        let left = if c.count == 0 { 0x1_0000 } else { u64::from(c.count) };
        room.min(left) as usize
    }

    /// Where memory outside the arena at A-bus address `addr` lies, if a read of it there has
    /// no effect, or one only on where the SA-1 has run to while it is quiet
    /// ([`SysBus::sa1_read`]) or the Cx4 while it is idle: SRAM (the SA-1's BW-RAM, but while
    /// character conversion of type 1 converts what is read of it), the SA-1's I-RAM or the
    /// Cx4's RAM, the mask of the aligned block of addresses around `addr` that show it in
    /// order, and the byte's offset in it.
    fn quiet_block(&self, addr: u32) -> Option<(Shown, u32, usize)> {
        if self.sram_disabled() || self.gsu.as_deref().is_some_and(|g| g.owns(false)) {
            return None;
        }
        if let Some(sa1) = self.sa1.as_deref() {
            // Where [`SysBus::read_slow`] finds I-RAM.
            let a = addr as usize & 0xFFFF;
            if addr & 0x40_0000 == 0 && (0x3000..0x3800).contains(&a) {
                return Some((Shown::Iram, IRAM_SIZE as u32 - 1, a & (IRAM_SIZE - 1)));
            }
            if sa1.r.cc1 {
                return None;
            }
        }
        let offset = match self.board.target(addr) {
            Some(CartTarget::Sram(offset)) => offset,
            Some(CartTarget::Cx4) => {
                // An idle chip leaves its RAM alone until the S-CPU has it do something. The RAM's
                // 3 KiB are in order in blocks of 1 KiB.
                let chip = self.cx4.as_deref().filter(|chip| chip.r.activity == Activity::Idle)?;
                return Some((Shown::Cx4, 0x3FF, chip.ram_offset(addr)?));
            }
            _ => return None,
        };
        let size = self.arena.region_len(Region::Sram);
        if !size.is_power_of_two() {
            return None;
        }
        // Every board shows SRAM in aligned blocks of at least 4 KiB of addresses, where an
        // SRAM smaller than that repeats: its bytes lie in order in blocks of the smaller size.
        Some((Shown::Sram, (size.min(0x1000) - 1) as u32, offset))
    }

    /// Move a byte between the A-bus at `a` and the B-bus at $21`b`; from ROM, the next byte
    /// of `unpacking` if the S-DD1 unpacks the transfer.
    fn transfer(&mut self, a: u32, b: u8, b_to_a: bool, unpacking: Option<&mut Decompressor>) {
        // While the A-bus reaches WRAM, its port at $2180 does not answer the B-bus: it is
        // neither read nor written, and its address does not step. The A-bus's write to WRAM
        // still happens, of the data bus that nothing drives, which writes $00.
        let valid = b != WRAM_PORT || !a_bus_reaches_wram(a);
        self.tick(DMA_BYTE / 2);
        if b_to_a {
            let v = if valid { self.b_read(b) } else { 0 };
            if valid && self.watch.is_some() {
                self.note_watched(B_BUS | u32::from(b), v, false);
            }
            self.mdr = v;
            self.tick(DMA_BYTE / 2);
            if a_bus_reachable(a) {
                self.write_access(a, v);
            }
        } else {
            let v = match unpacking {
                Some(d) if matches!(self.board.target(a), Some(CartTarget::Rom(_))) => self.sdd1_byte(a, d),
                _ if a_bus_reachable(a) => self.read_access(a),
                _ => self.mdr,
            };
            self.mdr = v;
            self.tick(DMA_BYTE / 2);
            if valid {
                self.b_write(b, v);
                if self.watch.is_some() {
                    self.note_watched(B_BUS | u32::from(b), v, true);
                }
            }
        }
    }

    /// The next byte that `unpacking` gives, for a read of ROM at `a`.
    #[cold]
    fn sdd1_byte(&mut self, a: u32, unpacking: &mut Decompressor) -> u8 {
        let (board, rom) = (&self.board, self.arena.region(Region::Rom));
        let mut v = 0;
        unpacking.unpack(std::slice::from_mut(&mut v), |addr| sdd1_fetch(board, rom, addr));
        if self.watch.is_some() {
            self.note_watched(a, v, false);
        }
        v
    }

    /// HDMA's table loads at the start of a frame and its transfers of a line, if due: whether
    /// a channel did any.
    fn run_hdma(&mut self) -> bool {
        let mut ran = false;
        if self.hdma_init_due {
            self.hdma_init_due = false;
            ran = self.hdma_enable != 0;
            self.hdma_init();
        }
        if self.hdma_line_due {
            // Due in the middle of general DMA, it does not wait for the processor's cycle.
            (self.hdma_line_due, self.hdma_wait) = (false, false);
            ran |= self.hdma_active() != 0;
            self.hdma_line();
        }
        ran
    }

    /// Read a byte of an HDMA table or indirect data.
    fn hdma_read(&mut self, addr: u32) -> u8 {
        let v = if a_bus_reachable(addr) { self.read_access(addr) } else { self.mdr };
        self.mdr = v;
        v
    }

    /// [`SysBus::hdma_read`] in 8 master cycles of its own.
    fn hdma_fetch(&mut self, addr: u32) -> u8 {
        self.tick(DMA_BYTE);
        self.hdma_read(addr)
    }

    /// Load channel `ch`'s next line count, in none of the master cycles but the channel's own
    /// 8, and for indirect HDMA its data address, in 8 more a byte; a count of 0 ends its table
    /// for the frame. In the last of the channels that HDMA runs on (`last`), the count of 0
    /// has only the address's high byte follow it, and the low byte becomes 0.
    fn hdma_load(&mut self, ch: usize, last: bool) {
        let c = self.dma[ch];
        let count = self.hdma_read(u32::from(c.a_bank) << 16 | u32::from(c.table));
        let c = &mut self.dma[ch];
        c.table = c.table.wrapping_add(1);
        c.line_counter = count;
        c.do_transfer = true;
        c.hdma_done = count == 0;
        if c.indirect() {
            let mut address = [0; 2];
            let from = if count == 0 && last { 1 } else { 0 };
            for byte in &mut address[from..] {
                let c = &mut self.dma[ch];
                let a = u32::from(c.a_bank) << 16 | u32::from(c.table);
                c.table = c.table.wrapping_add(1);
                *byte = self.hdma_fetch(a);
            }
            self.dma[ch].count = u16::from_le_bytes(address);
        }
    }

    /// The last of the channels `channels` (not 0), in which HDMA reads less at the end of an
    /// indirect table ([`SysBus::hdma_load`]).
    fn hdma_last(channels: u8) -> usize {
        7 - channels.leading_zeros() as usize
    }

    /// The channels that do HDMA and whose tables have not ended.
    fn hdma_active(&self) -> u8 {
        (0..8).filter(|&ch| !self.dma[ch].hdma_done).fold(0u8, |m, ch| m | 1 << ch) & self.hdma_enable
    }

    fn hdma_init(&mut self) {
        if self.hdma_enable == 0 {
            return;
        }
        self.tick(HDMA_OVERHEAD);
        self.hdma_reach.channels = 0;
        let last = Self::hdma_last(self.hdma_enable);
        for ch in 0..8 {
            if self.hdma_enable & 1 << ch == 0 {
                continue;
            }
            // HDMA takes the channel from general DMA.
            self.dma_pending &= !(1 << ch);
            self.dma[ch].table = self.dma[ch].a_addr;
            self.tick(DMA_CHANNEL);
            self.hdma_load(ch, ch == last);
        }
    }

    /// The HDMA of a line: the transfers of the channels that have one on it, then each
    /// channel's 8 master cycles, in which its line counter counts down and, at the end of its
    /// entry, the next loads.
    fn hdma_line(&mut self) {
        let active = self.hdma_active();
        if active == 0 {
            return;
        }
        // Foreseen to check the foresight in debug builds only: the release build would work it
        // out too, as it reads memory.
        let foreseen = cfg!(debug_assertions).then(|| self.hdma_line_cycles()).flatten();
        let (start, stalled, last) = (self.clock, self.stalled, Self::hdma_last(active));
        self.tick(HDMA_OVERHEAD);
        let channels = move || (0..8).filter(move |ch| active & 1 << ch != 0);
        let before = self.dma;
        for ch in channels() {
            self.dma_pending &= !(1 << ch);
            let c = self.dma[ch];
            if c.do_transfer {
                for (i, &offset) in c.pattern().iter().enumerate() {
                    let c = self.dma[ch];
                    let a = if c.indirect() {
                        u32::from(c.indirect_bank) << 16 | u32::from(c.count.wrapping_add(i as u16))
                    } else {
                        u32::from(c.a_bank) << 16 | u32::from(c.table.wrapping_add(i as u16))
                    };
                    self.transfer(a, c.b_addr.wrapping_add(offset), c.b_to_a(), None);
                }
                let n = c.pattern().len() as u16;
                let c = &mut self.dma[ch];
                if c.indirect() {
                    c.count = c.count.wrapping_add(n);
                } else {
                    c.table = c.table.wrapping_add(n);
                }
            }
        }
        for ch in channels() {
            self.tick(DMA_CHANNEL);
            let c = &mut self.dma[ch];
            c.line_counter = c.line_counter.wrapping_sub(1);
            c.do_transfer = c.line_counter & 0x80 != 0;
            if c.line_counter & 0x7F == 0 {
                self.hdma_load(ch, ch == last);
            }
            // From the first byte that it read of its table and its data to the last that it
            // may read of them in the next line: in one page, or [`HdmaReach`] may change.
            let (old, new) = (&before[ch], &self.dma[ch]);
            let mut moved = old.table ^ new.table.wrapping_add(HDMA_TABLE_BYTES - 1);
            if new.indirect() {
                moved |= old.count ^ new.count.wrapping_add(HDMA_DATA_BYTES - 1);
            }
            if usize::from(moved) >= PAGE_SIZE {
                self.hdma_reach.channels = 0;
            }
        }
        // The refresh, if it came in between, stopped it too.
        if let Some(cycles) = foreseen {
            debug_assert_eq!(self.clock - start - (self.stalled - stalled), cycles, "HDMA's cycles foreseen");
        }
    }

    /// The timer's registers changed: when its IRQ comes in this line.
    /// Changes the timer's settings with `set`, at the current master cycle.
    fn set_timer(&mut self, set: impl FnOnce(&mut CpuIo)) {
        let matched = self.matches_vtime();
        set(&mut self.io);
        self.schedule_irq(self.clock, matched);
        self.update_next_event();
    }

    /// The byte at `addr` as a debugger sees it: memory, or open bus for the registers, which
    /// are not read (reading some has effects).
    pub fn peek(&self, addr: u32) -> u8 {
        if let Some((region, o)) = self.arena.resolve(addr) {
            return self.arena.region(region)[o];
        }
        if let Some(v) = self.sa1_peek(addr) {
            return v;
        }
        match self.board.target(addr) {
            Some(CartTarget::Rom(o)) => self.arena.region(Region::Rom)[o],
            // Reads of the OBC1's ports have no effects.
            Some(CartTarget::Sram(o)) if self.board.map == MapMode::Obc1 => {
                obc1::read(self.arena.region(Region::Sram), o)
            }
            Some(CartTarget::Sram(o)) => self.arena.region(Region::Sram)[o],
            // Its reads have no effects: as the chip has run so far.
            Some(CartTarget::Cx4) => {
                let now = self.timing.cx4_cycles(self.clock);
                self.cx4.as_deref().and_then(|chip| chip.read(addr, now)).unwrap_or(self.mdr)
            }
            Some(CartTarget::Dsp(_) | CartTarget::Decompressed) | None => self.mdr,
        }
    }
}

impl SysBus {
    /// The start of a processor cycle: what interrupts it would take after this one.
    #[inline(always)]
    fn poll(&mut self) {
        self.poll_nmi = self.io.nmi_pending;
        self.poll_irq = self.io.irq_flag;
    }
}

impl cpu::Bus for SysBus {
    #[inline(always)]
    fn read(&mut self, addr: u32) -> u8 {
        self.poll();
        let speed = self.speed(addr);
        if self.edge_due {
            self.edge(speed);
        }
        self.tick(speed - 4);
        let v = self.read_access(addr);
        self.mdr = v;
        self.tick(4);
        self.io.alu_cycle();
        v
    }

    #[inline(always)]
    fn write(&mut self, addr: u32, value: u8) {
        self.poll();
        self.io.alu_cycle();
        let speed = self.speed(addr);
        if self.edge_due {
            self.edge(speed);
        }
        self.tick(speed);
        self.mdr = value;
        self.write_access(addr, value);
    }

    #[inline(always)]
    fn idle(&mut self) {
        self.poll();
        if self.edge_due {
            self.edge(FAST);
        }
        self.tick(FAST);
        self.io.alu_cycle();
    }

    /// The SA-1 may supply the NMI and IRQ vectors, and the GSU puts its own where the S-CPU
    /// fetches them while it has ROM.
    fn vector(&mut self, addr: u32) -> u8 {
        let v = self.read(addr);
        let chip = if self.sa1.is_some() {
            self.sa1_vector(addr)
        } else if self.gsu.is_some() {
            self.gsu_vector(addr)
        } else {
            None
        };
        if let Some(v) = chip {
            self.mdr = v;
            return v;
        }
        v
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        if self.poll_nmi {
            self.poll_nmi = false;
            self.io.nmi_pending = false;
            return Some(Interrupt::Nmi);
        }
        (self.poll_irq || self.cart_irq).then_some(Interrupt::Irq)
    }

    /// What [`SysBus::poll`] would see.
    fn peek_interrupt(&self) -> Option<Interrupt> {
        if self.io.nmi_pending {
            return Some(Interrupt::Nmi);
        }
        self.irq_line().then_some(Interrupt::Irq)
    }
}

/// Memory outside the arena that [`SysBus::quiet_dma`] reads ([`SysBus::quiet_block`]).
#[derive(Clone, Copy)]
enum Shown {
    Sram,
    /// The SA-1's.
    Iram,
    /// The Cx4's RAM.
    Cx4,
}

/// Ticks of the clock in an iteration of a polling loop, at most: two for each read, one for
/// each idle cycle.
const POLL_TICKS: usize = 48;

/// An iteration of a polling loop as the bus takes its cycles, which
/// [`SysBus::skip_polling_through`] goes through in its ticks: the master cycle after its
/// start at which each tick of the clock ends, in order (a read ticks to the moment of its
/// access, then to its end; an idle cycle in one), and the tick after which the last access
/// that has the SA-1 or the GSU catch up comes, if one does. The iteration runs on a copy of
/// the processor against the bus read without effects ([`SysBus::poll_peek`]), which ends as the one run did if it read the
/// same and took the same branches, and then took its cycles.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PollTicks {
    /// `u16::MAX` past the last tick, above the end of any: a tick takes at most 8.
    ends: [u16; POLL_TICKS],
    len: usize,
    sync: Option<usize>,
    /// The tick after which the last read of $4212 has its access, if one does and the
    /// iteration read it with a given hblank flag ([`SysBus::hblank_poll`]).
    flag: Option<usize>,
}

/// What going through HDMA takes of an iteration of [`PollTicks`]: the ticks with which the
/// processor's cycles start, as bits, before each of which HDMA due runs ([`SysBus::edge`]);
/// those that end at the moment of a read's access, and the byte that each reads; whether a
/// read reads the open bus, at least in part.
struct PollCycles {
    starts: u64,
    reads: u64,
    values: [u8; POLL_TICKS],
    open: bool,
}

impl PollCycles {
    const NONE: Self = Self { starts: 0, reads: 0, values: [0; POLL_TICKS], open: false };

    /// The master cycles of the processor's cycle that starts with tick `i` of `p`, if one
    /// does: a read's two ticks, or an idle cycle's one.
    fn cycle(&self, p: &PollTicks, i: usize) -> Option<u64> {
        let read = self.reads & 1 << i != 0;
        (self.starts & 1 << i != 0).then(|| p.tick(i) + if read { 4 } else { 0 })
    }
}

impl PollTicks {
    /// The ticks of an iteration of `insns` instructions by `cpu`, if it ends as it started,
    /// having only read and idled.
    fn of(bus: &SysBus, cpu: &cpu::Cpu, insns: u8) -> Option<Self> {
        Self::probe(bus, cpu, insns, None, None).filter(|(_, c, _)| c == cpu).map(|(p, ..)| p)
    }

    /// [`PollTicks::of`], with what going through HDMA takes.
    fn with_cycles(bus: &SysBus, cpu: &cpu::Cpu, insns: u8) -> Option<(Self, PollCycles)> {
        let probe = Self::probe(bus, cpu, insns, Some(PollCycles::NONE), None).filter(|(_, c, _)| c == cpu);
        probe.and_then(|(p, _, c)| Some((p, c?)))
    }

    /// The ticks of an iteration of `insns` instructions by `cpu` and the processor after it,
    /// if it only read and idled, and ended with the byte on the bus that it started with; with
    /// `hblank`, its reads of $4212 read that hblank flag.
    fn probe(
        bus: &SysBus,
        cpu: &cpu::Cpu,
        insns: u8,
        cycles: Option<PollCycles>,
        hblank: Option<bool>,
    ) -> Option<(Self, cpu::Cpu, Option<PollCycles>)> {
        let mut probe = TickProbe::new(bus, cycles);
        let mut c = cpu.clone();
        match hblank {
            None => (0..insns).for_each(|_| c.step(&mut probe)),
            Some(hblank) => {
                let mut forced = HblankProbe { probe, hblank };
                (0..insns).for_each(|_| c.step(&mut forced));
                probe = forced.probe;
            }
        }
        (probe.plain && probe.mdr == bus.mdr).then_some((probe.ticks, c, probe.cycles))
    }

    /// Master cycles of the first `n` ticks.
    fn until(&self, n: usize) -> u64 {
        n.checked_sub(1).map_or(0, |i| u64::from(self.ends[i]))
    }

    /// Master cycles of tick `i`.
    fn tick(&self, i: usize) -> u64 {
        self.until(i + 1) - self.until(i)
    }

    /// The first tick that ends `at` master cycles or more after the iteration's start, or
    /// `len` if none does.
    fn ending_by(&self, at: u64) -> usize {
        // The ends rise: the ticks that end before `at` are those before that one, counted
        // without a branch.
        let at = at.min(u64::from(u16::MAX)) as u16;
        self.ends.iter().filter(|&&end| end < at).count()
    }

    /// The ticks take the `period` of the iteration run, and its access that had the chip
    /// catch up came `read_at` master cycles after its start.
    fn fits(&self, period: u64, read_at: Option<u64>) -> bool {
        self.until(self.len) == period && self.sync.map(|i| self.until(i + 1)) == read_at
    }
}

/// The bus of [`PollTicks::of`].
struct TickProbe<'a> {
    bus: &'a SysBus,
    ticks: PollTicks,
    mdr: u8,
    /// Nothing but reads and idle cycles, in as many ticks as fit.
    plain: bool,
    /// What going through HDMA takes, if noted.
    cycles: Option<PollCycles>,
}

impl<'a> TickProbe<'a> {
    /// At the start of an iteration, with the byte that `bus` has on it.
    fn new(bus: &'a SysBus, cycles: Option<PollCycles>) -> Self {
        let ticks = PollTicks { ends: [u16::MAX; POLL_TICKS], len: 0, sync: None, flag: None };
        Self { bus, ticks, mdr: bus.mdr, plain: true, cycles }
    }
}

impl TickProbe<'_> {
    /// A processor cycle starts with the next tick.
    fn start(&mut self) {
        if let Some(c) = &mut self.cycles
            && self.ticks.len < POLL_TICKS
        {
            c.starts |= 1 << self.ticks.len;
        }
    }

    fn tick(&mut self, cycles: u64) {
        let p = &mut self.ticks;
        let end = p.until(p.len) + cycles;
        match p.ends.get_mut(p.len) {
            Some(e) => {
                *e = end as u16;
                p.len += 1;
            }
            None => self.plain = false,
        }
    }
}

impl TickProbe<'_> {
    /// A read of `addr`, of `value` if given, else of what the bus has there.
    #[inline(always)]
    fn read_value(&mut self, addr: u32, value: Option<u8>) -> u8 {
        self.start();
        self.tick(self.bus.speed(addr) - 4);
        if self.bus.sa1.is_some() && self.bus.reaches_sa1(addr)
            || self.bus.reaches_gsu(addr)
            || SysBus::reaches_apu(addr)
            || self.bus.reaches_cx4(addr)
        {
            self.ticks.sync = self.ticks.len.checked_sub(1);
        }
        let v = value.unwrap_or_else(|| self.bus.poll_peek(addr, self.mdr));
        if let Some(c) = &mut self.cycles
            && let Some(i) = self.ticks.len.checked_sub(1)
        {
            (c.reads, c.values[i]) = (c.reads | 1 << i, v);
            c.open |= v != self.bus.poll_peek(addr, !self.mdr);
        }
        self.mdr = v;
        self.tick(4);
        self.mdr
    }
}

impl cpu::Bus for TickProbe<'_> {
    fn read(&mut self, addr: u32) -> u8 {
        self.read_value(addr, None)
    }

    fn write(&mut self, _: u32, _: u8) {
        self.plain = false;
    }

    fn idle(&mut self) {
        self.start();
        self.tick(FAST);
    }

    fn vector(&mut self, _: u32) -> u8 {
        self.plain = false;
        self.mdr
    }

    /// None that the loop takes: it would not have ended as it started.
    fn interrupt(&mut self) -> Option<Interrupt> {
        None
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        None
    }
}

/// Instructions in an iteration of a loop that [`SysBus::skip_sa1_polling`] goes past, at most.
const SA1_LOOP_INSNS: usize = 4;

/// An iteration of a polling loop of bytes of the SA-1's memories
/// ([`SysBus::skip_sa1_polling`]).
struct Sa1Loop {
    ticks: PollTicks,
    cycles: PollCycles,
    insns: [Sa1LoopInsn; SA1_LOOP_INSNS],
    len: usize,
    reads: [Sa1LoopRead; 2],
    n_reads: usize,
}

/// An instruction of a [`Sa1Loop`]: the processor and the byte on the bus as it starts, and the
/// ticks of the iteration up to its end.
#[derive(Debug, Clone, Default)]
struct Sa1LoopInsn {
    cpu: cpu::Cpu,
    mdr: u8,
    end: usize,
}

/// A read of a [`Sa1Loop`]: the tick after which it has its access, and the value that it reads as
/// long as the loop goes on.
#[derive(Debug, Clone, Copy, Default)]
struct Sa1LoopRead {
    tick: usize,
    addr: u32,
    /// The address is BW-RAM's, at an offset in it, or else I-RAM's.
    bwram: bool,
    offset: usize,
    value: u8,
}

/// Where the iterations of a [`Sa1Loop`] end going on alike: the master cycle of the catching up
/// of the SA-1 after which they do not, and the S-CPU's IRQ line then.
#[derive(Debug, Clone, Copy)]
struct Sa1Change {
    at: u64,
    line: bool,
}

/// The catching up of the SA-1 that the iterations of a [`Sa1Loop`] have it do, which meet no
/// event but its own: at their reads, and at that event, one after another
/// ([`SysBus::sa1_iterations_alike`]). The SA-1 may run through those that leave the S-CPU alone
/// without coming back for each ([`Sa1Syncs::go_on`]).
#[derive(Debug)]
pub(crate) struct Sa1Syncs {
    /// The loop's, with the reads' master cycles from the start of the iteration.
    ticks: PollTicks,
    reads: [(u64, Sa1LoopRead); 2],
    n_reads: usize,
    period: u64,
    /// The iterations that end before this master cycle.
    limit: u64,
    /// The iteration, by where it starts, and those before it.
    start: u64,
    iterations: u64,
    /// The next read in it, by its number.
    read: usize,
    /// The SA-1's event ([`SysBus::next_sa1_sync`]), which comes in the tick that ends there or
    /// after; none does if `periodic` is unset.
    event: u64,
    periodic: bool,
    /// The catching up that is due: where, and whether it is the event's. None at first, and
    /// once the iterations do not go on.
    due: Option<(u64, bool)>,
    /// The S-CPU's IRQ line, and what has the iteration go otherwise.
    line: bool,
    changed: Option<Sa1Change>,
}

/// What the S-CPU's reads and events see of the SA-1 where it has run to ([`Sa1Syncs::go_on`]):
/// its clock, up to where it stays quiet ([`SysBus::sa1_quiet`]), the S-CPU's IRQ line, whether
/// character conversion of type 1 runs, and the memories.
pub(crate) struct Sa1Seen<'m> {
    pub clock: u64,
    pub quiet: u64,
    pub line: bool,
    pub converts: bool,
    pub iram: &'m [u8],
    pub bwram: &'m [u8],
}

impl Sa1Syncs {
    /// Those of the iterations of `l` from the clock of `bus` on that end before master cycle
    /// `limit`.
    fn new(l: &Sa1Loop, bus: &SysBus, limit: u64) -> Self {
        Self {
            ticks: l.ticks.clone(),
            reads: l.reads.map(|r| (l.ticks.until(r.tick + 1), r)),
            n_reads: l.n_reads,
            period: l.ticks.until(l.ticks.len),
            limit,
            start: bus.clock,
            iterations: 0,
            read: 0,
            event: bus.sa1_sync,
            periodic: bus.sa1_event_comes(),
            due: None,
            line: bus.cart_irq,
            changed: None,
        }
    }

    /// The master cycle up to which the SA-1 is to catch up now, if the iterations go on.
    pub fn due(&self) -> Option<u64> {
        self.due.map(|(at, _)| at)
    }

    /// The SA-1, which the S-CPU sees as `seen`, has caught up as was due, if anything was: look
    /// at what the S-CPU sees there, and go on to the next catching up that has the SA-1 run,
    /// past those that leave it where it is, as it has run past them already or stays quiet: up
    /// to where, if the iterations go on alike up to there.
    #[inline]
    pub fn go_on(&mut self, seen: &Sa1Seen) -> Option<u64> {
        loop {
            if let Some((at, event)) = self.due.take() {
                let r = (!event).then(|| self.reads[self.read].1);
                let byte = |r: Sa1LoopRead| if r.bwram { seen.bwram[r.offset] } else { seen.iram[r.offset] };
                if seen.line != self.line || r.is_some_and(|r| byte(r) != r.value) {
                    self.changed = Some(Sa1Change { at, line: seen.line });
                    return None;
                }
                if event {
                    self.event = sa1::event_after(at, self.periodic, seen.quiet);
                } else {
                    self.read += 1;
                }
            }
            // The next read, or the iteration's end; the event comes first if it comes by then,
            // as it does in the tick after which a read has its access.
            let (at, event) = loop {
                if self.read == 0 && self.start + self.period >= self.limit {
                    return None;
                }
                let r = self.reads[..self.n_reads].get(self.read);
                let at = self.start + r.map_or(self.period, |r| r.0);
                if self.event <= at {
                    let tick = self.ticks.ending_by(self.event - self.start);
                    break (self.start + self.ticks.until(tick + 1), true);
                }
                if let Some((_, r)) = r {
                    if seen.converts && r.bwram {
                        self.changed = Some(Sa1Change { at, line: self.line });
                        return None;
                    }
                    break (at, false);
                }
                (self.start, self.read) = (self.start + self.period, 0);
                self.iterations += 1;
            };
            self.due = Some((at, event));
            if at > seen.clock && at >= seen.quiet {
                return Some(at);
            }
        }
    }
}

impl Sa1Loop {
    /// The iteration of `insns` instructions that `cpu` starts, if it reads one or two bytes of
    /// the SA-1's memories, nothing else but memory, and writes nothing, and ends as it started
    /// when the bytes are as they are now. (The SA-1 may have changed the first after the
    /// iteration that has just run read it: those that follow go on alike with it as it is.)
    fn of(bus: &SysBus, cpu: &cpu::Cpu, insns: u8) -> Option<Self> {
        if usize::from(insns) > SA1_LOOP_INSNS {
            return None;
        }
        let (mut states, len) = (<[Sa1LoopInsn; SA1_LOOP_INSNS]>::default(), usize::from(insns));
        let (mut probe, mut c) = (Sa1Probe::new(bus, bus.mdr, Some(PollCycles::NONE)), cpu.clone());
        for s in &mut states[..len] {
            (s.cpu, s.mdr) = (c.clone(), probe.probe.mdr);
            c.step(&mut probe);
            s.end = probe.probe.ticks.len;
        }
        let Sa1Probe { probe, reads, n_reads, .. } = probe;
        let alike = probe.plain && probe.mdr == bus.mdr && c == *cpu && (1..=2).contains(&n_reads);
        let polled = alike && reads[..n_reads].iter().all(|r| bus.sa1_memory_polled(r.addr));
        let cycles = probe.cycles.filter(|_| polled)?;
        Some(Self { ticks: probe.ticks, cycles, insns: states, len, reads, n_reads })
    }

    fn insns(&self) -> &[Sa1LoopInsn] {
        &self.insns[..self.len]
    }

    fn reads(&self) -> &[Sa1LoopRead] {
        &self.reads[..self.n_reads]
    }
}

/// The bus of [`Sa1Loop::of`]: [`TickProbe`]'s, noting the first two reads of the SA-1's, and how
/// many there are; or for an instruction of the loop, with the values that its reads have found.
struct Sa1Probe<'a> {
    probe: TickProbe<'a>,
    reads: [Sa1LoopRead; 2],
    n_reads: usize,
    values: Option<(&'a Sa1Loop, [u8; 2])>,
}

impl<'a> Sa1Probe<'a> {
    /// With `mdr` on the bus, noting `cycles`.
    fn new(bus: &'a SysBus, mdr: u8, cycles: Option<PollCycles>) -> Self {
        let probe = TickProbe { mdr, ..TickProbe::new(bus, cycles) };
        Self { probe, reads: Default::default(), n_reads: 0, values: None }
    }
}

impl cpu::Bus for Sa1Probe<'_> {
    fn read(&mut self, addr: u32) -> u8 {
        let p = &mut self.probe;
        if !p.bus.reaches_sa1(addr) {
            // The bus does not forecast here what is not memory.
            p.plain &= p.bus.arena.read(addr).is_some();
            return p.read_value(addr, None);
        }
        let found = self.values.and_then(|(l, v)| l.reads().iter().zip(v).find(|(r, _)| r.addr == addr));
        // Its access comes after the first of the read's ticks.
        let tick = p.ticks.len;
        let value = p.read_value(addr, found.map(|(_, v)| v));
        if let Some(r) = self.reads.get_mut(self.n_reads) {
            let (bwram, offset) = p.bus.sa1_memory(addr);
            *r = Sa1LoopRead { tick, addr, bwram, offset, value };
        }
        self.n_reads += 1;
        value
    }

    fn write(&mut self, addr: u32, value: u8) {
        self.probe.write(addr, value);
    }

    fn idle(&mut self) {
        self.probe.idle();
    }

    fn vector(&mut self, addr: u32) -> u8 {
        self.probe.vector(addr)
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        self.probe.interrupt()
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        self.probe.peek_interrupt()
    }
}

/// The bus of [`SysBus::hblank_poll`]: [`TickProbe`]'s, but that reads of $4212 read the
/// hblank flag `hblank`.
struct HblankProbe<'a> {
    probe: TickProbe<'a>,
    hblank: bool,
}

impl cpu::Bus for HblankProbe<'_> {
    fn read(&mut self, addr: u32) -> u8 {
        let p = &mut self.probe;
        if !SysBus::polls_hblank(addr) {
            return p.read_value(addr, None);
        }
        let v = (p.mdr & 0x3E) | p.bus.hvbjoy() & !0x40 | u8::from(self.hblank) << 6;
        // Its access comes after the first of the read's ticks.
        let at = p.ticks.len;
        let v = p.read_value(addr, Some(v));
        p.ticks.flag = Some(at);
        v
    }

    fn write(&mut self, addr: u32, value: u8) {
        self.probe.write(addr, value);
    }

    fn idle(&mut self) {
        self.probe.idle();
    }

    fn vector(&mut self, addr: u32) -> u8 {
        self.probe.vector(addr)
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        self.probe.interrupt()
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        self.probe.peek_interrupt()
    }
}

/// Master cycles from master cycle `clock` to the next tick of DMA's clock, none if it ticks
/// there.
fn to_dma_clock(clock: u64) -> u64 {
    (DMA_CLOCK_PHASE + 8 - clock % 8) % 8
}

/// Master cycles that an access to `addr` takes, with MEMSEL as given.
pub fn speed(addr: u32, memsel: bool) -> u64 {
    let bank = addr >> 16;
    let a = addr & 0xFFFF;
    let rom = if bank & 0x80 != 0 && memsel { FAST } else { SLOW };
    if bank & 0x40 != 0 {
        // $40-$7F: WRAM and ROM; $C0-$FF: ROM.
        return if bank & 0x80 != 0 { rom } else { SLOW };
    }
    match a {
        0x0000..=0x1FFF => SLOW,
        0x2000..=0x3FFF => FAST,
        0x4000..=0x41FF => XSLOW,
        0x4200..=0x5FFF => FAST,
        0x6000..=0x7FFF => SLOW,
        _ => rom,
    }
}

/// The 4 bytes of compressed data that the S-DD1 reads from `addr` of the A-bus on, through its
/// map; 0 where its map has no ROM, where no game points it.
fn sdd1_fetch(board: &Board, rom: &[u8], addr: u32) -> [u8; 4] {
    let byte = |addr| match board.target(addr & 0xFF_FFFF) {
        Some(CartTarget::Rom(o)) => rom[o],
        _ => 0,
    };
    // Mostly one after another in ROM as well.
    if addr <= 0xFF_FFFC
        && let (Some(CartTarget::Rom(o)), Some(CartTarget::Rom(e))) = (board.target(addr), board.target(addr + 3))
        && e == o + 3
        && let Some(&bytes) = rom[o..].first_chunk()
    {
        return bytes;
    }
    [0, 1, 2, 3].map(|i| byte(addr + i))
}

/// What a page of ROM at `addr` shows, if its bytes are one page of ROM.
fn rom_page(board: &Board, addr: u32) -> Option<(Region, usize)> {
    let last = addr + PAGE_SIZE as u32 - 1;
    match (board.target(addr), board.target(last)) {
        (Some(CartTarget::Rom(o)), Some(CartTarget::Rom(e))) if e == o + PAGE_SIZE - 1 => Some((Region::Rom, o)),
        _ => None,
    }
}

/// Map WRAM and the cartridge's memories into the arena: WRAM in banks $7E-$7F and its first
/// 8 KiB at $0000-$1FFF of banks $00-$3F and $80-$BF; ROM and SRAM where the board puts them,
/// in the pages whose bytes are one page of the memory.
fn map_memories(arena: &mut Arena, board: &Board) -> std::io::Result<()> {
    // What a page shows and whether it may be written.
    let target = |page: usize| {
        let addr = (page << PAGE_SHIFT) as u32;
        let bank = addr >> 16;
        let a = addr & 0xFFFF;
        if bank == 0x7E || bank == 0x7F {
            Some((Region::Wram, (addr - 0x7E_0000) as usize, true))
        } else if bank & 0x40 == 0 && a < 0x2000 {
            Some((Region::Wram, a as usize, true))
        } else if bank & 0x40 == 0 && a < 0x6000 {
            None
        } else {
            let last = addr + PAGE_SIZE as u32 - 1;
            match (board.target(addr), board.target(last)) {
                (Some(CartTarget::Rom(o)), Some(CartTarget::Rom(e))) if e == o + PAGE_SIZE - 1 => {
                    Some((Region::Rom, o, false))
                }
                // The SA-1's BW-RAM and the GSU's RAM go the slow way, where the chip catches up
                // first, the SPC7110's SRAM, which its register $4830 turns on and off, and the
                // page of the OBC1's ports.
                (Some(CartTarget::Sram(o)), Some(CartTarget::Sram(e)))
                    if e == o + PAGE_SIZE - 1
                        && !matches!(board.map, MapMode::Sa1 | MapMode::Spc7110 | MapMode::SuperFx)
                        && !(board.map == MapMode::Obc1 && (o..=e).contains(&obc1::PORTS)) =>
                {
                    Some((Region::Sram, o, true))
                }
                _ => None,
            }
        }
    };
    let pages: Vec<_> = (0..PAGES).filter_map(|page| Some((page, target(page)?))).collect();
    // A mapping for each run of pages that show pages of a memory that follow each other: one
    // for each page took over 3000 calls to the kernel for a console.
    let runs = pages.chunk_by(|&(p, (r, o, w)), &(q, next)| q == p + 1 && next == (r, o + PAGE_SIZE, w));
    for run in runs {
        let (first, (region, offset, writable)) = run[0];
        arena.map_run(first, run.len(), Some((region, offset)), writable)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cart::MapMode;
    use crate::cpu::Bus as _;

    /// A LoROM cartridge of 512 KiB with 8 KiB of SRAM, each byte of ROM its offset's low
    /// byte.
    pub(crate) fn cart() -> Cartridge {
        let mut rom: Vec<u8> = (0..0x8_0000u32).map(|i| i as u8).collect();
        let h = 0x7FC0;
        rom[h..h + 21].copy_from_slice(b"OKSFC BUS TEST       ");
        rom[h + 0x15] = 0x20;
        rom[h + 0x16] = 0x02;
        rom[h + 0x17] = 0x09;
        rom[h + 0x18] = 0x03;
        rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
        rom[0] = 0x78;
        Cartridge::from_bytes(&rom).unwrap()
    }

    #[test]
    fn accesses_take_their_region_s_time() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        assert_eq!(bus.board.map, MapMode::LoRom);
        let took = |bus: &mut SysBus, addr: u32| {
            let before = bus.clock;
            bus.read(addr);
            bus.clock - before
        };
        assert_eq!(took(&mut bus, 0x00_0000), 8, "WRAM");
        assert_eq!(took(&mut bus, 0x00_2100), 6, "B-bus");
        assert_eq!(took(&mut bus, 0x00_4016), 12, "joypads");
        assert_eq!(took(&mut bus, 0x00_4210), 6);
        assert_eq!(took(&mut bus, 0x80_8000), 8, "ROM without MEMSEL");
        bus.write(0x00_420D, 1);
        assert_eq!(took(&mut bus, 0x80_8000), 6, "ROM with MEMSEL");
        assert_eq!(took(&mut bus, 0x00_8000), 8, "banks $00-$7F stay slow");
        assert_eq!(took(&mut bus, 0x7E_0000), 8, "WRAM");
        assert_eq!(took(&mut bus, 0xC0_0000), 6);
    }

    #[test]
    fn a_ppu_register_written_in_the_middle_of_a_line_leaves_the_dots_before_it() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // The backdrop, colour 1, at full brightness from line 1, forced blank from dot 100.
        bus.ppu.r.inidisp = 0x0F;
        bus.ppu.cgram.set(0, 1);
        while bus.v != 1 {
            bus.tick(2);
        }
        let at = bus.line_start + DRAW_AT + 4 * 100;
        bus.tick(at - FAST - bus.clock);
        bus.write(0x00_2100, 0x80);
        assert_eq!(bus.clock, at);
        while bus.v == 1 {
            bus.tick(2);
        }
        let (stride, width) = (crate::ppu::render::LINE_STRIDE, crate::ppu::WIDTH);
        let l = &bus.ppu.lines[stride..stride + width];
        assert!(l[..100].iter().all(|&c| c == 1), "{l:?}");
        assert!(l[100..].iter().all(|&c| c == 0), "{l:?}");
    }

    #[test]
    fn a_ppu_register_written_in_vblank_leaves_no_dots_drawn_for_the_next_frame() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // The backdrop, colour 1, at full brightness, then colour 2 from the next frame.
        bus.ppu.r.inidisp = 0x0F;
        bus.ppu.cgram.set(0, 1);
        while bus.v != 225 {
            bus.tick(2);
        }
        bus.ppu.cgram.set(0, 2);
        // BG1's horizontal scroll, in vblank at the dot where 40 dots would have been drawn.
        let at = bus.line_start + DRAW_AT + 4 * 40;
        bus.tick(at - FAST - bus.clock);
        bus.write(0x00_210D, 0x00);
        assert_eq!(bus.clock, at);
        while bus.v != 2 || bus.vblank {
            bus.tick(2);
        }
        let (stride, width) = (crate::ppu::render::LINE_STRIDE, crate::ppu::WIDTH);
        let l = &bus.ppu.lines[stride..stride + width];
        assert!(l.iter().all(|&c| c == 2), "{l:?}");
    }

    #[test]
    fn memories_are_where_the_board_puts_them() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        assert_eq!(bus.read(0x80_8123), 0x23);
        assert_eq!(bus.read(0x01_8001), 0x01, "bank $01 is the ROM's second 32 KiB");
        bus.write(0x7E_1FFF, 0xAB);
        assert_eq!(bus.read(0x80_1FFF), 0xAB, "low WRAM in every system bank");
        bus.write(0x70_0005, 0x5A);
        assert_eq!(bus.read(0xF0_2005), 0x5A, "8 KiB of SRAM repeat");
        bus.write(0x00_8000, 0x99);
        assert_eq!(bus.read(0x00_8000), 0x78, "ROM ignores writes");
    }

    #[test]
    fn unmapped_reads_see_the_last_byte_on_the_bus() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.read(0x00_8042);
        assert_eq!(bus.read(0x00_2000), 0x42);
        bus.write(0x7E_0000, 0x17);
        assert_eq!(bus.read(0x00_5000), 0x17);
    }

    #[test]
    fn the_wram_port_steps_through_wram() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        for (reg, v) in [(0x2181, 0xFE), (0x2182, 0xFF), (0x2183, 0x01)] {
            bus.write(reg, v);
        }
        bus.write(0x2180, 1);
        bus.write(0x2180, 2);
        bus.write(0x2180, 3);
        assert_eq!(bus.peek(0x7F_FFFE), 1);
        assert_eq!(bus.peek(0x7F_FFFF), 2);
        assert_eq!(bus.peek(0x7E_0000), 3, "the address wraps at 128 KiB");
        bus.write(0x2181, 0xFE);
        bus.write(0x2182, 0xFF);
        bus.write(0x2183, 1);
        assert_eq!(bus.read(0x2180), 1);
        assert_eq!(bus.read(0x2180), 2);
    }

    #[test]
    fn dma_between_wram_and_the_wram_port_leaves_the_port_alone() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        let run = |bus: &mut SysBus, params: u8| {
            // Channel 0: 16 bytes between $7E:1000 and $2180.
            for (reg, v) in [(0x4300, params), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x10), (0x4304, 0x7E)] {
                bus.write(reg, v);
            }
            bus.write(0x4305, 16);
            bus.write(0x4306, 0);
            bus.write(0x420B, 0x01);
            idle_until(bus, |b| b.dma_pending == 0 && !b.dma_due());
            assert_eq!([bus.read(0x4302), bus.read(0x4303), bus.read(0x4305)], [0x10, 0x10, 0]);
        };
        let wram = |bus: &mut SysBus| {
            let w = bus.arena.region_mut(Region::Wram);
            w[0x0800..0x0810].fill(0x55);
            w[0x1000..0x1010].fill(0xAA);
        };
        for params in [0x00, 0x80] {
            wram(&mut bus);
            wram_port(&mut bus, 0x0800);
            run(&mut bus, params);
            assert_eq!(bus.wram_port, 0x0800, "params {params:02X}");
            assert!(bus.arena.region(Region::Wram)[0x0800..0x0810].iter().all(|&v| v == 0x55));
            let to = if params & 0x80 == 0 { 0xAA } else { 0x00 };
            assert!(bus.arena.region(Region::Wram)[0x1000..0x1010].iter().all(|&v| v == to), "params {params:02X}");
        }
    }

    /// Idle cycles until `done`.
    fn idle_until(bus: &mut SysBus, done: impl Fn(&SysBus) -> bool) {
        let mut n = 0;
        while !done(bus) {
            bus.idle();
            n += 1;
            assert!(n < 1_000_000, "never");
        }
    }

    /// A console with NMI enabled at master cycle `h` of the first vblank line (of the line
    /// before if negative).
    fn at_vblank(h: i64) -> SysBus {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.write(0x4200, 0x80);
        idle_until(&mut bus, |b| b.v == 224 && b.hcycle() > REFRESH_AT);
        let start = bus.clock + bus.line_cycles - bus.hcycle();
        bus.tick(start.checked_add_signed(h).unwrap() - bus.clock);
        assert_eq!(bus.clock as i64 - start as i64, h);
        bus
    }

    #[test]
    fn vblank_sets_the_nmi_flag_and_requests_an_nmi_if_enabled() {
        let (flag, line) = (NMI_AT as i64, (NMI_AT + NMI_DELAY) as i64);
        let mut bus = at_vblank(flag - 2);
        assert!(!bus.io.nmi_flag);
        bus.tick(2);
        assert!(bus.io.nmi_flag);
        // The NMI line goes active later: a cycle that starts before polls no NMI.
        bus.tick(NMI_DELAY - 2);
        bus.idle();
        assert_eq!(bus.interrupt(), None);
        bus.idle();
        assert_eq!(bus.interrupt(), Some(Interrupt::Nmi));
        assert_eq!(bus.interrupt(), None, "taken");
        let mut bus = at_vblank(line);
        bus.idle();
        assert_eq!(bus.interrupt(), Some(Interrupt::Nmi));
        assert_eq!(bus.read(0x4210) & 0x8F, 0x80 | CPU_VERSION);
        assert_eq!(bus.read(0x4210) & 0x80, 0, "reading clears it");
        // A read in between does not clear it (a fast read is 2 master cycles into its cycle).
        for (read, cleared) in [(flag, false), (line - 2, false), (line, true)] {
            let mut bus = at_vblank(read - 2);
            assert_eq!(bus.read(0x4210) & 0x80, 0x80, "read at {read}");
            assert_eq!(bus.read(0x4210) & 0x80, if cleared { 0 } else { 0x80 }, "after a read at {read}");
        }
        // Disabling NMI keeps it from coming up to the line's master cycle (a write is at the
        // end of its cycle).
        for (write, nmi) in [(line - 2, None), (line, Some(Interrupt::Nmi))] {
            let mut bus = at_vblank(write - 6);
            bus.write(0x4200, 0);
            bus.idle();
            assert_eq!(bus.interrupt(), nmi, "write at {write}");
        }
        // Enabling it in between requests none sooner than the line.
        let mut bus = at_vblank(line - 2 - 12);
        bus.write(0x4200, 0);
        bus.write(0x4200, 0x80);
        assert!(bus.io.nmi_flag);
        bus.idle();
        assert_eq!(bus.interrupt(), None);
        bus.idle();
        assert_eq!(bus.interrupt(), Some(Interrupt::Nmi));
        // Enabling it later, while the flag is set, requests one as late after.
        let mut bus = at_vblank(-6);
        bus.write(0x4200, 0);
        bus.idle();
        assert!(bus.io.nmi_flag);
        bus.write(0x4200, 0x80);
        bus.idle();
        assert_eq!(bus.interrupt(), None);
        bus.idle();
        assert_eq!(bus.interrupt(), Some(Interrupt::Nmi));
        // Not once the flag is read.
        let mut bus = at_vblank(-6);
        bus.write(0x4200, 0);
        bus.idle();
        bus.read(0x4210);
        bus.write(0x4200, 0x80);
        idle_until(&mut bus, |b| b.v == 230);
        assert_eq!(bus.interrupt(), None);
    }

    /// A console with the timer enabled at HTIME 100 on every line, at master cycle `h` of
    /// line 10.
    fn at_htime(h: u64) -> SysBus {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // Past the line's match and its refresh.
        idle_until(&mut bus, |b| b.v == 9 && b.hcycle() > REFRESH_AT + REFRESH_CYCLES);
        bus.write(0x4207, 100);
        bus.write(0x4200, 0x10);
        let start = bus.clock + bus.line_cycles - bus.hcycle();
        bus.tick(start + h - bus.clock);
        assert_eq!((bus.v, bus.hcycle()), (10, h));
        bus
    }

    #[test]
    fn the_timer_flag_reads_set_ten_cycles_after_the_match_and_the_irq_comes_four_later() {
        // HTIME 100: dot 101 is master cycle 404.
        let flag = 404 + IRQ_DELAY;
        let line = flag + IRQ_LINE_DELAY;
        // A read before the IRQ line's master cycle reads the flag set and leaves it so (a
        // fast read is 2 master cycles into its cycle).
        for (read, set, cleared) in
            [(flag - 2, false, false), (flag, true, false), (line - 2, true, false), (line, true, true)]
        {
            let mut bus = at_htime(read - 2);
            assert_eq!(bus.read(0x4211) & 0x80 != 0, set, "read at {read}");
            if set {
                assert_eq!(bus.read(0x4211) & 0x80 == 0, cleared, "after a read at {read}");
            }
        }
        // The processor sees the IRQ from the line's master cycle: a cycle that starts before
        // polls none.
        let mut bus = at_htime(line - 2);
        bus.idle();
        assert_eq!(bus.interrupt(), None);
        bus.idle();
        assert_eq!(bus.interrupt(), Some(Interrupt::Irq));
        // Disabling the timer keeps the IRQ off up to the master cycle at which its flag reads
        // set (a write is at the end of its cycle), but not after.
        for (write, irq) in [(flag, false), (flag + 2, true)] {
            let mut bus = at_htime(write - 6);
            bus.write(0x4200, 0);
            idle_until(&mut bus, |b| b.hcycle() > line + 6);
            assert_eq!(bus.interrupt().is_some(), irq, "disabled at {write}");
        }
        let mut bus = at_htime(line);
        assert!(bus.io.irq_flag);
        bus.read(0x4211);
        assert!(!bus.io.irq_flag, "reading acknowledges it");
        idle_until(&mut bus, |b| b.io.irq_flag);
        assert_eq!(bus.v, 11, "every line");
        // Disabling the timer acknowledges it.
        bus.write(0x4200, 0);
        assert!(!bus.io.irq_flag);
        // VTIME 200 alone: once a frame, at the start of the line.
        bus.write(0x4209, 200);
        bus.write(0x4200, 0x20);
        idle_until(&mut bus, |b| b.io.irq_flag);
        assert_eq!(bus.v, 200);
        assert!((line - 404..line - 404 + 6).contains(&bus.hcycle()), "{}", bus.hcycle());
    }

    /// CLC fetched from $217F, a port of the S-SMP that reads $18, as the IRQ line goes
    /// active: CLC's second cycle reads WMDATA after it, which the IRQ's first cycle reads
    /// again. Run from WRAM, the read takes WRAM's time. With the line active after that
    /// cycle's start, it is an internal one.
    #[test]
    fn an_irq_after_an_instruction_of_a_byte_and_two_cycles_has_it_read_the_next() {
        let line = 404 + IRQ_DELAY + IRQ_LINE_DELAY;
        for (pc, fetch, next) in [(0x217F, FAST, FAST), (0x0100, SLOW, SLOW)] {
            for irq in [true, false] {
                let mut bus = at_htime(line - fetch - if irq { 0 } else { 2 });
                bus.apu.mem.to_cpu[3] = 0x18;
                bus.arena.region_mut(Region::Wram)[0x0100] = 0x18;
                let mut cpu = cpu::Cpu { e: false, p: 0, pc, ..cpu::Cpu::default() };
                let start = bus.clock;
                cpu.step(&mut bus);
                let at = format!("CLC at ${pc:04X} with the IRQ {}", if irq { "in time" } else { "late" });
                assert_eq!(bus.clock - start, fetch + if irq { next } else { FAST }, "{at}");
                assert_eq!(cpu.pending, irq.then_some(Interrupt::Irq), "{at}");
                assert_eq!(bus.wram_port, u32::from(irq && pc == 0x217F), "{at}");
                if irq {
                    cpu.step(&mut bus);
                    assert_eq!(cpu.pc, 0xEFEE, "{at}: in the handler");
                    assert_eq!(bus.wram_port, u32::from(pc == 0x217F) * 2, "{at}");
                }
            }
        }
    }

    #[test]
    fn htime_339_matches_in_no_last_line_of_a_frame() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.write(0x4207, 0x53);
        bus.write(0x4208, 1);
        // The IRQ of a match at HTIME 339 comes in the next line.
        for (vtime, fires) in [(260, true), (261, false)] {
            idle_until(&mut bus, |b| b.v == 100);
            bus.write(0x4209, vtime as u8);
            bus.write(0x420A, (vtime >> 8) as u8);
            bus.write(0x4200, 0x30);
            idle_until(&mut bus, |b| b.v == 1);
            assert_eq!(bus.read(0x4211) & 0x80 != 0, fires, "V {vtime}");
            bus.write(0x4200, 0);
        }
        // HTIME 339 alone: in every line but the last.
        idle_until(&mut bus, |b| b.v == 100);
        bus.write(0x4200, 0x10);
        let mut lines = std::collections::BTreeSet::new();
        // A frame from line 101.
        idle_until(&mut bus, |b| b.v == 101);
        let mut wrapped = false;
        while !(wrapped && bus.v == 101) {
            wrapped |= bus.v == 0;
            if bus.read(0x4211) & 0x80 != 0 {
                lines.insert(bus.v);
            }
        }
        assert_eq!(lines.len(), 261, "{lines:?}");
        assert!(!lines.contains(&0), "none from line 261");
    }

    #[test]
    fn vtime_alone_interrupts_as_its_match_starts() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.write(0x4209, 20);
        bus.write(0x4200, 0x20);
        idle_until(&mut bus, |b| b.io.irq_flag);
        assert_eq!(bus.v, 20);
        bus.read(0x4211);
        // Later in the line: the same VTIME again, HTIME, or the same mode again, leaves the
        // match as it was.
        idle_until(&mut bus, |b| b.hcycle() > 400);
        bus.write(0x4209, 20);
        bus.write(0x420A, 0);
        bus.write(0x4207, 7);
        bus.write(0x4200, 0x21);
        for _ in 0..20 {
            bus.idle();
        }
        assert!(!bus.io.irq_flag, "matched already");
        // Turned off and on again, or set to the line from another, the timer matches anew.
        bus.write(0x4200, 0);
        bus.write(0x4200, 0x20);
        idle_until(&mut bus, |b| b.io.irq_flag);
        assert_eq!(bus.v, 20);
        bus.read(0x4211);
        bus.write(0x4209, 21);
        bus.write(0x4209, 20);
        idle_until(&mut bus, |b| b.io.irq_flag);
        assert_eq!(bus.v, 20);
    }

    #[test]
    fn products_and_quotients_appear_bit_by_bit() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.write(0x4202, 0x81);
        bus.write(0x4203, 0x02);
        for _ in 0..8 {
            bus.idle();
        }
        assert_eq!((bus.read(0x4216), bus.read(0x4217)), (0x02, 0x01));
        for (reg, v) in [(0x4204, 0x10), (0x4205, 0x27), (0x4206, 100)] {
            bus.write(reg, v);
        }
        // Read 4 cycles in: not done.
        let early = bus.read(0x4214);
        for _ in 0..16 {
            bus.idle();
        }
        let q = u16::from_le_bytes([bus.read(0x4214), bus.read(0x4215)]);
        assert_eq!(q, 10_000 / 100);
        assert_ne!(u16::from(early), q);
    }

    #[test]
    fn the_controllers_are_read_at_vblank_and_by_hand() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        bus.pads = [crate::io::buttons::A | crate::io::buttons::START, crate::io::buttons::L];
        bus.write(0x4200, 0x01);
        idle_until(&mut bus, |b| b.io.joy_busy);
        assert_eq!(bus.read(0x4212) & 1, 1);
        idle_until(&mut bus, |b| !b.io.joy_busy);
        assert_eq!([bus.read(0x4218), bus.read(0x4219), bus.read(0x421A)], [0x80, 0x10, 0x20]);
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);
        let bits: Vec<u8> = (0..12).map(|_| bus.read(0x4016) & 1).collect();
        assert_eq!(bits, [0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0]);
    }

    /// Point the WRAM port at `addr`.
    fn wram_port(bus: &mut SysBus, addr: u32) {
        for (i, reg) in [0x2181, 0x2182, 0x2183].into_iter().enumerate() {
            bus.write(reg, (addr >> (8 * i)) as u8);
        }
    }

    /// DMA and HDMA give a register of the B-bus, not a bank: a watch sees it in bank $00.
    #[test]
    fn dma_s_and_hdma_s_accesses_to_the_b_bus_are_watched() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        let mut w = BusWatch::default();
        w.add(0x00_2121, 0x00_2121, false, true);
        w.add(0x00_2180, 0x00_2180, true, false);
        bus.set_watch(Some(w)).unwrap();
        let take = |bus: &mut SysBus| bus.watch.as_mut().unwrap().hit.take().map(|h| (h.addr, h.value, h.write));
        // Channel 0 between $70:0100, or $70:0200 from the B-bus, and $21`port`.
        let channel_0 = |bus: &mut SysBus, params: u8, port: u8| {
            let high = if params & 0x80 != 0 { 0x02 } else { 0x01 };
            for (reg, v) in [(0x4300, params), (0x4301, port), (0x4302, 0x00), (0x4303, high), (0x4304, 0x70)] {
                bus.write(reg, v);
            }
        };
        let dma_of_a_byte = |bus: &mut SysBus| {
            for (reg, v) in [(0x4305, 1), (0x4306, 0), (0x420B, 0x01)] {
                bus.write(reg, v);
            }
            bus.idle();
            bus.idle();
        };
        // For HDMA: a line with a byte, then the end.
        for (i, v) in [0x81, 0x5A, 0x00].into_iter().enumerate() {
            bus.write(0x70_0100 + i as u32, v);
        }
        channel_0(&mut bus, 0x00, 0x21);
        dma_of_a_byte(&mut bus);
        assert_eq!(take(&mut bus), Some((0x00_2121, 0x81, true)));
        bus.write(0x7E_1000, 0x66);
        wram_port(&mut bus, 0x1000);
        channel_0(&mut bus, 0x80, 0x80);
        dma_of_a_byte(&mut bus);
        assert_eq!(take(&mut bus), Some((0x00_2180, 0x66, false)));
        channel_0(&mut bus, 0x00, 0x21);
        idle_until(&mut bus, |b| b.v == 225);
        bus.write(0x420C, 0x01);
        idle_until(&mut bus, |b| b.v == 10);
        let hit = bus.watch.as_mut().unwrap().hit.take().unwrap();
        assert_eq!((hit.addr, hit.value, hit.write, hit.v), (0x00_2121, 0x5A, true, 0));
        assert!(hit.h > 1024, "in the horizontal blank: {}", hit.h);
    }

    #[test]
    fn dma_moves_bytes_while_the_processor_waits() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        wram_port(&mut bus, 0x1000);
        // Channel 2: 300 bytes of ROM from $01:8010 to $2180, one register.
        for (reg, v) in [(0x4320, 0x00), (0x4321, 0x80), (0x4322, 0x10), (0x4323, 0x80), (0x4324, 0x01)] {
            bus.write(reg, v);
        }
        bus.write(0x4325, 300u16 as u8);
        bus.write(0x4326, (300u16 >> 8) as u8);
        bus.write(0x420B, 0x04);
        // The cycle after the write runs first, with nothing moved.
        let before = bus.clock;
        bus.idle();
        assert_eq!((bus.clock - before, bus.dma_pending, bus.dma_due()), (FAST, 0x04, true));
        let before = bus.clock;
        bus.idle();
        let took = bus.clock - before;
        // 8 a byte, 8 + 8 of overhead, up to 8 to align and a cycle of 6 to resume, and the
        // DRAM refreshes of the two lines it takes.
        assert!((300 * 8 + 16 + 6..=300 * 8 + 16 + 7 + 12 + 2 * 40).contains(&took), "{took}");
        let wram = bus.arena.region(Region::Wram);
        // ROM byte i of the image is i's low byte: $01:8010 is offset $8010.
        assert!((0..300).all(|i| wram[0x1000 + i] == (0x10 + i) as u8));
        assert_eq!(bus.read(0x4325), 0, "the count runs down to 0");
        assert_eq!(bus.read(0x420B), 0);
    }

    /// The cycle that follows a write of $420B runs before the DMA, and polls the interrupts
    /// as they stand before the DMA's time passes; the one after it starts the DMA, and polls
    /// before it too, so that the IRQ that comes up during the DMA is seen by the third.
    #[test]
    fn dma_starts_at_the_second_cycle_after_the_write_and_is_polled_for_interrupts_after_it() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        wram_port(&mut bus, 0x1000);
        for (reg, v) in [(0x4320, 0x00), (0x4321, 0x80), (0x4322, 0x10), (0x4323, 0x80), (0x4324, 0x01)] {
            bus.write(reg, v);
        }
        bus.write(0x4325, 300u16 as u8);
        bus.write(0x4326, (300u16 >> 8) as u8);
        // The timer's IRQ at dot 101 of every line, the last one acknowledged: the next comes
        // in the line after this, in the DMA's time.
        bus.write(0x4207, 100);
        bus.write(0x4200, 0x10);
        idle_until(&mut bus, |b| b.io.irq_flag);
        bus.read(0x4211);
        bus.write(0x420B, 0x04);
        bus.idle();
        assert!(bus.dma_due() && !bus.io.irq_flag);
        assert!(bus.interrupt().is_none());
        // This cycle polls before the DMA, which runs 300 bytes through the line's end.
        bus.idle();
        assert!(!bus.dma_due() && bus.io.irq_flag, "the IRQ came up in the DMA");
        assert!(bus.interrupt().is_none(), "polled before it did");
        bus.idle();
        assert!(matches!(bus.interrupt(), Some(Interrupt::Irq)));
    }

    /// A state saved between a write of $420B and the cycle that follows restores to a bus
    /// that goes on as the saved: the cycle after the write first, then the DMA.
    #[test]
    fn a_state_saved_while_dma_waits_for_its_cycle_goes_on_with_the_wait() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        wram_port(&mut bus, 0x1000);
        for (reg, v) in [(0x4320, 0x00), (0x4321, 0x80), (0x4322, 0x10), (0x4323, 0x80), (0x4324, 0x01)] {
            bus.write(reg, v);
        }
        bus.write(0x4325, 100);
        bus.write(0x4326, 0);
        bus.write(0x420B, 0x04);
        let state = bus.state();
        assert!(state.dma_wait && state.edge_due && state.dma_pending == 0x04);
        let mut other = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        other.arena.region_mut(Region::Wram).copy_from_slice(bus.arena.region(Region::Wram));
        other.restore(state);
        for b in [&mut bus, &mut other] {
            b.idle();
            assert!(b.dma_due() && b.dma_pending == 0x04, "the cycle after the write comes first");
            b.idle();
            assert!(!b.dma_due() && b.dma_pending == 0);
        }
        assert_eq!(bus.clock, other.clock);
        assert!(bus.arena.region(Region::Wram) == other.arena.region(Region::Wram));
    }

    /// [`cart`] with an SA-1, whose code at $C000 waits for I-RAM's first byte to change, its
    /// timer matching on every line if `timer`: up to its next match, the SA-1 is quiet.
    fn sa1_cart(timer: bool) -> Cartridge {
        let mut image = cart().rom;
        image[0x7FD6] = 0x34;
        let tmc = u8::from(timer);
        let code = [
            0x78, 0x18, 0xFB, // SEI; CLC; XCE
            0xC2, 0x30, 0xA2, 0xFF, 0x07, 0x9A, // REP #$30; LDX #$07FF; TXS
            0xE2, 0x20, // SEP #$20
            0xA9, 100, 0x8D, 0x12, 0x22, // LDA #100; STA $2212 (HCNT)
            0xA9, tmc, 0x8D, 0x10, 0x22, // LDA #tmc; STA $2210 (TMC: H)
            0xAD, 0x00, 0x30, // wait: LDA $3000
            0xF0, 0xFB, // BEQ wait
            0xDB, // STP
        ];
        image[0x4000..0x4000 + code.len()].copy_from_slice(&code);
        let cart = Cartridge::from_bytes(&image).unwrap();
        assert_eq!(cart.header.map, MapMode::Sa1);
        cart
    }

    /// [`cart`] with a Cx4 in place of its SRAM.
    fn cx4_cart() -> Cartridge {
        let mut image = cart().rom;
        (image[0x7FD6], image[0x7FBF]) = (0xF3, 0x10);
        let cart = Cartridge::from_bytes(&image).unwrap();
        assert_eq!(cart.header.map, MapMode::Cx4);
        cart
    }

    /// The bus after general DMA of `count` bytes (0 for 65536) on `cart`, from A-bus address
    /// `from` to `port` (the pattern and the B-bus register), through lines of forced blank, with
    /// HDMA on channel 1 to $2126 in between. With `watched`, a watch on an address the transfer
    /// does not reach has each byte go as [`SysBus::transfer`] moves it. An SA-1 is released and
    /// waits ([`sa1_cart`]); a Cx4 copies 512 bytes of ROM to its RAM as the transfer starts.
    /// WRAM's port is at the last 256 bytes.
    fn after_dma(cart: &Cartridge, from: u32, count: u16, port: [u8; 2], watched: bool) -> SysBus {
        let mut bus = SysBus::new(cart, VideoRegion::Ntsc).unwrap();
        if watched {
            let mut w = BusWatch::default();
            w.add(0x7F_FFFF, 0x7F_FFFF, true, false);
            bus.set_watch(Some(w)).unwrap();
        }
        for (i, v) in bus.arena.region_mut(Region::Sram).iter_mut().enumerate() {
            *v = (i * 7 + 3) as u8;
        }
        if let Some(sa1) = bus.sa1.as_deref_mut() {
            // All but the byte the SA-1 waits for.
            for (i, v) in sa1.iram.iter_mut().enumerate().skip(1) {
                *v = (i * 3 + 2) as u8;
            }
            // Its reset vector $C000, and released.
            for (reg, v) in [(0x2203, 0x00), (0x2204, 0xC0), (0x2200, 0x00)] {
                bus.write(reg, v);
            }
        }
        for (i, v) in bus.arena.region_mut(Region::Wram).iter_mut().enumerate() {
            *v = (i * 5 + 1) as u8;
        }
        // HDMA's table at $7E:F000: four times 16 lines of a byte each, then the end.
        let table: Vec<u8> =
            (0..4).flat_map(|k| std::iter::once(0x90).chain((0..16).map(move |i| k * 16 + i))).collect();
        let at = 0xF000;
        bus.arena.region_mut(Region::Wram)[at..at + table.len()].copy_from_slice(&table);
        bus.arena.region_mut(Region::Wram)[at + table.len()] = 0;
        for (reg, v) in [(0x4310, 0x00), (0x4311, 0x26), (0x4312, 0x00), (0x4313, 0xF0), (0x4314, 0x7E)] {
            bus.write(reg, v);
        }
        idle_until(&mut bus, |b| b.v == 225);
        bus.write(0x420C, 0x02);
        idle_until(&mut bus, |b| b.v == 3);
        // Forced blank, VRAM's address stepping after the high byte from $0100.
        for (reg, v) in [(0x2100, 0x80), (0x2115, 0x80), (0x2116, 0x00), (0x2117, 0x01)] {
            bus.write(reg, v);
        }
        wram_port(&mut bus, 0x1_FF00);
        let [pattern, b] = port;
        for (reg, v) in [(0x4300, pattern), (0x4301, b), (0x4302, from as u8), (0x4303, (from >> 8) as u8)] {
            bus.write(reg, v);
        }
        for (reg, v) in [(0x4304, (from >> 16) as u8), (0x4305, count as u8), (0x4306, (count >> 8) as u8)] {
            bus.write(reg, v);
        }
        if bus.sa1.is_some() {
            // It catches up to wait.
            bus.read(0x00_3000);
            assert!(bus.sa1_quiet_now() > bus.clock, "the SA-1 is quiet");
        }
        if let Some(chip) = bus.cx4.as_deref_mut() {
            for (i, v) in chip.r.ram.iter_mut().enumerate() {
                *v = (i * 11 + i / 256 + 4) as u8;
            }
            // From $01:8003, 512 bytes, to $00:6100, which starts it.
            for (i, v) in [0x03, 0x80, 0x01, 0x00, 0x02, 0x00, 0x61, 0x00].into_iter().enumerate() {
                bus.write(0x00_7F40 + i as u32, v);
            }
            assert!(bus.cx4.as_deref().unwrap().r.activity != Activity::Idle, "the Cx4 is busy");
        }
        bus.write(0x420B, 0x01);
        bus.idle();
        bus.idle();
        bus
    }

    #[test]
    fn dma_to_the_ports_of_memories_moves_its_bytes_as_one_at_a_time() {
        let lorom = cart();
        let mut image = cart().rom;
        // The same board with a GSU, whose RAM goes the slow way.
        image[0x7FD6] = 0x14;
        let superfx = Cartridge::from_bytes(&image).unwrap();
        assert_eq!(superfx.header.map, MapMode::SuperFx);
        // With an SA-1 quiet throughout, and one quiet up to its timer's match on each line.
        let (sa1, timed) = (sa1_cart(false), sa1_cart(true));
        let cx4 = cx4_cart();
        // VRAM's two ports by turns, VRAM's high one, OAM's and CGRAM's.
        let (vram, high, oam, cgram) = ([0x01, 0x18], [0x00, 0x19], [0x00, 0x04], [0x02, 0x22]);
        let wram = [0x00, 0x80];
        for (cart, from, count, port) in [
            (&lorom, 0x7E_1234, 5000, vram),
            (&lorom, 0x01_8010, 3001, vram),
            (&lorom, 0x70_0F00, 6000, high),
            (&lorom, 0x7E_0100, 544, oam),
            (&lorom, 0x7F_0100, 512, cgram),
            // From one address, and from one down across a bank's start.
            (&lorom, 0x7E_1234, 700, [0x09, 0x18]),
            (&lorom, 0x7E_0234, 5000, [0x11, 0x18]),
            (&superfx, 0x70_1234, 5000, [0x11, 0x18]),
            (&superfx, 0x70_0F00, 9000, vram),
            (&superfx, 0x00_7F00, 700, vram),
            (&superfx, 0x71_7FF0, 0, vram),
            (&sa1, 0x40_0F00, 9000, vram),
            (&sa1, 0x40_0000, 0, vram),
            (&timed, 0x40_0F00, 9000, vram),
            (&timed, 0x00_6F80, 3000, high),
            (&sa1, 0x00_3000, 544, oam),
            (&timed, 0x00_3700, 700, cgram),
            // The RAM as the Cx4 writes it and after; its ends, with the open bus between them;
            // from one address and down; and its space in bank $70, which reads 0.
            (&cx4, 0x00_6000, 544, oam),
            (&cx4, 0x80_60F0, 9000, vram),
            (&cx4, 0x3F_7280, 700, [0x09, 0x18]),
            (&cx4, 0x00_7BF0, 5000, [0x11, 0x18]),
            (&cx4, 0x70_6000, 700, cgram),
            // WRAM's port, from all of these, from one address and down; not while the A-bus
            // reaches WRAM: past the end of bank $00, throughout or never; and with the register
            // that follows it.
            (&lorom, 0x01_8010, 5000, wram),
            (&lorom, 0x70_0F00, 3000, [0x02, 0x80]),
            (&lorom, 0x01_8010, 700, [0x08, 0x80]),
            (&superfx, 0x70_1234, 5000, [0x10, 0x80]),
            (&timed, 0x40_0F00, 9000, wram),
            (&timed, 0x00_3700, 700, wram),
            (&cx4, 0x00_6000, 9000, wram),
            (&lorom, 0x00_FE00, 700, wram),
            (&lorom, 0x7E_0100, 700, wram),
            (&lorom, 0x40_8000, 700, wram),
            (&lorom, 0x01_8010, 300, [0x01, 0x80]),
        ] {
            let (quick, slow) = (after_dma(cart, from, count, port, false), after_dma(cart, from, count, port, true));
            let what = format!("from ${from:06X}, {count} bytes to {port:02X?}");
            assert_eq!((quick.clock, quick.mdr, quick.dma[0]), (slow.clock, slow.mdr, slow.dma[0]), "{what}");
            assert!(quick.ppu == slow.ppu, "{what}: the PPU");
            assert_eq!(quick.wram_port, slow.wram_port, "{what}: WRAM's port");
            assert!(quick.arena.region(Region::Wram) == slow.arena.region(Region::Wram), "{what}: WRAM");
            let sa1 = |bus: &SysBus| (bus.sa1_caught_up, bus.sa1.as_deref().map(|sa1| sa1.r.clock));
            assert_eq!(sa1(&quick), sa1(&slow), "{what}: the SA-1");
            assert_eq!(quick.cx4_read_at, slow.cx4_read_at, "{what}: the Cx4's last read");
            assert!(quick.cx4 == slow.cx4, "{what}: the Cx4");
        }
    }

    #[test]
    fn hdma_writes_a_line_s_bytes_in_its_horizontal_blank() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // A table in SRAM (WRAM cannot go to the WRAM port): 2 lines of $11, then 3 lines
        // with a byte each, then the end.
        let table = [0x02, 0x11, 0x83, 0x21, 0x22, 0x23, 0x00];
        for (i, &v) in table.iter().enumerate() {
            bus.write(0x70_0100 + i as u32, v);
        }
        for (reg, v) in [(0x4300, 0x00), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x01), (0x4304, 0x70)] {
            bus.write(reg, v);
        }
        // Enabled in vertical blanking: the tables load as the next frame starts.
        idle_until(&mut bus, |b| b.v == 225);
        bus.write(0x420C, 0x01);
        wram_port(&mut bus, 0x2000);
        idle_until(&mut bus, |b| b.v == 10);
        let wram = bus.arena.region(Region::Wram);
        // Line 0: $11, line 1: nothing (the count was 2 without the repeat bit), lines 2-4:
        // $21-$23, then the table ends.
        let untouched = crate::arena::WRAM_POWER_ON;
        assert_eq!(&wram[0x2000..0x2006], [0x11, 0x21, 0x22, 0x23, untouched, untouched]);
        assert_eq!(bus.wram_port, 0x2004);
    }

    /// Master cycles that channel 0's HDMA takes to load its table, with `params` ($4300) from
    /// `table` at $70:0100, then each of `lines` lines.
    fn hdma_cycles(params: u8, table: &[u8], lines: usize) -> (u64, Vec<u64>) {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        for (i, &v) in table.iter().enumerate() {
            bus.write(0x70_0100 + i as u32, v);
        }
        for (reg, v) in [(0x4300, params), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x01), (0x4304, 0x70)] {
            bus.write(reg, v);
        }
        bus.write(0x4307, 0x70);
        wram_port(&mut bus, 0x2000);
        // At the start of a line, its events far off.
        idle_until(&mut bus, |b| b.v == 100);
        bus.hdma_enable = 0x01;
        let took = |bus: &mut SysBus, run: fn(&mut SysBus)| {
            let (clock, stalled) = (bus.clock, bus.stalled);
            run(bus);
            assert_eq!(stalled, bus.stalled, "nothing else came in between");
            bus.clock - clock
        };
        let init = took(&mut bus, SysBus::hdma_init);
        let lines = (0..lines).map(|_| took(&mut bus, SysBus::hdma_line)).collect();
        (init, lines)
    }

    /// A channel loads a line count in the 8 master cycles that it takes anyway, a transfer and
    /// an indirect address in 8 more a byte.
    #[test]
    fn hdma_loads_a_line_count_in_its_channel_s_cycles() {
        // A byte on line 0, then 2 lines with a byte on the first, then 1 with a byte, then the
        // end: a count loads after lines 0, 2 and 3.
        let table = [0x01, 0x11, 0x02, 0x22, 0x01, 0x33, 0x00];
        let (load, lines) = hdma_cycles(0x00, &table, 4);
        let (o, ch, byte) = (HDMA_OVERHEAD, DMA_CHANNEL, DMA_BYTE);
        assert_eq!(load, o + ch);
        assert_eq!(lines, [o + ch + byte, o + ch + byte, o + ch, o + ch + byte]);
        // The same lines indirect, up to the end: each count's address follows it.
        let table = [0x01, 0x00, 0x02, 0x02, 0x10, 0x02, 0x01, 0x20, 0x02];
        let (load, lines) = hdma_cycles(0x40, &table, 3);
        let address = 2 * byte;
        assert_eq!(load, o + ch + address);
        assert_eq!(lines, [o + ch + byte + address, o + ch + byte, o + ch + address]);
    }

    /// At the end of an indirect table, the last of the channels that HDMA runs on reads only
    /// the address's high byte after the count of 0, and the low byte becomes 0; the others
    /// read both bytes. The loads of the tables as a frame starts do the same.
    #[test]
    fn hdma_reads_a_byte_of_the_last_channel_s_address_after_the_end_of_its_table() {
        // Channels 0 and 1 (as `channels` enables them) on the same table at $70:0100, each
        // writing a byte to the WRAM port from its address in bank $70: the master cycles of
        // the loads and of the first line, and each channel's table and address after each.
        let run = |table: &[u8], channels: u8| {
            let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
            for (i, &v) in table.iter().enumerate() {
                bus.write(0x70_0100 + i as u32, v);
            }
            for ch in [0x4300, 0x4310] {
                for (reg, v) in [(0, 0x40), (1, 0x80), (2, 0x00), (3, 0x01), (4, 0x70), (7, 0x70)] {
                    bus.write(ch + reg, v);
                }
            }
            wram_port(&mut bus, 0x2000);
            idle_until(&mut bus, |b| b.v == 100);
            bus.hdma_enable = channels;
            let stalled = bus.stalled;
            let took = |bus: &mut SysBus, run: fn(&mut SysBus)| {
                let clock = bus.clock;
                run(bus);
                (bus.clock - clock, [0, 1].map(|ch| (bus.dma[ch].table, bus.dma[ch].count)))
            };
            let loads = took(&mut bus, SysBus::hdma_init);
            let line = took(&mut bus, SysBus::hdma_line);
            assert_eq!(stalled, bus.stalled, "nothing else came in between");
            (loads, line)
        };
        let (o, ch, byte) = (HDMA_OVERHEAD, DMA_CHANNEL, DMA_BYTE);
        // A line, then the end, followed by $AA and $BB.
        let table = [0x01, 0x00, 0x02, 0x00, 0xAA, 0xBB];
        let ((loads, _), (line, after)) = run(&table, 0x03);
        assert_eq!(loads, o + 2 * (ch + 2 * byte));
        assert_eq!(after, [(0x106, 0xBBAA), (0x105, 0xAA00)]);
        assert_eq!(line, o + 2 * (ch + byte) + 3 * byte);
        let ((_, _), (line, after)) = run(&table, 0x01);
        assert_eq!(after[0], (0x105, 0xAA00));
        assert_eq!(line, o + ch + byte + byte);
        // The end at once: the loads as the frame starts read it.
        let table = [0x00, 0xAA, 0xBB];
        let ((loads, after), (line, _)) = run(&table, 0x03);
        assert_eq!(after, [(0x103, 0xBBAA), (0x102, 0xAA00)]);
        assert_eq!(loads, o + 2 * ch + 3 * byte);
        assert_eq!(line, 0, "the tables have ended");
        let ((loads, after), _) = run(&table, 0x01);
        assert_eq!(after[0], (0x102, 0xAA00));
        assert_eq!(loads, o + ch + byte);
    }

    /// The HDMA channels load their tables at dot 6 of line 0: the first of the processor's
    /// cycles that starts from then on waits for the loads, which take the overhead of a line's
    /// HDMA from a tick of DMA's clock, and goes on at a cycle of its own clock after them.
    #[test]
    fn hdma_loads_its_tables_at_dot_6_of_line_0() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // Channel 0, direct, from a table at $70:0100.
        bus.write(0x70_0100, 0x01);
        for (reg, v) in [(0x4300, 0x00), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x01), (0x4304, 0x70)] {
            bus.write(reg, v);
        }
        idle_until(&mut bus, |b| b.v == 225);
        bus.write(0x420C, 0x01);
        idle_until(&mut bus, |b| b.v == 0);
        // Idle cycles of 6 master cycles, up to the one that waits; dot 6 is master cycle 24.
        let dot_6 = 24;
        loop {
            let (h, clock, stalled) = (bus.hcycle(), bus.clock, bus.stalled);
            bus.idle();
            if bus.stalled == stalled {
                assert!(h < dot_6, "no wait from master cycle {h}");
                assert_eq!(bus.dma[0].table, 0xFFFF, "not loaded");
                continue;
            }
            assert!((dot_6..dot_6 + FAST).contains(&h), "a wait from master cycle {h}");
            assert_eq!((bus.dma[0].table, bus.dma[0].line_counter), (0x0101, 0x01), "loaded");
            let took = to_dma_clock(clock) + HDMA_OVERHEAD + DMA_CHANNEL;
            assert_eq!(bus.stalled - stalled, took + FAST - took % FAST);
            break;
        }
    }

    /// The HDMA of a line does the transfers of all its channels before their 8 master cycles
    /// each: one that latches the counters by reading $2137 does so after the overhead and the
    /// transfers of the channels before it.
    #[test]
    fn hdma_does_the_transfers_of_a_line_before_the_channels_cycles() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // Channel 0 writes a byte to the WRAM port on each line, from SRAM; channel 1 reads
        // $2137 on each line, into SRAM.
        for (i, &v) in [0x81, 0x11, 0x81, 0x22, 0x00].iter().enumerate() {
            bus.write(0x70_0100 + i as u32, v);
        }
        for (i, &v) in [0x81, 0x00, 0x00].iter().enumerate() {
            bus.write(0x70_0200 + i as u32, v);
        }
        for (reg, v) in [(0x4300, 0x00), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x01), (0x4304, 0x70)] {
            bus.write(reg, v);
        }
        for (reg, v) in [(0x4310, 0x80), (0x4311, 0x37), (0x4312, 0x00), (0x4313, 0x02), (0x4314, 0x70)] {
            bus.write(reg, v);
        }
        wram_port(&mut bus, 0x2000);
        idle_until(&mut bus, |b| b.v == 100);
        bus.hdma_enable = 0x03;
        bus.hdma_init();
        let start = bus.hcycle();
        bus.hdma_line();
        let read = start + HDMA_OVERHEAD + DMA_BYTE + DMA_BYTE / 2;
        assert_eq!(bus.ppu.latched_h, Ppu::dot(read, bus.line_cycles));
    }

    /// The HDMA of a line, due at its horizontal blanking, lets the first of the processor's
    /// cycles from then on run and stops it at the second; a state saved in between goes on
    /// so.
    #[test]
    fn hdma_of_a_line_stops_the_processor_at_its_second_cycle_from_the_horizontal_blanking() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        for (i, &v) in [0x81, 0x11, 0x81, 0x22, 0x81, 0x33, 0x00].iter().enumerate() {
            bus.write(0x70_0100 + i as u32, v);
        }
        for (reg, v) in [(0x4300, 0x00), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x01), (0x4304, 0x70)] {
            bus.write(reg, v);
        }
        wram_port(&mut bus, 0x2000);
        idle_until(&mut bus, |b| b.v == 225);
        bus.write(0x420C, 0x01);
        idle_until(&mut bus, |b| b.v == 1);
        idle_until(&mut bus, |b| b.dma_due());
        assert!(bus.hcycle() >= HDMA_AT && bus.hcycle() < HDMA_AT + FAST);
        let state = bus.state();
        assert!(state.hdma_wait && state.hdma_line_due);
        let mut other = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        for region in [Region::Wram, Region::Sram] {
            other.arena.region_mut(region).copy_from_slice(bus.arena.region(region));
        }
        other.restore(state);
        for b in [&mut bus, &mut other] {
            let before = b.clock;
            b.idle();
            assert_eq!((b.clock - before, b.hdma_line_due), (FAST, true), "the first cycle runs");
            let before = b.clock;
            b.idle();
            assert!(!b.hdma_line_due && b.clock - before > FAST, "the HDMA stops the second");
        }
        assert_eq!((bus.clock, bus.wram_port), (other.clock, other.wram_port));
    }

    /// What the HDMA of a line reaches, kept from line to line, is found anew when it changes:
    /// whether compiled code may run an instruction that it comes in, and the writes that this
    /// may not do.
    #[test]
    fn what_hdma_reaches_is_found_anew_when_it_changes() {
        // An instruction of 40 master cycles that starts as the HDMA of a line is about to come.
        let through = |bus: &mut SysBus| {
            idle_until(bus, |b| (HDMA_AT - 2 * FAST..HDMA_AT).contains(&b.hcycle()));
            assert!(!bus.pass_events(40));
            let found = bus.pass_hdma(40);
            idle_until(bus, |b| b.hcycle() < HDMA_AT / 2);
            found
        };
        let set = |bus: &mut SysBus, regs: &[(u32, u8)]| regs.iter().for_each(|&(reg, v)| bus.write(reg, v));
        let any = WRITES | WRITES_LOW;
        type Change<'a> = (&'a str, &'a dyn Fn(&mut SysBus), Option<u64>);
        let changes: [Change; 8] = [
            ("nothing", &|_| {}, Some(WRITES)),
            ("the table, in low WRAM", &|b| set(b, &[(0x4309, 0x10)]), Some(any)),
            ("the port, WRAM's", &|b| set(b, &[(0x4301, 0x80)]), None),
            ("the table, in the registers", &|b| set(b, &[(0x4304, 0x00)]), None),
            ("the same with HDMA off", &|b| set(b, &[(0x420C, 0), (0x4304, 0x00), (0x420C, 1)]), None),
            (
                "a watch of the table",
                &|b| {
                    let mut watch = BusWatch::default();
                    watch.add(0x7E_4000, 0x7E_40FF, true, false);
                    b.set_watch(Some(watch)).unwrap();
                },
                None,
            ),
            (
                "a state",
                &|b| {
                    let mut state = b.state();
                    state.dma[0].a_bank = 0x00;
                    b.restore(state);
                },
                None,
            ),
            (
                // Until the HDMA of the line takes the channel: its address goes down to WRAM.
                "general DMA of a channel with indirect HDMA",
                &|b| {
                    set(b, &[(0x4300, 0x40), (0x4305, 0x08), (0x4306, 0x20), (0x4307, 0x00)]);
                    assert_eq!(through(b), None, "data in the registers");
                    set(b, &[(0x420B, 1)]);
                },
                Some(any),
            ),
        ];
        // Channel 0 writes a byte to COLDATA in each line, from a table in WRAM of $FF.
        let running = || {
            let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
            bus.arena.region_mut(Region::Wram)[..0x5000].fill(0xFF);
            set(&mut bus, &[(0x4300, 0x00), (0x4301, 0x32), (0x4302, 0x00), (0x4303, 0x40), (0x4304, 0x7E)]);
            idle_until(&mut bus, |b| b.v == 225);
            set(&mut bus, &[(0x420C, 0x01)]);
            idle_until(&mut bus, |b| b.v == 10);
            assert_eq!(through(&mut bus), Some(WRITES));
            bus
        };
        for (what, change, expected) in changes {
            let mut bus = running();
            change(&mut bus);
            assert_eq!(through(&mut bus), expected, "{what}");
        }
        // A table that runs on from WRAM into the registers.
        let mut bus = running();
        set(&mut bus, &[(0x4304, 0x00), (0x4308, 0xF0), (0x4309, 0x1F)]);
        let lines: Vec<bool> = (0..20).map(|_| through(&mut bus).is_some()).collect();
        assert_eq!(lines.iter().position(|&found| !found), Some(12), "$1FFC and the 4 bytes after it: {lines:?}");
        assert!(lines[12..].iter().all(|&found| !found));
    }

    #[test]
    fn what_hdma_reaches_is_found_anew_as_banks_are_switched_and_mapped() {
        let mut image = cart().rom;
        (image[0x7FD5], image[0x7FD6]) = (0x32, 0x43);
        let cart = Cartridge::from_bytes(&image).unwrap();
        assert_eq!(cart.header.map, MapMode::Sdd1);
        let mut bus = SysBus::new(&cart, VideoRegion::Ntsc).unwrap();
        // Channel 0's table is in bank $E0, and it writes to COLDATA.
        for (reg, v) in [(0x4300, 0x00), (0x4301, 0x32), (0x4302, 0x00), (0x4303, 0x10), (0x4304, 0xE0)] {
            bus.write(reg, v);
        }
        let in_memory = |bus: &mut SysBus| bus.hdma_reach(1).most != u64::MAX;
        assert!(in_memory(&mut bus));
        bus.write(0x4806, 4);
        assert!(!in_memory(&mut bus), "yet to be mapped");
        bus.write(0x4806, 2);
        assert!(in_memory(&mut bus), "the bank is back");
        bus.write(0x4806, 4);
        assert!(!in_memory(&mut bus));
        bus.map_rom().unwrap();
        assert!(in_memory(&mut bus), "the ROM, smaller than a bank's block, shows there again");
        assert_eq!(bus.map_generation, 0);
    }

    /// HDMA that comes in the middle of general DMA takes 8 master cycles more than it does
    /// when it stops the processor.
    #[test]
    fn hdma_in_the_middle_of_general_dma_takes_8_master_cycles_more() {
        let took = |hdma: bool| {
            let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
            // Channel 0's HDMA writes a byte to the WRAM port; channel 2's DMA 16 bytes of ROM.
            for (i, &v) in [0x81, 0x11, 0x81, 0x22, 0x00].iter().enumerate() {
                bus.write(0x70_0100 + i as u32, v);
            }
            for (reg, v) in [(0x4300, 0x00), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x01), (0x4304, 0x70)] {
                bus.write(reg, v);
            }
            for (reg, v) in [(0x4320, 0x00), (0x4321, 0x80), (0x4322, 0x00), (0x4323, 0x80), (0x4324, 0x01)] {
                bus.write(reg, v);
            }
            bus.write(0x4325, 16);
            bus.write(0x4326, 0);
            wram_port(&mut bus, 0x2000);
            idle_until(&mut bus, |b| b.v == 100);
            bus.hdma_enable = 0x01;
            bus.hdma_init();
            bus.hdma_line_due = hdma;
            let line = if hdma { bus.hdma_line_cycles().unwrap() } else { 0 };
            let (clock, stalled) = (bus.clock, bus.stalled);
            // As $420B leaves it for [`SysBus::edge`].
            bus.dma_pending = 1 << 2;
            bus.run_dma(2);
            assert!(!bus.hdma_line_due);
            (bus.clock - clock - (bus.stalled - stalled), line)
        };
        let ((with, line), (without, _)) = (took(true), took(false));
        assert!(line > 0);
        assert_eq!(with - without, line + HDMA_IN_DMA);
    }

    /// HDMA that comes in the middle of general DMA takes the channels it runs on: the DMA of
    /// the channel that is moving its bytes ends where it is, and that of a channel waiting
    /// for its turn does not start. The loads of the tables as a frame starts take them too.
    #[test]
    fn hdma_ends_the_general_dma_of_the_channels_it_takes() {
        // Channels 0 and 1: general DMA of 128 bytes from $70:0000, which holds 1, 2, 3...,
        // to the WRAM port, started at master cycle `h` of line `v`, and HDMA from the same
        // registers.
        let run = |v: u16, h: u64| {
            let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
            for i in 0..0x80u32 {
                bus.write(0x70_0000 + i, i as u8 + 1);
            }
            for ch in [0x4300, 0x4310] {
                for (reg, v) in [(0, 0x00), (1, 0x80), (2, 0x00), (3, 0x00), (4, 0x70), (5, 0x80), (6, 0x00)] {
                    bus.write(ch + reg, v);
                }
            }
            wram_port(&mut bus, 0x1000);
            idle_until(&mut bus, |b| b.v == 225);
            bus.write(0x420C, 0x03);
            idle_until(&mut bus, |b| b.v == v && b.clock - b.line_start >= h);
            bus.write(0x420B, 0x03);
            bus.idle();
            bus.idle();
            assert_eq!(bus.dma_pending, 0, "the DMA ran");
            (bus.dma[0], bus.dma[1])
        };
        // The HDMA of line 0 comes as channel 0's DMA is moving its bytes: channel 0 stops
        // with the rest of its count; channel 1 keeps all of it. Each channel's HDMA wrote a
        // line's byte, then loaded its next line count, 3.
        let (c0, c1) = run(0, 400);
        assert!((1..0x80).contains(&c0.count), "{:#X}", c0.count);
        assert_eq!(c0.a_addr, 0x80 - c0.count);
        assert_eq!((c1.a_addr, c1.count), (0, 0x80));
        assert_eq!((c0.table, c0.line_counter, c1.table, c1.line_counter), (3, 3, 3, 3));
        // The loads as the frame starts, as channel 0's DMA of the last line goes into it:
        // channel 0's table starts where its DMA stopped, with the byte there as its count.
        let (c0, c1) = run(261, 800);
        assert!((1..0x80).contains(&c0.count), "{:#X}", c0.count);
        assert_eq!(c0.a_addr, 0x80 - c0.count);
        assert_eq!((c0.table, c0.line_counter), (c0.a_addr + 1, c0.a_addr as u8 + 1));
        assert_eq!((c1.a_addr, c1.count, c1.table, c1.line_counter), (0, 0x80, 1, 1));
    }

    #[test]
    fn hdma_enabled_mid_frame_runs_from_its_registers() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // The table in SRAM: 2 lines without the repeat bit (2 bytes sent once), then the end.
        for (i, &v) in [0x02, 0x77, 0x66, 0x00].iter().enumerate() {
            bus.write(0x70_0100 + i as u32, v);
        }
        idle_until(&mut bus, |b| b.v == 225);
        // Two bytes to the WRAM port; the table's start says nothing: the game sets the
        // current address and the line counter itself, 1 so that the entry loads at once.
        for (reg, v) in [(0x4300, 0x02), (0x4301, 0x80), (0x4302, 0x00), (0x4303, 0x08), (0x4304, 0x70)] {
            bus.write(reg, v);
        }
        for (reg, v) in [(0x4308, 0x00), (0x4309, 0x01), (0x430A, 0x01)] {
            bus.write(reg, v);
        }
        wram_port(&mut bus, 0x2000);
        idle_until(&mut bus, |b| b.v == 100);
        bus.write(0x420C, 0x01);
        idle_until(&mut bus, |b| b.v == 110);
        let wram = bus.arena.region(Region::Wram);
        let untouched = crate::arena::WRAM_POWER_ON;
        assert_eq!(&wram[0x2000..0x2003], [0x77, 0x66, untouched]);
        assert_eq!(bus.wram_port, 0x2002);
        assert_eq!(bus.dma[0].line_counter, 0x00, "the table ended");
    }

    /// The S-CPU's side of the IPL ROM's protocol: upload `code` to `at` in the S-SMP's RAM
    /// and have it jump there.
    fn upload(bus: &mut SysBus, at: u16, code: &[u8]) {
        let wait = until_port;
        wait(bus, 0, 0xAA);
        wait(bus, 1, 0xBB);
        bus.write(0x2142, at as u8);
        bus.write(0x2143, (at >> 8) as u8);
        bus.write(0x2141, 0x01);
        bus.write(0x2140, 0xCC);
        wait(bus, 0, 0xCC);
        for (i, &byte) in code.iter().enumerate() {
            bus.write(0x2141, byte);
            bus.write(0x2140, i as u8);
            wait(bus, 0, i as u8);
        }
        bus.write(0x2142, at as u8);
        bus.write(0x2143, (at >> 8) as u8);
        bus.write(0x2141, 0x00);
        let kick = (code.len() as u8).wrapping_add(1);
        bus.write(0x2140, kick);
        wait(bus, 0, kick);
    }

    /// Idle cycles until the S-CPU reads `v` at port `port`.
    fn until_port(bus: &mut SysBus, port: u32, v: u8) {
        let mut n = 0;
        while bus.read(0x2140 + port) != v {
            bus.idle();
            n += 1;
            assert!(n < 1_000_000, "port {port} never reads ${v:02X}");
        }
    }

    #[test]
    fn the_s_smp_runs_what_the_s_cpu_uploads() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // MOV $F7, #$5A; MOV A, $F6; MOV $F6, A; BRA -6: answers on port 3, echoes port 2
        // on port 2.
        upload(&mut bus, 0x0300, &[0x8F, 0x5A, 0xF7, 0xE4, 0xF6, 0xC4, 0xF6, 0x2F, 0xFA]);
        until_port(&mut bus, 3, 0x5A);
        bus.write(0x2142, 0x77);
        until_port(&mut bus, 2, 0x77);
        assert_eq!(bus.apu.mem.ram[0x0300], 0x8F, "the code is in RAM");
    }

    #[test]
    fn watched_accesses_go_the_slow_way_through_every_mirror() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        let mut w = BusWatch::default();
        w.add(0x7E_0010, 0x7E_0010, false, true);
        w.add(0x00_4212, 0x00_4212, true, false);
        bus.set_watch(Some(w)).unwrap();
        assert_eq!(bus.arena.read(0x80_0010), None, "the mirror's page goes the slow way");
        bus.write(0x80_0010, 0x66);
        let hit = bus.watch.as_mut().unwrap().hit.take().unwrap();
        assert_eq!((hit.addr, hit.value, hit.write), (0x80_0010, 0x66, true));
        assert_eq!(bus.peek(0x7E_0010), 0x66);
        bus.read(0x7E_0010);
        bus.read(0x00_4212);
        assert_eq!(bus.watch.as_mut().unwrap().hit.take().map(|h| h.addr), Some(0x00_4212));
        bus.set_watch(None).unwrap();
        assert_eq!(bus.arena.read(0x80_0010), Some(0x66), "the fast way again");
    }

    #[test]
    fn rom_patches_show_only_at_their_address() {
        use crate::patch::RomPatch;
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        let patch = |addr, value, compare| RomPatch { addr, value, compare };
        let patches = [patch(0x00_8010, 0x99, None), patch(0x00_8011, 0x77, Some(0x55)), patch(0x7E_0000, 1, None)];
        bus.set_rom_patches(&patches).unwrap();
        assert_eq!(bus.read(0x00_8010), 0x99);
        assert_eq!(bus.read(0x80_8010), 0x10, "the mirror in bank $80 keeps the ROM's byte");
        assert_eq!(bus.read(0x00_8011), 0x11, "the ROM does not hold the compare value");
        assert_eq!(bus.peek(0x7E_0000), crate::arena::WRAM_POWER_ON, "not ROM: left out");
        assert_eq!(bus.arena.region(Region::Rom)[0x10], 0x10, "the ROM itself is kept");
        bus.set_rom_patches(&[]).unwrap();
        assert_eq!(bus.read(0x00_8010), 0x10);
        let many: Vec<RomPatch> =
            (0..65).map(|i| patch(0x00_8000 + i * 0x1000 % 0x8000 + (i / 8) * 0x1_0000, 0, None)).collect();
        assert!(bus.set_rom_patches(&many).is_err(), "65 pages");
    }

    #[test]
    fn the_counters_latch_on_reading_2137_and_on_the_io_port() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // Past the line's DRAM refresh.
        idle_until(&mut bus, |b| b.v == 100 && b.hcycle() > 600);
        let h = bus.hcycle();
        bus.read(0x2137);
        // The B-bus takes 6 master cycles, and reads 4 before the end.
        let dot = Ppu::dot(h + 2, 1364);
        let pair = |bus: &mut SysBus, reg| u16::from_le_bytes([bus.read(reg), bus.read(reg) & 1]);
        assert_eq!((pair(&mut bus, 0x213C), pair(&mut bus, 0x213D)), (dot, 100));
        assert_eq!(bus.read(0x213F) & 0x40, 0x40, "latched");
        assert_eq!(bus.read(0x213F) & 0x40, 0, "reading $213F clears the flag");
        // The I/O port going low latches; while it is low, $2137 does not.
        idle_until(&mut bus, |b| b.v == 120);
        bus.write(0x4201, 0x7F);
        assert_eq!(bus.read(0x213F) & 0x40, 0x40);
        assert_eq!((bus.read(0x213D), bus.read(0x213D) & 1), (120, 0));
        idle_until(&mut bus, |b| b.v == 121);
        bus.read(0x2137);
        bus.write(0x4201, 0x00);
        assert_eq!(bus.read(0x213F) & 0x40, 0);
    }

    #[test]
    fn vram_takes_writes_only_in_vblank_or_forced_blank() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        let store = |bus: &mut SysBus, word: u16| {
            for (reg, v) in
                [(0x2115, 0x80), (0x2116, 0x00), (0x2117, 0x20), (0x2118, word as u8), (0x2119, (word >> 8) as u8)]
            {
                bus.write(reg, v);
            }
        };
        store(&mut bus, 0x1111);
        assert_eq!(bus.ppu.vram[0x2000], 0x1111, "forced blank since power-on");
        bus.write(0x2100, 0x0F);
        idle_until(&mut bus, |b| b.v == 10);
        store(&mut bus, 0x2222);
        assert_eq!(bus.ppu.vram[0x2000], 0x1111, "the picture is being drawn");
        idle_until(&mut bus, |b| b.vblank);
        store(&mut bus, 0x3333);
        assert_eq!(bus.ppu.vram[0x2000], 0x3333);
    }

    #[test]
    fn overscan_starts_vblank_at_line_240_once_a_frame() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Pal).unwrap();
        assert_eq!(bus.read(0x213F) & 0x10, 0x10, "a PAL console");
        bus.write(0x2133, 0x04);
        idle_until(&mut bus, |b| b.frame_done);
        assert_eq!(bus.v, 240);
        bus.write(0x2133, 0x00);
        idle_until(&mut bus, |b| b.v == 230);
        bus.write(0x2133, 0x04);
        let frame = bus.frame;
        idle_until(&mut bus, |b| b.v == 1);
        assert_eq!(bus.frame, frame, "vblank started at 225");
        assert!(!bus.vblank);
        // Cleared past line 225, before line 240: vblank comes there all the same.
        idle_until(&mut bus, |b| b.v == 230);
        assert!(!bus.vblank);
        bus.write(0x2133, 0x00);
        idle_until(&mut bus, |b| b.frame > frame);
        assert_eq!((bus.v, bus.vblank), (240, true));
    }

    #[test]
    fn the_ppu_draws_a_line_as_its_horizontal_blanking_starts() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        let backdrop = |bus: &mut SysBus, colour: u16| {
            bus.write(0x2121, 0);
            bus.write(0x2122, colour as u8);
            bus.write(0x2122, (colour >> 8) as u8);
        };
        // The lines drawn so far, and the picture once the frame is done.
        let drawn = |bus: &SysBus, v: usize| bus.ppu.lines[v * 512];
        let first = |bus: &SysBus, v: usize| bus.ppu.picture().0[v * crate::ppu::render::LINE_STRIDE];
        bus.write(0x2100, 0x0F);
        backdrop(&mut bus, 0x001F);
        idle_until(&mut bus, |b| b.v == 60 && b.hcycle() > HDMA_AT + 8);
        backdrop(&mut bus, 0x7C00);
        idle_until(&mut bus, |b| b.v == 62);
        assert_eq!([drawn(&bus, 59), drawn(&bus, 60), drawn(&bus, 61)], [0x001F, 0x001F, 0x7C00]);
        idle_until(&mut bus, |b| b.v == 225);
        assert_eq!([first(&bus, 0), first(&bus, 59), first(&bus, 224), first(&bus, 225)], [0, 0x001F, 0x7C00, 0]);
    }

    #[test]
    fn frames_take_their_lines_and_refreshes() {
        let mut bus = SysBus::new(&cart(), VideoRegion::Ntsc).unwrap();
        // Idle cycles from power-on to the end of the first and the third frame.
        let run = |bus: &mut SysBus| {
            bus.frame_done = false;
            while !bus.frame_done {
                bus.idle();
            }
        };
        run(&mut bus);
        let (v, h) = (bus.v, bus.hcycle());
        assert_eq!(v, 225);
        assert!(h < 6, "the frame ends as the line starts");
        let start = bus.clock - h;
        run(&mut bus);
        run(&mut bus);
        let two = bus.clock - bus.hcycle() - start;
        assert_eq!(two, 2 * 262 * 1364 - 4, "one of two frames has a short line");
        // A line of idle cycles: 1364 master cycles, 40 of them the refresh's.
        let line = bus.v;
        let mut idles = 0;
        while bus.v == line {
            bus.idle();
            idles += 1;
        }
        assert!(((1364 - 40) / 6..=(1364 - 40) / 6 + 2).contains(&idles), "{idles} idle cycles in a line");
    }
}
