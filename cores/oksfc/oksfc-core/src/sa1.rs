//! The SA-1: a second 65816 on the cartridge, at half the master clock (10.74 MHz), with 2 KiB
//! of I-RAM, the board's BW-RAM (the arena's SRAM, which a battery may keep), the Super MMC
//! that maps ROM for both processors, registers through which the two send each other
//! messages and interrupts, a timer, DMA between its memories and from bitmaps to the PPU's
//! characters, an arithmetic unit and a reader of bit fields of any length.
//!
//! # The S-CPU's side
//!
//! The S-CPU sees the chip's registers at $2200-$23FF and I-RAM at $3000-$37FF of banks
//! $00-$3F and $80-$BF, BW-RAM at $6000-$7FFF there (the 8 KiB block that BMAPS chooses) and
//! in banks $40-$4F, and ROM as the Super MMC maps it ([`crate::cart::Board::target`]). ROM is
//! in fastmem, mapped anew when the MMC's registers change, which bumps
//! [`SysBus::map_generation`]; the rest goes the slow way.
//!
//! # Time
//!
//! The SA-1 runs behind the S-CPU and catches up to it ([`SysBus::sync_sa1`]) before each
//! access of the S-CPU to the chip, its I-RAM or BW-RAM, before the S-CPU fetches a vector
//! that the chip may supply, and at an event of the bus every [`SYNC_PERIOD`] master cycles,
//! which bounds how late an IRQ that the SA-1 requests reaches the S-CPU (which takes it as
//! of the end of an instruction, [`SysBus::cart_irq`]), while one may raise its line
//! ([`SysBus::next_sa1_sync`]). Until it catches up, nothing changes what it sees, so it
//! runs whole instructions, the last ending at most an instruction past the S-CPU's moment.
//! A debugger that reads its memories catches it up without taking its IRQ
//! ([`SysBus::catch_up_sa1`]); one that traces it has it note each instruction it runs in
//! [`SysBus::sa1_trace`]; one with breakpoints on it, or stepping it, has it watch for them,
//! or count its instructions ([`SysBus::sa1_watch`]), and stop at them where it catches up
//! between two instructions of the S-CPU ([`SysBus::catch_up_sa1_to_hit`]). Compiled code
//! and the interpreter of the S-CPU meet it at the same cycles: its accesses go the slow
//! way, which the interpreter takes, and events come at the same cycles in both. A save
//! state keeps the SA-1's state after the console's ([`Sa1State`]).
//!
//! Programs have the SA-1 wait for the S-CPU in a loop that reads I-RAM over and over, for
//! most of its time in some games. Once an iteration has left the processor as it was, having
//! written nothing, read no register and met no interrupt or match of the timer, the next ones
//! do the same while the bytes it read hold the same values: the SA-1 goes past them at once,
//! up to where it catches up to or the timer next matches, and catches up at once from where
//! it was left in such a loop ([`Poll`]). As nothing it does then reaches the S-CPU before the
//! timer matches, the S-CPU's reads of the chip and the periodic events leave it behind, until
//! a write of the S-CPU to the chip, or anything else that may change what it sees, has it
//! catch up again ([`SysBus::sa1_quiet_now`]); of the periodic events, only the last before
//! the timer matches comes ([`SysBus::next_sa1_sync`]). The S-CPU's own polling loops of the
//! chip's registers and memories go by as fast while the SA-1 waits so
//! ([`SysBus::sa1_poll_steady`]); the JIT goes past them, and those of $4210 and $4211, through
//! the bus's events too, leaving the SA-1 behind as the interpreter does
//! ([`SysBus::skip_polling_through`]).
//!
//! Others have the S-CPU wait for the SA-1 in a loop that reads only SFR, as the SA-1 works.
//! Going past such a loop, the JIT has the SA-1 run ahead of the S-CPU ([`SysBus::sa1_ahead`])
//! up to an instruction that would change what the S-CPU sees of the chip, or bring the SA-1
//! back to the head of a polling loop of its own ([`Sa1::run_ahead`]): until there, SFR stays
//! as the S-CPU reads it, and the reads that the interpreter's S-CPU makes meanwhile have its
//! SA-1 run the same instructions, as far as that or less, the next one leaving both alike.
//! Where the loop reads a byte of I-RAM instead (Super Mario RPG's, from WRAM), which the SA-1
//! writes as it works, the JIT has the SA-1 catch up as each read and each periodic event would,
//! and looks at the byte, up to the first read that sees it changed
//! ([`SysBus::skip_sa1_polling`]); so it does for loops that read two of them, one after the
//! other (the same game's, which end as the SA-1 is done or has something for the S-CPU).
//!
//! An access of the SA-1 takes a cycle of 2 master cycles (I-RAM, ROM, the registers), or two
//! for BW-RAM; the cycles it waits while the S-CPU uses ROM or BW-RAM at the same moment are
//! not counted.
//!
//! # Compiled code
//!
//! With the JIT, an engine runs the SA-1's code compiled where it can ([`Sa1Engine`]), as it
//! catches up and as it runs ahead: whole instructions in native mode that reach nothing but
//! ROM, I-RAM, BW-RAM and the registers of the arithmetic unit and of DMA, with no interrupt to
//! take, up to the one that reaches the end of the run; the interpreter runs the others, and
//! those in which the timer's next match may come. Of the jumps back, after which the interpreter looks
//! for polling loops ([`Poll::looped`]), it leaves those that would have it look into one to the
//! interpreter, and counts the others as the interpreter does: the SA-1 goes past the same
//! loops' iterations, stops before them running ahead, and catches up when it does without
//! compiled code.
//!
//! What is not emulated: the write protection of BW-RAM and I-RAM (SBWE, CBWE, BWPA, SIWP and
//! CIWP are kept but protect nothing), and DMA's sharing of the bus with the SA-1, which
//! waits while a transfer runs.
//!
//! Reference: fullsnes ("SNES Cart SA-1"), for the registers and the memory map. The results
//! of the arithmetic unit beyond its 32-bit products and quotients (the fifth byte after a
//! multiplication, a division by zero, the overflow flag) are not documented there: see
//! `Chip::arithmetic`.

use std::ops::RangeInclusive;

use serde::{Deserialize, Serialize};

use crate::arena::Region;
use crate::bus::{FAST, REFRESH_CYCLES, Sa1Seen, Sa1Syncs, SysBus};
use crate::cart::{CartTarget, SA1_BANKS, mirror, sa1_rom_offset};
use crate::clock::LINE_CYCLES;
use crate::cpu::disasm::Decoded;
use crate::cpu::{self, Cpu, Interrupt, flags};
use crate::savestate::bytes;

/// I-RAM: 2 KiB.
pub const IRAM_SIZE: usize = 0x800;
/// Master cycles of a cycle of the SA-1.
pub const CYCLE: u64 = 2;
/// Master cycles of an access to BW-RAM.
pub const BWRAM_CYCLE: u64 = 4;
/// The most master cycles that an instruction of the SA-1 takes in compiled code: a shift of 16
/// bits at an absolute address indexed by X, of BW-RAM and in it.
pub const INSN_CYCLES: u64 = 3 * BWRAM_CYCLE + CYCLE + 2 * BWRAM_CYCLE + CYCLE + 2 * BWRAM_CYCLE;
/// Master cycles between the events of the bus at which the SA-1 catches up with the S-CPU: a
/// quarter of a line. They come at its multiples, not a period after the end of the S-CPU's
/// cycle that met the last one: where one comes does not depend on where the S-CPU met those
/// before.
pub const SYNC_PERIOD: u64 = 341;

/// The first of the SA-1's periodic events after master cycle `t`.
pub(crate) fn sync_after(t: u64) -> u64 {
    (t / SYNC_PERIOD + 1) * SYNC_PERIOD
}

/// The one of them that comes next after master cycle `t`, if they come (`u64::MAX` if not), with
/// the SA-1 quiet up to `quiet`: the last before that ends ([`SysBus::next_sa1_sync`]).
pub(crate) fn event_after(t: u64, comes: bool, quiet: u64) -> u64 {
    let next = sync_after(t);
    if !comes {
        u64::MAX
    } else if quiet > next {
        (quiet - 1) / SYNC_PERIOD * SYNC_PERIOD
    } else {
        next
    }
}

/// 32 KiB pieces of the 24-bit address space, by which the SA-1's ROM map goes.
const CHUNKS: usize = 0x200;
/// A piece of the space that is not ROM.
const NO_ROM: u32 = u32::MAX;

/// Bytes of the pages by which compiled code finds the SA-1's memories ([`Sa1Run::page`]):
/// I-RAM's size, the smallest piece of the space that is all one thing.
pub const PAGE_SIZE: usize = 0x800;

/// The registers of the arithmetic unit that the SA-1 reads, the result and its overflow, and
/// those that it writes, the operation and the operands. What they hold depends on nothing else
/// than these writes, and nothing else on it.
pub const ARITHMETIC_READS: RangeInclusive<u16> = 0x2306..=0x230B;
pub const ARITHMETIC_WRITES: RangeInclusive<u16> = 0x2250..=0x2254;

/// The registers of DMA and of character conversion that the SA-1 writes, but for the bitmap's
/// dots: the operation, the source, the destination and the length.
pub const DMA_WRITES: RangeInclusive<u16> = 0x2230..=0x2239;

/// Master cycles of an access of the SA-1 to `addr`: [`BWRAM_CYCLE`] for BW-RAM and its bitmap
/// view, [`CYCLE`] for anything else.
pub fn access_cycles(addr: u32) -> u64 {
    let (bank, a) = (addr >> 16 & 0xFF, addr & 0xFFFF);
    let bwram =
        if bank & 0x40 == 0 { (0x6000..0x8000).contains(&a) } else { matches!(bank, 0x40..=0x4F | 0x60..=0x6F) };
    if bwram { BWRAM_CYCLE } else { CYCLE }
}

/// Bits of $2301 (CFR) and $220A (CIE): the SA-1's interrupts.
pub mod irq {
    /// IRQ from the S-CPU ($2200 bit 7).
    pub const CPU: u8 = 0x80;
    /// The timer matched.
    pub const TIMER: u8 = 0x40;
    /// Normal DMA ended.
    pub const DMA: u8 = 0x20;
    /// NMI from the S-CPU ($2200 bit 4).
    pub const NMI: u8 = 0x10;
}

/// The 40 bits of the arithmetic unit's result.
const MR_MASK: u64 = (1 << 40) - 1;

/// The chip's registers and the time the SA-1 has run to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regs {
    /// Master cycles since power-on that the SA-1 has run to (a multiple of [`CYCLE`]).
    pub clock: u64,
    /// The last byte on the SA-1's data bus.
    pub mdr: u8,
    /// Lines of a frame of the timer in its H/V mode: 262, or 312 on a PAL console.
    pub lines: u16,

    /// $2200 (CCNT): the SA-1 waits (bit 6, RDYB) or is held in reset (bit 5, RESB); the
    /// message to it (bits 0-3, SMEG), which $2301 shows.
    pub waiting: bool,
    pub held: bool,
    pub smeg: u8,
    /// Released from reset: it fetches its reset vector before its next instruction.
    pub reset_due: bool,
    /// $2203-$2208: the SA-1's reset, NMI and IRQ vectors (CRV, CNV, CIV).
    pub crv: u16,
    pub cnv: u16,
    pub civ: u16,
    /// $2209 (SCNT): the S-CPU's IRQ (bit 6) and NMI (bit 4) vectors are SIV and SNV; the
    /// message to the S-CPU (bits 0-3, CMEG), which $2300 shows.
    pub ivsw: bool,
    pub nvsw: bool,
    pub cmeg: u8,
    /// $220C-$220F: SNV and SIV.
    pub snv: u16,
    pub siv: u16,
    /// $2201 (SIE): the S-CPU's IRQs from the SA-1 (bit 7) and from character conversion DMA
    /// (bit 5) enabled.
    pub sie: u8,
    /// $2300 (SFR) bits 7 and 5: the SA-1 requested an IRQ of the S-CPU ($2209 bit 7), and
    /// character conversion DMA is ready; $2202 (SIC) clears them.
    pub cpu_irq: bool,
    pub cpu_cc_irq: bool,
    /// $220A (CIE): the SA-1's interrupts enabled ([`irq`]).
    pub cie: u8,
    /// $2301 (CFR) bits 4-7: the SA-1's interrupts requested ([`irq`]); $220B (CIC) clears
    /// them.
    pub cfr: u8,
    /// An NMI is to be taken: the S-CPU requested one while CIE enabled it, or CIE enabled
    /// one requested.
    pub nmi_due: bool,

    /// $2210 (TMC): linear mode (bit 7), V (bit 1) and H (bit 0) matches interrupt.
    pub tmc: u8,
    /// $2212-$2215: the H count (in dots of 4 master cycles) and the V count to match, 9
    /// bits each.
    pub hcnt: u16,
    pub vcnt: u16,
    /// The counters at master cycle `timer_at`, as master cycles since they were both 0:
    /// the V count times the master cycles of the mode's line, plus the H count's.
    pub timer_pos: u64,
    pub timer_at: u64,
    /// $2302-$2305: the counters as reading $2302 latched them.
    pub hcr: u16,
    pub vcr: u16,
    /// Master cycle of the timer's next match that interrupts, `u64::MAX` for none.
    pub timer_next: u64,

    /// $2220-$2223 (CXB-FXB): the Super MMC's banks.
    pub banks: [u8; 4],
    /// $2224 (BMAPS), $2225 (BMAP): the block of BW-RAM at $6000 for the S-CPU and the SA-1
    /// (whose bit 7 shows the bitmap view instead).
    pub bmaps: u8,
    pub bmap: u8,
    /// $2226 (SBWE), $2227 (CBWE), $2228 (BWPA), $2229 (SIWP), $222A (CIWP): the write
    /// protection, kept but not applied.
    pub sbwe: u8,
    pub cbwe: u8,
    pub bwpa: u8,
    pub siwp: u8,
    pub ciwp: u8,

    /// $2230 (DCNT): DMA enabled (bit 7), character conversion (bit 5) of type 1 (bit 4) or
    /// 2, to BW-RAM (bit 2) or I-RAM, from ROM, BW-RAM or I-RAM (bits 0-1).
    pub dcnt: u8,
    /// $2231 (CDMA): character conversion's colours (bits 0-1: 8, 4 or 2 bits a dot) and the
    /// width of its bitmap in characters (bits 2-4: a power of two).
    pub cdma: u8,
    /// $2232-$2237: DMA's source (24 bits) and destination.
    pub sda: u32,
    pub dda: u32,
    /// $2238-$2239: the bytes normal DMA moves.
    pub dtc: u16,
    /// Character conversion DMA of type 1 runs: the S-CPU reads BW-RAM as characters.
    pub cc1: bool,
    /// The characters it has converted, the last one into the buffer's other half.
    pub cc1_chars: u32,
    /// The next line of characters that type 2 converts (0-15: two characters).
    pub cc2_line: u8,
    /// $223F (BBF): the bitmap view has 2 bits a dot (bit 7), else 4.
    pub bbf: u8,
    /// $2240-$224F (BRF): two lines of 8 dots for type 2.
    pub brf: [u8; 16],

    /// $2250 (MCNT): cumulative sum (bit 1), else division (bit 0) or multiplication.
    pub mcnt: u8,
    /// $2251-$2254: the operands.
    pub ma: u16,
    pub mb: u16,
    /// $2306-$230A: the result, 40 bits.
    pub mr: u64,
    /// $230B bit 7: the last cumulative sum overflowed.
    pub overflow: bool,

    /// $2258 (VBD): the bits a field has (bits 0-3, 0 for 16), read with the pointer moving
    /// on as $230D is read (bit 7) or as VBD is written.
    pub vbd: u8,
    /// $2259-$225B: the address of the bit fields, and the bit in its byte where the next
    /// starts.
    pub va: u32,
    pub vbit: u8,
}

impl Regs {
    fn new(lines: u16) -> Self {
        Self {
            clock: 0,
            mdr: 0,
            lines,
            waiting: false,
            held: true,
            smeg: 0,
            reset_due: false,
            crv: 0,
            cnv: 0,
            civ: 0,
            ivsw: false,
            nvsw: false,
            cmeg: 0,
            snv: 0,
            siv: 0,
            sie: 0,
            cpu_irq: false,
            cpu_cc_irq: false,
            cie: 0,
            cfr: 0,
            nmi_due: false,
            tmc: 0,
            hcnt: 0,
            vcnt: 0,
            timer_pos: 0,
            timer_at: 0,
            hcr: 0,
            vcr: 0,
            timer_next: u64::MAX,
            banks: SA1_BANKS,
            bmaps: 0,
            bmap: 0,
            sbwe: 0,
            cbwe: 0,
            bwpa: 0,
            siwp: 0,
            ciwp: 0,
            dcnt: 0,
            cdma: 0,
            sda: 0,
            dda: 0,
            dtc: 0,
            cc1: false,
            cc1_chars: 0,
            cc2_line: 0,
            bbf: 0,
            brf: [0; 16],
            mcnt: 0,
            ma: 0,
            mb: 0,
            mr: 0,
            overflow: false,
            vbd: 0,
            va: 0,
            vbit: 0,
        }
    }

    /// The SA-1's IRQ line: an interrupt requested and enabled ([`irq`] but the NMI).
    pub fn irq_line(&self) -> bool {
        self.cfr & self.cie & (irq::CPU | irq::TIMER | irq::DMA) != 0
    }

    /// Nothing but its processor runs the SA-1: it is neither held, halted nor reset, and no
    /// interrupt is requested of it.
    fn calm(&self) -> bool {
        !(self.held || self.waiting || self.reset_due || self.nmi_due || self.irq_line())
    }

    /// The S-CPU's IRQ line from the chip: the SA-1's request or character conversion DMA's,
    /// enabled.
    pub fn cpu_irq_line(&self) -> bool {
        self.cpu_irq && self.sie & 0x80 != 0 || self.cpu_cc_irq && self.sie & 0x20 != 0
    }

    /// Whether what the SA-1 does may raise [`Regs::cpu_irq_line`]: SIE enables a request,
    /// and the line is low. Only the S-CPU's writes to SIE and SIC, and a reset, change that.
    pub fn may_raise_cpu_irq(&self) -> bool {
        self.sie != 0 && !self.cpu_irq_line()
    }

    /// $2300 as the S-CPU reads it (SFR), or open bus for the others.
    fn cpu_read_reg(&self, a: u16, open: u8) -> u8 {
        match a {
            0x2300 => {
                u8::from(self.cpu_irq) << 7
                    | u8::from(self.ivsw) << 6
                    | u8::from(self.cpu_cc_irq) << 5
                    | u8::from(self.nvsw) << 4
                    | self.cmeg
            }
            _ => open,
        }
    }

    // ------------------------------------------------------------------ the timer

    /// Master cycles of a line of the timer and lines of its frame: the console's lines in
    /// H/V mode, 512 lines of 2048 master cycles (512 dots) in linear mode.
    fn timer_shape(&self) -> (u64, u64) {
        if self.tmc & 0x80 != 0 { (2048, 512) } else { (LINE_CYCLES, u64::from(self.lines)) }
    }

    /// The counters at master cycle `t` (not before `timer_at`), as in `timer_pos`.
    fn timer_pos_at(&self, t: u64) -> u64 {
        let (line, lines) = self.timer_shape();
        (self.timer_pos + t.saturating_sub(self.timer_at)) % (line * lines)
    }

    /// The H and V counts at master cycle `t`: dots and lines.
    fn counters(&self, t: u64) -> (u16, u16) {
        let (line, _) = self.timer_shape();
        let pos = self.timer_pos_at(t);
        (((pos % line) / 4) as u16, (pos / line) as u16)
    }

    /// Set the counters at master cycle `t` to `h` dots and `v` lines in the timer's mode now.
    fn set_counters(&mut self, t: u64, h: u16, v: u16) {
        let (line, lines) = self.timer_shape();
        self.timer_pos = (u64::from(v) * line + u64::from(h) * 4) % (line * lines);
        self.timer_at = t;
    }

    /// When the timer next matches after master cycle `now`, as TMC, HCNT and VCNT have it:
    /// the H count matches HCNT on every line, the V count VCNT at the start of its line, or
    /// both at once.
    fn schedule_timer(&mut self, now: u64) {
        let (line, lines) = self.timer_shape();
        let (h, v) = (u64::from(self.hcnt) * 4, u64::from(self.vcnt));
        let pos = self.timer_pos_at(now);
        let period = line * lines;
        let (target, every) = match self.tmc & 3 {
            1 if h < line => (h, line),
            2 if v < lines => (v * line, period),
            3 if h < line && v < lines => (v * line + h, period),
            _ => {
                self.timer_next = u64::MAX;
                return;
            }
        };
        // A match at `now` itself has been taken.
        let wait = (target + period - pos % every) % every;
        self.timer_next = now + if wait == 0 { every } else { wait };
    }
}

/// An instruction of the SA-1 as it was about to run, for a debugger's trace
/// ([`SysBus::sa1_trace`]); or an interrupt it was about to take, before the instruction at
/// its program counter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sa1Step {
    /// The processor's registers before it.
    pub cpu: Cpu,
    /// The instruction at the program counter.
    pub op: Decoded,
    /// The master cycle since power-on at which it started, and where the picture was then:
    /// the line, and the master cycle in it.
    pub clock: u64,
    pub v: u16,
    pub h: u64,
}

/// What the SA-1 met that a debugger stops at ([`Sa1Watch`]): an instruction at an address
/// watched for execution, or after the instructions stepped, about to run; or an access
/// watched, the instruction that made it done. A breakpoint stops there if its condition
/// holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sa1Hit {
    /// The processor's registers: before the instruction, or after the one that made the
    /// access.
    pub cpu: Cpu,
    /// The access; none for an instruction.
    pub access: Option<Sa1Access>,
    /// The instructions stepped ran ([`Sa1Watch::steps`]): this one is the next.
    pub stepped: bool,
    /// The master cycle since power-on at which the instruction started, or the access was
    /// made, and where the picture was then: the line, and the master cycle in it.
    pub clock: u64,
    pub v: u16,
    pub h: u64,
}

/// A read or write of the SA-1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sa1Access {
    /// The address on its bus.
    pub addr: u32,
    pub value: u8,
    pub write: bool,
}

/// `addr` of the SA-1's space with an address of I-RAM ($0000-$07FF and $3000-$37FF of banks
/// $00-$3F and $80-$BF) moved to $00:3000-$37FF: a watch of any sees the accesses and the
/// instructions through the others.
pub fn canonical(addr: u32) -> u32 {
    let a = addr & 0xFFFF;
    if addr & 0x40_0000 == 0 && (a < 0x800 || (0x3000..0x3800).contains(&a)) { 0x3000 | a & 0x7FF } else { addr }
}

/// The ranges of the SA-1's addresses whose instructions, reads or writes a debugger's
/// breakpoints are on, the instructions it steps, and what the SA-1 met of them where it could
/// not stop.
#[derive(Debug, Clone, Default)]
pub struct Sa1Watch {
    /// While a debugger steps it, how many instructions it is to run and how many it ran.
    pub steps: Option<Sa1Steps>,
    /// First and last address (canonical) of instructions.
    exec: Vec<(u32, u32)>,
    /// First and last address (canonical) of accesses, reads, writes.
    access: Vec<(u32, u32, bool, bool)>,
    /// The last access watched of the instruction running, and its master cycle.
    seen: Option<(Sa1Access, u64)>,
    /// What the SA-1 met, in order, as it caught up within an instruction of the S-CPU, which
    /// needed it to run on ([`SysBus::catch_up_sa1`]).
    pub passed: Vec<Sa1Hit>,
}

/// The instructions that the SA-1 steps: it stops before the next once `ran` reaches `count`
/// ([`Sa1Hit::stepped`]), and counts on where it could not stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sa1Steps {
    pub count: u64,
    pub ran: u64,
}

impl Sa1Watch {
    /// Watch the instructions at `[first, last]` (24-bit addresses).
    pub fn add_exec(&mut self, first: u32, last: u32) {
        self.exec.push((canonical(first), canonical(last)));
    }

    /// Watch `[first, last]` for reads and/or writes.
    pub fn add_access(&mut self, first: u32, last: u32, read: bool, write: bool) {
        self.access.push((canonical(first), canonical(last), read, write));
    }

    fn executes(&self, pc: u32) -> bool {
        let a = canonical(pc);
        self.exec.iter().any(|&(first, last)| (first..=last).contains(&a))
    }

    /// Keep `access`, made at master cycle `clock`, if it is watched.
    fn note(&mut self, access: Sa1Access, clock: u64) {
        let a = canonical(access.addr);
        let write = access.write;
        if self.access.iter().any(|&(first, last, r, w)| (first..=last).contains(&a) && if write { w } else { r }) {
            self.seen = Some((access, clock));
        }
    }
}

/// What a save state keeps of the SA-1: the chip, the IRQ it requested of the S-CPU as of its
/// last catching up, and when it catches up next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa1State {
    pub sa1: Sa1,
    pub cart_irq: bool,
    pub sync_at: u64,
}

/// The SA-1: its processor, its registers and I-RAM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sa1 {
    pub cpu: Cpu,
    pub r: Regs,
    #[serde(with = "bytes")]
    pub iram: Box<[u8; IRAM_SIZE]>,
    /// The offset in ROM of each 32 KiB of the space that the Super MMC maps ROM to,
    /// [`NO_ROM`] for the others; derived from `r.banks`.
    #[serde(skip, default = "no_rom_map")]
    rom_map: Box<[u32; CHUNKS]>,
    /// Tells `rom_map` as it is from what it was before: compiled code from ROM holds while it
    /// stays ([`Sa1Layout`]).
    #[serde(skip)]
    map_id: MapId,
    #[serde(skip)]
    poll: Poll,
}

fn no_rom_map() -> Box<[u32; CHUNKS]> {
    Box::new([NO_ROM; CHUNKS])
}

/// A number that no other ROM map of any SA-1 has had: each time one is worked out, the next.
/// Two chips are alike whatever it holds.
#[derive(Debug, Clone, Copy)]
struct MapId(u64);

impl Default for MapId {
    fn default() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }
}

impl PartialEq for MapId {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for MapId {}

impl Sa1 {
    /// The chip at power-on, held in reset, on a board with `rom_size` bytes of ROM, in a
    /// console whose frames have `lines` lines.
    pub fn new(rom_size: usize, lines: u16) -> Self {
        let mut sa1 = Self {
            cpu: Cpu::default(),
            r: Regs::new(lines),
            iram: Box::new([0; IRAM_SIZE]),
            rom_map: no_rom_map(),
            map_id: MapId::default(),
            poll: Poll::default(),
        };
        sa1.map_rom(rom_size);
        sa1
    }

    /// The reset button: the registers go back to their state at power-on and the SA-1 is
    /// held in reset; I-RAM keeps what it holds.
    pub fn reset(&mut self, rom_size: usize) {
        let (clock, lines) = (self.r.clock, self.r.lines);
        self.r = Regs { clock, timer_at: clock, ..Regs::new(lines) };
        self.map_rom(rom_size);
    }

    /// Work out where the SA-1 sees ROM from the MMC's registers (after they or a state
    /// loaded changed them).
    pub fn map_rom(&mut self, rom_size: usize) {
        for (chunk, base) in self.rom_map.iter_mut().enumerate() {
            let addr = (chunk as u32) << 15;
            let bank = addr >> 16;
            let rom = bank >= 0xC0 || bank & 0x40 == 0 && addr & 0x8000 != 0;
            *base = if rom { mirror(sa1_rom_offset(addr, self.r.banks), rom_size) as u32 } else { NO_ROM };
        }
        self.map_id = MapId::default();
    }

    /// The chip with the board's memories.
    fn chip<'a>(&'a mut self, rom: &'a [u8], bwram: &'a mut [u8]) -> (&'a mut Cpu, Chip<'a>) {
        let Sa1 { cpu, r, iram, rom_map, .. } = self;
        (cpu, Chip { r, iram, rom_map, rom, bwram })
    }

    /// Run the SA-1 until its clock reaches master cycle `target`, in whole instructions; then
    /// [`Sa1::quiet_until`], if it found that on the way.
    pub fn run_until(&mut self, target: u64, rom: &[u8], bwram: &mut [u8]) -> Option<u64> {
        self.run::<false>(target, rom, bwram, None, None)
    }

    /// [`Sa1::run_until`], with `engine` running the instructions that its compiled code can
    /// and the interpreter the others.
    pub fn run_compiled(
        &mut self,
        target: u64,
        rom: &[u8],
        bwram: &mut [u8],
        engine: &mut dyn Sa1Engine,
    ) -> Option<u64> {
        self.run::<false>(target, rom, bwram, Some(engine), None)
    }

    /// [`Sa1::run_compiled`] up to the catching up due of `syncs`, and on through those that
    /// follow as far as compiled code runs through them ([`Sa1Run::go_on`]): it leaves the SA-1
    /// as the last that is due then does.
    pub(crate) fn run_through(
        &mut self,
        syncs: &mut Sa1Syncs,
        rom: &[u8],
        bwram: &mut [u8],
        engine: &mut dyn Sa1Engine,
    ) -> Option<u64> {
        let target = syncs.due().unwrap_or(0);
        self.run::<false>(target, rom, bwram, Some(engine), Some(syncs))
    }

    /// [`Sa1::run_until`] ahead of the S-CPU, which only reads SFR meanwhile: it stops before
    /// an instruction that would change what the S-CPU sees of the chip ([`shown`]), and
    /// before one that would bring the processor back to the head of its polling loop, from
    /// where [`Poll::looped`] goes on as far as the catching up that runs it asks. The master
    /// cycle it has run to: up to there, a catching up leaves it as it is, as catching up there
    /// would have, and as no catching up between its last and there could have told. `None`
    /// for an SA-1 parked in its polling loop ([`Poll::parked`]), which goes on likewise.
    ///
    /// With `engine`, its compiled code runs the instructions that it can: up to an instruction
    /// that the interpreter runs, which then stops or goes on as it does without.
    pub fn run_ahead(
        &mut self,
        target: u64,
        rom: &[u8],
        bwram: &mut [u8],
        engine: Option<&mut dyn Sa1Engine>,
    ) -> Option<u64> {
        if self.poll.parked(&self.cpu, &self.r).is_some() {
            return None;
        }
        self.run::<true>(target, rom, bwram, engine, None);
        Some(self.r.clock)
    }

    /// [`Sa1::run_until`], or with `AHEAD`, [`Sa1::run_ahead`]: each step is undone where it
    /// should not have run, the polling loop's head being where an iteration of the loop
    /// [`Poll::mark`] starts (which leaves it unparked, and so [`Poll::on_cycle`] unset). With
    /// `engine`, compiled code runs what it can between the interpreter's steps, none of which
    /// it undoes: it stops before the steps that the interpreter could undo. With `syncs`, it
    /// goes on past `target` where it reaches it ([`Sa1::run_through`]).
    fn run<const AHEAD: bool>(
        &mut self,
        mut target: u64,
        rom: &[u8],
        bwram: &mut [u8],
        mut engine: Option<&mut dyn Sa1Engine>,
        mut syncs: Option<&mut Sa1Syncs>,
    ) -> Option<u64> {
        let Sa1 { cpu, r, iram, rom_map, map_id, poll } = self;
        let mut undo = Undo::default();
        let mut chip = Chip { r, iram, rom_map, rom, bwram };
        let parked = poll.parked(cpu, chip.r).map(|(_, step)| step);
        if let Some(step) = parked
            && poll.jump(step, cpu, &mut chip, target)
        {
            return Some(chip.r.timer_next);
        }
        poll.on_cycle = parked.is_some();
        // The clock from which compiled code may run again: past the instruction after the
        // last it ran, which it left to the interpreter, or the timer's match, which it stopped
        // short of; or `AT_A_JUMP`, past the next jump, where it left new code to the interpreter.
        const AT_A_JUMP: u64 = u64::MAX;
        let mut compiled_from = 0;
        while chip.r.clock < target {
            if chip.r.held || chip.r.waiting {
                (poll.rec, poll.on_cycle) = (None, false);
                chip.idle_until(target);
                break;
            }
            if chip.r.reset_due {
                (poll.rec, poll.on_cycle) = (None, false);
                chip.r.reset_due = false;
                cpu.reset(&mut chip);
                continue;
            }
            // Waiting or stopped, only the timer can change anything before `target`.
            if cpu.stopped || cpu.waiting && !chip.wakes() {
                (poll.rec, poll.on_cycle) = (None, false);
                chip.idle_until(target.min(chip.r.timer_next));
                continue;
            }
            if poll.rec.is_none()
                && chip.r.clock >= compiled_from
                && let Some(e) = engine.as_deref_mut()
                && compiled_may_run(cpu, chip.r)
            {
                let deadline = target.min(chip.r.timer_next.saturating_sub(INSN_CYCLES));
                let head = poll.mark.as_ref().map_or(NO_HEAD, |l| l.steps[0].cpu.pc24());
                let retries = &mut poll.retries.left;
                let map_id = map_id.0;
                // Where the catching up started parked, where it ends tells whether it is again.
                let through = syncs.as_deref_mut().filter(|_| !poll.on_cycle);
                let mut run = Sa1Run { cpu: &mut *cpu, chip: &mut chip, map_id, head, retries, ahead: AHEAD, through };
                let stop = e.run(&mut run, deadline);
                // The catching up that is due now, past which the SA-1 is once none is.
                if let Some(s) = &syncs {
                    target = s.due().unwrap_or(0);
                }
                compiled_from = match stop {
                    Sa1Stop::Next => chip.r.clock + 1,
                    Sa1Stop::New => AT_A_JUMP,
                    Sa1Stop::Deadline => {
                        // Short of the match, or the engine would run again from here for ever.
                        let (clock, timer) = (chip.r.clock, chip.r.timer_next);
                        debug_assert!((deadline..timer).contains(&clock), "{clock} not in {deadline}..{timer}");
                        timer
                    }
                };
                continue;
            }
            let before = AHEAD.then(|| Before::of(cpu, chip.r));
            if poll.rec.is_some() {
                let stop = poll.record_step(cpu, &mut chip, target, AHEAD.then_some(&mut undo));
                if let Some(b) = &before {
                    if stop {
                        undo.undo(cpu, &mut chip, b);
                        break;
                    }
                    undo.keep();
                }
                continue;
            }
            let pc = cpu.pc24();
            if let Some(b) = &before {
                cpu.step(&mut Ahead { chip: &mut chip, undo: &mut undo });
                let head = cpu.pc24() <= pc && poll.mark.as_ref().is_some_and(|l| l.steps[0].is(cpu, chip.r));
                if head || undo.blocked {
                    undo.undo(cpu, &mut chip, b);
                    break;
                }
                undo.keep();
            } else {
                cpu.step(&mut chip);
            }
            if chip.r.clock >= chip.r.timer_next {
                chip.timer_matched();
                poll.on_cycle = false;
            }
            if compiled_from == AT_A_JUMP && !cpu.went_on_from(pc) {
                compiled_from = 0;
            }
            if cpu.pc24() < pc || cpu.pc24() == pc && !chip.moves(pc) {
                poll.looped(cpu, &mut chip, target);
            }
        }
        poll.park(cpu, &chip);
        (poll.parked.is_some() && chip.r.calm()).then_some(chip.r.timer_next)
    }

    /// The master cycle up to which the SA-1 leaves alone what the S-CPU reads of the chip
    /// (its registers, I-RAM and BW-RAM), if it can tell: until the timer next matches, while
    /// the SA-1 runs a polling loop as its last catching up left it, nothing the loop reads has
    /// changed and no interrupt is requested ([`Poll`]). It writes nothing then.
    pub fn quiet_until(&self, rom: &[u8], bwram: &[u8]) -> Option<u64> {
        let r = &self.r;
        let (l, _) = self.poll.parked(&self.cpu, r)?;
        (r.calm() && l.holds(r, &self.iram, &self.rom_map, rom, bwram)).then_some(r.timer_next)
    }

    /// [`Sa1::run_until`] for a debugger, an instruction at a time, so that the loop that runs
    /// them is the same as without one: it notes each instruction in `trace`, and meets what
    /// `watch` watches and the end of the instructions it steps (where the picture was is left
    /// at 0). With `stop`, it returns the first hit, before the instruction or after the one
    /// that made the access (with `skip_exec`, the next instruction is not one); without, it
    /// keeps them in [`Sa1Watch::passed`] and runs on. Up to the next instruction, it lets
    /// `run_until` do in one go what it does before running one: idle while held, halted,
    /// stopped or waiting (until the timer may end the wait), or reset the processor.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn run_until_debug(
        &mut self,
        target: u64,
        rom: &[u8],
        bwram: &mut [u8],
        mut trace: Option<&mut Vec<Sa1Step>>,
        mut watch: Option<&mut Sa1Watch>,
        stop: bool,
        mut skip_exec: bool,
    ) -> Option<Sa1Hit> {
        while self.r.clock < target {
            let (r, cpu) = (&self.r, &self.cpu);
            // The cases of `run_until`'s loop, in its order.
            let next = if r.held || r.waiting {
                target
            } else if r.reset_due {
                r.clock + 1
            } else if cpu.stopped {
                target
            } else if cpu.waiting && !(r.nmi_due || r.irq_line()) {
                target.min(r.timer_next).max(r.clock + 1)
            } else {
                // An instruction, or an interrupt taken before it; ending a WAI, the step only
                // idles.
                if !cpu.waiting
                    && cpu.pending.is_none()
                    && let Some(w) = watch.as_deref_mut()
                {
                    if !std::mem::take(&mut skip_exec) {
                        let stepped = w.steps.is_some_and(|s| s.ran == s.count);
                        if stepped || w.executes(cpu.pc24()) {
                            let hit = Sa1Hit { cpu: cpu.clone(), access: None, stepped, clock: r.clock, v: 0, h: 0 };
                            if stop {
                                return Some(hit);
                            }
                            w.passed.push(hit);
                        }
                    }
                    if let Some(s) = &mut w.steps {
                        s.ran += 1;
                    }
                }
                if !cpu.waiting
                    && let Some(trace) = trace.as_deref_mut()
                {
                    let op = Decoded::decode(cpu.pc24(), cpu.m8(), cpu.x8(), |a| self.peek(a, rom, bwram));
                    trace.push(Sa1Step { cpu: cpu.clone(), op, clock: r.clock, v: 0, h: 0 });
                }
                r.clock + 1
            };
            let Some(w) = watch.as_deref_mut().filter(|_| next == self.r.clock + 1 && !self.r.reset_due) else {
                self.run_until(next, rom, bwram);
                continue;
            };
            self.step_watched(rom, bwram, w);
            if let Some((access, clock)) = w.seen.take() {
                let hit = Sa1Hit { cpu: self.cpu.clone(), access: Some(access), stepped: false, clock, v: 0, h: 0 };
                if stop {
                    return Some(hit);
                }
                w.passed.push(hit);
            }
        }
        None
    }

    /// The step that [`Sa1::run_until`] takes from where it would run an instruction (or take
    /// an interrupt), its accesses noted in `watch`: a bus of its own, so that the loop of
    /// `run_until` stays as it is without a watch.
    fn step_watched(&mut self, rom: &[u8], bwram: &mut [u8], watch: &mut Sa1Watch) {
        let (cpu, chip) = self.chip(rom, bwram);
        let mut bus = Watched { chip, watch };
        cpu.step(&mut bus);
        if bus.chip.r.clock >= bus.chip.r.timer_next {
            bus.chip.timer_matched();
        }
    }

    /// The byte at `addr` as the SA-1 sees it, without effects (its registers read as open
    /// bus).
    pub fn peek(&self, addr: u32, rom: &[u8], bwram: &[u8]) -> u8 {
        peek(&self.r, &self.iram, &self.rom_map, rom, bwram, addr).unwrap_or(self.r.mdr)
    }
}

/// What runs the SA-1's code compiled, where it can, in place of the interpreter
/// ([`Sa1::run_compiled`], [`Sa1::run_ahead`]). It must leave the processor, the clock, the
/// byte on the bus and memory as the interpreter would.
pub trait Sa1Engine: std::any::Any + std::fmt::Debug + Send {
    /// Run instructions of `sa1` from where its processor is, in native mode with no interrupt
    /// to take, each that starts before master cycle `deadline` (the end of the run, or
    /// [`INSN_CYCLES`] before the timer's next match) and reaches nothing but memory
    /// ([`Sa1Run::page`]), the arithmetic unit ([`Sa1Run::arithmetic_read`],
    /// [`Sa1Run::arithmetic_write`]) and DMA ([`Sa1Run::dma_write`]): where it stops before
    /// `deadline`, the interpreter runs the next instruction, or the next ones ([`Sa1Stop::New`]).
    /// At the deadline, it goes on up to the one that [`Sa1Run::go_on`] gives, if it does.
    ///
    /// After an instruction whose next is at an address no later than its own (a jump back),
    /// but for a block move that goes on, the interpreter looks for a polling loop: it stops
    /// before one that goes to the head of the polling loop found ([`Sa1Run::head`]), or to a
    /// head whose jumps back to let go by before the next look have run out
    /// ([`Sa1Run::retries`]), which the interpreter runs and then looks; the others it counts
    /// down there.
    fn run(&mut self, sa1: &mut Sa1Run<'_, '_>, deadline: u64) -> Sa1Stop;
}

/// The head of no polling loop ([`Sa1Run::head`]).
pub const NO_HEAD: u32 = u32::MAX;

/// Where an [`Sa1Engine`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sa1Stop {
    /// Before an instruction that its compiled code does not run.
    Next,
    /// Before code that is new to it, which it leaves to the interpreter up to a jump: asking it
    /// at each instruction, and compiling the code that starts at some of them once they have run
    /// a few times, took a sixth of Super Mario RPG's slowest frames.
    New,
    /// At the deadline or past it.
    Deadline,
}

/// Compiled code may run the SA-1's next instruction: the processor runs, in native mode, and
/// takes no interrupt before it, nor at its end, as only the instructions that compiled code
/// leaves to the interpreter (writes of the registers, the flag I) and the timer's match may
/// request one.
fn compiled_may_run(cpu: &Cpu, r: &Regs) -> bool {
    let irq = r.irq_line() && !cpu.flag(flags::I);
    !(cpu.e || cpu.waiting || cpu.stopped || cpu.pending.is_some() || r.nmi_due || irq)
}

/// The SA-1 as an [`Sa1Engine`] runs it: its processor, between two instructions, and the
/// memories it reaches.
pub struct Sa1Run<'c, 'a> {
    pub cpu: &'c mut Cpu,
    chip: &'c mut Chip<'a>,
    map_id: u64,
    head: u32,
    retries: &'c mut [u16; POLL_SLOTS],
    /// It runs ahead of the S-CPU ([`Sa1::run_ahead`]).
    ahead: bool,
    /// The catching up to run through ([`Sa1Run::go_on`]).
    through: Option<&'c mut Sa1Syncs>,
}

/// What a page of [`PAGE_SIZE`] bytes of the SA-1's space holds, from an address that is a
/// multiple of it: memory, from an offset in it, that its accesses read and write as they
/// would bytes of an array (ROM ignoring writes), or something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sa1Page {
    Rom(usize),
    Iram(usize),
    Bwram(usize),
    /// The registers, open bus, the bitmap view of BW-RAM, or memory that repeats within the
    /// page (ROM or BW-RAM smaller than a page, the part of ROM that the end of a smaller one
    /// mirrors).
    Other,
}

/// What tells where the pages of the SA-1's space are ([`Sa1Run::page`]): while it stays the
/// same, so do they, and the memories they are in stay where they are in the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sa1Layout {
    /// The ROM map: a new number each time it is worked out.
    pub rom_map: u64,
    /// BMAP, which maps BW-RAM or its bitmap view at $6000-$7FFF.
    pub bmap: u8,
    /// The host addresses of I-RAM, BW-RAM and ROM, and the sizes of the last two.
    pub iram: usize,
    pub bwram: (usize, usize),
    pub rom: (usize, usize),
}

impl std::fmt::Debug for Sa1Run<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sa1Run").field("cpu", &self.cpu).field("clock", &self.chip.r.clock).finish_non_exhaustive()
    }
}

impl Sa1Run<'_, '_> {
    /// Master cycles since power-on that the SA-1 has run to.
    pub fn clock(&self) -> u64 {
        self.chip.r.clock
    }

    /// Compiled code has run to the deadline, to master cycle `clock`: the deadline up to which
    /// it is to go on from there, if it is, where the SA-1 catches up with a polling loop of the
    /// S-CPU that goes on alike ([`SysBus::skip_sa1_polling`]). Ending the catching up there and
    /// starting the next would leave the SA-1 as it is: it is not parked in a polling loop of its
    /// own ([`Poll::park`]), and neither the processor nor its interrupts have changed otherwise
    /// than by compiled code.
    pub fn go_on(&mut self, clock: u64) -> Option<u64> {
        let syncs = self.through.as_deref_mut()?;
        // It may have stopped short of the timer's match instead.
        if syncs.due().is_none_or(|at| clock < at) {
            return None;
        }
        let next = syncs.go_on(&self.chip.seen(clock, 0))?;
        (next <= self.chip.r.timer_next.saturating_sub(INSN_CYCLES)).then_some(next)
    }

    /// The last byte on its data bus.
    pub fn mdr(&self) -> u8 {
        self.chip.r.mdr
    }

    /// The SA-1 has run to master cycle `clock` (a multiple of [`CYCLE`]), leaving `mdr` on its
    /// data bus.
    pub fn ran(&mut self, clock: u64, mdr: u8) {
        debug_assert!(clock >= self.chip.r.clock && clock.is_multiple_of(CYCLE), "{clock}");
        (self.chip.r.clock, self.chip.r.mdr) = (clock, mdr);
    }

    /// The 24-bit address of the head of the polling loop found last ([`Poll::mark`]), or
    /// [`NO_HEAD`].
    pub fn head(&self) -> u32 {
        self.head
    }

    /// The jumps back to a loop's head that the finder of polling loops lets go by before it
    /// looks into the loop, at the head's slot ([`poll_slot`]).
    pub fn retries(&mut self) -> &mut [u16; POLL_SLOTS] {
        self.retries
    }

    /// What tells where the pages are now.
    pub fn layout(&self) -> Sa1Layout {
        let c = &*self.chip;
        Sa1Layout {
            rom_map: self.map_id,
            bmap: c.r.bmap,
            iram: c.iram.as_ptr() as usize,
            bwram: (c.bwram.as_ptr() as usize, c.bwram.len()),
            rom: (c.rom.as_ptr() as usize, c.rom.len()),
        }
    }

    /// What the page of `addr` (24 bits) holds.
    pub fn page(&self, addr: u32) -> Sa1Page {
        let addr = addr & 0xFF_FFFF & !(PAGE_SIZE as u32 - 1);
        let c = &*self.chip;
        match place(c.r, addr) {
            Place::Rom => {
                let base = c.rom_map[(addr >> 15) as usize & (CHUNKS - 1)];
                let o = base as usize + (addr as usize & 0x7FFF);
                if base != NO_ROM && o + PAGE_SIZE <= c.rom.len() { Sa1Page::Rom(o) } else { Sa1Page::Other }
            }
            Place::Iram(o) => Sa1Page::Iram(o),
            Place::Bwram(o) if c.bwram.len() >= PAGE_SIZE => Sa1Page::Bwram(o & (c.bwram.len() - 1)),
            _ => Sa1Page::Other,
        }
    }

    /// The memories: I-RAM, BW-RAM and ROM.
    pub fn memories(&mut self) -> (&mut [u8; IRAM_SIZE], &mut [u8], &[u8]) {
        let c = &mut *self.chip;
        (c.iram, c.bwram, c.rom)
    }

    /// The byte at `addr`, without effects, if it is memory (not the registers or open bus).
    pub fn peek(&self, addr: u32) -> Option<u8> {
        self.chip.memory(addr)
    }

    /// The register `a` of the arithmetic unit's result ([`ARITHMETIC_READS`]), as the SA-1
    /// reads it.
    pub fn arithmetic_read(&mut self, a: u16) -> u8 {
        debug_assert!(ARITHMETIC_READS.contains(&a), "{a:04X}");
        self.chip.sa1_read_reg(a)
    }

    /// Write `v` to the register `a` of the arithmetic unit's operation and operands
    /// ([`ARITHMETIC_WRITES`]), as the SA-1 does.
    pub fn arithmetic_write(&mut self, a: u16, v: u8) {
        debug_assert!(ARITHMETIC_WRITES.contains(&a), "{a:04X}");
        self.chip.write_reg(a, v, Side::Sa1);
    }

    /// Write the `n` low bytes of `value` to the registers of DMA from `a` on ([`DMA_WRITES`]),
    /// as an instruction of the SA-1 does that started at master cycle `clock`; the clock past
    /// the DMA that they start, if any. `None`, with none written, for an instruction that the
    /// interpreter is to run: running ahead, one that writes what the S-CPU sees ([`shown`]), or
    /// where DMA may go on to the timer's next match or requests an interrupt that is enabled.
    pub fn dma_write(&mut self, a: u16, value: u16, n: u16, clock: u64) -> Option<u64> {
        debug_assert!(DMA_WRITES.contains(&a) && DMA_WRITES.contains(&(a + n - 1)), "{n} at {a:04X}");
        let chip = &mut *self.chip;
        if self.ahead && (a..a + n).any(shown) {
            return None;
        }
        if (a..a + n).any(|a| chip.dma_starts(a)) {
            let room = chip.r.timer_next.saturating_sub(clock + INSN_CYCLES);
            if u64::from(chip.r.dtc) * chip.dma_cycles() >= room || chip.r.cie & irq::DMA != 0 {
                return None;
            }
        }
        chip.r.clock = clock;
        for (a, v) in (a..a + n).zip(value.to_le_bytes()) {
            chip.r.mdr = v;
            chip.write_reg(a, v, Side::Sa1);
        }
        Some(chip.r.clock)
    }
}

/// The byte at `addr` of the SA-1's space that is memory (ROM, I-RAM, BW-RAM and its bitmap
/// view), without effects.
fn peek(r: &Regs, iram: &[u8; IRAM_SIZE], rom_map: &[u32; CHUNKS], rom: &[u8], bwram: &[u8], addr: u32) -> Option<u8> {
    load(r, iram, rom_map, rom, bwram, place(r, addr), addr)
}

/// The byte at `addr`, which is at `place`, if it is memory.
#[inline(always)]
fn load(
    r: &Regs,
    iram: &[u8; IRAM_SIZE],
    rom_map: &[u32; CHUNKS],
    rom: &[u8],
    bwram: &[u8],
    place: Place,
    addr: u32,
) -> Option<u8> {
    match place {
        Place::Rom => {
            let base = rom_map[(addr >> 15) as usize & (CHUNKS - 1)];
            (base != NO_ROM).then(|| {
                let i = base as usize + (addr as usize & 0x7FFF);
                rom.get(i).copied().unwrap_or_else(|| rom[mirror(i, rom.len())])
            })
        }
        Place::Iram(o) => Some(iram[o]),
        Place::Bwram(o) => bw_offset(bwram, o).map(|o| bwram[o]),
        Place::Bitmap(o) => bitmap_byte(r, bwram, o).map(|(o, shift, mask)| bwram[o] >> shift & mask),
        Place::Register | Place::Open => None,
    }
}

/// What an address of the SA-1's space is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Rom,
    /// I-RAM at an offset: $0000-$07FF and $3000-$37FF of banks $00-$3F and $80-$BF.
    Iram(usize),
    /// BW-RAM at an offset (before its size wraps it): $6000-$7FFF there (the block that BMAP
    /// chooses) and banks $40-$4F.
    Bwram(usize),
    /// The bitmap view of BW-RAM, by dot: banks $60-$6F, and $6000-$7FFF when BMAP's bit 7
    /// chooses one of its blocks.
    Bitmap(usize),
    /// $2200-$23FF.
    Register,
    Open,
}

#[inline(always)]
fn place(r: &Regs, addr: u32) -> Place {
    let bank = (addr >> 16) as usize & 0xFF;
    let a = addr as usize & 0xFFFF;
    if bank & 0x40 == 0 {
        match a {
            0x8000.. => Place::Rom,
            0x0000..=0x07FF | 0x3000..=0x37FF => Place::Iram(a & (IRAM_SIZE - 1)),
            0x2200..=0x23FF => Place::Register,
            0x6000..=0x7FFF if r.bmap & 0x80 != 0 => Place::Bitmap(usize::from(r.bmap & 0x7F) * 0x2000 + (a - 0x6000)),
            0x6000..=0x7FFF => Place::Bwram(usize::from(r.bmap & 0x1F) * 0x2000 + (a - 0x6000)),
            _ => Place::Open,
        }
    } else {
        match bank {
            0xC0.. => Place::Rom,
            0x40..=0x4F => Place::Bwram((bank & 0x0F) << 16 | a),
            0x60..=0x6F => Place::Bitmap((bank & 0x0F) << 16 | a),
            _ => Place::Open,
        }
    }
}

/// `offset` in BW-RAM, which repeats over its size (a power of two); none without any.
fn bw_offset(bwram: &[u8], offset: usize) -> Option<usize> {
    (!bwram.is_empty()).then(|| offset & (bwram.len() - 1))
}

/// The byte of BW-RAM that dot `dot` of the bitmap view is in, its shift and its mask: two
/// dots a byte, the first in the low nibble, or with BBF's bit 7 four, the first in the low
/// bits.
fn bitmap_byte(r: &Regs, bwram: &[u8], dot: usize) -> Option<(usize, u32, u8)> {
    if r.bbf & 0x80 == 0 {
        Some((bw_offset(bwram, dot >> 1)?, (dot as u32 & 1) * 4, 0x0F))
    } else {
        Some((bw_offset(bwram, dot >> 2)?, (dot as u32 & 3) * 2, 0x03))
    }
}

/// Which processor writes a register: each has its own, and both those of character
/// conversion DMA ($2231-$2237).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Cpu,
    Sa1,
}

/// The chip with the memories it reaches: what its registers, its DMA and the SA-1's bus
/// work on.
struct Chip<'a> {
    r: &'a mut Regs,
    iram: &'a mut [u8; IRAM_SIZE],
    rom_map: &'a [u32; CHUNKS],
    rom: &'a [u8],
    bwram: &'a mut [u8],
}

impl Chip<'_> {
    /// What the S-CPU sees of it with the SA-1 at master cycle `clock` and quiet up to `quiet`.
    fn seen(&self, clock: u64, quiet: u64) -> Sa1Seen<'_> {
        let r = &*self.r;
        Sa1Seen { clock, quiet, line: r.cpu_irq_line(), converts: r.cc1, iram: self.iram, bwram: self.bwram }
    }
}

/// The registers' writes by the SA-1 that change what the S-CPU sees of the chip: SCNT
/// ($2209), with the flags and the message of SFR and the S-CPU's IRQ; CDMA ($2231), which
/// ends character conversion of type 1, by which the S-CPU reads BW-RAM; DDA ($2235-$2237),
/// which starts it, flagging it in SFR, or starts normal DMA. (The others leave alone what
/// the S-CPU sees, but for SNV and SIV, its vectors, which it fetches only once the SA-1
/// has caught up again.)
fn shown(a: u16) -> bool {
    matches!(a, 0x2209 | 0x2231 | 0x2235..=0x2237)
}

/// What a step of the SA-1 run ahead of the S-CPU has changed, besides its processor and what
/// [`Before`] keeps, to undo it ([`Sa1::run_ahead`]): the registers as its first access to
/// one found them, the bytes of memory it wrote (four at most: an interrupt's), and whether it
/// came to a write that [`shown`] names, which it left out ([`Ahead`]).
#[derive(Debug, Default)]
struct Undo {
    regs: Option<Regs>,
    /// Of I-RAM or else BW-RAM, by offset, with the value before, in the order written.
    written: [(bool, usize, u8); 4],
    len: usize,
    blocked: bool,
}

/// The processor and the registers that a step changes other than by its accesses to them:
/// the clock, the byte on the bus, and an NMI that the processor polls ([`Chip::interrupt`]).
struct Before {
    cpu: Cpu,
    clock: u64,
    mdr: u8,
    nmi_due: bool,
}

impl Before {
    fn of(cpu: &Cpu, r: &Regs) -> Self {
        Self { cpu: cpu.clone(), clock: r.clock, mdr: r.mdr, nmi_due: r.nmi_due }
    }
}

impl Undo {
    /// The step reads `addr` of `chip`: keep the registers as they were if it is one of them
    /// ([`Place::Register`]).
    #[inline(always)]
    fn reading(&mut self, chip: &Chip, addr: u32) {
        if addr & 0x40_0000 == 0 && addr & 0xFE00 == 0x2200 {
            self.regs.get_or_insert_with(|| chip.r.clone());
        }
    }

    /// The step writes `addr` of `chip`: keep what it changes, the registers as they were or
    /// the byte of memory; false, leaving it unwritten, for a register that [`shown`] names.
    fn writing(&mut self, chip: &Chip, addr: u32) -> bool {
        let offset = match place(chip.r, addr) {
            Place::Rom | Place::Open => None,
            Place::Register => {
                self.regs.get_or_insert_with(|| chip.r.clone());
                self.blocked |= shown(addr as u16);
                return !self.blocked;
            }
            Place::Iram(o) => Some((true, o, chip.iram[o])),
            Place::Bwram(o) => bw_offset(chip.bwram, o).map(|o| (false, o, chip.bwram[o])),
            Place::Bitmap(dot) => bitmap_byte(chip.r, chip.bwram, dot).map(|(o, ..)| (false, o, chip.bwram[o])),
        };
        if let Some(w) = offset {
            self.written[self.len] = w;
            self.len += 1;
        }
        true
    }

    /// The step stays.
    fn keep(&mut self) {
        (self.regs, self.len) = (None, 0);
    }

    /// Undo the step in `chip` from `before`, with the processor `cpu`.
    fn undo(&mut self, cpu: &mut Cpu, chip: &mut Chip, before: &Before) {
        if let Some(r) = self.regs.take() {
            *chip.r = r;
        }
        for &(iram, o, v) in self.written[..self.len].iter().rev() {
            if iram {
                chip.iram[o] = v;
            } else {
                chip.bwram[o] = v;
            }
        }
        (self.len, self.blocked) = (0, false);
        cpu.clone_from(&before.cpu);
        (chip.r.clock, chip.r.mdr, chip.r.nmi_due) = (before.clock, before.mdr, before.nmi_due);
    }
}

impl Chip<'_> {
    /// Let master cycles pass up to `until` (rounded up to a cycle of the SA-1), and the
    /// timer match in them.
    fn idle_until(&mut self, until: u64) {
        self.r.clock = self.r.clock.max(until.next_multiple_of(CYCLE));
        if self.r.clock >= self.r.timer_next {
            self.timer_matched();
        }
    }

    /// The timer has matched (once or more) by now.
    fn timer_matched(&mut self) {
        self.r.cfr |= irq::TIMER;
        self.r.schedule_timer(self.r.clock);
    }

    /// An interrupt would end a WAI.
    fn wakes(&self) -> bool {
        self.r.nmi_due || self.r.irq_line()
    }

    fn peek(&self, addr: u32) -> u8 {
        self.memory(addr).unwrap_or(self.r.mdr)
    }

    /// The byte at `addr`, without effects, if it is memory.
    fn memory(&self, addr: u32) -> Option<u8> {
        peek(self.r, self.iram, self.rom_map, self.rom, self.bwram, addr)
    }

    /// The instruction at `pc` is MVN or MVP, which goes back to itself until it is done: no
    /// polling loop, as it writes.
    fn moves(&self, pc: u32) -> bool {
        matches!(self.peek(pc), 0x44 | 0x54)
    }

    /// The bytes that the polling loop `l` reads hold the values they had.
    fn holds(&self, l: &Loop) -> bool {
        l.holds(self.r, self.iram, self.rom_map, self.rom, self.bwram)
    }

    /// Read `addr` as the SA-1 does; the master cycles it takes.
    fn access_read(&mut self, addr: u32) -> (u8, u64) {
        let place = place(self.r, addr);
        let cycles = if matches!(place, Place::Bwram(_) | Place::Bitmap(_)) { BWRAM_CYCLE } else { CYCLE };
        let v = match place {
            Place::Register => self.sa1_read_reg(addr as u16),
            _ => load(self.r, self.iram, self.rom_map, self.rom, self.bwram, place, addr).unwrap_or(self.r.mdr),
        };
        (v, cycles)
    }

    /// Write `addr` as the SA-1 does; the master cycles it takes.
    fn access_write(&mut self, addr: u32, value: u8) -> u64 {
        match place(self.r, addr) {
            Place::Rom | Place::Open => CYCLE,
            Place::Iram(o) => {
                self.iram[o] = value;
                CYCLE
            }
            Place::Register => {
                self.write_reg(addr as u16, value, Side::Sa1);
                CYCLE
            }
            Place::Bwram(o) => {
                if let Some(o) = bw_offset(self.bwram, o) {
                    self.bwram[o] = value;
                }
                BWRAM_CYCLE
            }
            Place::Bitmap(dot) => {
                if let Some((o, shift, mask)) = bitmap_byte(self.r, self.bwram, dot) {
                    let b = &mut self.bwram[o];
                    *b = (*b & !(mask << shift)) | (value & mask) << shift;
                }
                BWRAM_CYCLE
            }
        }
    }

    // ------------------------------------------------------------------ registers

    /// A register as the SA-1 reads it: $2301-$230D, else open bus.
    fn sa1_read_reg(&mut self, a: u16) -> u8 {
        let r = &mut *self.r;
        match a {
            0x2301 => r.cfr | r.smeg,
            0x2302 => {
                (r.hcr, r.vcr) = r.counters(r.clock);
                r.hcr as u8
            }
            0x2303 => (r.hcr >> 8) as u8,
            0x2304 => r.vcr as u8,
            0x2305 => (r.vcr >> 8) as u8,
            0x2306..=0x230A => (r.mr >> (8 * (a - 0x2306))) as u8,
            0x230B => u8::from(r.overflow) << 7,
            0x230C => self.bit_field() as u8,
            0x230D => {
                let v = (self.bit_field() >> 8) as u8;
                if self.r.vbd & 0x80 != 0 {
                    self.advance_bits();
                }
                v
            }
            _ => r.mdr,
        }
    }

    /// Write a register from `side`; whether the Super MMC's banks changed.
    fn write_reg(&mut self, a: u16, v: u8, side: Side) -> bool {
        let r = &mut *self.r;
        let word = |w: &mut u16, high: bool| {
            *w = if high { (*w & 0xFF) | u16::from(v) << 8 } else { (*w & 0xFF00) | u16::from(v) }
        };
        let odd = a & 1 != 0;
        match (side, a) {
            (Side::Cpu, 0x2200) => {
                if r.held && v & 0x20 == 0 {
                    r.reset_due = true;
                }
                r.waiting = v & 0x40 != 0;
                r.held = v & 0x20 != 0;
                r.smeg = v & 0x0F;
                if v & 0x80 != 0 {
                    r.cfr |= irq::CPU;
                }
                if v & 0x10 != 0 {
                    r.cfr |= irq::NMI;
                    if r.cie & irq::NMI != 0 {
                        r.nmi_due = true;
                    }
                }
            }
            (Side::Cpu, 0x2201) => r.sie = v & 0xA0,
            (Side::Cpu, 0x2202) => {
                r.cpu_irq &= v & 0x80 == 0;
                r.cpu_cc_irq &= v & 0x20 == 0;
            }
            (Side::Cpu, 0x2203 | 0x2204) => word(&mut r.crv, a == 0x2204),
            (Side::Cpu, 0x2205 | 0x2206) => word(&mut r.cnv, a == 0x2206),
            (Side::Cpu, 0x2207 | 0x2208) => word(&mut r.civ, a == 0x2208),
            (Side::Sa1, 0x2209) => {
                r.cpu_irq |= v & 0x80 != 0;
                r.ivsw = v & 0x40 != 0;
                r.nvsw = v & 0x10 != 0;
                r.cmeg = v & 0x0F;
            }
            (Side::Sa1, 0x220A) => {
                let enabled = v & !r.cie;
                r.cie = v & 0xF0;
                if enabled & r.cfr & irq::NMI != 0 {
                    r.nmi_due = true;
                }
            }
            (Side::Sa1, 0x220B) => r.cfr &= !(v & 0xF0),
            (Side::Sa1, 0x220C | 0x220D) => word(&mut r.snv, odd),
            (Side::Sa1, 0x220E | 0x220F) => word(&mut r.siv, odd),
            (Side::Sa1, 0x2210) => {
                let now = r.clock;
                let (h, v_count) = r.counters(now);
                r.tmc = v & 0x83;
                r.set_counters(now, h, v_count);
                r.schedule_timer(now);
            }
            (Side::Sa1, 0x2211) => {
                r.set_counters(r.clock, 0, 0);
                r.schedule_timer(r.clock);
            }
            (Side::Sa1, 0x2212..=0x2215) => {
                let w = if a < 0x2214 { &mut r.hcnt } else { &mut r.vcnt };
                word(w, odd);
                *w &= 0x1FF;
                r.schedule_timer(r.clock);
            }
            (Side::Cpu, 0x2220..=0x2223) => {
                let i = usize::from(a - 0x2220);
                let changed = r.banks[i] != v;
                r.banks[i] = v;
                return changed;
            }
            (Side::Cpu, 0x2224) => r.bmaps = v,
            (Side::Sa1, 0x2225) => r.bmap = v,
            (Side::Cpu, 0x2226) => r.sbwe = v,
            (Side::Sa1, 0x2227) => r.cbwe = v,
            (Side::Cpu, 0x2228) => r.bwpa = v,
            (Side::Cpu, 0x2229) => r.siwp = v,
            (Side::Sa1, 0x222A) => r.ciwp = v,
            (Side::Sa1, 0x2230) => {
                r.dcnt = v;
                if v & 0x80 == 0 {
                    r.cc2_line = 0;
                }
            }
            (_, 0x2231) => {
                r.cdma = v;
                if v & 0x80 != 0 {
                    r.cc1 = false;
                }
            }
            (_, 0x2232..=0x2234) => {
                let shift = 8 * u32::from(a - 0x2232);
                r.sda = (r.sda & !(0xFF << shift)) | u32::from(v) << shift;
            }
            (_, 0x2235..=0x2237) => {
                let shift = 8 * u32::from(a - 0x2235);
                r.dda = (r.dda & !(0xFF << shift)) | u32::from(v) << shift;
                self.dda_written(a);
            }
            (Side::Sa1, 0x2238 | 0x2239) => word(&mut r.dtc, a == 0x2239),
            (Side::Sa1, 0x223F) => r.bbf = v,
            (Side::Sa1, 0x2240..=0x224F) => {
                r.brf[usize::from(a & 0x0F)] = v;
                // Type 2 converts a line as its eighth dot is written.
                if a & 7 == 7 && r.dcnt & 0xB0 == 0xA0 {
                    self.convert_line();
                }
            }
            (Side::Sa1, 0x2250) => {
                r.mcnt = v & 3;
                if v & 2 != 0 {
                    r.mr = 0;
                    r.overflow = false;
                }
            }
            (Side::Sa1, 0x2251 | 0x2252) => word(&mut r.ma, a == 0x2252),
            (Side::Sa1, 0x2253) => word(&mut r.mb, false),
            (Side::Sa1, 0x2254) => {
                word(&mut r.mb, true);
                self.arithmetic();
            }
            (Side::Sa1, 0x2258) => {
                r.vbd = v;
                if v & 0x80 == 0 {
                    self.advance_bits();
                }
            }
            (Side::Sa1, 0x2259..=0x225B) => {
                let shift = 8 * u32::from(a - 0x2259);
                r.va = (r.va & !(0xFF << shift)) | u32::from(v) << shift;
                if a == 0x225B {
                    r.vbit = 0;
                }
            }
            _ => {}
        }
        false
    }

    // ------------------------------------------------------------------ arithmetic

    /// The operation of MCNT, as MB's high byte is written: a signed multiplication of MA by
    /// MB, a division of MA (signed) by MB (unsigned) into a quotient (bits 0-15) and a
    /// remainder that is never negative (bits 16-31), or a cumulative sum of products in 40
    /// bits.
    ///
    /// Not documented, and chosen so: a product fills all 40 bits, as the sum would; a
    /// division by zero gives a quotient of $FFFF and the dividend as the remainder; the
    /// overflow flag says the sum left the range of 40 signed bits. A multiplication and a
    /// sum clear MB and keep MA for the next; a division clears both.
    fn arithmetic(&mut self) {
        let r = &mut *self.r;
        let product = i64::from(r.ma as i16) * i64::from(r.mb as i16);
        if r.mcnt & 2 != 0 {
            let sum = ((r.mr << 24) as i64 >> 24) + product;
            r.overflow = !(-(1 << 39)..1 << 39).contains(&sum);
            r.mr = sum as u64 & MR_MASK;
            r.mb = 0;
        } else if r.mcnt & 1 != 0 {
            let (dividend, divisor) = (i32::from(r.ma as i16), i32::from(r.mb));
            let (quotient, remainder) = if divisor == 0 {
                (0xFFFF, dividend as u16)
            } else {
                let rem = dividend.rem_euclid(divisor);
                (((dividend - rem) / divisor) as u16, rem as u16)
            };
            r.mr = u64::from(remainder) << 16 | u64::from(quotient);
            r.ma = 0;
            r.mb = 0;
        } else {
            r.mr = product as u64 & MR_MASK;
            r.mb = 0;
        }
    }

    // ------------------------------------------------------------------ bit fields

    /// The 16 bits from the field pointer on: the 3 bytes at VA, from bit `vbit`.
    fn bit_field(&self) -> u16 {
        let va = self.r.va;
        let bytes = (0..3).fold(0u32, |acc, i| acc | u32::from(self.peek((va + i) & 0xFF_FFFF)) << (8 * i));
        (bytes >> self.r.vbit) as u16
    }

    /// Move the field pointer past a field of VBD's length.
    fn advance_bits(&mut self) {
        let r = &mut *self.r;
        let len = match r.vbd & 0x0F {
            0 => 16,
            n => u32::from(n),
        };
        let bit = u32::from(r.vbit) + len;
        r.va = (r.va + (bit >> 3)) & 0xFF_FFFF;
        r.vbit = (bit & 7) as u8;
    }

    // ------------------------------------------------------------------ DMA

    /// Writing the register `a` starts normal DMA: that to I-RAM starts with DDA's middle byte,
    /// that to BW-RAM with its high byte.
    fn dma_starts(&self, a: u16) -> bool {
        let to_bwram = self.r.dcnt & 0x04 != 0;
        self.r.dcnt & 0xB0 == 0x80 && a == if to_bwram { 0x2237 } else { 0x2236 }
    }

    /// Master cycles that normal DMA takes for a byte: a cycle, or two with BW-RAM.
    fn dma_cycles(&self) -> u64 {
        if self.r.dcnt & 0x07 == 0 { CYCLE } else { BWRAM_CYCLE }
    }

    /// DDA's byte at `a` was written, which may start normal DMA ([`Chip::dma_starts`]), or, its
    /// middle byte, character conversion of type 1.
    fn dda_written(&mut self, a: u16) {
        if self.dma_starts(a) {
            self.normal_dma();
        } else if self.r.dcnt & 0xB0 == 0xB0 && a == 0x2236 {
            // The S-CPU's DMA reads the characters from BW-RAM from now on, which an IRQ tells
            // it.
            self.r.cc1 = true;
            self.r.cc1_chars = 0;
            self.r.cpu_cc_irq = true;
        }
    }

    /// Normal DMA: DTC bytes from SDA (ROM, BW-RAM or I-RAM) to DDA (I-RAM or BW-RAM), in
    /// [`Chip::dma_cycles`] each, while the SA-1 waits; then its interrupt. A transfer between two
    /// places of the same memory moves nothing.
    fn normal_dma(&mut self) {
        let (src, to_bwram) = (self.r.dcnt & 3, self.r.dcnt & 0x04 != 0);
        let valid = matches!((src, to_bwram), (0, _) | (1, false) | (2, true));
        let cycles = self.dma_cycles();
        for _ in 0..self.r.dtc {
            let (s, d) = (self.r.sda, self.r.dda);
            if valid {
                let v = match src {
                    0 => self.peek(s),
                    1 => bw_offset(self.bwram, s as usize).map_or(self.r.mdr, |o| self.bwram[o]),
                    _ => self.iram[s as usize & (IRAM_SIZE - 1)],
                };
                if to_bwram {
                    if let Some(o) = bw_offset(self.bwram, d as usize) {
                        self.bwram[o] = v;
                    }
                } else {
                    self.iram[d as usize & (IRAM_SIZE - 1)] = v;
                }
            }
            self.r.sda = (s + 1) & 0xFF_FFFF;
            self.r.dda = (d + 1) & 0xFF_FFFF;
            self.r.clock += cycles;
        }
        self.r.dtc = 0;
        self.r.cfr |= irq::DMA;
    }

    /// Bits a dot of character conversion: 8, 4 or 2 (CDMA bits 0-1).
    fn cc_depth(&self) -> usize {
        8 >> (self.r.cdma & 3).min(2)
    }

    /// The byte the S-CPU reads at `offset` of BW-RAM while character conversion of type 1 runs.
    ///
    /// The addresses from SDA upward stand for the bitmap as characters, left to right and then
    /// top to bottom. In the bitmap a line of 8 dots takes as many bytes as a dot has bits, the
    /// first dot in the lowest bits, and a line of the bitmap holds CDMA's width of characters.
    /// Reading a character's first byte converts it into the half of the I-RAM buffer that the
    /// previous character did not go to; its other bytes come from that half. Without BW-RAM
    /// the read is open bus.
    fn cc1_read(&mut self, offset: usize) -> u8 {
        if self.bwram.is_empty() {
            return self.r.mdr;
        }
        let depth = self.cc_depth();
        let char_bytes = 8 * depth;
        let sda = self.r.sda as usize;
        let wrap = self.bwram.len() - 1;
        let pos = offset.wrapping_sub(sda) & wrap;
        let (n, byte) = (pos / char_bytes, pos % char_bytes);
        let half = if byte == 0 {
            let half = self.r.cc1_chars as usize & 1;
            // Widths 6 and 7 are reserved: taken as the largest, 32 characters.
            let width = 1usize << (self.r.cdma >> 2 & 7).min(5);
            let top_left = sda + (n / width) * 8 * width * depth + (n % width) * depth;
            for y in 0..8 {
                let line = top_left + y * width * depth;
                let dots = (0..depth).fold(0u64, |acc, i| acc | u64::from(self.bwram[(line + i) & wrap]) << (8 * i));
                for (p, &plane) in planar(dots, depth).iter().enumerate().take(depth) {
                    // Planes go in pairs of 16 bytes, a line's two bytes next to each other.
                    let index = p / 2 * 16 + y * 2 + p % 2;
                    self.iram[cc_buffer_slot(self.r.dda, char_bytes, half, index)] = plane;
                }
            }
            self.r.cc1_chars = self.r.cc1_chars.wrapping_add(1);
            half
        } else {
            self.r.cc1_chars.wrapping_sub(1) as usize & 1
        };
        self.iram[cc_buffer_slot(self.r.dda, char_bytes, half, byte)]
    }

    /// Character conversion of type 2: the line of 8 dots in BRF's half just written goes
    /// into I-RAM as a line of a character, at DDA's two characters, the lines of the first
    /// then of the second.
    fn convert_line(&mut self) {
        let depth = self.cc_depth();
        let line = usize::from(self.r.cc2_line);
        let dots = self.r.brf[(line & 1) * 8..][..8]
            .iter()
            .enumerate()
            .fold(0u64, |acc, (x, &d)| acc | u64::from(d) << (x * depth));
        let base = (self.r.dda as usize & (IRAM_SIZE - 1) & !(16 * depth - 1)) + (line & 8) * depth + (line & 7) * 2;
        for (p, &plane) in planar(dots, depth)[..depth].iter().enumerate() {
            self.iram[(base + ((p & 6) << 3) + (p & 1)) & (IRAM_SIZE - 1)] = plane;
        }
        self.r.cc2_line = (self.r.cc2_line + 1) & 15;
    }
}

/// The planes of a line of 8 dots of `depth` bits each, the first dot in the lowest bits of
/// `dots`: plane p has bit p of each dot, the first dot in bit 7.
fn planar(dots: u64, depth: usize) -> [u8; 8] {
    let mut planes = [0; 8];
    for x in 0..8 {
        let dot = dots >> (x * depth);
        for (p, plane) in planes.iter_mut().enumerate().take(depth) {
            *plane |= ((dot >> p & 1) as u8) << (7 - x);
        }
    }
    planes
}

/// Where byte `index` of half `half` of the character conversion buffer is in I-RAM. The buffer
/// holds two characters of `char_bytes` from DDA; only DDA's low bits count, so that a buffer
/// not aligned to its size wraps inside its block.
fn cc_buffer_slot(dda: u32, char_bytes: usize, half: usize, index: usize) -> usize {
    let dda = dda as usize;
    let mask = 2 * char_bytes - 1;
    (dda & !mask | (dda + half * char_bytes + index) & mask) & (IRAM_SIZE - 1)
}

impl cpu::Bus for Chip<'_> {
    #[inline(always)]
    fn read(&mut self, addr: u32) -> u8 {
        // ROM, which most reads are (the code's fetches among them), straight from the MMC's
        // map, without working out the place of the address: the pieces that the map gives an
        // offset are those that `place` finds ROM. The others, and ROM past the end of one
        // smaller than a piece (which `load` mirrors), go the long way.
        let base = self.rom_map[(addr >> 15) as usize & (CHUNKS - 1)];
        let v = match self.rom.get(base as usize + (addr as usize & 0x7FFF)) {
            Some(&v) if base != NO_ROM => {
                self.r.clock += CYCLE;
                v
            }
            _ => {
                let (v, cycles) = self.access_read(addr);
                self.r.clock += cycles;
                v
            }
        };
        self.r.mdr = v;
        v
    }

    #[inline(always)]
    fn write(&mut self, addr: u32, value: u8) {
        self.r.mdr = value;
        let cycles = self.access_write(addr, value);
        self.r.clock += cycles;
    }

    #[inline(always)]
    fn idle(&mut self) {
        self.r.clock += CYCLE;
    }

    /// The SA-1's vectors are its registers: CRV for reset, CNV for NMI and CIV for IRQ, in
    /// native mode.
    fn vector(&mut self, addr: u32) -> u8 {
        let r = &*self.r;
        let v = match addr {
            0xFFFC | 0xFFFD => r.crv,
            0xFFEA | 0xFFEB => r.cnv,
            0xFFEE | 0xFFEF => r.civ,
            _ => return self.read(addr),
        };
        let v = if addr & 1 == 0 { v as u8 } else { (v >> 8) as u8 };
        self.r.clock += CYCLE;
        self.r.mdr = v;
        v
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        if self.r.nmi_due {
            self.r.nmi_due = false;
            return Some(Interrupt::Nmi);
        }
        self.r.irq_line().then_some(Interrupt::Irq)
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        if self.r.nmi_due {
            return Some(Interrupt::Nmi);
        }
        self.r.irq_line().then_some(Interrupt::Irq)
    }
}

/// The SA-1's bus with a debugger's watch, which notes its accesses (a vector's fetch as a
/// read of its address).
struct Watched<'a, 'w> {
    chip: Chip<'a>,
    watch: &'w mut Sa1Watch,
}

impl Watched<'_, '_> {
    fn note(&mut self, clock: u64, addr: u32, value: u8, write: bool) -> u8 {
        self.watch.note(Sa1Access { addr, value, write }, clock);
        value
    }
}

impl cpu::Bus for Watched<'_, '_> {
    fn read(&mut self, addr: u32) -> u8 {
        let clock = self.chip.r.clock;
        let v = self.chip.read(addr);
        self.note(clock, addr, v, false)
    }

    fn write(&mut self, addr: u32, value: u8) {
        let clock = self.chip.r.clock;
        self.chip.write(addr, value);
        self.note(clock, addr, value, true);
    }

    fn idle(&mut self) {
        self.chip.idle();
    }

    fn vector(&mut self, addr: u32) -> u8 {
        let clock = self.chip.r.clock;
        let v = self.chip.vector(addr);
        self.note(clock, addr, v, false)
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        self.chip.interrupt()
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        self.chip.peek_interrupt()
    }
}

/// The SA-1's bus while it runs ahead of the S-CPU ([`Sa1::run_ahead`]), which keeps in `undo`
/// what a step changes: a bus of its own, so that the loop of [`Sa1::run_until`] stays as it
/// is otherwise. A write that [`shown`] names is left out, and so are the step's writes of the
/// registers after it: the step is undone.
struct Ahead<'c, 'a> {
    chip: &'c mut Chip<'a>,
    undo: &'c mut Undo,
}

impl cpu::Bus for Ahead<'_, '_> {
    #[inline(always)]
    fn read(&mut self, addr: u32) -> u8 {
        self.undo.reading(self.chip, addr);
        self.chip.read(addr)
    }

    #[inline(always)]
    fn write(&mut self, addr: u32, value: u8) {
        if self.undo.writing(self.chip, addr) {
            self.chip.write(addr, value);
        }
    }

    #[inline(always)]
    fn idle(&mut self) {
        self.chip.idle();
    }

    fn vector(&mut self, addr: u32) -> u8 {
        self.chip.vector(addr)
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        self.chip.interrupt()
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        self.chip.peek_interrupt()
    }
}

// ---------------------------------------------------------------------- the S-CPU's side

/// A step of the S-CPU run for [`SysBus::earliest_sa1_sync`]: it reads memory without effects
/// and times its cycles by their speed and the DRAM's refresh, which DMA and HDMA only add to,
/// and notes the first master cycle at which it has the SA-1 catch up: an access to the chip's
/// registers, I-RAM or BW-RAM (a read 4 master cycles before its cycle's end, a write at the
/// end), the fetch of a vector that the chip may supply (after it), the end of a write of
/// $420B, which starts DMA a cycle after the one that follows (the bound is early by that
/// cycle, which only leaves the SA-1 less far ahead), or the end of the tick of the clock in
/// which its periodic catching up comes due ([`SysBus::events`]).
struct Reach<'a> {
    bus: &'a SysBus,
    clock: u64,
    /// The refresh of the line, until a tick has gone past it.
    refresh: u64,
    first: Option<u64>,
}

impl Reach<'_> {
    /// A tick of the clock of `cycles`, and the events due at its end that move the clock or
    /// have the SA-1 catch up, in their order: the refresh, then the periodic catching up.
    fn tick(&mut self, cycles: u64) {
        self.clock += cycles;
        if self.clock >= self.refresh {
            self.refresh = u64::MAX;
            self.clock += REFRESH_CYCLES;
        }
        if self.clock >= self.bus.sa1_sync {
            self.catch_up();
        }
    }

    /// The SA-1 catches up here, if it has not already.
    fn catch_up(&mut self) {
        self.first.get_or_insert(self.clock);
    }

    /// A cycle accessing `addr`, a read's two ticks or another's one, which has the SA-1 catch
    /// up at the access if it `reaches` it.
    fn cycle(&mut self, addr: u32, reaches: bool, read: bool) {
        let speed = self.bus.speed(addr);
        self.tick(if read { speed - 4 } else { speed });
        if reaches {
            self.catch_up();
        }
        if read {
            self.tick(4);
        }
    }
}

impl cpu::Bus for Reach<'_> {
    fn read(&mut self, addr: u32) -> u8 {
        self.cycle(addr, self.bus.reaches_sa1(addr), true);
        self.bus.peek(addr)
    }

    fn write(&mut self, addr: u32, _: u8) {
        let dma = addr & 0x40_0000 == 0 && addr & 0xFFFF == 0x420B;
        self.cycle(addr, dma || self.bus.reaches_sa1(addr), false);
    }

    fn idle(&mut self) {
        self.tick(FAST);
    }

    fn vector(&mut self, addr: u32) -> u8 {
        self.cycle(addr, false, true);
        if matches!(addr, 0xFFEA | 0xFFEB | 0xFFEE | 0xFFEF) {
            self.catch_up();
        }
        self.bus.peek(addr)
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        None
    }

    /// The interrupt requested as the step starts, which the poll in its last cycle finds
    /// too, unless an event requests it in between. The read that an interrupt makes of an
    /// instruction's second cycle (of one of a byte and two cycles), left out then, reaches
    /// the chip only where the opcode's fetch before it does, but at the end of a memory.
    fn peek_interrupt(&self) -> Option<Interrupt> {
        self.bus.peek_interrupt()
    }
}

/// Instructions of an iteration of a polling loop, at most.
const POLL_INSNS: usize = 16;
/// Bytes of memory that an iteration of a polling loop reads, at most.
const POLL_READS: usize = 24;
/// Jumps back to a loop's head to let go by, after an iteration that turned out not to be one of
/// a polling loop, before recording another: most loops are not, and run slower while recorded.
/// Each such iteration doubles them for the next, up to the second.
const POLL_RETRY: u16 = 16;
const POLL_RETRY_MAX: u16 = 1024;
/// Loops that count them apart, by the addresses of their heads ([`poll_slot`]).
pub const POLL_SLOTS: usize = 256;

/// Where the loop whose head is at `head` (24 bits) counts its jumps back: loops that share a
/// slot share the count.
pub fn poll_slot(head: u32) -> usize {
    (head ^ head >> 8) as usize % POLL_SLOTS
}

/// The polling loop that the SA-1 last ran, by which it goes past the iterations that would
/// do what the one recorded did, and the iteration it records.
///
/// An iteration is recorded from a jump back (a loop's head) to the next return to the same
/// program counter: the bytes of memory it reads, and whether it does anything else that the
/// next iteration may not do alike: a write, a read of a register (which may have effects or
/// change with time), the fetch of a vector, an interrupt requested, a match of the timer. If
/// it did nothing else and came back to the same registers and the same byte on the bus, it is
/// a [`Loop`]: from those registers, while the bytes it read hold the same values, an iteration
/// reads the same bytes, takes the same cycles and comes back to them. A recording may go on
/// from one catching up to the next, while the S-CPU changes memory: it holds the value each
/// byte had through it (a byte read with two values ends it), so that the bytes holding those
/// values again later has the next iteration do the same. Two chips are alike whatever this
/// holds: it only makes the SA-1 faster.
///
/// Where a catching up ends with the processor as it was at a step of the polling loop's
/// iteration, while the bytes the loop reads hold their values, it is parked there: from
/// there, it runs iterations of the loop (until an interrupt or a match of the timer). The
/// next catching up goes to its end at once, to the step where the processor would be, if the
/// bytes still hold their values and no interrupt is requested ([`Poll::jump`]). Until the
/// timer matches, nothing the parked SA-1 does changes what the S-CPU sees
/// ([`Sa1::quiet_until`]).
#[derive(Debug, Clone, Default)]
struct Poll {
    mark: Option<Loop>,
    rec: Option<Recording>,
    retries: Retries,
    /// Where the last catching up ended, if the processor was parked there.
    parked: Option<Parked>,
    /// While it runs: the processor has come to the loop's head, or started parked; else it is
    /// not looked for among the steps where the catching up ends.
    on_cycle: bool,
    /// The steps of a recording that ended, to record the next into.
    spare: Vec<Step>,
}

/// The jumps back to let go by before recording an iteration, by the slots of the loops' heads
/// ([`poll_slot`]). Games go from loop to loop many times a frame: with one count for all of them,
/// Kirby Super Deluxe had its loop over the game's objects recorded again and again, and its
/// polling loop go on unrecorded for a while each time.
#[derive(Debug, Clone)]
struct Retries {
    /// Those to let go by now, which compiled code counts down too ([`Sa1Run::retries`]).
    left: [u16; POLL_SLOTS],
    /// Those to let go by after the next iteration recorded that is not a polling loop's.
    next: [u16; POLL_SLOTS],
}

impl Default for Retries {
    fn default() -> Self {
        Self { left: [0; POLL_SLOTS], next: [POLL_RETRY; POLL_SLOTS] }
    }
}

impl Retries {
    /// A jump back to `head`: let it go by, or else an iteration is to be recorded.
    fn let_by(&mut self, head: u32) -> bool {
        let left = &mut self.left[poll_slot(head)];
        let by = *left > 0;
        *left -= u16::from(by);
        by
    }

    /// An iteration from `head` was one of a polling loop, or one recorded was not. A loop that
    /// has polled is likely to poll again with other values, and then lets few go by at first.
    fn recorded(&mut self, head: u32, polls: bool) {
        let slot = poll_slot(head);
        let (left, next) = (&mut self.left[slot], &mut self.next[slot]);
        (*left, *next) = if polls { (0, 0) } else { (*next, (2 * *next).clamp(1, POLL_RETRY_MAX)) };
    }
}

/// At which step of the polling loop the SA-1 was parked ([`Loop::steps`]), and when.
#[derive(Debug, Clone)]
struct Parked {
    step: usize,
    clock: u64,
}

impl PartialEq for Poll {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for Poll {}

/// A polling loop: where each instruction of an iteration starts (from its head, the first),
/// the master cycles of an iteration, and the bytes of memory it reads, by runs of addresses
/// one after the other.
#[derive(Debug, Clone)]
struct Loop {
    steps: Vec<Step>,
    period: u64,
    reads: Vec<(u32, Vec<u8>)>,
}

/// The processor and the byte on the bus before an instruction of an iteration, and the
/// master cycles from the start of the iteration.
#[derive(Debug, Clone)]
struct Step {
    at: u64,
    cpu: Cpu,
    mdr: u8,
}

impl Step {
    fn is(&self, cpu: &Cpu, r: &Regs) -> bool {
        *cpu == self.cpu && r.mdr == self.mdr
    }
}

impl Loop {
    /// The loop of an iteration that has read `reads`.
    fn new(steps: Vec<Step>, period: u64, reads: &Reads) -> Self {
        let mut at = reads.at[..reads.len].to_vec();
        at.sort_unstable_by_key(|&(a, _)| a);
        let mut runs: Vec<(u32, Vec<u8>)> = Vec::new();
        for (a, v) in at {
            match runs.last_mut() {
                Some((start, bytes)) if *start + bytes.len() as u32 == a => bytes.push(v),
                _ => runs.push((a, vec![v])),
            }
        }
        Self { steps, period, reads: runs }
    }

    /// The bytes it reads hold the values they had, in the SA-1's space as `r` has it.
    fn holds(&self, r: &Regs, iram: &[u8; IRAM_SIZE], rom_map: &[u32; CHUNKS], rom: &[u8], bwram: &[u8]) -> bool {
        self.reads.iter().all(|(addr, bytes)| match span(r, iram, rom_map, rom, bwram, *addr, bytes.len()) {
            Some(memory) => memory == &bytes[..],
            None => bytes.iter().zip(*addr..).all(|(&v, a)| peek(r, iram, rom_map, rom, bwram, a) == Some(v)),
        })
    }
}

/// The `len` bytes of memory from `addr` on, if they lie one after the other in ROM, I-RAM or
/// BW-RAM.
fn span<'m>(
    r: &Regs,
    iram: &'m [u8; IRAM_SIZE],
    rom_map: &[u32; CHUNKS],
    rom: &'m [u8],
    bwram: &'m [u8],
    addr: u32,
    len: usize,
) -> Option<&'m [u8]> {
    let last = addr + len as u32 - 1;
    match (place(r, addr), place(r, last)) {
        (Place::Rom, Place::Rom) if addr >> 15 == last >> 15 => {
            let base = rom_map[(addr >> 15) as usize & (CHUNKS - 1)];
            let i = base as usize + (addr as usize & 0x7FFF);
            if base == NO_ROM { None } else { rom.get(i..i + len) }
        }
        (Place::Iram(o), Place::Iram(e)) if e == o + len - 1 => Some(&iram[o..=e]),
        (Place::Bwram(o), Place::Bwram(e)) if e == o + len - 1 && !bwram.is_empty() => {
            let o = o & (bwram.len() - 1);
            bwram.get(o..o + len)
        }
        _ => None,
    }
}

/// An iteration being recorded from master cycle `start`: where each instruction started
/// (the first at the head), where the processor and the clock were after the last (anything
/// else running the processor ends the recording), what the instructions read; `pure` while
/// they have done nothing else.
#[derive(Debug, Clone)]
struct Recording {
    start: u64,
    steps: Vec<Step>,
    cpu: Cpu,
    clock: u64,
    reads: Reads,
    pure: bool,
}

/// Bytes of memory read, by address, with their values.
#[derive(Debug, Clone)]
struct Reads {
    at: [(u32, u8); POLL_READS],
    len: usize,
}

impl Reads {
    fn new() -> Self {
        Self { at: [(0, 0); POLL_READS], len: 0 }
    }

    /// Note that `addr` read `value`: false if it read another value before, or if there is
    /// no room for it.
    fn note(&mut self, addr: u32, value: u8) -> bool {
        if let Some(&(_, seen)) = self.at[..self.len].iter().find(|&&(a, _)| a == addr) {
            return seen == value;
        }
        if self.len == POLL_READS {
            return false;
        }
        self.at[self.len] = (addr, value);
        self.len += 1;
        true
    }
}

impl Poll {
    /// The processor has just jumped back, to the head of a loop: go past the iterations of
    /// the polling loop that it is the head of, up to `target` and before the timer's next
    /// match, if the bytes it reads still hold their values; else record an iteration from
    /// here, unless one was recorded from it not long ago ([`Retries`]).
    #[cold]
    #[inline(never)]
    fn looped(&mut self, cpu: &Cpu, chip: &mut Chip, target: u64) {
        if let Some(l) = &self.mark
            && l.steps[0].is(cpu, chip.r)
        {
            self.on_cycle = true;
            let r = &*chip.r;
            // Each skipped iteration ends before the timer matches, the last no later than
            // `target`: where the loop of `Sa1::run_until` would have stopped.
            let room = target.saturating_sub(r.clock).min(r.timer_next.saturating_sub(r.clock + 1));
            let skip = room / l.period;
            // One that the timer requested as it matched within the jump comes first.
            if skip == 0 || !r.calm() {
                return;
            }
            // No interrupt is requested: the processor polled them at the end of the jump, and
            // takes none. One that comes takes a write or the timer.
            if chip.holds(l) {
                chip.r.clock += skip * l.period;
                self.retries.recorded(cpu.pc24(), true);
                return;
            }
            // Memory has changed: the loop may wait on with other values.
        } else if self.retries.let_by(cpu.pc24()) {
            return;
        }
        let start = chip.r.clock;
        let mut steps = std::mem::take(&mut self.spare);
        steps.clear();
        steps.push(Step { at: 0, cpu: cpu.clone(), mdr: chip.r.mdr });
        self.rec = Some(Recording { start, steps, cpu: cpu.clone(), clock: start, reads: Reads::new(), pure: true });
    }

    /// The polling loop and the step of it where the SA-1 is parked, if it is: it has not run
    /// since its last catching up left it there.
    fn parked(&self, cpu: &Cpu, r: &Regs) -> Option<(&Loop, usize)> {
        let (l, p) = (self.mark.as_ref()?, self.parked.as_ref()?);
        (l.steps[p.step].is(cpu, r) && r.clock == p.clock).then_some((l, p.step))
    }

    /// Run the SA-1 parked at `step` up to `target` at once, if the bytes the loop reads hold
    /// their values, no interrupt is requested and the timer does not match before: to the
    /// first step of an iteration that starts at or after `target`, as [`Sa1::run_until`] would
    /// have.
    fn jump(&mut self, step: usize, cpu: &mut Cpu, chip: &mut Chip, target: u64) -> bool {
        let Some(l) = &self.mark else { return false };
        let r = &*chip.r;
        if r.clock >= target || !r.calm() || !chip.holds(l) {
            return false;
        }
        // Master cycles from the start of an iteration to `target`, and the step there.
        let from = l.steps[step].at;
        let to = from + (target - r.clock);
        let (iterations, rest) = (to / l.period, to % l.period);
        let (next, at) = match l.steps.iter().position(|s| s.at >= rest) {
            Some(i) => (i, iterations * l.period + l.steps[i].at),
            None => (0, (iterations + 1) * l.period),
        };
        let clock = r.clock + (at - from);
        if clock >= r.timer_next {
            return false;
        }
        let s = &l.steps[next];
        cpu.clone_from(&s.cpu);
        (chip.r.clock, chip.r.mdr) = (clock, s.mdr);
        self.parked = Some(Parked { step: next, clock });
        true
    }

    /// Run an instruction, as the loop of [`Sa1::run_until`] does, recording it; at the end of
    /// an iteration that makes a polling loop, keep it and go past the iterations that follow.
    /// Running `ahead` ([`Sa1::run_ahead`]), keeping there what the step changes, it leaves
    /// the recording as it was where the step came to a write that [`shown`] names or ended
    /// such an iteration, which it returns, for the step to be undone.
    fn record_step(&mut self, cpu: &mut Cpu, chip: &mut Chip, target: u64, mut ahead: Option<&mut Undo>) -> bool {
        let Some(rec) = self.rec.as_mut() else { return false };
        if *cpu != rec.cpu || chip.r.clock != rec.clock {
            self.end_recording();
            return false;
        }
        // The step only adds to the bytes read, and was pure before it.
        let reads = rec.reads.len;
        cpu.step(&mut Probe { chip, rec, undo: ahead.as_deref_mut() });
        if ahead.as_ref().is_some_and(|u| u.blocked) {
            (rec.reads.len, rec.pure) = (reads, true);
            return true;
        }
        if chip.r.clock >= chip.r.timer_next {
            chip.timer_matched();
            rec.pure = false;
            self.on_cycle = false;
        }
        let head = rec.steps[0].cpu.pc24();
        if !rec.pure || cpu.waiting || cpu.stopped || rec.steps.len() == POLL_INSNS {
            self.retries.recorded(head, false);
            self.end_recording();
            return false;
        }
        if cpu.pc24() != head {
            (rec.cpu, rec.clock) = (cpu.clone(), chip.r.clock);
            rec.steps.push(Step { at: chip.r.clock - rec.start, cpu: cpu.clone(), mdr: chip.r.mdr });
            return false;
        }
        if !rec.steps[0].is(cpu, chip.r) {
            self.retries.recorded(head, false);
            self.end_recording();
            return false;
        }
        if ahead.is_some() {
            rec.reads.len = reads;
            return true;
        }
        self.retries.recorded(head, true);
        let Some(rec) = self.rec.take() else { return false };
        let period = chip.r.clock - rec.start;
        let old = self.mark.replace(Loop::new(rec.steps, period, &rec.reads));
        self.spare = old.map(|l| l.steps).unwrap_or_default();
        self.looped(cpu, chip, target);
        false
    }

    /// End the recording, keeping nothing of it.
    fn end_recording(&mut self) {
        if let Some(rec) = self.rec.take() {
            self.spare = rec.steps;
        }
    }

    /// The catching up has ended: the processor is parked if it is as at a step of the loop and
    /// the bytes the loop reads hold their values.
    fn park(&mut self, cpu: &Cpu, chip: &Chip) {
        let step = self
            .on_cycle
            .then_some(self.mark.as_ref())
            .flatten()
            .filter(|l| chip.holds(l))
            .and_then(|l| l.steps.iter().position(|s| s.is(cpu, chip.r)));
        self.parked = step.map(|step| Parked { step, clock: chip.r.clock });
    }
}

/// The SA-1's bus while an iteration is recorded ([`Poll`]), running ahead of the S-CPU with
/// `undo` (as [`Ahead`] does).
struct Probe<'c, 'a> {
    chip: &'c mut Chip<'a>,
    rec: &'c mut Recording,
    undo: Option<&'c mut Undo>,
}

impl cpu::Bus for Probe<'_, '_> {
    fn read(&mut self, addr: u32) -> u8 {
        let chip = &mut *self.chip;
        let place = place(chip.r, addr);
        if place == Place::Register {
            self.rec.pure = false;
        } else if let Some(v) = load(chip.r, chip.iram, chip.rom_map, chip.rom, chip.bwram, place, addr) {
            // Open bus is the byte before, which the registers and the bytes read so far set.
            self.rec.pure &= self.rec.reads.note(addr, v);
        }
        if let Some(u) = self.undo.as_deref_mut() {
            u.reading(chip, addr);
        }
        chip.read(addr)
    }

    fn write(&mut self, addr: u32, value: u8) {
        self.rec.pure = false;
        if self.undo.as_deref_mut().is_none_or(|u| u.writing(self.chip, addr)) {
            self.chip.write(addr, value);
        }
    }

    fn idle(&mut self) {
        self.chip.idle();
    }

    fn vector(&mut self, addr: u32) -> u8 {
        self.rec.pure = false;
        self.chip.vector(addr)
    }

    fn interrupt(&mut self) -> Option<Interrupt> {
        let i = self.chip.interrupt();
        self.rec.pure &= i.is_none();
        i
    }

    fn peek_interrupt(&self) -> Option<Interrupt> {
        self.chip.peek_interrupt()
    }
}

impl SysBus {
    /// Run the SA-1, if the cartridge has one, up to the S-CPU's moment, and take the IRQ it
    /// requests of the S-CPU.
    pub fn sync_sa1(&mut self) {
        self.sync_sa1_to(self.clock);
    }

    /// [`SysBus::sync_sa1`] up to master cycle `until`.
    pub(crate) fn sync_sa1_to(&mut self, until: u64) {
        self.sa1_quiet = self.catch_up_sa1_to(until);
        if let Some(sa1) = self.sa1.as_deref() {
            self.cart_irq = sa1.r.cpu_irq_line();
        }
    }

    /// Run the SA-1, if the cartridge has one, up to the S-CPU's moment, without taking the
    /// IRQ it requests of the S-CPU: for a debugger, which reads its memories as they are
    /// now, or writes them, without changing anything else the game does. The S-CPU takes
    /// that IRQ at the next [`SysBus::sync_sa1`], as it would have anyway: the SA-1 runs the
    /// same instructions whether it catches up at once or in several steps, as nothing it
    /// sees changes before that sync. What its watch watches it meets without stopping
    /// ([`Sa1Watch::passed`]).
    pub fn catch_up_sa1(&mut self) {
        self.catch_up_sa1_to(self.clock);
        // What the debugger writes may reach it.
        self.forget_sa1_quiet();
    }

    /// The SA-1's periodic event that comes next after the S-CPU's moment: at the next multiple
    /// of [`SYNC_PERIOD`] ([`sync_after`]), or while the SA-1 stays quiet ([`SysBus::sa1_quiet`])
    /// at the last one before that ends. Those it goes past would have left the SA-1 behind:
    /// each comes at the end of the S-CPU's cycle in which it falls, before that last one, as
    /// no cycle lasts a period. None comes (`u64::MAX`) while nothing the SA-1 does may raise
    /// the S-CPU's IRQ line ([`Regs::may_raise_cpu_irq`]): until the S-CPU's next access, which
    /// has it catch up, the events would change nothing the S-CPU sees; one that writes the
    /// chip, or a reset, has them come again ([`SysBus::forget_sa1_quiet`]).
    pub(crate) fn next_sa1_sync(&self) -> u64 {
        let debugged = self.sa1_trace.is_some() || self.sa1_watch.is_some();
        let quiet = self.sa1_quiet.filter(|_| !debugged).unwrap_or(0);
        event_after(self.clock, debugged || self.sa1_event_comes(), quiet)
    }

    /// The SA-1's periodic event comes, as nothing but a debugger has it come otherwise
    /// ([`SysBus::next_sa1_sync`]).
    pub(crate) fn sa1_event_comes(&self) -> bool {
        self.sa1.as_deref().is_none_or(|sa1| sa1.r.may_raise_cpu_irq())
    }

    /// What the SA-1 sees may have changed: [`SysBus::sa1_quiet`] is no longer known, and the
    /// SA-1's periodic event, which [`SysBus::next_sa1_sync`] may have put further off or left
    /// out, comes at the next multiple of [`SYNC_PERIOD`] again, where it would have come had
    /// none been gone past. The S-CPU's accesses come where its cycle has ended, after the
    /// events due by then.
    pub(crate) fn forget_sa1_quiet(&mut self) {
        self.sa1_quiet = None;
        let next = sync_after(self.clock);
        if next < self.sa1_sync {
            self.sa1_sync = next;
            self.update_next_event();
        }
    }

    /// [`SysBus::catch_up_sa1`] up to master cycle `until`; then [`SysBus::sa1_quiet`] as it
    /// leaves the SA-1.
    fn catch_up_sa1_to(&mut self, until: u64) -> Option<u64> {
        let sa1 = self.sa1.as_deref_mut()?;
        self.sa1_caught_up = until;
        if sa1.r.clock >= until {
            self.sa1_quiet
        } else if self.sa1_trace.is_some() || self.sa1_watch.is_some() {
            self.debug_sa1(until, false, false);
            Some(0)
        } else {
            let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
            let quiet = match self.sa1_engine.as_deref_mut() {
                Some(engine) => sa1.run_compiled(until, rom, bwram, engine),
                None => sa1.run_until(until, rom, bwram),
            };
            Some(quiet.unwrap_or(0))
        }
    }

    /// [`SysBus::poll_steady`] for an address that reaches the chip
    /// ([`SysBus::reaches_sa1`]): reading it changes nothing but where the SA-1 has run to, and
    /// reads the same while the SA-1 leaves the chip alone ([`Sa1::quiet_until`]); but reading
    /// BW-RAM while character conversion of type 1 runs converts, and a debugger that traces or
    /// watches the SA-1 meets it as it catches up.
    pub(crate) fn sa1_poll_steady(&self, addr: u32, from: u64) -> Option<u64> {
        let sa1 = self.sa1.as_deref()?;
        if self.sa1_trace.is_some() || self.sa1_watch.is_some() || sa1.r.cc1 && self.sa1_place(addr).is_some() {
            return None;
        }
        let quiet = self.sa1_quiet.unwrap_or_else(|| self.sa1_quiet_until().unwrap_or(0));
        Some(if quiet == 0 { from } else { quiet })
    }

    /// [`Sa1::quiet_until`], where no debugger meets the SA-1 as it catches up: up to there,
    /// it may catch up later than at its periodic event and run as it would have, as nothing
    /// it does reaches the S-CPU before, nor its IRQ, which only its writes request.
    pub(crate) fn sa1_quiet_until(&self) -> Option<u64> {
        let sa1 = self.sa1.as_deref()?;
        if self.sa1_trace.is_some() || self.sa1_watch.is_some() {
            return None;
        }
        sa1.quiet_until(self.arena.region(Region::Rom), self.arena.region(Region::Sram))
    }

    /// [`SysBus::sa1_quiet_until`] as the SA-1 and what it sees are now, 0 for none, found
    /// once for as long as they stay so ([`SysBus::sa1_quiet`]). Up to there, the S-CPU's reads
    /// of the chip and the SA-1's periodic event leave it behind, as it then catches up to the
    /// same, and the JIT does the same where it goes past them.
    pub(crate) fn sa1_quiet_now(&mut self) -> u64 {
        if self.sa1_trace.is_some() || self.sa1_watch.is_some() {
            return 0;
        }
        let quiet = self.sa1_quiet.unwrap_or_else(|| self.sa1_quiet_until().unwrap_or(0));
        self.sa1_quiet = Some(quiet);
        quiet
    }

    /// Whether a polling loop's reads of `addr` are of SFR ($2300; the high byte of a 16-bit
    /// read, $2301, is open bus), which the SA-1, running ahead of the S-CPU, tells for as long
    /// as the loop runs ([`SysBus::sa1_ahead`]). Not where a debugger meets either processor.
    pub fn sa1_polled(&self, addr: u32) -> bool {
        self.sa1.is_some()
            && self.watch.is_none()
            && self.sa1_trace.is_none()
            && self.sa1_watch.is_none()
            && addr & 0x40_0000 == 0
            && addr & 0xFFFF == 0x2300
    }

    /// Whether a polling loop's reads of `addr` are of a byte of I-RAM or BW-RAM, whose reads
    /// that follow the JIT has catch the SA-1 up as they would, for as long as they read the
    /// same ([`SysBus::skip_sa1_polling`]). Not where a debugger meets either processor.
    pub fn sa1_memory_polled(&self, addr: u32) -> bool {
        let registers = addr & 0x40_0000 == 0 && matches!(addr & 0xFFFF, 0x2200..=0x23FF);
        self.sa1.is_some()
            && self.watch.is_none()
            && self.sa1_trace.is_none()
            && self.sa1_watch.is_none()
            && self.reaches_sa1(addr)
            && !registers
    }

    /// Where the byte at `addr` of the S-CPU's space is, of I-RAM or BW-RAM: whether it is
    /// BW-RAM's, and its offset there.
    pub(crate) fn sa1_memory(&self, addr: u32) -> (bool, usize) {
        self.sa1_place(addr).map_or((false, addr as usize & (IRAM_SIZE - 1)), |o| (true, o))
    }

    /// [`Sa1Syncs::go_on`] with the SA-1 as it is now: whether it is to catch up as is due then.
    pub(crate) fn sa1_go_on(&mut self, syncs: &mut Sa1Syncs) -> bool {
        let quiet = self.sa1_quiet_now();
        let Some(sa1) = self.sa1.as_deref_mut() else { return false };
        let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let (_, chip) = sa1.chip(rom, bwram);
        syncs.go_on(&chip.seen(chip.r.clock, quiet)).is_some()
    }

    /// Have the SA-1 catch up as is due of `syncs`, and through those that follow as far as it
    /// does so at once, leaving the S-CPU's IRQ line as it is.
    pub(crate) fn sync_sa1_through(&mut self, syncs: &mut Sa1Syncs) {
        let Some(sa1) = self.sa1.as_deref_mut() else { return };
        let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let quiet = match self.sa1_engine.as_deref_mut() {
            Some(engine) => sa1.run_through(syncs, rom, bwram, engine),
            None => sa1.run_until(syncs.due().unwrap_or(0), rom, bwram),
        };
        self.sa1_quiet = Some(quiet.unwrap_or(0));
    }

    /// Run the SA-1 ahead of the S-CPU up to master cycle `to`, while the S-CPU does nothing
    /// but run a polling loop of SFR ([`SysBus::sa1_polled`]), as far as nothing it does
    /// reaches the S-CPU ([`Sa1::run_ahead`]): the master cycle up to which the S-CPU's reads
    /// read SFR as it is now and leave the SA-1 where it is, as they would have had it catch
    /// up to. What it ran instead of catching up then makes no difference but where its last
    /// catching up left it, which the S-CPU's next access past there has it go on from.
    pub(crate) fn sa1_ahead(&mut self, to: u64) -> u64 {
        let Some(sa1) = self.sa1.as_deref_mut() else { return u64::MAX };
        if sa1.r.clock >= to {
            return sa1.r.clock;
        }
        let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        match sa1.run_ahead(to, rom, bwram, self.sa1_engine.as_deref_mut()) {
            Some(at) => {
                // Not parked: it is not quiet.
                self.sa1_quiet = Some(0);
                at
            }
            None => sa1.r.clock,
        }
    }

    /// [`SysBus::catch_up_sa1`] between two steps of the S-CPU, for a debugger with breakpoints
    /// on the SA-1, up to master cycle `until`: the S-CPU's moment, or as far ahead of it as
    /// the S-CPU's next step leaves the SA-1 alone ([`SysBus::earliest_sa1_sync`]). It stops
    /// at the first hit of its watch, which it returns (with `skip_exec`, the next instruction
    /// is not one).
    pub fn catch_up_sa1_to_hit(&mut self, until: u64, skip_exec: bool) -> Option<Sa1Hit> {
        self.forget_sa1_quiet();
        let behind = self.sa1.as_deref().is_some_and(|sa1| sa1.r.clock < until);
        if behind { self.debug_sa1(until, true, skip_exec) } else { None }
    }

    /// The master cycle at which the S-CPU's next step, by `cpu`, has the SA-1 catch up first,
    /// at the earliest, or at which it ends: up to there, nothing the S-CPU does reaches the
    /// SA-1, which may run that far ahead of it and then runs as it would have. The step runs
    /// on a copy of `cpu` against memory read without effects ([`Reach`]); HDMA may come due
    /// first ([`SysBus::next_hdma_event`]), and where DMA or HDMA is due, the step may have it
    /// catch up at once.
    pub fn earliest_sa1_sync(&self, cpu: &Cpu) -> u64 {
        if self.dma_due() {
            return self.clock;
        }
        let mut reach = Reach { bus: self, clock: self.clock, refresh: self.refresh_at(), first: None };
        cpu.clone().step(&mut reach);
        reach.first.unwrap_or(reach.clock).min(self.next_hdma_event())
    }

    /// Whether the S-CPU's access to `addr` goes to the chip's registers, I-RAM or BW-RAM,
    /// having the SA-1 catch up.
    pub fn reaches_sa1(&self, addr: u32) -> bool {
        let system = addr & 0x40_0000 == 0 && matches!(addr & 0xFFFF, 0x2200..=0x23FF | 0x3000..=0x37FF);
        system || self.sa1_place(addr).is_some()
    }

    /// [`Sa1::run_until_debug`] up to master cycle `until`, then where the picture was at what
    /// it noted.
    #[cold]
    #[inline(never)]
    fn debug_sa1(&mut self, until: u64, stop: bool, skip_exec: bool) -> Option<Sa1Hit> {
        let sa1 = self.sa1.as_deref_mut()?;
        let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let traced = self.sa1_trace.as_ref().map_or(0, Vec::len);
        let passed = self.sa1_watch.as_ref().map_or(0, |w| w.passed.len());
        let (trace, watch) = (self.sa1_trace.as_mut(), self.sa1_watch.as_deref_mut());
        let mut hit = sa1.run_until_debug(until, rom, bwram, trace, watch, stop, skip_exec);
        if let Some(mut trace) = self.sa1_trace.take() {
            for s in &mut trace[traced..] {
                (s.v, s.h) = self.position(s.clock);
            }
            self.sa1_trace = Some(trace);
        }
        if let Some(mut watch) = self.sa1_watch.take() {
            for h in &mut watch.passed[passed..] {
                (h.v, h.h) = self.position(h.clock);
            }
            self.sa1_watch = Some(watch);
        }
        if let Some(h) = &mut hit {
            (h.v, h.h) = self.position(h.clock);
        }
        hit
    }

    /// Where the S-CPU's access to `addr`, which is the SA-1's, goes: BW-RAM at an offset, or
    /// the chip's registers or I-RAM ($2200-$23FF, $3000-$37FF of the system banks).
    fn sa1_place(&self, addr: u32) -> Option<usize> {
        match self.board.target(addr) {
            Some(CartTarget::Sram(o)) => Some(o),
            _ => None,
        }
    }

    /// What a read of the S-CPU at master cycle `at` does with the SA-1 before it reads, one
    /// that `converts` by character conversion of type 1 or not: catch it up, or while it
    /// leaves the S-CPU alone, count it as caught up, as it reads the same as after that and
    /// catches up to the same later.
    fn sa1_read_sync(&mut self, at: u64, converts: bool) {
        if !converts && at < self.sa1_quiet_now() {
            self.sa1_caught_up = at;
        } else {
            self.sync_sa1_to(at);
        }
    }

    /// The S-CPU reads `addr` of the SA-1's: its registers, I-RAM or BW-RAM.
    #[cold]
    #[inline(never)]
    pub(crate) fn sa1_read(&mut self, addr: u32) -> u8 {
        let bw = self.sa1_place(addr);
        let converts = bw.is_some() && self.sa1.as_deref().is_some_and(|sa1| sa1.r.cc1);
        self.sa1_read_sync(self.clock, converts);
        let open = self.mdr;
        let Some(sa1) = self.sa1.as_deref_mut() else { return open };
        let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let (_, mut chip) = sa1.chip(rom, bwram);
        let a = addr as u16;
        match bw {
            Some(o) if converts => {
                let v = chip.cc1_read(o);
                // Converting writes I-RAM.
                self.forget_sa1_quiet();
                v
            }
            Some(o) => chip.bwram[o],
            None if a >= 0x3000 => chip.iram[usize::from(a) & (IRAM_SIZE - 1)],
            None => chip.r.cpu_read_reg(a, open),
        }
    }

    /// What the S-CPU would read at `addr` of the SA-1's, with `open` on the bus, as the SA-1
    /// has left it: [`SysBus::sa1_read`] without catching it up, and with the byte of BW-RAM
    /// as it is where character conversion of type 1 would convert it.
    pub(crate) fn sa1_cpu_peek(&self, addr: u32, open: u8) -> u8 {
        let Some(sa1) = self.sa1.as_deref() else { return open };
        let a = addr as u16;
        match self.sa1_place(addr) {
            Some(o) => self.arena.region(Region::Sram)[o],
            None if a >= 0x3000 => sa1.iram[usize::from(a) & (IRAM_SIZE - 1)],
            None => sa1.r.cpu_read_reg(a, open),
        }
    }

    /// The S-CPU writes `addr` of the SA-1's.
    #[cold]
    #[inline(never)]
    pub(crate) fn sa1_write(&mut self, addr: u32, value: u8) {
        let bw = self.sa1_place(addr);
        self.sync_sa1();
        let Some(sa1) = self.sa1.as_deref_mut() else { return };
        let rom_size = self.board.rom_size;
        let (rom, bwram) = self.arena.region_and_region_mut(Region::Rom, Region::Sram);
        let (_, mut chip) = sa1.chip(rom, bwram);
        let a = addr as u16;
        let mut banks = false;
        match bw {
            Some(o) => chip.bwram[o] = value,
            None if a >= 0x3000 => chip.iram[usize::from(a) & (IRAM_SIZE - 1)] = value,
            None => banks = chip.write_reg(a, value, Side::Cpu),
        }
        self.board.bw_block = sa1.r.bmaps;
        self.cart_irq = sa1.r.cpu_irq_line();
        if banks {
            self.board.banks = sa1.r.banks;
            sa1.map_rom(rom_size);
            self.remap_rom().expect("mapping the ROM that the SA-1's Super MMC chose");
        }
        self.forget_sa1_quiet();
    }

    /// The vector byte at `addr` that the chip supplies instead of ROM, as SCNT has it: SNV at
    /// $FFEA-$FFEB, SIV at $FFEE-$FFEF.
    #[cold]
    pub(crate) fn sa1_vector(&mut self, addr: u32) -> Option<u8> {
        if !matches!(addr, 0xFFEA | 0xFFEB | 0xFFEE | 0xFFEF) {
            return None;
        }
        self.sync_sa1();
        let r = &self.sa1.as_deref()?.r;
        let v = match addr {
            0xFFEA | 0xFFEB if r.nvsw => r.snv,
            0xFFEE | 0xFFEF if r.ivsw => r.siv,
            _ => return None,
        };
        Some(if addr & 1 == 0 { v as u8 } else { (v >> 8) as u8 })
    }

    /// The byte of I-RAM at `addr` of the S-CPU's space, if it is there.
    pub(crate) fn sa1_peek(&self, addr: u32) -> Option<u8> {
        let a = addr as usize & 0xFFFF;
        let sa1 = self.sa1.as_deref()?;
        (addr & 0x40_0000 == 0 && (0x3000..0x3800).contains(&a)).then(|| sa1.iram[a & (IRAM_SIZE - 1)])
    }

    /// The byte at `addr` of the SA-1's space, without effects.
    pub fn sa1_space_peek(&self, addr: u32) -> Option<u8> {
        let sa1 = self.sa1.as_deref()?;
        Some(sa1.peek(addr, self.arena.region(Region::Rom), self.arena.region(Region::Sram)))
    }

    /// Write the memory at `addr` of the SA-1's space without effects (not its registers);
    /// whether it was ROM, which code compiled from it then no longer shows.
    pub fn sa1_space_poke(&mut self, addr: u32, value: u8) -> bool {
        let Some(sa1) = self.sa1.as_deref_mut() else { return false };
        match place(&sa1.r, addr) {
            Place::Rom => {
                let base = sa1.rom_map[(addr >> 15) as usize & (CHUNKS - 1)] as usize;
                let rom = self.arena.region_mut(Region::Rom);
                let i = mirror(base + (addr as usize & 0x7FFF), rom.len());
                rom[i] = value;
                return true;
            }
            Place::Iram(o) => sa1.iram[o] = value,
            Place::Bwram(o) => {
                let bwram = self.arena.region_mut(Region::Sram);
                if let Some(o) = bw_offset(bwram, o) {
                    bwram[o] = value;
                }
            }
            Place::Bitmap(dot) => {
                let (r, bwram) = (&sa1.r, self.arena.region_mut(Region::Sram));
                if let Some((o, shift, mask)) = bitmap_byte(r, bwram, dot) {
                    bwram[o] = (bwram[o] & !(mask << shift)) | (value & mask) << shift;
                }
            }
            Place::Register | Place::Open => {}
        }
        false
    }

    /// The reset button, for the chip: its registers and the Super MMC's banks as at
    /// power-on.
    pub(crate) fn reset_sa1(&mut self) {
        self.sync_sa1();
        let rom_size = self.board.rom_size;
        let Some(sa1) = self.sa1.as_deref_mut() else { return };
        sa1.reset(rom_size);
        self.cart_irq = false;
        self.forget_sa1_quiet();
        (self.board.banks, self.board.bw_block) = (SA1_BANKS, 0);
        self.remap_rom().expect("mapping the ROM that the SA-1's Super MMC chose");
    }

    /// What a save state keeps of the SA-1, if the cartridge has one.
    pub(crate) fn sa1_state(&self) -> Option<Sa1State> {
        let sa1 = self.sa1.as_deref()?.clone();
        Some(Sa1State { sa1, cart_irq: self.cart_irq, sync_at: self.sa1_sync })
    }

    /// Take the SA-1's state from a save state.
    pub(crate) fn restore_sa1(&mut self, state: Sa1State) -> std::io::Result<()> {
        let Sa1State { mut sa1, cart_irq, sync_at } = state;
        sa1.map_rom(self.board.rom_size);
        (self.board.banks, self.board.bw_block) = (sa1.r.banks, sa1.r.bmaps);
        (self.cart_irq, self.sa1_sync, self.sa1_quiet) = (cart_irq, sync_at, None);
        self.sa1 = Some(Box::new(sa1));
        self.update_next_event();
        self.remap_rom()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpu::Bus as _;

    fn regs() -> Regs {
        Regs::new(262)
    }

    /// An SA-1 with 64 KiB of ROM, each byte its offset's low byte but for `rom`'s at the
    /// start, and 8 KiB of BW-RAM.
    struct Board {
        sa1: Sa1,
        rom: Vec<u8>,
        bwram: Vec<u8>,
    }

    impl Board {
        fn new(rom: &[u8]) -> Self {
            let mut image: Vec<u8> = (0..0x1_0000u32).map(|i| i as u8).collect();
            image[..rom.len()].copy_from_slice(rom);
            Self { sa1: Sa1::new(image.len(), 262), rom: image, bwram: vec![0; 0x2000] }
        }

        fn chip(&mut self) -> Chip<'_> {
            self.sa1.chip(&self.rom, &mut self.bwram).1
        }

        /// The SA-1 writes registers.
        fn write(&mut self, writes: &[(u16, u8)]) {
            let mut chip = self.chip();
            for &(a, v) in writes {
                chip.write(u32::from(a), v);
            }
        }

        fn read(&mut self, a: u16) -> u8 {
            self.chip().read(u32::from(a))
        }
    }

    /// What compiled code finds in each page of the SA-1's space ([`Sa1Run::page`]) is what the
    /// chip reads and writes there, at the cycles that [`access_cycles`] gives; with BMAP's
    /// blocks of BW-RAM, its bitmap view, and ROM smaller than its pieces of 32 KiB.
    #[test]
    fn the_pages_of_compiled_code_are_the_chips_memories() {
        for (rom_size, bwram_size, bmap) in [(0x1_0000, 0x2000, 0x00), (0x1_0000, 0x2000, 0x03), (0x6000, 0x800, 0x80)]
        {
            let mut b = Board::new(&[]);
            b.rom.truncate(rom_size);
            b.bwram = (0..bwram_size).map(|i| (i * 7) as u8).collect();
            b.sa1.iram.iter_mut().enumerate().for_each(|(i, v)| *v = (i * 13) as u8);
            b.sa1.r.bmap = bmap;
            b.sa1.map_rom(rom_size);
            for page in 0..1 << 24 >> PAGE_SIZE.trailing_zeros() {
                let base = (page * PAGE_SIZE) as u32;
                let found = {
                    let Sa1 { cpu, r, iram, rom_map, map_id, poll } = &mut b.sa1;
                    let mut chip = Chip { r, iram, rom_map, rom: &b.rom, bwram: &mut b.bwram };
                    let retries = &mut poll.retries.left;
                    let run = Sa1Run {
                        cpu,
                        chip: &mut chip,
                        map_id: map_id.0,
                        head: NO_HEAD,
                        retries,
                        ahead: false,
                        through: None,
                    };
                    run.page(base)
                };
                for addr in [base, base + 0x123, base + PAGE_SIZE as u32 - 1] {
                    let at = |o: usize| o + (addr - base) as usize;
                    let (memory, writable) = match found {
                        Sa1Page::Rom(o) => (Some(b.rom[at(o)]), false),
                        Sa1Page::Iram(o) => (Some(b.sa1.iram[at(o)]), true),
                        Sa1Page::Bwram(o) => (Some(b.bwram[at(o)]), true),
                        Sa1Page::Other => (None, false),
                    };
                    let mut chip = b.chip();
                    let (v, cycles) = chip.access_read(addr);
                    assert_eq!(cycles, access_cycles(addr), "{addr:06X}");
                    if let Some(m) = memory {
                        assert_eq!(m, v, "{addr:06X} in {found:?}");
                        assert_eq!(chip.memory(addr), Some(m), "{addr:06X}");
                    }
                    if writable {
                        assert_eq!(chip.access_write(addr, v ^ 0xFF), cycles);
                        let mut chip = b.chip();
                        assert_eq!(chip.access_read(addr).0, v ^ 0xFF, "{addr:06X} written");
                        chip.access_write(addr, v);
                    }
                }
            }
        }
    }

    #[test]
    fn the_arithmetic_unit_multiplies_divides_and_sums() {
        let mut b = Board::new(&[]);
        // -3 * 1000
        b.write(&[(0x2250, 0), (0x2251, 0xFD), (0x2252, 0xFF), (0x2253, 0xE8), (0x2254, 0x03)]);
        assert_eq!(b.sa1.r.mr, (-3000i64 as u64) & MR_MASK);
        assert_eq!((b.read(0x2306), b.read(0x2307), b.read(0x230A)), (0x48, 0xF4, 0xFF));
        assert_eq!((b.sa1.r.ma, b.sa1.r.mb), (0xFFFD, 0), "MA kept for the next");
        // -7 / 2: -4, remainder 1.
        b.write(&[(0x2250, 1), (0x2251, 0xF9), (0x2252, 0xFF), (0x2253, 2), (0x2254, 0)]);
        assert_eq!(b.sa1.r.mr, 1 << 16 | 0xFFFC);
        // 100 * 200 + -5 * 4
        b.write(&[(0x2250, 2), (0x2251, 100), (0x2252, 0), (0x2253, 200), (0x2254, 0)]);
        b.write(&[(0x2251, 0xFB), (0x2252, 0xFF), (0x2253, 4), (0x2254, 0)]);
        assert_eq!(b.sa1.r.mr, 19_980);
        assert_eq!(b.read(0x230B), 0);
        b.write(&[(0x2250, 2)]);
        assert_eq!(b.sa1.r.mr, 0, "a new sum");
    }

    #[test]
    fn bit_fields_are_read_from_rom_a_length_at_a_time() {
        let mut b = Board::new(&[0b1011_0110, 0b0101_1100, 0b1110_0001, 0xFF]);
        // $00:8000 is ROM's first byte; 4-bit fields, the pointer moving on with $230D.
        b.write(&[(0x2258, 0x84), (0x2259, 0x00), (0x225A, 0x80), (0x225B, 0x00)]);
        assert_eq!(b.read(0x230C), 0b1011_0110);
        assert_eq!(b.read(0x230D), 0b0101_1100);
        assert_eq!(b.read(0x230C), 0b1100_1011, "4 bits on");
        b.read(0x230D);
        // Fixed mode: writing VBD moves it, 3 bits.
        b.write(&[(0x2258, 0x03)]);
        assert_eq!((b.sa1.r.va, b.sa1.r.vbit), (0x00_8001, 3));
        assert_eq!(b.read(0x230C), 0b0010_1011, "$E15C >> 3");
    }

    #[test]
    fn normal_dma_moves_rom_to_i_ram_and_interrupts() {
        let mut b = Board::new(&[]);
        b.write(&[(0x220A, irq::DMA), (0x2230, 0x80), (0x2232, 0x10), (0x2233, 0x80), (0x2234, 0x00)]);
        b.write(&[(0x2238, 4), (0x2239, 0), (0x2235, 0x20), (0x2236, 0x00)]);
        assert_eq!(&b.sa1.iram[0x20..0x24], &[0x10, 0x11, 0x12, 0x13]);
        assert!(b.sa1.r.irq_line());
        // I-RAM to BW-RAM starts with DDA's high byte.
        b.write(&[(0x2230, 0x86), (0x2232, 0x20), (0x2233, 0), (0x2238, 2), (0x2235, 0x08), (0x2236, 0)]);
        assert_eq!(b.bwram[8], 0, "not yet");
        b.write(&[(0x2237, 0)]);
        assert_eq!(&b.bwram[8..10], &[0x10, 0x11]);
    }

    #[test]
    fn character_conversion_2_turns_lines_of_dots_into_planes() {
        let mut b = Board::new(&[]);
        // 4 bits a dot, the buffer at I-RAM $100.
        b.write(&[(0x2231, 0x01), (0x2235, 0x00), (0x2236, 0x01), (0x2230, 0xA0)]);
        for x in 0..8u16 {
            b.write(&[(0x2240 + x, x as u8 + 8)]);
        }
        // Dots 8-15: plane 3 all set, plane 0 every other.
        let iram = &b.sa1.iram;
        assert_eq!((iram[0x100], iram[0x101], iram[0x110], iram[0x111]), (0b0101_0101, 0b0011_0011, 0b0000_1111, 0xFF));
        for x in 0..8u16 {
            b.write(&[(0x2248 + x, 1)]);
        }
        assert_eq!((b.sa1.iram[0x102], b.sa1.iram[0x103]), (0xFF, 0), "the second line");
    }

    #[test]
    fn character_conversion_1_reads_a_bitmap_as_characters() {
        let mut b = Board::new(&[]);
        // 2 bits a dot, 2 characters wide: a line of the bitmap has 4 bytes. Character 1's
        // first line: dots 3, 0, 0, 0, 0, 0, 0, 1.
        b.bwram[2] = 0x03;
        b.bwram[3] = 0x40;
        b.write(&[(0x2230, 0xB0), (0x2231, 0x06), (0x2232, 0), (0x2233, 0), (0x2234, 0)]);
        b.write(&[(0x2235, 0x00), (0x2236, 0x02)]);
        assert!(b.sa1.r.cc1 && b.sa1.r.cpu_cc_irq);
        let mut chip = b.chip();
        let first: Vec<u8> = (0..16).map(|i| chip.cc1_read(i)).collect();
        assert!(first.iter().all(|&v| v == 0), "character 0 is empty: {first:?}");
        assert_eq!((chip.cc1_read(16), chip.cc1_read(17)), (0b1000_0001, 0b1000_0000));
        assert_eq!(b.sa1.iram[0x210], 0b1000_0001, "in the buffer's second half");
        b.write(&[(0x2231, 0x80)]);
        assert!(!b.sa1.r.cc1);
    }

    #[test]
    fn the_bitmap_view_reads_and_writes_dots() {
        let mut b = Board::new(&[]);
        b.write(&[(0x223F, 0x80)]);
        b.chip().write(0x60_0005, 0xFF);
        assert_eq!(b.bwram[1], 0b0000_1100, "2 bits a dot, the second dot of the second byte");
        b.write(&[(0x223F, 0x00), (0x2225, 0x80)]);
        b.chip().write(0x00_6003, 0x0A);
        assert_eq!(b.bwram[1], 0b1010_1100, "4 bits a dot through $6000");
        assert_eq!(b.read(0x6003), 0x0A);
        b.write(&[(0x2225, 0x00)]);
        assert_eq!(b.read(0x6001), 0b1010_1100, "BW-RAM itself");
    }

    #[test]
    fn the_sa1_fetches_its_vectors_from_its_registers() {
        let mut b = Board::new(&[]);
        b.sa1.r.crv = 0x8123;
        b.sa1.r.civ = 0x9456;
        let mut chip = b.chip();
        assert_eq!((chip.vector(0xFFFC), chip.vector(0xFFFD), chip.vector(0xFFEF)), (0x23, 0x81, 0x94));
        assert_eq!(chip.vector(0xFFE6), 0xE6, "BRK's is in ROM");
    }

    /// A program that waits in a loop for I-RAM $3000 to be set, then copies it to $3001 and
    /// counts in $3003 as time goes by. Its IRQs, of the timer once a frame and of the S-CPU,
    /// count into $3002.
    fn polling_board() -> Board {
        let mut rom = vec![0xEA; 0x1010];
        // CLC, XCE, CLI; LDA $3000; BEQ back to it; STA $3001; INC $3003; BRA back to it.
        let code = [0x18, 0xFB, 0x58, 0xAD, 0x00, 0x30, 0xF0, 0xFB, 0x8D, 0x01, 0x30, 0xEE, 0x03, 0x30, 0x80, 0xFB];
        rom[..code.len()].copy_from_slice(&code);
        // At $9000: LDA #$C0, STA $220B (both flags cleared), INC $3002, RTI.
        rom[0x1000..0x1009].copy_from_slice(&[0xA9, 0xC0, 0x8D, 0x0B, 0x22, 0xEE, 0x02, 0x30, 0x40]);
        let mut b = Board::new(&rom);
        let r = &mut b.sa1.r;
        (r.held, r.reset_due, r.crv, r.civ) = (false, true, 0x8000, 0x9000);
        // The counters match 100 dots into line 10.
        (r.cie, r.tmc, r.hcnt, r.vcnt) = (irq::TIMER | irq::CPU, 3, 100, 10);
        r.schedule_timer(0);
        b
    }

    /// [`Sa1::run_until`] without its polling loops: an instruction at a time.
    fn run_plain(b: &mut Board, target: u64) {
        let (cpu, mut chip) = b.sa1.chip(&b.rom, &mut b.bwram);
        while chip.r.clock < target {
            if chip.r.held || chip.r.waiting {
                chip.idle_until(target);
                break;
            }
            if chip.r.reset_due {
                chip.r.reset_due = false;
                cpu.reset(&mut chip);
                continue;
            }
            if cpu.stopped || cpu.waiting && !chip.wakes() {
                chip.idle_until(target.min(chip.r.timer_next));
                continue;
            }
            cpu.step(&mut chip);
            if chip.r.clock >= chip.r.timer_next {
                chip.timer_matched();
            }
        }
    }

    #[test]
    fn polling_loops_run_alike_skipped() {
        let run = |b: &mut Board, target: u64, chunk: u64| {
            while b.sa1.r.clock < target {
                let to = (b.sa1.r.clock + chunk).min(target);
                let quiet = b.sa1.run_until(to, &b.rom, &mut b.bwram);
                assert_eq!(quiet, b.sa1.quiet_until(&b.rom, &b.bwram), "what it found on the way, at {to}");
            }
        };
        // What the S-CPU does at each moment: request an IRQ, set $3000; at each phase of
        // the loop's iterations (14 master cycles), for catchings up longer and shorter than
        // an iteration.
        for (phase, chunk) in (0..14).step_by(2).flat_map(|p| [(p, 1), (p, 13), (p, 997)]) {
            let (mut fast, mut slow) = (polling_board(), polling_board());
            for (until, irq, set) in [(30_000, true, false), (60_000, false, true), (90_000, false, false)] {
                run_plain(&mut slow, until + phase);
                run(&mut fast, until + phase, chunk);
                let at = format!("phase {phase}, by {chunk}, at {until}");
                assert!(fast.sa1.poll.mark.is_some(), "a polling loop found: {at}");
                assert_eq!(fast.sa1.cpu, slow.sa1.cpu, "{at}");
                assert_eq!(fast.sa1.r, slow.sa1.r, "{at}");
                assert_eq!(fast.sa1.iram, slow.sa1.iram, "{at}");
                for b in [&mut fast, &mut slow] {
                    b.sa1.r.cfr |= if irq { irq::CPU } else { 0 };
                    b.sa1.iram[0] = if set { 7 } else { b.sa1.iram[0] };
                }
            }
            let iram = &fast.sa1.iram;
            assert_eq!(iram[1], 7, "the loop saw $3000 set");
            assert!(iram[3] > 0, "and counted on");
            assert_eq!(iram[2], 2, "the timer and the S-CPU interrupted");
        }
    }

    /// An SA-1 parked at the head of a loop that waits for $3000 to be set, then clears it
    /// and counts in $3003; its NMI and its IRQ from the S-CPU enabled, without a timer.
    fn parked_board() -> Board {
        // CLC, XCE, CLI; LDA $3000; BEQ back to it; STZ $3000; INC $3003; BRA back to the LDA.
        let mut rom = vec![0xEA; 0x1010];
        let code = [0x18, 0xFB, 0x58, 0xAD, 0x00, 0x30, 0xF0, 0xFB, 0x9C, 0x00, 0x30, 0xEE, 0x03, 0x30, 0x80, 0xF3];
        rom[..code.len()].copy_from_slice(&code);
        // At $9000: LDA #$80, STA $220B (the S-CPU's IRQ acknowledged), RTI.
        rom[0x1000..0x1006].copy_from_slice(&[0xA9, 0x80, 0x8D, 0x0B, 0x22, 0x40]);
        let mut b = Board::new(&rom);
        let r = &mut b.sa1.r;
        (r.held, r.reset_due, r.crv, r.cnv, r.civ) = (false, true, 0x8000, 0x9000, 0x9000);
        r.cie = irq::CPU | irq::NMI;
        b.sa1.run_until(10_000, &b.rom, &mut b.bwram);
        // To the loop's head, a cycle at a time.
        while b.sa1.cpu.pc != 0x8003 {
            b.sa1.run_until(b.sa1.r.clock + 1, &b.rom, &mut b.bwram);
        }
        b
    }

    #[test]
    fn a_parked_sa1_is_quiet_while_nothing_it_reads_changes() {
        let quiet = |b: &Board| b.sa1.quiet_until(&b.rom, &b.bwram);
        let mut b = parked_board();
        assert_eq!(quiet(&b), Some(u64::MAX), "parked, without a timer");
        b.sa1.iram[0] = 1;
        assert_eq!(quiet(&b), None, "$3000 set");
        b.sa1.iram[0] = 0;
        assert_eq!(quiet(&b), Some(u64::MAX), "and cleared again");
        b.sa1.r.cfr |= irq::CPU;
        assert_eq!(quiet(&b), None, "an IRQ requested");
        b.sa1.r.cfr = 0;
        // $3000 set, the SA-1 leaves the loop and clears it (LDA, BEQ, STZ: 20 master
        // cycles), back to what the loop read, but not to the loop: INC $3003 writes next.
        b.sa1.iram[0] = 1;
        b.sa1.run_until(b.sa1.r.clock + 20, &b.rom, &mut b.bwram);
        assert_eq!((b.sa1.cpu.pc, b.sa1.iram[0]), (0x800B, 0));
        assert_eq!(quiet(&b), None, "out of the loop");
        // An NMI requested, which it has polled and takes next.
        let mut b = parked_board();
        b.sa1.r.nmi_due = true;
        b.sa1.run_until(b.sa1.r.clock + 1, &b.rom, &mut b.bwram);
        assert_eq!((b.sa1.cpu.pending, b.sa1.r.nmi_due), (Some(Interrupt::Nmi), false));
        assert_eq!(quiet(&b), None, "an NMI to take");
    }

    /// A loop that waits for bit 7 of $3000 is found again within two iterations whenever another
    /// value without it leaves the loop other registers, also after it ended.
    #[test]
    fn a_polling_loop_is_found_at_once_with_other_values() {
        // CLC, XCE; LDA $3000; BPL back to it; STZ $3000; INC $3003; BRA back to the LDA.
        let code = [0x18, 0xFB, 0xAD, 0x00, 0x30, 0x10, 0xFB, 0x9C, 0x00, 0x30, 0xEE, 0x03, 0x30, 0x80, 0xF3];
        let mut b = Board::new(&code);
        (b.sa1.r.held, b.sa1.r.reset_due, b.sa1.r.crv) = (false, true, 0x8000);
        b.sa1.run_until(1000, &b.rom, &mut b.bwram);
        for v in 1..=60 {
            let ends = v % 5 == 0;
            b.sa1.iram[0] = if ends { 0x80 } else { v };
            // LDA and BPL take 14 master cycles; the rest of the program 28, and it reads $3000
            // cleared.
            b.sa1.run_until(b.sa1.r.clock + if ends { 14 + 28 + 5 * 14 } else { 4 * 14 }, &b.rom, &mut b.bwram);
            assert_eq!(b.sa1.quiet_until(&b.rom, &b.bwram), Some(u64::MAX), "with {:02X}", b.sa1.iram[0]);
        }
        assert_eq!(b.sa1.iram[3], 12, "the times it ended");
    }

    /// A loop that never polls is recorded after twice as many jumps back each time, whatever
    /// polling loop is found meanwhile, and a block move neither recorded nor counted.
    #[test]
    fn a_loop_that_does_not_poll_is_recorded_less_and_less() {
        // CLC, XCE; INC $3000; REP #$20, LDA #$0020, LDX #0, LDY #$80, MVN, SEP #$20; LDX #0; DEX;
        // BNE back to it; LDA $3001; BEQ back to it; STZ $3001; BRA back to the INC.
        let code = [
            0x18, 0xFB, 0xEE, 0x00, 0x30, 0xC2, 0x20, 0xA9, 0x20, 0x00, 0xA2, 0x00, 0xA0, 0x80, 0x54, 0x00, 0x00, 0xE2,
            0x20, 0xA2, 0x00, 0xCA, 0xD0, 0xFD, 0xAD, 0x01, 0x30, 0xF0, 0xFB, 0x9C, 0x01, 0x30, 0x80, 0xE0,
        ];
        let mut b = Board::new(&code);
        (b.sa1.r.held, b.sa1.r.reset_due, b.sa1.r.crv) = (false, true, 0x8000);
        for _ in 0..40 {
            b.sa1.run_until(b.sa1.r.clock + 5000, &b.rom, &mut b.bwram);
            assert!(b.sa1.quiet_until(&b.rom, &b.bwram).is_some(), "waiting for $3001");
            b.sa1.iram[1] = 1;
        }
        let next = |head| b.sa1.poll.retries.next[poll_slot(head)];
        assert_eq!((b.sa1.iram[0], next(0x8015), next(0x8018)), (40, POLL_RETRY_MAX, 0));
        assert_eq!((next(0x800E), b.sa1.poll.retries.left[poll_slot(0x800E)]), (POLL_RETRY, 0), "the MVN");
    }

    /// A program that works for the S-CPU: it clears $3006 and counts $3004 down from 8,
    /// writing each count to MA ($2251), waits in a loop for $3006 to be set by its handler of
    /// the timer, which interrupts it on every line, then counts its message in $3005, shows it
    /// in SFR (SCNT), and waits for the S-CPU to set $3000, which it clears to start again.
    fn working_board() -> Board {
        let mut rom = vec![0xEA; 0x1010];
        #[rustfmt::skip]
        let code = [
            0x18, 0xFB, 0x58, // CLC, XCE, CLI
            0x9C, 0x06, 0x30, 0xA9, 0x08, 0x8D, 0x04, 0x30, // STZ $3006; LDA #8, STA $3004
            0xAD, 0x04, 0x30, 0x8D, 0x51, 0x22, 0xCE, 0x04, 0x30, 0xD0, 0xF5, // LDA, STA $2251, DEC, BNE
            0xAD, 0x06, 0x30, 0xF0, 0xFB, // LDA $3006, BEQ back to it ($8019)
            0xEE, 0x05, 0x30, 0xAD, 0x05, 0x30, 0x29, 0x0F, 0x8D, 0x09, 0x22, // INC, LDA, AND, STA $2209 ($8023)
            0xAD, 0x00, 0x30, 0xF0, 0xFB, 0x9C, 0x00, 0x30, 0x80, 0xD3, // LDA $3000, BEQ; STZ; BRA $8003
        ];
        rom[..code.len()].copy_from_slice(&code);
        // At $9000: PHA, LDA #$C0, STA $220B (both flags cleared), STA $3006, PLA, RTI.
        rom[0x1000..0x100C].copy_from_slice(&[0x48, 0xA9, 0xC0, 0x8D, 0x0B, 0x22, 0x8D, 0x06, 0x30, 0x68, 0x40, 0xEA]);
        let mut b = Board::new(&rom);
        let r = &mut b.sa1.r;
        (r.held, r.reset_due, r.crv, r.civ) = (false, true, 0x8000, 0x9000);
        // The H counter matches 100 dots into every line.
        (r.cie, r.tmc, r.hcnt) = (irq::TIMER, 1, 100);
        r.schedule_timer(0);
        b
    }

    #[test]
    fn running_ahead_of_the_s_cpu_leaves_the_sa1_as_catching_up_would() {
        // The S-CPU reads SFR every `period` master cycles, and sets $3000 some 300 reads after
        // it has seen a new message. Meanwhile, the SA-1 runs ahead over the next `reads`, for
        // which the S-CPU does not have it catch up while it has run past them.
        for (period, reads) in [15, 22].into_iter().flat_map(|p| [1, 3, 40, 1000].map(|r| (p, r))) {
            let (mut fast, mut slow) = (working_board(), working_board());
            let (mut steady, mut message, mut release) = (0, 0, None);
            let (mut skipped, mut shown, mut looped, mut parked) = (0, 0, 0, 0);
            for k in 1..40_000 {
                let at = k * period;
                slow.sa1.run_until(at, &slow.rom, &mut slow.bwram);
                let sfr = slow.sa1.r.cpu_read_reg(0x2300, 0);
                let when = format!("every {period}, by {reads}, at {at}");
                if at <= steady {
                    assert_eq!(fast.sa1.r.cpu_read_reg(0x2300, 0), sfr, "SFR as run ahead: {when}");
                    skipped += 1;
                    continue;
                }
                fast.sa1.run_until(at, &fast.rom, &mut fast.bwram);
                assert_eq!(fast.sa1.cpu, slow.sa1.cpu, "{when}");
                assert_eq!(fast.sa1.r, slow.sa1.r, "{when}");
                assert_eq!(fast.sa1.iram, slow.sa1.iram, "{when}");
                if release == Some(k) {
                    (fast.sa1.iram[0], slow.sa1.iram[0], release) = (1, 1, None);
                } else if release.is_none() && sfr != message {
                    (message, release) = (sfr, Some(k + 290 + k % 23));
                } else if release.is_none() {
                    match fast.sa1.run_ahead(at + reads * period, &fast.rom, &mut fast.bwram, None) {
                        Some(to) => {
                            steady = to;
                            match fast.sa1.cpu.pc {
                                0x8023 => shown += 1,
                                0x8019 => looped += 1,
                                _ => {}
                            }
                        }
                        None => parked += 1,
                    }
                }
            }
            let counts = format!(
                "every {period}, by {reads}: {skipped} reads skipped; stopped {shown} times before STA $2209, {looped} in the loop; {parked} parked"
            );
            assert!(slow.sa1.iram[5] > 50, "messages shown: {}", slow.sa1.iram[5]);
            assert!(skipped > 1000 && shown > 0 && looped > 0 && parked > 0, "{counts}");
        }
    }

    #[test]
    fn the_timer_matches_its_h_count_on_every_line_and_its_v_count_once_a_frame() {
        let mut r = regs();
        r.hcnt = 100;
        r.tmc = 1;
        r.schedule_timer(0);
        assert_eq!(r.timer_next, 400);
        r.schedule_timer(400);
        assert_eq!(r.timer_next, 400 + LINE_CYCLES);
        r.tmc = 3;
        r.vcnt = 2;
        r.schedule_timer(400);
        assert_eq!(r.timer_next, 2 * LINE_CYCLES + 400);
        r.tmc = 2;
        r.schedule_timer(2 * LINE_CYCLES + 400);
        assert_eq!(r.timer_next, 262 * LINE_CYCLES + 2 * LINE_CYCLES);
        r.tmc = 0x81;
        r.set_counters(1000, 0, 0);
        r.schedule_timer(1000);
        assert_eq!(r.timer_next, 1400, "linear mode, from a restart");
        r.hcnt = 0x1FF;
        r.tmc = 1;
        r.schedule_timer(1000);
        assert_eq!(r.timer_next, u64::MAX, "beyond the line");
    }

    #[test]
    fn the_counters_count_dots_and_lines() {
        let mut r = regs();
        r.set_counters(10, 0, 0);
        assert_eq!(r.counters(10 + 3 * LINE_CYCLES + 8), (2, 3));
        assert_eq!(r.counters(10 + 262 * LINE_CYCLES), (0, 0), "a frame later");
    }

    #[test]
    fn planes_take_a_bit_of_each_dot() {
        // 2 bits a dot: dots 0..8 are 0, 1, 2, 3, 0, 1, 2, 3.
        let dots = (0..8).fold(0u64, |acc, x| acc | (x % 4) << (2 * x));
        let p = planar(dots, 2);
        assert_eq!(p[0], 0b0101_0101);
        assert_eq!(p[1], 0b0011_0011);
    }
}
