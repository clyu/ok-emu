//! The Capcom Cx4 of Mega Man X2 and X3: a Hitachi HG51B169, a processor of 24-bit words that
//! runs a program which the game keeps in its ROM, with 3 KiB of RAM and a data ROM of 1024
//! words of mathematical tables. The S-CPU reaches its RAM, its sixteen registers R0-R15 and the
//! ports that start it at $6000-$7FFF of the system banks ([`Cx4::read`], [`Cx4::write`]).
//!
//! The chip has no program memory of its own but two cache pages of 256 words, into which it
//! loads 512 bytes of the cartridge's ROM, a program page, before it runs them: the page that
//! $7F4D-$7F4E (P) names, at the base address of $7F49-$7F4B plus 512 bytes a page. Writing
//! $7F48 loads a cache page; writing $7F4F runs the program page in P from the instruction
//! there, loading it into a cache page if neither holds it, and so do the far jumps and calls of
//! the program, and its returns. The chip is busy ($7F5E bit 6) until the program stops.
//!
//! Every instruction takes a cycle of the chip's 20 MHz clock, a jump or call that is taken and a
//! return 3, and one skipped by a skip a cycle; loading a cache page, its DMA and its reads of the
//! cartridge's ROM take a cycle a byte and the wait states of $7F50 more. The chip runs behind the
//! S-CPU and catches up with it as the S-CPU reaches it ([`Cx4::run_until`]): nothing else sees it
//! but its IRQ, as it stops. The words of a cache page are decoded as it loads, for the loop that
//! runs the program to find what each instruction does and its operand without taking its bits
//! apart ([`Cx4::interpret`]). With the JIT, an engine runs the program compiled where it can
//! ([`Cx4Engine`]), and the interpreter the rest. While the S-CPU waits for it in a polling loop
//! of its busy flag, which the JIT goes past, it runs ahead as far as that loop goes on
//! ([`SysBus::cx4_ahead`]).
//!
//! References: fullsnes ("SNES Cart Capcom CX4", its I/O ports, opcodes and data ROM's
//! formulas); Overload's documentation of the HG51B169 (users.tpg.com.au/advlink/dsp/cx4.html,
//! the instruction set with its flags, the registers and their values at reset); the notes of
//! ikari_01 from his tests on the hardware (sd2snes.de/files/cx4_notes.txt: the cache pages and
//! their locks, the ports $7F48-$7F5E, the reads of the ROM through register $2E, the timing);
//! the superfamicom.org wiki ("Capcom Cx4 - Hitachi HG51B169": how the program's address adds
//! up, the self-test's checksum of the data ROM); and Overload's test ROM (cx4test: which bits of
//! the ports hold what is written, the mirrors of the RAM and of R0-R15).
//!
//! Where they leave it open, this does as follows. Register address $00 is A (fullsnes). $40 is
//! the increment of the bus address, which ikari_01 timed (Overload's guess is a read with it).
//! The ports read back what was written, $7F53-$7F5F the status but $7F58 and $7F5A, which read
//! 0; $6C00-$6FFF and $7C00-$7F3F, which hold nothing, leave the bus open. The chip's DMA and
//! its cache read the cartridge as the S-CPU does (ROM at $8000-$FFFF of the system banks, its
//! own RAM at $6000-$6BFF), and read 0 elsewhere, where the hardware locks up; a length of 0
//! moves nothing. Port $2E reads ROM whatever the address, as LoROM decodes it; port $2F, which
//! reaches the RAM that no board has, reads 0. At the end of cache page 0 the program goes on in
//! cache page 1, loaded with P unless it holds it or is locked; at the end of cache page 1 it
//! stops. The IRQ comes as the program stops, not as DMA ends or a write of $7F53 stops it.
//! A multiplication's product is there for the next instruction. The reset button resets the
//! chip, but for its RAM and its cache pages' words.

use std::fmt;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::arena::Region;
use crate::bus::SysBus;
use crate::cart::{CartTarget, mirror};
use crate::savestate::{bytes, words};

/// Bytes of the chip's RAM, at $6000-$6BFF and again at $7000-$7BFF.
pub const RAM_SIZE: usize = 0xC00;
/// Words of the data ROM.
pub const DATA_ROM_WORDS: usize = 1024;
/// Words of a program page and of a cache page.
pub const PAGE_WORDS: usize = 256;
/// Cycles of the chip's clock a second.
pub const HZ: u32 = 20_000_000;

/// The 24 bits of a word.
pub const MASK: u32 = 0xFF_FFFF;
/// Levels of the stack of return addresses, which wraps around.
pub const STACK: usize = 8;
/// Bits of P, the program page.
pub const P_MASK: u16 = 0x7FFF;
/// The left shifts of A that the ALU's operations take (bits 8-9 of the instruction).
const SHIFTS: [u32; 4] = [0, 1, 8, 16];
/// The values of registers $50-$5F, which hold constants.
const CONSTANTS: [u32; 16] = [
    0x00_0000, 0xFF_FFFF, 0x00_FF00, 0xFF_0000, 0x00_FFFF, 0xFF_FF00, 0x80_0000, 0x7F_FFFF, 0x00_8000, 0x00_7FFF,
    0xFF_7FFF, 0xFF_FF7F, 0x01_0000, 0xFE_FFFF, 0x00_0100, 0x00_FEFF,
];

/// The data ROM: tables of 1/x, √x, sine, arcsine, tangent and cosine, as fullsnes gives their
/// formulas, rounded down: 800000h/N for N = 0-255 (FFFFFFh for 0), 100000h·√N for N = 0-255,
/// and for N = 0-127 of an angle of N × 90°/128, 1000000h·sin, 800000h·arcsin(N/128)/90°,
/// 10000h·tan and 1000000h·cos (FFFFFFh for N = 0). They make the dump of the chip's ROM bit for
/// bit, whose bytes add up to $054336 as the chip's self-test reports. Only tan 45° comes out
/// as an integer in a way that floating point misses (0.99999… × 10000h): the values within a
/// millionth of an integer are that integer, which none of the others is within 10⁻⁴ of.
pub static DATA_ROM: LazyLock<[u32; DATA_ROM_WORDS]> = LazyLock::new(|| {
    use std::f64::consts::FRAC_PI_2;
    let floor = |x: f64| {
        let near = x.round();
        let v = if (x - near).abs() < 1e-6 { near } else { x.floor() };
        (v as u32).min(MASK)
    };
    let angle = |n: usize| n as f64 * FRAC_PI_2 / 128.0;
    let mut rom = [0; DATA_ROM_WORDS];
    for n in 0..256 {
        rom[n] = if n == 0 { MASK } else { 0x80_0000 / n as u32 };
        rom[0x100 + n] = floor(f64::from(0x10_0000) * (n as f64).sqrt());
    }
    for n in 0..128 {
        rom[0x200 + n] = floor(f64::from(0x100_0000) * angle(n).sin());
        rom[0x280 + n] = floor(f64::from(0x80_0000) * (n as f64 / 128.0).asin() / FRAC_PI_2);
        rom[0x300 + n] = floor(f64::from(0x1_0000) * angle(n).tan());
        rom[0x380 + n] = floor(f64::from(0x100_0000) * angle(n).cos());
    }
    rom
});

/// The flags, which the arithmetic, logical and shift instructions set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Flags {
    /// Z: the result is 0.
    pub z: bool,
    /// C: the carry of an addition, or a subtraction without a borrow (Overload's T, "greater
    /// or equal").
    pub c: bool,
    /// N: bit 23 of the result.
    pub n: bool,
    /// V: an addition or subtraction overflowed, as signed numbers.
    pub v: bool,
}

impl Flags {
    /// Set N and Z for `v`.
    #[inline(always)]
    fn nz(&mut self, v: u32) {
        self.n = v & 0x80_0000 != 0;
        self.z = v & MASK == 0;
    }

    /// `x + y`, setting the flags.
    #[inline(always)]
    fn add(&mut self, x: u32, y: u32) -> u32 {
        let sum = x + y;
        let r = sum & MASK;
        self.nz(r);
        self.c = sum > MASK;
        self.v = !(x ^ y) & (x ^ r) & 0x80_0000 != 0;
        r
    }

    /// `x - y`, setting the flags: C without a borrow.
    #[inline(always)]
    fn sub(&mut self, x: u32, y: u32) -> u32 {
        let r = x.wrapping_sub(y) & MASK;
        self.nz(r);
        self.c = x >= y;
        self.v = (x ^ y) & (x ^ r) & 0x80_0000 != 0;
        r
    }
}

/// What the chip does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Activity {
    /// Nothing: it waits for the S-CPU.
    Idle,
    /// DMA ($7F47): moving `left` bytes from `src` to `dst`, a byte at a time.
    Dma { src: u32, dst: u32, left: u16 },
    /// Running the program.
    Running,
}

/// An access of the program to the cartridge's bus, through register $2E or $2F, under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusAccess {
    /// The cycle at which it ends.
    pub ready_at: u64,
    /// The byte that a read brings to MBR then; `None` for a write.
    pub value: Option<u8>,
}

/// The chip's registers, cache and RAM, and the time it has run to: what a save state keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Regs {
    /// Cycles of the chip's clock since power-on that it has run to.
    pub cycles: u64,
    pub activity: Activity,
    /// The cycle up to which the chip loads a cache page, the S-CPU's access to ROM cut off.
    pub fill_until: u64,
    /// The cycle up to which a write of $7F55-$7F5C suspends the chip (`u64::MAX`: until a
    /// write of $7F5D).
    pub suspend_until: u64,

    /// The cache page that runs, and the next instruction's address in it.
    pub cache_page: u8,
    pub pc: u8,
    /// The accumulator and the flags.
    pub a: u32,
    pub flags: Flags,
    /// The high and the low 24 bits of the last product (MACH, MACL).
    pub mach: u32,
    pub macl: u32,
    /// The byte of the cartridge's bus that the program reads or writes (MBR), and its address
    /// (MAR).
    pub mbr: u8,
    pub mar: u32,
    /// The word last read from the data ROM (ROMB), and the 3 bytes of RAM that the program
    /// reads and writes (RAMB), with their address's base (DPR, 12 bits).
    pub romb: u32,
    pub ramb: u32,
    pub dpr: u16,
    /// The program page (15 bits) of far jumps and calls and of a start, which $7F4D-$7F4E
    /// also hold.
    pub p: u16,
    /// R0-R15, which the S-CPU reaches at $7F80-$7FAF.
    pub gpr: [u32; 16],
    /// The return addresses, a program page and an address in it each (`page << 8 | pc`), and
    /// the level of the next.
    pub stack: [u32; STACK],
    pub sp: u8,
    /// The next instruction is skipped.
    pub skip: bool,
    pub bus: Option<BusAccess>,

    /// The program page that each cache page holds, and their words.
    pub tags: [Option<u16>; 2],
    #[serde(with = "words")]
    pub cache: Box<[u16; 2 * PAGE_WORDS]>,

    /// The ports: DMA's source, length and destination ($7F40-$7F47), the cache page loaded
    /// ($7F48), the program's base address ($7F49-$7F4B), the cache pages locked ($7F4C), the
    /// instruction started at ($7F4F), the wait states of ROM (bits 4-6) and of the RAM that
    /// no board has (bits 0-2) ($7F50), the IRQ off ($7F51), the ROM's configuration ($7F52)
    /// and $7F60-$7F7F, which hold the S-CPU's vectors.
    pub dma_src: u32,
    pub dma_len: u16,
    pub dma_dst: u32,
    pub cache_select: u8,
    pub base: u32,
    pub lock: u8,
    pub ip: u8,
    pub wait: u8,
    pub irq_off: bool,
    pub rom_config: u8,
    pub vectors: [u8; 32],
    /// The program stopped with the IRQ on: the flag of the status ($7F5E bit 1), which a write
    /// of $7F5E clears, and the IRQ line, which a write of 1 to $7F51 releases.
    pub irq_flag: bool,
    pub irq_line: bool,

    #[serde(with = "bytes")]
    pub ram: Box<[u8; RAM_SIZE]>,
}

impl Regs {
    /// The registers at reset, at the chip's cycle `cycles`, with `ram` and the cache pages'
    /// words `cache`: Overload's values, A, MAR and ROMB all ones (ROMB the data ROM's first
    /// word), P $00FF and the others 0; the ports 0, which pages the cache holds forgotten.
    fn at_reset(cycles: u64, ram: Box<[u8; RAM_SIZE]>, cache: Box<[u16; 2 * PAGE_WORDS]>) -> Self {
        Self {
            cycles,
            activity: Activity::Idle,
            fill_until: 0,
            suspend_until: 0,
            cache_page: 0,
            pc: 0,
            a: MASK,
            flags: Flags::default(),
            mach: 0,
            macl: 0,
            mbr: 0,
            mar: MASK,
            romb: DATA_ROM[0],
            ramb: 0,
            dpr: 0,
            p: 0x00FF,
            gpr: [0; 16],
            stack: [0; STACK],
            sp: 0,
            skip: false,
            bus: None,
            tags: [None; 2],
            cache,
            dma_src: 0,
            dma_len: 0,
            dma_dst: 0,
            cache_select: 0,
            base: 0,
            lock: 0,
            ip: 0,
            wait: 0,
            irq_off: false,
            rom_config: 0,
            vectors: [0; 32],
            irq_flag: false,
            irq_line: false,
            ram,
        }
    }
}

/// Bits of the status ($7F53, and its mirrors at $7F54-$7F57, $7F59 and $7F5B-$7F5F).
pub mod status {
    /// The chip has the cartridge's bus, the S-CPU's access to ROM cut off: it loads a cache
    /// page, moves bytes by DMA or reads or writes for the program.
    pub const BUS: u8 = 0x80;
    /// The chip is busy: it runs the program, loads a cache page or moves bytes by DMA.
    pub const BUSY: u8 = 0x40;
    /// The program stopped with the IRQ on.
    pub const IRQ: u8 = 0x02;
    /// The chip is suspended.
    pub const SUSPENDED: u8 = 0x01;
}

/// Slots of the file of registers that the program runs with ([`File`]), by which the decoded
/// instructions name their operands and the registers that they write ([`Insn`]): R0-R15 in
/// 0-15, then these.
pub mod slot {
    pub const MACH: u8 = 16;
    pub const MACL: u8 = 17;
    pub const MBR: u8 = 18;
    pub const ROMB: u8 = 19;
    pub const RAMB: u8 = 20;
    pub const MAR: u8 = 21;
    pub const DPR: u8 = 22;
    pub const P: u8 = 23;
    /// Always 0: the slot of an operand that is an immediate or a constant.
    pub const ZERO: u8 = 24;

    /// The bits that the register in slot `s` has.
    pub fn bits(s: u8) -> u32 {
        match s {
            MBR => 0xFF,
            DPR => 0xFFF,
            P => u32::from(super::P_MASK),
            ZERO.. => 0,
            _ => super::MASK,
        }
    }
}

/// Slots of the file: a power of two, which indexes it without a bounds check.
const FILE: usize = 32;

/// What a decoded instruction does ([`Insn`]), as [`Cx4::execute`] does it. Each takes a cycle
/// but the jumps, calls and returns taken (3) and [`Kind::Wait`] (up to the end of the access to
/// the cartridge's bus under way).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Nothing but take its cycle.
    Nop,
    /// One left to [`Cx4::step`]: a far jump or call, a stop, a write of PC or an operand of A
    /// or PC.
    Step,
    /// Jump to `imm` in the page that runs: always, or if Z, C, N or V.
    Jump,
    JumpZ,
    JumpC,
    JumpN,
    JumpV,
    /// Call `imm` in the page that runs, if condition `slot` holds (bits 10-12 of the
    /// instruction: 2 always, 3-6 Z, C, N, V).
    Call,
    /// Return, to the page that runs; to another one by [`Cx4::step`].
    Return,
    /// Skip the next instruction if V, C, Z or N is `imm`.
    SkipV,
    SkipC,
    SkipZ,
    SkipN,
    /// Wait for the access to the cartridge's bus under way.
    Wait,
    /// The next address on the cartridge's bus.
    IncMar,
    /// Compare A shifted with the operand: the operand less it, it less the operand.
    CmpFrom,
    Cmp,
    /// Sign-extend A's low 8 or 16 bits.
    Sext8,
    Sext16,
    /// A, MBR, MAR or P = the operand.
    MovA,
    MovMbr,
    MovMar,
    MovP,
    /// MBR from ROM or the RAM that no board has, at MAR, by register $2E or $2F.
    ReadRom,
    ReadRam,
    /// The byte of RAMB at bit `shift` from RAM at A, or at DPR plus `imm`.
    LdRambA,
    LdRambDpr,
    /// ROMB from the data ROM at A, or at `imm`.
    LdRomA,
    LdRom,
    /// P's low or high byte from the operand.
    SetPLo,
    SetPHi,
    /// A = A shifted plus the operand, the operand less it, it less the operand.
    Add,
    SubFrom,
    Sub,
    /// MACH:MACL = A × the operand, as signed numbers.
    Mul,
    /// A = A shifted XNOR, XOR, AND, OR the operand.
    Xnor,
    Xor,
    And,
    Or,
    /// A shifted by the operand's low 5 bits.
    Shr,
    Sar,
    Ror,
    Shl,
    /// Register `slot` = A or MBR, the bits `imm` of it.
    Store,
    StoreMbr,
    /// MBR to the RAM that no board has, by register $2F.
    WriteRam,
    /// RAM at A, or at DPR plus `imm`, from the byte of RAMB at bit `shift`.
    StRamA,
    StRamDpr,
    /// Swap A and register `slot`.
    Swap,
    /// A, DPR, P and RAMB = 0.
    Clear,
}

/// An instruction of a cache page decoded as the page loads, which [`Cx4::interpret`] runs
/// without taking its bits apart again. Its operand is the register in slot `slot` of the file
/// ([`slot`]) ORed with `imm`: for an immediate or a constant, the slot that holds 0 and the
/// value. `shift` is the left shift of A that the ALU's operations take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    pub kind: Kind,
    pub slot: u8,
    pub shift: u8,
    pub imm: u32,
}

/// Where an instruction finds register `n` (7 bits) ([`Cx4::reg`]): a slot of the file and a
/// value ORed with it. `None` for A and PC, which the file does not hold.
fn source(n: u8) -> Option<(u8, u32)> {
    Some(match n & 0x7F {
        0x00 | 0x20 => return None,
        0x01 => (slot::MACH, 0),
        0x02 => (slot::MACL, 0),
        0x03 => (slot::MBR, 0),
        0x08 => (slot::ROMB, 0),
        0x0C => (slot::RAMB, 0),
        0x13 => (slot::MAR, 0),
        0x1C => (slot::DPR, 0),
        0x28 => (slot::P, 0),
        n @ 0x50..=0x5F => (slot::ZERO, CONSTANTS[usize::from(n & 0xF)]),
        n @ 0x60..=0x7F => (n & 0xF, 0),
        _ => (slot::ZERO, 0),
    })
}

/// What a write of register `n` (7 bits) reaches ([`Cx4::set_reg`]).
enum Target {
    A,
    Pc,
    /// A slot of the file, which keeps the register's bits ([`slot::bits`]).
    Slot(u8),
    None,
}

fn target(n: u8) -> Target {
    match n & 0x7F {
        0x00 => Target::A,
        0x03 => Target::Slot(slot::MBR),
        0x0C => Target::Slot(slot::RAMB),
        0x13 => Target::Slot(slot::MAR),
        0x1C => Target::Slot(slot::DPR),
        0x20 => Target::Pc,
        0x28 => Target::Slot(slot::P),
        n @ 0x60..=0x7F => Target::Slot(n & 0xF),
        _ => Target::None,
    }
}

impl Insn {
    const STEP: Self = Self::of(Kind::Step);
    const NOP: Self = Self::of(Kind::Nop);

    const fn of(kind: Kind) -> Self {
        Self { kind, slot: slot::ZERO, shift: 0, imm: 0 }
    }

    /// Decode instruction `op`, as [`Cx4::execute`] takes it apart.
    pub fn decode(op: u16) -> Self {
        let sub = (op >> 8) & 3;
        let imm = u32::from(op as u8);
        let shift = SHIFTS[usize::from(sub)] as u8;
        // The operand of the instructions with a register or an immediate (bit 10).
        let operand = if op & 0x400 != 0 { Some((slot::ZERO, imm)) } else { source(op as u8) };
        let with = |kind, operand: Option<(u8, u32)>| match operand {
            Some((slot, imm)) => Self { kind, slot, shift, imm },
            None => Self::STEP,
        };
        let with_imm = |kind, imm| Self { imm, ..Self::of(kind) };
        match op >> 10 {
            0x02..=0x06 | 0x0A..=0x0E if op & 0x200 == 0 => {
                let cond = (op >> 10) & 7;
                if op & 0x2000 != 0 {
                    Self { slot: cond as u8, ..with_imm(Kind::Call, imm) }
                } else {
                    with_imm(
                        [Kind::Jump, Kind::JumpZ, Kind::JumpC, Kind::JumpN, Kind::JumpV][usize::from(cond - 2)],
                        imm,
                    )
                }
            }
            0x07 => Self::of(Kind::Wait),
            0x09 => with_imm([Kind::SkipV, Kind::SkipC, Kind::SkipZ, Kind::SkipN][usize::from(sub)], u32::from(op & 1)),
            0x0F => Self::of(Kind::Return),
            0x10 => Self::of(Kind::IncMar),
            0x12 | 0x13 => with(Kind::CmpFrom, operand),
            0x14 | 0x15 => with(Kind::Cmp, operand),
            0x16 => match sub {
                1 => Self::of(Kind::Sext8),
                2 => Self::of(Kind::Sext16),
                _ => Self::NOP,
            },
            0x18 | 0x19 => {
                let gpr = if op & 0x400 != 0 { (slot::ZERO, imm) } else { ((op & 0xF) as u8, 0) };
                match sub {
                    // A = A.
                    0 if op & 0x47F == 0 => Self::NOP,
                    0 => with(Kind::MovA, operand),
                    1 if op & 0x47E == 0x2E => Self::of(if op & 1 == 0 { Kind::ReadRom } else { Kind::ReadRam }),
                    1 => with(Kind::MovMbr, operand),
                    2 => with(Kind::MovMar, Some(gpr)),
                    _ => with(Kind::MovP, Some(gpr)),
                }
            }
            0x1A | 0x1B if sub < 3 => {
                let shift = 8 * sub as u8;
                if op >> 10 == 0x1A {
                    Self { shift, ..Self::of(Kind::LdRambA) }
                } else {
                    Self { shift, ..with_imm(Kind::LdRambDpr, imm) }
                }
            }
            0x1C => Self::of(Kind::LdRomA),
            0x1D => with_imm(Kind::LdRom, u32::from(op & 0x3FF)),
            0x1E | 0x1F => with(if sub & 1 == 0 { Kind::SetPLo } else { Kind::SetPHi }, operand),
            0x20 | 0x21 => with(Kind::Add, operand),
            0x22 | 0x23 => with(Kind::SubFrom, operand),
            0x24 | 0x25 => with(Kind::Sub, operand),
            0x26 | 0x27 => with(Kind::Mul, operand),
            0x28..=0x2F => with([Kind::Xnor, Kind::Xor, Kind::And, Kind::Or][usize::from((op >> 11) & 3)], operand),
            0x30..=0x37 => {
                let count = if op & 0x400 != 0 { Some((slot::ZERO, u32::from(op & 0x1F))) } else { source(op as u8) };
                with([Kind::Shr, Kind::Sar, Kind::Ror, Kind::Shl][usize::from((op >> 11) & 3)], count)
            }
            0x38 => match (sub, target(op as u8)) {
                (1, _) if op & 0x7F == 0x2F => Self::of(Kind::WriteRam),
                (0 | 1, Target::Pc) => Self::STEP,
                (0, Target::Slot(slot)) => Self { slot, ..with_imm(Kind::Store, slot::bits(slot)) },
                (1, Target::Slot(slot)) => Self { slot, ..with_imm(Kind::StoreMbr, slot::bits(slot)) },
                // A = MBR.
                (1, Target::A) => Self { slot: slot::MBR, ..Self::of(Kind::MovA) },
                _ => Self::NOP,
            },
            0x3A | 0x3B if sub < 3 => {
                let shift = 8 * sub as u8;
                if op >> 10 == 0x3A {
                    Self { shift, ..Self::of(Kind::StRamA) }
                } else {
                    Self { shift, ..with_imm(Kind::StRamDpr, imm) }
                }
            }
            0x3C => Self { slot: (op & 0xF) as u8, ..Self::of(Kind::Swap) },
            0x3E => Self::of(Kind::Clear),
            // The stop, and the far jumps and calls.
            0x3F | 0x02..=0x06 | 0x0A..=0x0E => Self::STEP,
            _ => Self::NOP,
        }
    }
}

/// The instructions of the cache pages' words `cache`, decoded.
fn decode_all(cache: &[u16; 2 * PAGE_WORDS]) -> Box<[Insn; 2 * PAGE_WORDS]> {
    Box::new(std::array::from_fn(|i| Insn::decode(cache[i])))
}

/// The registers that the instructions read by their address, kept in a local while the program
/// runs ([`Cx4::interpret`]) and in [`Regs`] otherwise, by slot ([`slot`]).
struct File([u32; FILE]);

impl File {
    #[inline(always)]
    fn get(&self, s: u8) -> u32 {
        self.0[usize::from(s) % FILE]
    }

    #[inline(always)]
    fn set(&mut self, s: u8, v: u32) {
        self.0[usize::from(s) % FILE] = v;
    }

    /// The operand of instruction `i`.
    #[inline(always)]
    fn operand(&self, i: Insn) -> u32 {
        self.get(i.slot) | i.imm
    }

    /// How far a shift of instruction `i` shifts A: the operand's low 5 bits, or 0 if they
    /// count more than 24.
    #[inline(always)]
    fn count(&self, i: Insn) -> u32 {
        let count = self.operand(i) & 0x1F;
        if count > 24 { 0 } else { count }
    }
}

/// The rest of the state that the instructions use, kept in locals while the program runs, apart
/// from the file, which they index ([`File`]): A, the flags, where the program is and the access
/// to the cartridge's bus under way.
struct Hot {
    a: u32,
    flags: Flags,
    /// The cache page that runs, and the next instruction's address in it: 256 once the
    /// instruction at 255 has run, until the program goes on in cache page 1 or stops.
    page: usize,
    pc: usize,
    cycles: u64,
    skip: bool,
    /// The cycle at which the access to the cartridge's bus under way ends (`u64::MAX` if
    /// none is), and the byte that it brings to MBR then.
    bus_at: u64,
    bus_value: Option<u8>,
}

impl Hot {
    /// The state that `r` holds, and its file.
    #[inline(always)]
    fn load(r: &Regs) -> (Self, File) {
        let mut file = [0; FILE];
        file[..16].copy_from_slice(&r.gpr);
        for (s, v) in [
            (slot::MACH, r.mach),
            (slot::MACL, r.macl),
            (slot::MBR, u32::from(r.mbr)),
            (slot::ROMB, r.romb),
            (slot::RAMB, r.ramb),
            (slot::MAR, r.mar),
            (slot::DPR, u32::from(r.dpr)),
            (slot::P, u32::from(r.p)),
        ] {
            file[usize::from(s)] = v;
        }
        let hot = Self {
            a: r.a,
            flags: r.flags,
            page: usize::from(r.cache_page),
            pc: usize::from(r.pc),
            cycles: r.cycles,
            skip: r.skip,
            bus_at: r.bus.map_or(u64::MAX, |b| b.ready_at),
            bus_value: r.bus.and_then(|b| b.value),
        };
        (hot, File(file))
    }

    /// Put the state, with its file, back in `r`.
    #[inline(always)]
    fn store(&self, file: &File, r: &mut Regs) {
        debug_assert!(
            (0..FILE).all(|s| file.0[s] & !slot::bits(s as u8) == 0) && self.a & !MASK == 0,
            "a register holds bits that it does not have"
        );
        r.gpr.copy_from_slice(&file.0[..16]);
        r.mach = file.get(slot::MACH);
        r.macl = file.get(slot::MACL);
        r.mbr = file.get(slot::MBR) as u8;
        r.romb = file.get(slot::ROMB);
        r.ramb = file.get(slot::RAMB);
        r.mar = file.get(slot::MAR);
        r.dpr = file.get(slot::DPR) as u16;
        r.p = file.get(slot::P) as u16;
        r.a = self.a;
        r.flags = self.flags;
        r.cache_page = self.page as u8;
        r.pc = self.pc as u8;
        r.cycles = self.cycles;
        r.skip = self.skip;
        r.bus = (self.bus_at != u64::MAX).then_some(BusAccess { ready_at: self.bus_at, value: self.bus_value });
    }

    /// A shifted as instruction `i` takes it.
    #[inline(always)]
    fn shifted(&self, i: Insn) -> u32 {
        (self.a << i.shift) & MASK
    }

    /// Whether the condition of a call, bits 10-12 of the instruction, holds.
    #[inline(always)]
    fn holds(&self, cond: u8) -> bool {
        match cond {
            2 => true,
            3 => self.flags.z,
            4 => self.flags.c,
            5 => self.flags.n,
            _ => self.flags.v,
        }
    }

    /// A jump of instruction `i`, if `taken`: its cycles.
    #[inline(always)]
    fn jump_if(&mut self, taken: bool, i: Insn) -> u64 {
        if taken {
            self.pc = i.imm as usize;
            3
        } else {
            1
        }
    }

    /// A = `v`, setting N and Z.
    #[inline(always)]
    fn set_a_nz(&mut self, v: u32) {
        self.a = v & MASK;
        self.flags.nz(self.a);
    }
}

/// The chip with its data ROM.
#[derive(Clone)]
pub struct Cx4 {
    /// Its state. The words of its cache pages change only as it loads them or with
    /// [`Cx4::restore`], which decode them too.
    pub r: Regs,
    data_rom: &'static [u32; DATA_ROM_WORDS],
    /// The instructions of the cache pages, decoded.
    decoded: Box<[Insn; 2 * PAGE_WORDS]>,
    /// The identities of the cache pages' words ([`Cx4::cache_id`]).
    ids: [u64; 2],
}

/// Two chips are alike if their states are: the rest follows from them, but for the identities
/// of the cache pages' words, which a copy keeps and a state restored does not.
impl PartialEq for Cx4 {
    fn eq(&self, other: &Self) -> bool {
        self.r == other.r
    }
}

impl Eq for Cx4 {}

/// The next identity of words of a cache page ([`Cx4::cache_id`]).
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn new_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// What runs the program compiled, where it can, in place of the interpreter
/// ([`Cx4::run_compiled`]). It must leave the chip as the interpreter would.
pub trait Cx4Engine: std::any::Any + fmt::Debug + Send {
    /// Run the program from the chip's state between two instructions, while its clock is
    /// before `limit`: the chip runs it and is not suspended. It runs instructions that the
    /// interpreter would run up to `limit`, but none that stops the program or loads a cache
    /// page, and stops between two of them. The cycle up to which the interpreter is to run
    /// the program next (as [`Cx4::run_until`]'s), past the chip's clock: the next instruction
    /// alone, or all those up to `limit`.
    fn run(&mut self, chip: &mut Cx4, limit: u64, rom: &[u8]) -> u64;
}

impl fmt::Debug for Cx4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cx4")
            .field("cycles", &self.r.cycles)
            .field("activity", &self.r.activity)
            .field("page", &self.r.tags[usize::from(self.r.cache_page)])
            .field("pc", &self.r.pc)
            .finish_non_exhaustive()
    }
}

impl Default for Cx4 {
    fn default() -> Self {
        Self::new()
    }
}

/// Sign-extend the 24-bit `v`.
fn signed(v: u32) -> i64 {
    i64::from((v << 8) as i32 >> 8)
}

impl Cx4 {
    /// The chip at power-on, its RAM and cache clear.
    pub fn new() -> Self {
        let r = Regs::at_reset(0, Box::new([0; RAM_SIZE]), Box::new([0; 2 * PAGE_WORDS]));
        let decoded = decode_all(&r.cache);
        Self { r, data_rom: LazyLock::force(&DATA_ROM), decoded, ids: [new_id(), new_id()] }
    }

    /// Take state `r`, from a save state.
    pub fn restore(&mut self, r: Regs) {
        self.decoded = decode_all(&r.cache);
        self.ids = [new_id(), new_id()];
        self.r = r;
    }

    /// The identity of the words of cache page `cache` (0 or 1): a number that no other words
    /// held in a cache page of a chip of this process had. It changes as they may, as the page
    /// loads or a state is restored, and a copy of the chip keeps it.
    pub fn cache_id(&self, cache: usize) -> u64 {
        self.ids[cache % 2]
    }

    /// The reset input: the chip stops, and its registers and ports take their values at reset
    /// ([`Regs::at_reset`]); its RAM and the words of its cache pages stay.
    pub fn reset(&mut self) {
        let ram = std::mem::replace(&mut self.r.ram, Box::new([0; RAM_SIZE]));
        let cache = std::mem::replace(&mut self.r.cache, Box::new([0; 2 * PAGE_WORDS]));
        self.r = Regs::at_reset(self.r.cycles, ram, cache);
    }

    /// The IRQ line to the S-CPU is active.
    pub fn irq_line(&self) -> bool {
        self.r.irq_line
    }

    /// The program runs and will request the IRQ as it stops: it is on, its line not active
    /// already, and the chip not suspended until the S-CPU resumes it.
    pub fn irq_to_come(&self) -> bool {
        self.r.activity == Activity::Running && !self.r.irq_off && !self.r.irq_line && self.r.suspend_until != u64::MAX
    }

    /// Run until the chip's clock reaches `cycles`, the cartridge's ROM being `rom`. An
    /// instruction, a byte of DMA or the loading of a cache page that starts before then ends
    /// after, a few cycles further.
    pub fn run_until(&mut self, cycles: u64, rom: &[u8]) {
        self.run(cycles, rom, None);
    }

    /// [`Cx4::run_until`], with `engine` running the program where it can.
    pub fn run_compiled(&mut self, cycles: u64, rom: &[u8], engine: &mut dyn Cx4Engine) {
        self.run(cycles, rom, Some(engine));
    }

    fn run(&mut self, cycles: u64, rom: &[u8], mut engine: Option<&mut dyn Cx4Engine>) {
        while self.r.cycles < cycles {
            if self.r.cycles < self.r.suspend_until {
                self.r.cycles = cycles.min(self.r.suspend_until);
                continue;
            }
            match self.r.activity {
                Activity::Idle => self.r.cycles = cycles,
                Activity::Dma { .. } => self.dma_byte(rom),
                // Nothing but the S-CPU suspends the chip: the program runs on.
                Activity::Running => {
                    self.run_program(cycles, rom, engine.as_deref_mut());
                }
            }
        }
    }

    /// Run the program, a copy of the chip, up to where it stops, if it does before the chip's
    /// clock reaches `limit`: the cycle at which the instruction that stops it starts, which the
    /// chip, caught up past it, has run. `engine` runs the program where it can.
    pub fn stop_before(&self, limit: u64, rom: &[u8], mut engine: Option<&mut dyn Cx4Engine>) -> Option<u64> {
        let mut chip = self.clone();
        while chip.r.cycles < limit && chip.r.activity == Activity::Running {
            if chip.r.cycles < chip.r.suspend_until {
                chip.r.cycles = limit.min(chip.r.suspend_until);
                continue;
            }
            let last = chip.run_program(limit, rom, engine.as_deref_mut());
            if chip.r.activity != Activity::Running {
                return last;
            }
        }
        None
    }

    /// Run on toward the chip's cycle `cycles` as [`Cx4::run_until`] does, but no further than
    /// the instruction or byte of DMA that ends what it does: the last cycle at which a read of
    /// the status, having it catch up, finds it busy ([`status::BUSY`]), if one does. Where it
    /// stops, a read past that cycle would have left it too. `engine` runs the program where it
    /// can.
    pub fn run_busy(&mut self, cycles: u64, rom: &[u8], mut engine: Option<&mut dyn Cx4Engine>) -> Option<u64> {
        // Where the instruction or byte that ended it started, if one did.
        let mut last = None;
        while self.r.cycles < cycles && self.r.activity != Activity::Idle {
            if self.r.cycles < self.r.suspend_until {
                self.r.cycles = cycles.min(self.r.suspend_until);
                continue;
            }
            match self.r.activity {
                Activity::Dma { .. } => {
                    last = Some(self.r.cycles);
                    self.dma_byte(rom);
                }
                Activity::Running => last = self.run_program(cycles, rom, engine.as_deref_mut()).or(last),
                Activity::Idle => {}
            }
        }
        let busy = if self.r.activity == Activity::Idle { last } else { Some(self.r.cycles) };
        // And while it loads a cache page.
        busy.max(self.r.fill_until.checked_sub(1))
    }

    /// The status as the S-CPU reads it at the chip's cycle `now`.
    pub fn status(&self, now: u64) -> u8 {
        let r = &self.r;
        let filling = now < r.fill_until;
        let on_bus = filling || matches!(r.activity, Activity::Dma { .. }) || r.bus.is_some_and(|b| now < b.ready_at);
        let mut v = 0;
        if on_bus {
            v |= status::BUS;
        }
        if r.activity != Activity::Idle || filling {
            v |= status::BUSY;
        }
        if r.irq_flag {
            v |= status::IRQ;
        }
        if now < r.suspend_until {
            v |= status::SUSPENDED;
        }
        v
    }

    /// The S-CPU reads `addr` of the chip's space at the chip's cycle `now`, the chip caught up
    /// to it: $6000-$7FFF of the system banks, or $0000-$7FFF of banks $70-$77, where the RAM
    /// that no board has reads 0 (fullsnes). `None` for the open bus.
    pub fn read(&self, addr: u32, now: u64) -> Option<u8> {
        if addr & 0x40_0000 != 0 {
            return Some(0);
        }
        let r = &self.r;
        let a = addr as u16;
        let byte = |v: u32, i: u16| (v >> (8 * i)) as u8;
        Some(match a {
            0x6000..=0x6BFF | 0x7000..=0x7BFF => r.ram[usize::from(a & 0xFFF)],
            0x7F40..=0x7F42 => byte(r.dma_src, a - 0x7F40),
            0x7F43..=0x7F44 => byte(u32::from(r.dma_len), a - 0x7F43),
            0x7F45..=0x7F47 => byte(r.dma_dst, a - 0x7F45),
            0x7F48 => r.cache_select,
            0x7F49..=0x7F4B => byte(r.base, a - 0x7F49),
            0x7F4C => r.lock,
            0x7F4D..=0x7F4E => byte(u32::from(r.p), a - 0x7F4D),
            0x7F4F => r.ip,
            0x7F50 => r.wait,
            0x7F51 => u8::from(r.irq_off),
            0x7F52 => r.rom_config,
            0x7F58 | 0x7F5A => 0,
            0x7F53..=0x7F5F => self.status(now),
            0x7F60..=0x7F7F => r.vectors[usize::from(a - 0x7F60)],
            0x7F80..=0x7FAF | 0x7FC0..=0x7FEF => {
                let i = usize::from(a & 0x3F);
                byte(r.gpr[i / 3], (i % 3) as u16)
            }
            0x7FB0..=0x7FBF | 0x7FF0..=0x7FFF => 0,
            _ => return None,
        })
    }

    /// Where `addr` of the chip's space reaches its RAM ([`Cx4::read`]).
    pub(crate) fn ram_offset(&self, addr: u32) -> Option<usize> {
        let offset = addr as usize & 0xFFF;
        (addr & 0x40_E000 == 0x6000 && offset < RAM_SIZE).then_some(offset)
    }

    /// The S-CPU writes `value` to `addr` of the chip's space at the chip's cycle `now`, the
    /// chip caught up to it ([`Cx4::read`]). Writes of $7F47, $7F48 and $7F4F start DMA, the
    /// loading of a cache page and the program, from `now` or where the chip has got to past it.
    pub fn write(&mut self, addr: u32, value: u8, now: u64, rom: &[u8]) {
        if addr & 0x40_0000 != 0 {
            return;
        }
        let a = addr as u16;
        let at = self.r.cycles.max(now);
        let set = |v: &mut u32, i: u16| *v = (*v & !(0xFF << (8 * i))) | u32::from(value) << (8 * i);
        let r = &mut self.r;
        match a {
            0x6000..=0x6BFF | 0x7000..=0x7BFF => r.ram[usize::from(a & 0xFFF)] = value,
            0x7F40..=0x7F42 => set(&mut r.dma_src, a - 0x7F40),
            0x7F43 => r.dma_len = (r.dma_len & 0xFF00) | u16::from(value),
            0x7F44 => r.dma_len = (r.dma_len & 0x00FF) | u16::from(value) << 8,
            0x7F45..=0x7F47 => {
                set(&mut r.dma_dst, a - 0x7F45);
                if a == 0x7F47 {
                    r.cycles = at;
                    r.activity = match r.dma_len {
                        0 => Activity::Idle,
                        left => Activity::Dma { src: r.dma_src, dst: r.dma_dst, left },
                    };
                }
            }
            0x7F48 => {
                r.cache_select = value & 1;
                let page = r.p;
                let cycles = self.load_page(usize::from(value & 1), page, rom);
                self.r.fill_until = at + cycles;
                self.r.cycles = at + cycles;
            }
            0x7F49..=0x7F4B => set(&mut r.base, a - 0x7F49),
            0x7F4C => r.lock = value & 3,
            0x7F4D => r.p = (r.p & 0x7F00) | u16::from(value),
            0x7F4E => r.p = (r.p & 0x00FF) | u16::from(value & 0x7F) << 8,
            0x7F4F => {
                r.ip = value;
                r.cycles = at;
                self.start(value, rom);
            }
            0x7F50 => r.wait = value & 0x77,
            0x7F51 => {
                r.irq_off = value & 1 != 0;
                if r.irq_off {
                    r.irq_line = false;
                }
            }
            0x7F52 => r.rom_config = value & 1,
            0x7F53 => {
                r.activity = Activity::Idle;
                (r.skip, r.bus, r.fill_until) = (false, None, r.fill_until.min(now));
            }
            0x7F55 => r.suspend_until = u64::MAX,
            0x7F56..=0x7F5C => r.suspend_until = at + 32 * u64::from(a - 0x7F55),
            0x7F5D => r.suspend_until = 0,
            0x7F5E => r.irq_flag = false,
            0x7F60..=0x7F7F => r.vectors[usize::from(a - 0x7F60)] = value,
            0x7F80..=0x7FAF | 0x7FC0..=0x7FEF => {
                let i = usize::from(a & 0x3F);
                set(&mut r.gpr[i / 3], (i % 3) as u16);
            }
            _ => {}
        }
    }

    /// The byte at `addr` of the chip's view of the cartridge's bus, for its DMA and its cache:
    /// ROM at $8000-$FFFF of the system banks, its RAM at $6000-$6BFF; 0 elsewhere.
    fn bus_read(&self, addr: u32, rom: &[u8]) -> u8 {
        let a = addr as u16;
        if addr & 0x40_0000 != 0 {
            0
        } else if a & 0x8000 != 0 {
            rom_byte(addr, rom)
        } else if a & 0xE000 == 0x6000 {
            self.ram_byte(a)
        } else {
            0
        }
    }

    /// Write the chip's view of the cartridge's bus, for its DMA: only its RAM takes it.
    fn bus_write(&mut self, addr: u32, value: u8) {
        let a = addr as u16;
        if addr & 0x40_0000 == 0 && a & 0xE000 == 0x6000 {
            self.set_ram_byte(a, value);
        }
    }

    /// The wait states of an access to `addr` of the cartridge's bus: ROM's, the RAM's in banks
    /// $70-$77, none for the chip's own RAM.
    fn wait_states(&self, addr: u32) -> u64 {
        let (bank, a) = ((addr >> 16) & 0x7F, addr as u16);
        if bank & 0x40 == 0 && a & 0x8000 != 0 {
            u64::from(self.r.wait >> 4)
        } else if (0x70..0x78).contains(&bank) && a & 0x8000 == 0 {
            u64::from(self.r.wait & 7)
        } else {
            0
        }
    }

    /// The RAM's byte at `addr` (12 bits), 0 past its 3 KiB.
    fn ram_byte(&self, addr: u16) -> u8 {
        self.r.ram.get(usize::from(addr & 0xFFF)).copied().unwrap_or(0)
    }

    fn set_ram_byte(&mut self, addr: u16, value: u8) {
        if let Some(b) = self.r.ram.get_mut(usize::from(addr & 0xFFF)) {
            *b = value;
        }
    }

    /// Move a byte of DMA.
    fn dma_byte(&mut self, rom: &[u8]) {
        let Activity::Dma { src, dst, left } = self.r.activity else { return };
        let v = self.bus_read(src, rom);
        self.bus_write(dst, v);
        self.r.cycles += 1 + self.wait_states(src) + self.wait_states(dst);
        self.r.activity = match left - 1 {
            0 => Activity::Idle,
            left => Activity::Dma { src: (src + 1) & MASK, dst: (dst + 1) & MASK, left },
        };
    }

    /// Load cache page `cache` with program page `page`: its 512 bytes at the base address plus
    /// 512 a page. The cycles it takes.
    fn load_page(&mut self, cache: usize, page: u16, rom: &[u8]) -> u64 {
        let start = self.r.base + u32::from(page) * 2 * PAGE_WORDS as u32;
        for i in 0..PAGE_WORDS as u32 {
            let at = start + 2 * i;
            let word = u16::from_le_bytes([self.bus_read(at & MASK, rom), self.bus_read((at + 1) & MASK, rom)]);
            self.r.cache[cache * PAGE_WORDS + i as usize] = word;
            self.decoded[cache * PAGE_WORDS + i as usize] = Insn::decode(word);
        }
        self.r.tags[cache] = Some(page);
        self.ids[cache] = new_id();
        (2 * PAGE_WORDS) as u64 * (1 + self.wait_states(start & MASK))
    }

    /// Have the program go to `pc` of program page `page`: the cache page that holds it, or one
    /// loaded with it, the other than the one running unless that is locked; if both are, the
    /// program stops (`None`). The cycles that loading a page takes.
    fn go_to(&mut self, page: u16, pc: u8, rom: &[u8]) -> Option<u64> {
        let here = usize::from(self.r.cache_page);
        let other = here ^ 1;
        let mut cycles = 0;
        let to = if self.r.tags[here] == Some(page) {
            here
        } else if self.r.tags[other] == Some(page) {
            other
        } else if self.r.lock & (1 << other) == 0 {
            cycles = self.load_page(other, page, rom);
            other
        } else if self.r.lock & (1 << here) == 0 {
            cycles = self.load_page(here, page, rom);
            here
        } else {
            return None;
        };
        (self.r.cache_page, self.r.pc) = (to as u8, pc);
        Some(cycles)
    }

    /// Start the program at `pc` of the program page in P ($7F4F).
    fn start(&mut self, pc: u8, rom: &[u8]) {
        let r = &mut self.r;
        (r.skip, r.bus) = (false, None);
        match self.go_to(self.r.p, pc, rom) {
            Some(cycles) => {
                self.r.activity = Activity::Running;
                if cycles > 0 {
                    self.r.cycles += cycles;
                    self.r.fill_until = self.r.cycles;
                }
            }
            None => self.stop(),
        }
    }

    /// The program stops, requesting the IRQ if it is on.
    fn stop(&mut self) {
        let r = &mut self.r;
        r.activity = Activity::Idle;
        r.skip = false;
        if !r.irq_off {
            (r.irq_line, r.irq_flag) = (true, true);
        }
    }

    /// The program page that the running cache page holds.
    fn page(&self) -> u16 {
        self.r.tags[usize::from(self.r.cache_page)].unwrap_or(0)
    }

    /// Register `n` (7 bits) as the instructions read it: those that the address does not
    /// name read 0.
    #[inline(always)]
    fn reg(&self, n: u8) -> u32 {
        let r = &self.r;
        match n & 0x7F {
            0x00 => r.a,
            0x01 => r.mach,
            0x02 => r.macl,
            0x03 => u32::from(r.mbr),
            0x08 => r.romb,
            0x0C => r.ramb,
            0x13 => r.mar,
            0x1C => u32::from(r.dpr),
            // The address after the instruction's.
            0x20 => u32::from(r.pc),
            0x28 => u32::from(r.p),
            n @ 0x50..=0x5F => CONSTANTS[usize::from(n & 0xF)],
            n @ 0x60..=0x7F => r.gpr[usize::from(n & 0xF)],
            _ => 0,
        }
    }

    /// Write register `n` (7 bits): A, MBR, RAMB, MAR, DPR, PC, P and R0-R15 take it, the
    /// others not. Whether the write jumped, as one of PC does.
    #[inline(always)]
    fn set_reg(&mut self, n: u8, v: u32) -> bool {
        let r = &mut self.r;
        match n & 0x7F {
            0x00 => r.a = v & MASK,
            0x03 => r.mbr = v as u8,
            0x0C => r.ramb = v & MASK,
            0x13 => r.mar = v & MASK,
            0x1C => r.dpr = v as u16 & 0xFFF,
            0x20 => {
                r.pc = v as u8;
                return true;
            }
            0x28 => r.p = v as u16 & P_MASK,
            n @ 0x60..=0x7F => r.gpr[usize::from(n & 0xF)] = v & MASK,
            _ => {}
        }
        false
    }

    /// Run the program until the chip's clock reaches `limit` or the program stops, by `engine`
    /// where it can and the interpreter otherwise: the cycle at which the instruction that
    /// stopped it started, if it stopped. The chip runs the program and is not suspended.
    fn run_program(&mut self, limit: u64, rom: &[u8], engine: Option<&mut dyn Cx4Engine>) -> Option<u64> {
        let Some(engine) = engine else { return self.interpret(limit, rom) };
        let mut last = None;
        while self.r.cycles < limit && self.r.activity == Activity::Running {
            let to = engine.run(self, limit, rom);
            debug_assert!(to > self.r.cycles || self.r.cycles >= limit, "the engine leaves the interpreter nothing");
            last = self.interpret(to.max(self.r.cycles + 1).min(limit), rom).or(last);
        }
        last
    }

    /// Run the program, as [`Cx4::step`] runs it an instruction at a time, until the chip's
    /// clock reaches `limit` or the program stops: the cycle at which the last instruction that
    /// ran started, if one did. The chip runs the program and is not suspended.
    #[inline(never)]
    fn interpret(&mut self, limit: u64, rom: &[u8]) -> Option<u64> {
        let (mut h, mut file) = Hot::load(&self.r);
        let mut last = None;
        // The cycle from which there is more to do than run the next instruction: where the
        // program stops running for now, where the access to the bus under way ends, or at once
        // if the next instruction is skipped.
        let event_of = |h: &Hot| if h.skip { 0 } else { limit.min(h.bus_at) };
        let mut event = event_of(&h);
        // Have `step` run the instruction just fetched, from where it starts.
        macro_rules! step {
            () => {{
                h.pc -= 1;
                h.store(&file, &mut self.r);
                self.step_alone(rom);
                (h, file) = Hot::load(&self.r);
                if self.r.activity != Activity::Running {
                    return last;
                }
                event = event_of(&h);
                continue;
            }};
        }
        loop {
            let at = h.cycles;
            let mut i = self.decoded[(h.page * PAGE_WORDS + h.pc) % (2 * PAGE_WORDS)];
            if at >= event {
                if at >= limit {
                    break;
                }
                if at >= h.bus_at {
                    if let Some(v) = h.bus_value {
                        file.set(slot::MBR, u32::from(v));
                    }
                    h.bus_at = u64::MAX;
                }
                if std::mem::take(&mut h.skip) {
                    i = Insn::NOP;
                }
                event = event_of(&h);
            }
            last = Some(at);
            h.pc += 1;
            let cycles = match i.kind {
                Kind::Nop => 1,
                Kind::Step => step!(),
                Kind::Jump => h.jump_if(true, i),
                Kind::JumpZ => h.jump_if(h.flags.z, i),
                Kind::JumpC => h.jump_if(h.flags.c, i),
                Kind::JumpN => h.jump_if(h.flags.n, i),
                Kind::JumpV => h.jump_if(h.flags.v, i),
                Kind::Call => {
                    let taken = h.holds(i.slot);
                    if taken {
                        // The return address ([`Cx4::push`]).
                        let page = self.r.tags[h.page % 2].unwrap_or(0);
                        self.r.stack[usize::from(self.r.sp) % STACK] = u32::from(page) << 8 | (h.pc as u32 & 0xFF);
                        self.r.sp = (self.r.sp + 1) % STACK as u8;
                    }
                    h.jump_if(taken, i)
                }
                Kind::Return => {
                    let sp = self.r.sp.wrapping_sub(1) % STACK as u8;
                    let to = self.r.stack[usize::from(sp)];
                    if (to >> 8) as u16 & P_MASK != self.r.tags[h.page % 2].unwrap_or(0) {
                        step!()
                    }
                    self.r.sp = sp;
                    h.pc = (to & 0xFF) as usize;
                    3
                }
                Kind::SkipV => {
                    h.skip = h.flags.v == (i.imm != 0);
                    event = if h.skip { 0 } else { event };
                    1
                }
                Kind::SkipC => {
                    h.skip = h.flags.c == (i.imm != 0);
                    event = if h.skip { 0 } else { event };
                    1
                }
                Kind::SkipZ => {
                    h.skip = h.flags.z == (i.imm != 0);
                    event = if h.skip { 0 } else { event };
                    1
                }
                Kind::SkipN => {
                    h.skip = h.flags.n == (i.imm != 0);
                    event = if h.skip { 0 } else { event };
                    1
                }
                Kind::Wait => {
                    if h.bus_at == u64::MAX {
                        1
                    } else {
                        if let Some(v) = h.bus_value {
                            file.set(slot::MBR, u32::from(v));
                        }
                        std::mem::replace(&mut h.bus_at, u64::MAX) - at
                    }
                }
                Kind::IncMar => {
                    file.set(slot::MAR, (file.get(slot::MAR) + 1) & MASK);
                    1
                }
                Kind::CmpFrom => {
                    let (x, y) = (file.operand(i), h.shifted(i));
                    h.flags.sub(x, y);
                    1
                }
                Kind::Cmp => {
                    let (x, y) = (h.shifted(i), file.operand(i));
                    h.flags.sub(x, y);
                    1
                }
                Kind::Sext8 => {
                    h.set_a_nz(h.a as u8 as i8 as u32);
                    1
                }
                Kind::Sext16 => {
                    h.set_a_nz(h.a as u16 as i16 as u32);
                    1
                }
                Kind::MovA => {
                    h.a = file.operand(i);
                    1
                }
                Kind::MovMbr => {
                    file.set(slot::MBR, file.operand(i) & 0xFF);
                    1
                }
                Kind::MovMar => {
                    file.set(slot::MAR, file.operand(i));
                    1
                }
                Kind::MovP => {
                    file.set(slot::P, file.operand(i) & u32::from(P_MASK));
                    1
                }
                Kind::ReadRom => {
                    h.bus_at = at + 1 + u64::from((self.r.wait >> 4).max(1));
                    h.bus_value = Some(rom_byte(file.get(slot::MAR), rom));
                    event = event.min(h.bus_at);
                    1
                }
                Kind::ReadRam => {
                    h.bus_at = at + 1 + u64::from((self.r.wait & 7).max(1));
                    h.bus_value = Some(0);
                    event = event.min(h.bus_at);
                    1
                }
                Kind::WriteRam => {
                    h.bus_at = at + 1 + u64::from((self.r.wait & 7).max(1));
                    h.bus_value = None;
                    event = event.min(h.bus_at);
                    1
                }
                Kind::LdRambA | Kind::LdRambDpr => {
                    let addr =
                        if i.kind == Kind::LdRambA { h.a as u16 } else { file.get(slot::DPR) as u16 + i.imm as u16 };
                    let v = u32::from(self.ram_byte(addr));
                    file.set(slot::RAMB, (file.get(slot::RAMB) & !(0xFF << i.shift)) | v << i.shift);
                    1
                }
                Kind::LdRomA => {
                    file.set(slot::ROMB, self.data_rom[(h.a & 0x3FF) as usize]);
                    1
                }
                Kind::LdRom => {
                    file.set(slot::ROMB, self.data_rom[(i.imm & 0x3FF) as usize]);
                    1
                }
                Kind::SetPLo => {
                    file.set(slot::P, (file.get(slot::P) & 0x7F00) | (file.operand(i) & 0xFF));
                    1
                }
                Kind::SetPHi => {
                    file.set(slot::P, (file.get(slot::P) & 0x00FF) | (file.operand(i) & 0x7F) << 8);
                    1
                }
                Kind::Add => {
                    let (x, y) = (h.shifted(i), file.operand(i));
                    h.a = h.flags.add(x, y);
                    1
                }
                Kind::SubFrom => {
                    let (x, y) = (file.operand(i), h.shifted(i));
                    h.a = h.flags.sub(x, y);
                    1
                }
                Kind::Sub => {
                    let (x, y) = (h.shifted(i), file.operand(i));
                    h.a = h.flags.sub(x, y);
                    1
                }
                Kind::Mul => {
                    let product = signed(h.a) * signed(file.operand(i));
                    file.set(slot::MACH, (product >> 24) as u32 & MASK);
                    file.set(slot::MACL, product as u32 & MASK);
                    1
                }
                Kind::Xnor => {
                    h.set_a_nz(!(h.shifted(i) ^ file.operand(i)));
                    1
                }
                Kind::Xor => {
                    h.set_a_nz(h.shifted(i) ^ file.operand(i));
                    1
                }
                Kind::And => {
                    h.set_a_nz(h.shifted(i) & file.operand(i));
                    1
                }
                Kind::Or => {
                    h.set_a_nz(h.shifted(i) | file.operand(i));
                    1
                }
                Kind::Shr => {
                    h.set_a_nz(h.a >> file.count(i));
                    1
                }
                Kind::Sar => {
                    h.set_a_nz((signed(h.a) >> file.count(i)) as u32);
                    1
                }
                Kind::Ror => {
                    let count = file.count(i);
                    h.set_a_nz(h.a >> count | h.a.checked_shl(24 - count).unwrap_or(0));
                    1
                }
                Kind::Shl => {
                    h.set_a_nz(h.a << file.count(i));
                    1
                }
                Kind::Store => {
                    file.set(i.slot, h.a & i.imm);
                    1
                }
                Kind::StoreMbr => {
                    file.set(i.slot, file.get(slot::MBR) & i.imm);
                    1
                }
                Kind::StRamA | Kind::StRamDpr => {
                    let addr =
                        if i.kind == Kind::StRamA { h.a as u16 } else { file.get(slot::DPR) as u16 + i.imm as u16 };
                    self.set_ram_byte(addr, (file.get(slot::RAMB) >> i.shift) as u8);
                    1
                }
                Kind::Swap => {
                    let v = file.get(i.slot);
                    file.set(i.slot, h.a);
                    h.a = v;
                    1
                }
                Kind::Clear => {
                    h.a = 0;
                    file.set(slot::DPR, 0);
                    file.set(slot::P, 0);
                    file.set(slot::RAMB, 0);
                    1
                }
            };
            h.cycles = at + cycles;
            if h.pc == PAGE_WORDS {
                // Past the end of the cache page: on in cache page 1, or the program stops.
                if h.page == 0 {
                    let p = file.get(slot::P) as u16;
                    if self.r.tags[1] != Some(p) && self.r.lock & 2 == 0 {
                        h.cycles += self.load_page(1, p, rom);
                        self.r.fill_until = h.cycles;
                    }
                    (h.page, h.pc) = (1, 0);
                } else {
                    h.pc = 0;
                    h.store(&file, &mut self.r);
                    self.stop();
                    return last;
                }
            }
        }
        h.store(&file, &mut self.r);
        last
    }

    /// Run the instruction at PC alone ([`Cx4::step`]), for [`Cx4::interpret`].
    #[cold]
    #[inline(never)]
    fn step_alone(&mut self, rom: &[u8]) {
        self.step(rom);
    }

    /// Run the instruction at PC; one skipped takes a cycle and does nothing. Past the end of
    /// cache page 0 the program goes on in cache page 1, past that of cache page 1 it stops.
    #[inline(always)]
    fn step(&mut self, rom: &[u8]) {
        let at = self.r.cycles;
        if let Some(b) = self.r.bus
            && b.ready_at <= at
        {
            self.r.mbr = b.value.unwrap_or(self.r.mbr);
            self.r.bus = None;
        }
        let op = self.r.cache[usize::from(self.r.cache_page) * PAGE_WORDS + usize::from(self.r.pc)];
        let last = self.r.pc == 0xFF;
        self.r.pc = self.r.pc.wrapping_add(1);
        let (mut cycles, mut jumped, mut fill) = (1, false, 0);
        // Cleared only when set: a store in every instruction holds up the program's loop.
        if !self.r.skip {
            (cycles, jumped) = self.execute(op, at, rom, &mut fill);
        } else {
            self.r.skip = false;
        }
        if last && !jumped && self.r.activity == Activity::Running {
            if self.r.cache_page == 0 {
                let p = self.r.p;
                if self.r.tags[1] != Some(p) && self.r.lock & 2 == 0 {
                    fill += self.load_page(1, p, rom);
                }
                (self.r.cache_page, self.r.pc) = (1, 0);
            } else {
                self.stop();
            }
        }
        self.r.cycles = at + cycles + fill;
        if fill > 0 {
            self.r.fill_until = self.r.cycles;
        }
    }

    /// Run instruction `op`, started at cycle `at`, adding the cycles of the cache pages it
    /// loads to `fill`: its own cycles, and whether it jumped.
    #[inline(always)]
    fn execute(&mut self, op: u16, at: u64, rom: &[u8], fill: &mut u64) -> (u64, bool) {
        let sub = (op >> 8) & 3;
        let imm = u32::from(op as u8);
        // The operand of the instructions with a register or an immediate (bit 10).
        let operand = |chip: &Self| if op & 0x400 != 0 { imm } else { chip.reg(op as u8) };
        let shifted = |chip: &Self| (chip.r.a << SHIFTS[usize::from(sub)]) & MASK;
        match op >> 10 {
            // Jumps and calls, if their condition holds: always, Z, C, N, V; to the address in
            // this program page, or with bit 9 in P's.
            0x02..=0x06 | 0x0A..=0x0E => {
                let f = self.r.flags;
                let taken = match (op >> 10) & 7 {
                    2 => true,
                    3 => f.z,
                    4 => f.c,
                    5 => f.n,
                    _ => f.v,
                };
                if !taken {
                    return (1, false);
                }
                if op & 0x2000 != 0 {
                    self.push();
                }
                if op & 0x200 == 0 {
                    self.r.pc = op as u8;
                } else {
                    match self.go_to(self.r.p, op as u8, rom) {
                        Some(cycles) => *fill += cycles,
                        None => self.stop(),
                    }
                }
                return (3, true);
            }
            // Wait for the access to the cartridge's bus under way.
            0x07 => {
                if let Some(b) = self.r.bus.take() {
                    self.r.mbr = b.value.unwrap_or(self.r.mbr);
                    return (b.ready_at.saturating_sub(at).max(1), false);
                }
            }
            // Skip the next instruction if V, C, Z or N is bit 0.
            0x09 => {
                let f = self.r.flags;
                let flag = [f.v, f.c, f.z, f.n][usize::from(sub)];
                self.r.skip = flag == (op & 1 != 0);
            }
            // Return.
            0x0F => {
                self.r.sp = self.r.sp.wrapping_sub(1) % STACK as u8;
                let to = self.r.stack[usize::from(self.r.sp)];
                let (page, pc) = ((to >> 8) as u16 & P_MASK, to as u8);
                if page == self.page() {
                    self.r.pc = pc;
                } else {
                    match self.go_to(page, pc, rom) {
                        Some(cycles) => *fill += cycles,
                        None => self.stop(),
                    }
                }
                return (3, true);
            }
            // The next address on the cartridge's bus.
            0x10 => self.r.mar = (self.r.mar + 1) & MASK,
            // Compare (A shifted) with the operand, in either order.
            0x12 | 0x13 => {
                let (x, y) = (operand(self), shifted(self));
                self.r.flags.sub(x, y);
            }
            0x14 | 0x15 => {
                let (x, y) = (shifted(self), operand(self));
                self.r.flags.sub(x, y);
            }
            // Sign-extend A's low 8 or 16 bits.
            0x16 => {
                let a = self.r.a;
                let a = match sub {
                    1 => a as u8 as i8 as u32,
                    2 => a as u16 as i16 as u32,
                    _ => return (1, false),
                } & MASK;
                self.r.a = a;
                self.r.flags.nz(a);
            }
            // Moves to A, MBR, MAR and P: of a register (MAR and P of R0-R15), or with bit 10 of
            // the immediate. MBR of register $2E reads ROM at MAR, of $2F the RAM that no board
            // has, the byte there once the bus's wait states have gone.
            0x18 | 0x19 => {
                let v = if op & 0x400 != 0 {
                    imm
                } else if sub >= 2 {
                    self.r.gpr[usize::from(op & 0xF)]
                } else {
                    self.reg(op as u8)
                };
                match sub {
                    0 => self.r.a = v,
                    1 if op & 0x47E == 0x2E => {
                        let rom_port = op & 1 == 0;
                        let (value, wait) =
                            if rom_port { (rom_byte(self.r.mar, rom), self.r.wait >> 4) } else { (0, self.r.wait & 7) };
                        self.r.bus = Some(BusAccess { ready_at: at + 1 + u64::from(wait.max(1)), value: Some(value) });
                    }
                    1 => self.r.mbr = v as u8,
                    2 => self.r.mar = v,
                    _ => self.r.p = v as u16 & P_MASK,
                }
            }
            // A byte of RAMB from RAM at A, or at DPR plus the immediate.
            0x1A | 0x1B if sub < 3 => {
                let addr = if op >> 10 == 0x1A { self.r.a as u16 } else { self.r.dpr + u16::from(op as u8) };
                let shift = 8 * u32::from(sub);
                let v = u32::from(self.ram_byte(addr));
                self.r.ramb = (self.r.ramb & !(0xFF << shift)) | v << shift;
            }
            // ROMB from the data ROM at A, or at the address in the instruction.
            0x1C => self.r.romb = self.data_rom[(self.r.a & 0x3FF) as usize],
            0x1D => self.r.romb = self.data_rom[usize::from(op & 0x3FF)],
            // P's low or high byte, of a register or of the immediate (fullsnes).
            0x1E | 0x1F => {
                let v = operand(self) as u16;
                self.r.p = match sub & 1 {
                    0 => (self.r.p & 0x7F00) | (v & 0xFF),
                    _ => (self.r.p & 0x00FF) | (v & 0x7F) << 8,
                };
            }
            // A = A shifted plus the operand, the operand less it, it less the operand.
            0x20 | 0x21 => {
                let (x, y) = (shifted(self), operand(self));
                self.r.a = self.r.flags.add(x, y);
            }
            0x22 | 0x23 => {
                let (x, y) = (operand(self), shifted(self));
                self.r.a = self.r.flags.sub(x, y);
            }
            0x24 | 0x25 => {
                let (x, y) = (shifted(self), operand(self));
                self.r.a = self.r.flags.sub(x, y);
            }
            // MACH:MACL = A × the operand, as signed numbers.
            0x26 | 0x27 => {
                let product = signed(self.r.a) * signed(operand(self));
                self.r.mach = (product >> 24) as u32 & MASK;
                self.r.macl = product as u32 & MASK;
            }
            // A = A shifted XNOR, XOR, AND, OR the operand.
            0x28..=0x2F => {
                let (x, y) = (shifted(self), operand(self));
                let v = match (op >> 11) & 3 {
                    0 => !(x ^ y),
                    1 => x ^ y,
                    2 => x & y,
                    _ => x | y,
                } & MASK;
                self.r.a = v;
                self.r.flags.nz(v);
            }
            // A shifted right logically or arithmetically, rotated right, or shifted left, by
            // the operand's low 5 bits, or none if they count more than 24.
            0x30..=0x37 => {
                let count = if op & 0x400 != 0 { u32::from(op & 0x1F) } else { self.reg(op as u8) & 0x1F };
                let count = if count > 24 { 0 } else { count };
                let a = self.r.a;
                let v = match (op >> 11) & 3 {
                    0 => a >> count,
                    1 => (signed(a) >> count) as u32,
                    2 => a >> count | a.checked_shl(24 - count).unwrap_or(0),
                    _ => a << count,
                } & MASK;
                self.r.a = v;
                self.r.flags.nz(v);
            }
            // A register from A, or from MBR, register $2F writing MBR to the RAM that no board
            // has.
            0x38 => match sub {
                0 => return (1, self.set_reg(op as u8, self.r.a)),
                1 if op & 0x7F == 0x2F => {
                    let wait = u64::from((self.r.wait & 7).max(1));
                    self.r.bus = Some(BusAccess { ready_at: at + 1 + wait, value: None });
                }
                1 => return (1, self.set_reg(op as u8, u32::from(self.r.mbr))),
                _ => {}
            },
            // RAM at A, or at DPR plus the immediate, from a byte of RAMB.
            0x3A | 0x3B if sub < 3 => {
                let addr = if op >> 10 == 0x3A { self.r.a as u16 } else { self.r.dpr + u16::from(op as u8) };
                self.set_ram_byte(addr, (self.r.ramb >> (8 * u32::from(sub))) as u8);
            }
            // Swap A and R0-R15.
            0x3C => std::mem::swap(&mut self.r.a, &mut self.r.gpr[usize::from(op & 0xF)]),
            0x3E => (self.r.a, self.r.dpr, self.r.p, self.r.ramb) = (0, 0, 0, 0),
            0x3F => self.stop(),
            _ => {}
        }
        (1, false)
    }

    /// Push the return address: the program page that runs, and the next instruction's.
    fn push(&mut self) {
        let to = u32::from(self.page()) << 8 | u32::from(self.r.pc);
        self.r.stack[usize::from(self.r.sp)] = to;
        self.r.sp = (self.r.sp + 1) % STACK as u8;
    }
}

/// Cycles of the chip's clock that the bus looks ahead of the running program for the IRQ that
/// it requests as it stops ([`SysBus::schedule_cx4_sync`]): the programs of the games take a
/// few thousand.
const LOOK_AHEAD: u64 = 16_384;

impl SysBus {
    /// Run the Cx4, if the cartridge has one, up to the S-CPU's moment; the cartridge's IRQ
    /// line is the chip's then.
    pub fn catch_up_cx4(&mut self) -> Option<&mut Cx4> {
        let cycles = self.timing.cx4_cycles(self.clock);
        let chip = self.cx4.as_deref_mut()?;
        let rom = self.arena.region(Region::Rom);
        match self.cx4_engine.as_deref_mut() {
            Some(engine) => chip.run_compiled(cycles, rom, engine),
            None => chip.run_until(cycles, rom),
        }
        self.cart_irq = chip.irq_line();
        Some(chip)
    }

    /// The S-CPU reads `addr` of the chip's space.
    #[cold]
    #[inline(never)]
    pub(crate) fn cx4_read(&mut self, addr: u32) -> u8 {
        let (now, open) = (self.timing.cx4_cycles(self.clock), self.mdr);
        self.cx4_read_at = self.clock;
        self.catch_up_cx4().and_then(|chip| chip.read(addr, now)).unwrap_or(open)
    }

    /// Leave the idle chip as the S-CPU's read of its RAM at master cycle `at` would, for DMA
    /// that read it otherwise ([`SysBus::quiet_dma`]).
    pub(crate) fn cx4_read_idle(&mut self, at: u64) {
        let cycles = self.timing.cx4_cycles(at);
        let Some(chip) = self.cx4.as_deref_mut() else { return };
        debug_assert_eq!(chip.r.activity, Activity::Idle);
        chip.run_until(cycles, self.arena.region(Region::Rom));
        self.cx4_read_at = at;
    }

    /// Whether the S-CPU's access to `addr` goes to the chip's RAM or ports, having it catch
    /// up.
    pub(crate) fn reaches_cx4(&self, addr: u32) -> bool {
        self.cx4.is_some() && self.board.target(addr) == Some(CartTarget::Cx4)
    }

    /// Whether a polling loop's reads of `addr` that use the bits `used` of the byte read are
    /// of the chip's status and use only its busy flag, which the chip, running ahead of the
    /// S-CPU, tells for as long as the loop runs ([`SysBus::cx4_ahead`]). Not where a debugger
    /// watches the S-CPU's accesses.
    pub fn cx4_polled(&self, addr: u32, used: u8) -> bool {
        self.watch.is_none()
            && addr & 0x40_0000 == 0
            && matches!(addr & 0xFFFF, 0x7F53..=0x7F57 | 0x7F59 | 0x7F5B..=0x7F5F)
            && used & !status::BUSY == 0
            && self.reaches_cx4(addr)
    }

    /// Run the chip ahead of the S-CPU up to master cycle `to`, while the S-CPU does nothing
    /// but run a polling loop of its busy flag ([`SysBus::cx4_polled`]), as far as it stays
    /// busy ([`Cx4::run_busy`]): the master cycle up to which the S-CPU's reads find it busy (0
    /// if none does). A read at a master cycle has it run the instructions that start before
    /// its cycle then ([`crate::clock::Timing::cx4_cycles`]).
    ///
    /// Up to there, the S-CPU reaches nothing else of the chip, and it may run nothing else
    /// before: it goes on to other code only once it reads the chip done, past there, or at an
    /// event that the caller has it stop at, by `to`. The program runs alike however often it
    /// catches up, and sees nothing else of the console, so the S-CPU's next access finds the
    /// chip as it would have; the caller has its next read come past where the chip stopped,
    /// which that one would have had it run. That read comes before the frame ends, which the
    /// caller stops short of: between frames, the chip is as it would have been.
    pub(crate) fn cx4_ahead(&mut self, to: u64) -> u64 {
        let cycles = self.timing.cx4_cycles(to);
        let Some(chip) = self.cx4.as_deref_mut() else { return 0 };
        let busy = chip.run_busy(cycles, self.arena.region(Region::Rom), self.cx4_engine.as_deref_mut());
        busy.map_or(0, |last| self.timing.master_of_cx4(last + 1) - 1)
    }

    /// The S-CPU writes `addr` of the chip's space.
    #[cold]
    #[inline(never)]
    pub(crate) fn cx4_write(&mut self, addr: u32, value: u8) {
        let now = self.timing.cx4_cycles(self.clock);
        self.catch_up_cx4();
        let Some(chip) = self.cx4.as_deref_mut() else { return };
        chip.write(addr, value, now, self.arena.region(Region::Rom));
        self.cart_irq = chip.irq_line();
        self.schedule_cx4_sync();
    }

    /// The bus's event for the chip, which has it catch up as its IRQ comes: at the master cycle
    /// at which the running program stops, if it requests the IRQ then and stops within
    /// [`LOOK_AHEAD`] cycles, which a copy of the chip runs to find; or where those end, to
    /// look further from there; none if no IRQ is to come.
    fn schedule_cx4_sync(&mut self) {
        self.cx4_sync = match self.cx4.as_deref() {
            Some(chip) if chip.irq_to_come() => {
                let limit = chip.r.cycles + LOOK_AHEAD;
                let stop = chip.stop_before(limit, self.arena.region(Region::Rom), self.cx4_engine.as_deref_mut());
                self.timing.master_of_cx4(stop.map_or(limit, |at| at + 1))
            }
            _ => u64::MAX,
        };
        self.update_next_event();
    }

    /// The bus's event for the chip ([`SysBus::schedule_cx4_sync`]).
    pub(crate) fn cx4_event(&mut self) {
        self.catch_up_cx4();
        self.schedule_cx4_sync();
    }

    /// The reset button, for the chip.
    pub(crate) fn reset_cx4(&mut self) {
        let Some(chip) = self.catch_up_cx4() else { return };
        chip.reset();
        self.cart_irq = false;
        self.schedule_cx4_sync();
    }

    /// What a save state keeps of the Cx4, if the cartridge has one.
    pub(crate) fn cx4_state(&self) -> Option<Regs> {
        Some(self.cx4.as_deref()?.r.clone())
    }

    /// Take the Cx4's state from a save state.
    pub(crate) fn restore_cx4(&mut self, r: Regs) {
        let Some(chip) = self.cx4.as_deref_mut() else { return };
        chip.restore(r);
        self.cart_irq = chip.irq_line();
        self.schedule_cx4_sync();
    }
}

/// The byte of `rom` at `addr` as the LoROM boards decode it: banks of 32 KiB, A15 not wired.
pub fn rom_byte(addr: u32, rom: &[u8]) -> u8 {
    let offset = ((addr >> 16) & 0x7F) << 15 | (addr & 0x7FFF);
    rom.get(mirror(offset as usize, rom.len())).copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ROM of 128 KiB with `pages` of program at $00:8000 plus 512 bytes a page, and the chip
    /// with its base address there and no wait states.
    fn board(pages: &[(u16, &[u16])]) -> (Cx4, Vec<u8>) {
        let mut rom = vec![0u8; 0x2_0000];
        for &(page, words) in pages {
            for (i, w) in words.iter().enumerate() {
                let at = usize::from(page) * 512 + 2 * i;
                rom[at..at + 2].copy_from_slice(&w.to_le_bytes());
            }
        }
        let mut chip = Cx4::new();
        for (addr, v) in [(0x7F49, 0x00), (0x7F4A, 0x80), (0x7F4B, 0x00)] {
            poke(&mut chip, &rom, addr, v);
        }
        (chip, rom)
    }

    /// The S-CPU writes `v` to `addr` of bank $00, the chip caught up.
    fn poke(chip: &mut Cx4, rom: &[u8], addr: u16, v: u8) {
        let now = chip.r.cycles;
        chip.write(u32::from(addr), v, now, rom);
    }

    fn peek(chip: &Cx4, addr: u16) -> Option<u8> {
        chip.read(u32::from(addr), chip.r.cycles)
    }

    /// Run the program from `pc` of program page `page` until it stops: the cycles it took
    /// from the write of $7F4F.
    fn run(chip: &mut Cx4, rom: &[u8], page: u16, pc: u8) -> u64 {
        poke(chip, rom, 0x7F4D, page as u8);
        poke(chip, rom, 0x7F4E, (page >> 8) as u8);
        let from = chip.r.cycles;
        poke(chip, rom, 0x7F4F, pc);
        let mut steps = 0;
        while chip.r.activity == Activity::Running {
            chip.run_until(chip.r.cycles + 1, rom);
            steps += 1;
            assert!(steps < 100_000, "the program does not stop");
        }
        chip.r.cycles - from
    }

    #[test]
    fn the_data_rom_is_the_chips() {
        let bytes: Vec<u8> = DATA_ROM.iter().flat_map(|w| w.to_le_bytes()[..3].to_vec()).collect();
        let mut sha = sha1_smol::Sha1::new();
        sha.update(&bytes);
        assert_eq!(sha.digest().to_string(), "a002f4efba42775a31185d443f3ed1790b0e949a", "the dump's SHA-1");
        let sum = bytes.iter().map(|&b| u32::from(b)).sum::<u32>();
        assert_eq!(sum, 0x05_4336, "the self-test's checksum");
        // The first and last words of each table, as fullsnes gives them.
        let ends = [
            (0x000, 0xFF_FFFF),
            (0x0FF, 0x00_8080),
            (0x100, 0x00_0000),
            (0x1FF, 0xFF_7FDF),
            (0x200, 0x00_0000),
            (0x27F, 0xFF_FB10),
            (0x280, 0x00_0000),
            (0x2FF, 0x75_CEB4),
            (0x300, 0x00_0000),
            (0x37F, 0x51_7BB5),
            (0x380, 0xFF_FFFF),
            (0x3FF, 0x03_243A),
        ];
        for (i, v) in ends {
            assert_eq!(DATA_ROM[i], v, "word ${i:03X}");
        }
        assert_eq!(DATA_ROM[0x340], 0x1_0000, "tan 45°");
    }

    /// What Overload's cx4test reads back.
    #[test]
    fn the_ports_hold_the_bits_written() {
        let (mut chip, rom) = board(&[]);
        for (addr, held) in
            [(0x7F48, 0x01), (0x7F4C, 0x03), (0x7F4E, 0x7F), (0x7F50, 0x77), (0x7F51, 0x01), (0x7F52, 0x01)]
        {
            poke(&mut chip, &rom, addr, 0xFF);
            assert_eq!(peek(&chip, addr), Some(held), "${addr:04X}");
            poke(&mut chip, &rom, addr, !held);
            assert_eq!(peek(&chip, addr), Some(0), "${addr:04X}");
        }
        for addr in 0x7F60..=0x7F7F {
            poke(&mut chip, &rom, addr, addr as u8 ^ 0x5A);
            assert_eq!(peek(&chip, addr), Some(addr as u8 ^ 0x5A));
        }
        for addr in 0x7F80..=0x7FAF {
            poke(&mut chip, &rom, addr, addr as u8);
            assert_eq!(peek(&chip, addr + 0x40), Some(addr as u8), "R0-R15 again at $7FC0");
        }
        assert_eq!(chip.r.gpr[0], 0x82_8180);
        assert_eq!(chip.r.gpr[15], 0xAF_AEAD);
        for addr in [0x7FB0, 0x7FBF, 0x7FF0, 0x7FFF] {
            poke(&mut chip, &rom, addr, 0xFF);
            assert_eq!(peek(&chip, addr), Some(0), "${addr:04X}");
        }
        poke(&mut chip, &rom, 0x6BFF, 0x12);
        assert_eq!(peek(&chip, 0x7BFF), Some(0x12), "the RAM again at $7000");
        poke(&mut chip, &rom, 0x7000, 0x34);
        assert_eq!(peek(&chip, 0x6000), Some(0x34));
        assert_eq!(peek(&chip, 0x6C00), None, "nothing past the RAM");
        assert_eq!(peek(&chip, 0x7F3F), None);
        assert_eq!(chip.read(0x70_1234, 0), Some(0), "the RAM that no board has");
    }

    #[test]
    fn the_alu_shifts_a_and_sets_the_flags() {
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x64FF, // A = $FF
                0x8501, // A = A × 2 + 1
                0xE060, // R0 = A
                0x6401, // A = 1
                0x9402, // A = A - 2
                0xE061, // R1 = A
                0xFC00,
            ],
        )]);
        run(&mut chip, &rom, 0, 0);
        assert_eq!(chip.r.gpr[..2], [0x1FF, 0xFF_FFFF]);
        assert_eq!(chip.r.flags, Flags { z: false, c: false, n: true, v: false }, "a borrow clears C");
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x6057, // A = $7FFFFF
                0x8401, // A = A + 1: overflow
                0xE060, // R0 = A
                0x6012, // A = 0 (the register at $12 reads 0)
                0x4C00, // compare 0 - A
                0xFC00,
            ],
        )]);
        run(&mut chip, &rom, 0, 0);
        assert_eq!(chip.r.gpr[0], 0x80_0000);
        assert_eq!(chip.r.flags, Flags { z: true, c: true, n: false, v: false });
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x64AB, // A = $AB
                0x86CD, // A = A × $100 + $CD
                0xB7FF, // A = A × $10000 & $FF
                0xE060, // R0 = A: $CD0000 & $FF = 0
                0x64AB, // A = $AB
                0xA400, // A = A XNOR 0
                0xE061, // R1 = A
                0x5900, // sign-extend A's low 8 bits
                0xE062, // R2 = A
                0x6455, // A = $55
                0x5A00, // sign-extend A's low 16 bits
                0xFC00,
            ],
        )]);
        run(&mut chip, &rom, 0, 0);
        assert_eq!(chip.r.gpr[..3], [0, 0xFF_FF54, 0x54]);
        assert_eq!((chip.r.a, chip.r.flags.n, chip.r.flags.z), (0x55, false, false));
    }

    #[test]
    fn multiplications_and_shifts() {
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x6051, // A = $FFFFFF (-1)
                0x9401, // A = -2
                0x9C03, // MACH:MACL = A × 3
                0x6001, // A = MACH
                0xE060, // R0 = A
                0x6002, // A = MACL
                0xE061, // R1 = A
                0x6056, // A = $800000
                0xBC01, // A = A | 1
                0xE063, // R3 = A
                0xCC04, // A = A >> 4, arithmetically
                0xE062, // R2 = A
                0x6063, // A = R3
                0xD404, // rotate A right by 4
                0xE064, // R4 = A
                0x6063, // A = R3
                0xC41F, // A = A >> 31: more than 24, no shift
                0xE065, // R5 = A
                0x6063, // A = R3
                0xDC18, // A = A << 24
                0xFC00,
            ],
        )]);
        run(&mut chip, &rom, 0, 0);
        assert_eq!(chip.r.gpr[..6], [0xFF_FFFF, 0xFF_FFFA, 0xF8_0000, 0x80_0001, 0x18_0000, 0x80_0001]);
        assert_eq!((chip.r.a, chip.r.flags.z), (0, true));
    }

    #[test]
    fn ram_and_the_data_rom() {
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x64AB, // A = $AB
                0x86CD, // A = A × $100 + $CD
                0x86EF, // A = $ABCDEF
                0xE00C, // RAMB = A
                0x6410, // A = $10
                0xE800, // RAM[A] = RAMB's low byte
                0x6411, // A = $11
                0xE900, // RAM[A] = RAMB's middle byte
                0xE01C, // DPR = A
                0xEE01, // RAM[DPR + 1] = RAMB's high byte
                0x6400, // A = 0
                0xE00C, // RAMB = 0
                0x6C00, // RAMB's low byte = RAM[DPR + 0]: $CD
                0x6DFF, // RAMB's middle byte = RAM[DPR + $FF]: $00
                0x6EFF, // its high byte = RAM[DPR + $FF]
                0x6410, // A = $10
                0x6A00, // RAMB's high byte = RAM[A]: $EF
                0x600C, // A = RAMB
                0xE060, // R0 = A
                0x6402, // A = 2
                0x7000, // ROMB = data ROM[A]
                0x6008, // A = ROMB
                0xE061, // R1 = A
                0x77FF, // ROMB = data ROM[$3FF]
                0x6008, // A = ROMB
                0xE062, // R2 = A
                0xFC00,
            ],
        )]);
        run(&mut chip, &rom, 0, 0);
        assert_eq!(chip.r.ram[0x10..0x13], [0xEF, 0xCD, 0xAB]);
        assert_eq!(chip.r.gpr[..3], [0xEF_00CD, 0x40_0000, 0x03_243A]);
        assert_eq!(peek(&chip, 0x6012), Some(0xAB));
    }

    #[test]
    fn jumps_calls_and_skips_take_their_cycles() {
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x6400, // 00: A = 0                      1
                0x5400, // 01: compare A - 0: Z           1
                0x0C05, // 02: jump to 05 if Z            3
                0xFC00, // 03
                0xFC00, // 04
                0x2808, // 05: call 08                    3
                0xE060, // 06: R0 = A                     1
                0xFC00, // 07: stop                       1
                0x6407, // 08: A = 7                      1
                0x3C00, // 09: return                     3
            ],
        )]);
        assert_eq!(run(&mut chip, &rom, 0, 0), 14 + 512, "with page 0 loaded");
        assert_eq!(chip.r.gpr[0], 7);
        assert_eq!(run(&mut chip, &rom, 0, 0), 14, "page 0 cached");
        let (mut chip, rom) = board(&[(
            0,
            &[
                0x6400, // A = 0
                0x5400, // compare: Z
                0x2601, // skip if Z
                0x6401, // A = 1: skipped
                0x2600, // skip if not Z: no
                0xE060, // R0 = A
                0x1000, // jump to 0 if C: C is set
                0xFC00,
            ],
        )]);
        poke(&mut chip, &rom, 0x7F48, 0);
        assert_eq!(chip.r.tags, [Some(0x00FF), None], "$7F48 loads P's page");
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        poke(&mut chip, &rom, 0x7F4F, 0);
        let start = chip.r.cycles;
        for _ in 0..7 {
            chip.run_until(chip.r.cycles + 1, &rom);
        }
        assert_eq!((chip.r.gpr[0], chip.r.pc), (0, 0), "back at 0");
        assert_eq!(chip.r.cycles - start, 6 + 3, "the skip and its skipped instruction, a cycle each");
    }

    #[test]
    fn far_jumps_load_the_other_cache_page_unless_locked() {
        let (mut chip, rom) = board(&[
            (
                0,
                &[
                    0x6701, // P = 1
                    0x2A10, // call 1:10
                    0xE060, // R0 = A
                    0xFC00,
                ],
            ),
            (1, &[0; 0x10]),
            (1, &[0; 0]),
        ]);
        let mut rom = rom;
        rom[512 + 0x20..512 + 0x24].copy_from_slice(&[0x09, 0x64, 0x00, 0x3C]); // 10: A = 9; return
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        assert_eq!(run(&mut chip, &rom, 0, 0), 1 + 3 + 512 + 1 + 3 + 1 + 1);
        assert_eq!(chip.r.gpr[0], 9);
        assert_eq!(chip.r.tags, [Some(0), Some(1)]);
        // Both locked, with neither holding page 2: the program stops at the jump.
        let (mut chip, rom) = board(&[(0, &[0x6702, 0x0A00, 0x6405, 0xFC00])]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        poke(&mut chip, &rom, 0x7F4C, 3);
        assert_eq!(run(&mut chip, &rom, 0, 0), 1 + 3);
        assert_eq!(chip.r.a, MASK, "A as at reset");
        // Page 1 locked: page 2 goes into page 0, which runs, and the return loads page 0 back.
        let (mut chip, mut rom) = board(&[(0, &[0x6702, 0x2A00, 0xE060, 0xFC00]), (2, &[0x6405, 0x3C00])]);
        rom[0x20000 - 2..].copy_from_slice(&[0, 0]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        poke(&mut chip, &rom, 0x7F4C, 2);
        assert_eq!(run(&mut chip, &rom, 0, 0), 1 + 3 + 512 + 1 + 3 + 512 + 1 + 1);
        assert_eq!((chip.r.gpr[0], chip.r.tags), (5, [Some(0), None]));
    }

    #[test]
    fn the_program_goes_on_in_cache_page_1_then_stops() {
        let (mut chip, rom) = board(&[(0, &[0x6702]), (2, &[0x6405, 0xE060])]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        assert_eq!(run(&mut chip, &rom, 0, 0), 256 + 512 + 256);
        assert_eq!((chip.r.gpr[0], chip.r.tags), (5, [Some(0), Some(2)]));
    }

    #[test]
    fn a_state_restored_decodes_its_cache_pages() {
        let (mut chip, rom) = board(&[(0, &[0x6405, 0xE060, 0xFC00])]); // R0 = 5
        let (mut other, other_rom) = board(&[(0, &[0x6409, 0xE060, 0xFC00])]); // R0 = 9
        run(&mut chip, &rom, 0, 0);
        run(&mut other, &other_rom, 0, 0);
        assert_eq!((chip.r.gpr[0], other.r.gpr[0]), (5, 9));
        other.restore(chip.r.clone());
        // Both run cache page 1 again, which holds program page 0.
        for chip in [&mut chip, &mut other] {
            poke(chip, &rom, 0x7F4F, 0);
            chip.run_until(chip.r.cycles + 10, &rom);
        }
        assert_eq!((chip.r.gpr[0], other.r.gpr[0]), (5, 5));
    }

    #[test]
    fn a_skipped_instruction_at_the_end_of_cache_page_0_goes_on_in_cache_page_1() {
        let mut page = [0; 256];
        page[0x00] = 0x08FB; // jump to FB
        page[0xFB] = 0x6701; // P = 1
        page[0xFC] = 0x6400; // A = 0
        page[0xFD] = 0x5400; // compare A - 0: Z
        page[0xFE] = 0x2601; // skip if Z
        page[0xFF] = 0x6401; // A = 1: skipped
        let (mut chip, rom) = board(&[(0, &page), (1, &[0xE060, 0xFC00])]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        assert_eq!(run(&mut chip, &rom, 0, 0), 3 + 5 + 512 + 2);
        assert_eq!((chip.r.gpr[0], chip.r.tags), (0, [Some(0), Some(1)]));
    }

    #[test]
    fn the_program_reads_rom_through_the_bus() {
        let (mut chip, mut rom) = board(&[(
            0,
            &[
                0x6481, // A = $81
                0x8623, // A = $8123
                0xE013, // MAR = A
                0x612E, // read ROM at MAR into MBR
                0x4000, // MAR + 1
                0x1C00, // wait for the read
                0x6003, // A = MBR
                0xE060, // R0 = A
                0x612E, // read
                0x1C00, // wait
                0x6003, // A = MBR
                0xE061, // R1 = A
                0xFC00,
            ],
        )]);
        rom[0x123..0x125].copy_from_slice(&[0x5A, 0xA5]);
        poke(&mut chip, &rom, 0x7F50, 0x40);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        assert_eq!(chip.r.cycles, 512 * 5, "4 wait states a byte");
        poke(&mut chip, &rom, 0x7F4F, 0);
        let start = chip.r.cycles;
        for _ in 0..3 {
            chip.run_until(chip.r.cycles + 1, &rom);
        }
        chip.run_until(chip.r.cycles + 1, &rom);
        assert_eq!(chip.status(chip.r.cycles), status::BUS | status::BUSY);
        while chip.r.activity == Activity::Running {
            chip.run_until(chip.r.cycles + 1, &rom);
        }
        assert_eq!(chip.r.gpr[..2], [0x5A, 0xA5]);
        assert_eq!(chip.r.cycles - start, 3 + (1 + 1 + 3) + 2 + (1 + 4) + 2 + 1);
    }

    #[test]
    fn dma_moves_rom_to_ram_a_byte_at_a_time() {
        let (mut chip, mut rom) = board(&[]);
        for (i, b) in rom[0x200..0x210].iter_mut().enumerate() {
            *b = i as u8 * 7;
        }
        poke(&mut chip, &rom, 0x7F50, 0x20);
        for (addr, v) in [(0x7F40, 0x00), (0x7F41, 0x82), (0x7F42, 0x00), (0x7F43, 16), (0x7F44, 0), (0x7F45, 0x00)] {
            poke(&mut chip, &rom, addr, v);
        }
        poke(&mut chip, &rom, 0x7F46, 0x61);
        poke(&mut chip, &rom, 0x7F47, 0x00);
        let start = chip.r.cycles;
        chip.run_until(start + 3 * 8, &rom);
        assert_eq!(chip.status(start + 3 * 8), status::BUS | status::BUSY);
        assert_eq!(chip.r.ram[0x107], 7 * 7);
        assert_eq!(chip.r.ram[0x108], 0, "not yet");
        chip.run_until(start + 3 * 16, &rom);
        assert_eq!(chip.r.ram[0x100..0x110], rom[0x200..0x210]);
        assert_eq!((chip.r.activity, chip.status(chip.r.cycles)), (Activity::Idle, 0));
    }

    #[test]
    fn the_irq_comes_as_the_program_stops() {
        let (mut chip, rom) = board(&[(0, &[0x0000, 0x0000, 0xFC00])]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        poke(&mut chip, &rom, 0x7F4F, 0);
        assert!(chip.irq_to_come());
        let at = chip.r.cycles;
        assert_eq!(chip.stop_before(at + 2, &rom, None), None);
        assert_eq!(chip.stop_before(at + 3, &rom, None), Some(at + 2));
        chip.run_until(at + 2, &rom);
        assert!(!chip.irq_line());
        chip.run_until(at + 3, &rom);
        assert!(chip.irq_line());
        assert_eq!(chip.status(at + 3), status::IRQ);
        poke(&mut chip, &rom, 0x7F5E, 0);
        assert_eq!((chip.status(at + 3), chip.irq_line()), (0, true), "$7F5E clears the flag, not the line");
        poke(&mut chip, &rom, 0x7F51, 1);
        assert!(!chip.irq_line());
        poke(&mut chip, &rom, 0x7F4F, 0);
        assert!(!chip.irq_to_come(), "off");
        chip.run_until(chip.r.cycles + 10, &rom);
        assert_eq!((chip.irq_line(), chip.r.irq_flag), (false, false));
    }

    #[test]
    fn running_ahead_while_busy_stops_where_the_program_does() {
        let (mut chip, rom) = board(&[(0, &[0x0000, 0x0000, 0xFC00])]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        let fill = chip.r.cycles;
        let mut loading = chip.clone();
        assert_eq!(loading.run_busy(fill + 100, &rom, None), Some(fill - 1), "busy while the cache page loads");
        assert_eq!(loading.r.cycles, fill);
        poke(&mut chip, &rom, 0x7F4F, 0);
        let at = chip.r.cycles;
        let mut ahead = chip.clone();
        assert_eq!(ahead.run_busy(at + 2, &rom, None), Some(at + 2), "a read at the STOP's cycle runs up to it");
        assert_eq!(ahead.run_busy(at + 100, &rom, None), Some(at + 2), "and no further");
        assert_eq!(ahead.r.cycles, at + 3);
        chip.run_until(at + 3, &rom);
        assert!(ahead == chip, "as a read past it leaves the chip");
        assert_eq!(chip.status(at + 3), status::IRQ);
        // DMA of 4 bytes, a cycle each without wait states.
        for (addr, v) in [(0x7F40, 0x00), (0x7F41, 0x80), (0x7F43, 4), (0x7F45, 0x00), (0x7F46, 0x60), (0x7F47, 0)] {
            poke(&mut chip, &rom, addr, v);
        }
        let at = chip.r.cycles;
        assert_eq!(chip.run_busy(at + 100, &rom, None), Some(at + 3));
        assert_eq!((chip.r.cycles, chip.r.activity), (at + 4, Activity::Idle));
    }

    /// Pseudo-random numbers (xorshift64*).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// [`Cx4::run_until`] an instruction at a time, by [`Cx4::step`]: the instructions run.
    fn run_stepping(chip: &mut Cx4, cycles: u64, rom: &[u8]) -> u64 {
        let mut steps = 0;
        while chip.r.cycles < cycles {
            if chip.r.cycles < chip.r.suspend_until {
                chip.r.cycles = cycles.min(chip.r.suspend_until);
                continue;
            }
            match chip.r.activity {
                Activity::Idle => chip.r.cycles = cycles,
                Activity::Dma { .. } => chip.dma_byte(rom),
                Activity::Running => {
                    chip.step(rom);
                    steps += 1;
                }
            }
        }
        steps
    }

    /// [`Cx4::run_busy`] an instruction at a time.
    fn run_busy_stepping(chip: &mut Cx4, cycles: u64, rom: &[u8]) -> Option<u64> {
        let mut last = None;
        while chip.r.cycles < cycles && chip.r.activity != Activity::Idle {
            if chip.r.cycles < chip.r.suspend_until {
                chip.r.cycles = cycles.min(chip.r.suspend_until);
                continue;
            }
            last = Some(chip.r.cycles);
            match chip.r.activity {
                Activity::Dma { .. } => chip.dma_byte(rom),
                _ => chip.step(rom),
            }
        }
        let busy = if chip.r.activity == Activity::Idle { last } else { Some(chip.r.cycles) };
        busy.max(chip.r.fill_until.checked_sub(1))
    }

    /// [`Cx4::stop_before`] an instruction at a time.
    fn stop_before_stepping(chip: &Cx4, limit: u64, rom: &[u8]) -> Option<u64> {
        let mut chip = chip.clone();
        while chip.r.cycles < limit && chip.r.activity == Activity::Running {
            let at = chip.r.cycles;
            if at < chip.r.suspend_until {
                chip.r.cycles = limit.min(chip.r.suspend_until);
                continue;
            }
            chip.step(rom);
            if chip.r.activity != Activity::Running {
                return Some(at);
            }
        }
        None
    }

    /// Programs, ROM and registers of pseudo-random bits: the decoded instructions run as
    /// [`Cx4::step`] runs them, up to every cycle at which the S-CPU might have the chip catch
    /// up, through jumps, calls, skips, the bus's accesses and the ends of the cache pages.
    #[test]
    fn the_decoded_instructions_run_as_step_runs_them() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut instructions = 0;
        for trial in 0..250 {
            let mut rom = vec![0u8; 0x1_0000];
            for b in rom.chunks_mut(8) {
                b.copy_from_slice(&rng.next().to_le_bytes());
            }
            // The registers that have a name, and an operand of R0-R15 or a constant.
            let named = [0x00, 0x01, 0x02, 0x03, 0x08, 0x0C, 0x13, 0x1C, 0x20, 0x28, 0x2E, 0x2F, 0x50, 0x60];
            for w in rom.chunks_mut(2) {
                if w[1] & 4 == 0 && rng.below(2) == 0 {
                    let n = named[rng.below(named.len() as u64) as usize];
                    w[0] = (w[0] & 0x80) | n | if n >= 0x50 { rng.below(16) as u8 } else { 0 };
                }
                // More accesses to the cartridge's bus, through $2E and $2F, and waits for them.
                let op = match rng.below(16) {
                    0 => Some(0x612E | rng.below(2) as u16),
                    1 => Some(0xE12F),
                    2 => Some(0x1C00),
                    _ => None,
                };
                if let Some(op) = op {
                    w.copy_from_slice(&op.to_le_bytes());
                }
                // Few stops, and far jumps and calls, so that the programs run long.
                if w[1] >= 0xFC && rng.below(8) != 0 {
                    w[1] = rng.below(0xFC) as u8;
                }
                if matches!(w[1] >> 2, 0x02..=0x06 | 0x0A..=0x0E) && rng.below(4) != 0 {
                    w[1] &= !2;
                }
            }
            let mut chip = Cx4::new();
            chip.r.gpr = std::array::from_fn(|_| rng.next() as u32 & MASK);
            (chip.r.a, chip.r.ramb, chip.r.mar) =
                (rng.next() as u32 & MASK, rng.next() as u32 & MASK, rng.next() as u32 & MASK);
            (chip.r.dpr, chip.r.mbr, chip.r.flags.c) = (rng.next() as u16 & 0xFFF, rng.next() as u8, rng.below(2) == 0);
            for b in chip.r.ram.iter_mut() {
                *b = rng.next() as u8;
            }
            // P and the instruction at which the program starts.
            let start = |rng: &mut Rng| {
                let (p, pc) = (rng.next() as u16, rng.next() as u8);
                [(0x7F4D, p as u8), (0x7F4E, (p >> 8) as u8 & 1), (0x7F4F, pc)]
            };
            let first = start(&mut rng);
            for (addr, v) in [
                (0x7F49, rng.next() as u8),
                (0x7F4A, rng.next() as u8 | 0x80),
                (0x7F4B, rng.below(2) as u8),
                (0x7F50, rng.next() as u8 & 0x33),
                (0x7F4C, rng.below(4) as u8),
            ]
            .into_iter()
            .chain(first)
            {
                poke(&mut chip, &rom, addr, v);
            }
            let mut slow = chip.clone();
            let mut t = chip.r.cycles;
            for _ in 0..300 {
                let most = if rng.below(4) == 0 { 2000 } else { 8 };
                t += 1 + rng.below(most);
                assert_eq!(chip.stop_before(t, &rom, None), stop_before_stepping(&slow, t, &rom), "trial {trial}");
                let (mut ahead, mut slow_ahead) = (chip.clone(), slow.clone());
                assert_eq!(ahead.run_busy(t, &rom, None), run_busy_stepping(&mut slow_ahead, t, &rom), "trial {trial}");
                assert_eq!(ahead.r, slow_ahead.r, "trial {trial}");
                chip.run_until(t, &rom);
                instructions += run_stepping(&mut slow, t, &rom);
                assert_eq!(chip.r, slow.r, "trial {trial}");
                assert!(chip == slow, "trial {trial}: the cache pages decoded alike");
                // Started again where it stops, and now and then elsewhere: out of the loops
                // that the jumps make, through more of the program.
                if chip.r.activity == Activity::Idle || rng.below(16) == 0 {
                    for (addr, v) in start(&mut rng) {
                        poke(&mut chip, &rom, addr, v);
                        poke(&mut slow, &rom, addr, v);
                    }
                } else if rng.below(32) == 0 {
                    // Suspended for a while.
                    let addr = 0x7F56 + rng.below(7) as u16;
                    poke(&mut chip, &rom, addr, 0);
                    poke(&mut slow, &rom, addr, 0);
                }
            }
            assert!(
                *chip.decoded == *decode_all(&chip.r.cache),
                "trial {trial}: the decoded cache pages are its words'"
            );
        }
        assert!(instructions > 2_000_000, "the programs ran: {instructions} instructions");
    }

    #[test]
    fn suspending_stopping_and_resetting() {
        let (mut chip, rom) = board(&[(0, &[0x0800])]);
        poke(&mut chip, &rom, 0x7F4D, 0);
        poke(&mut chip, &rom, 0x7F48, 0);
        poke(&mut chip, &rom, 0x7F4F, 0);
        poke(&mut chip, &rom, 0x7F57, 0);
        let at = chip.r.cycles;
        chip.run_until(at + 64, &rom);
        assert_eq!(chip.r.cycles, at + 64, "suspended for 64 cycles");
        assert_eq!(chip.status(at + 63), status::BUSY | status::SUSPENDED);
        chip.run_until(at + 65, &rom);
        assert_eq!((chip.r.cycles, chip.status(at + 65)), (at + 67, status::BUSY), "a jump after");
        poke(&mut chip, &rom, 0x7F55, 0);
        chip.run_until(at + 10_000, &rom);
        assert_eq!(chip.r.cycles, at + 10_000);
        assert!(!chip.irq_to_come(), "suspended until resumed");
        poke(&mut chip, &rom, 0x7F5D, 0);
        poke(&mut chip, &rom, 0x7F53, 0);
        assert_eq!(chip.r.activity, Activity::Idle);
        assert!(!chip.irq_line(), "a stop by $7F53 requests no IRQ");
        chip.r.ram[5] = 0x99;
        chip.r.gpr[3] = 0x123;
        chip.reset();
        assert_eq!((chip.r.ram[5], chip.r.gpr[3], chip.r.p, chip.r.a, chip.r.tags), (0x99, 0, 0xFF, MASK, [None; 2]));
    }
}
