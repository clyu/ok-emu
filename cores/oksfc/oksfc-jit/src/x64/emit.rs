//! x86-64 code generation (System V ABI).
//!
//! Registers while generated code runs:
//!
//! | host  | guest / role                                                        |
//! |-------|---------------------------------------------------------------------|
//! | r15   | fastmem base (guest address 0)                                      |
//! | r14   | `&JitCtx`                                                           |
//! | r13   | master clock                                                        |
//! | r12d  | C (A in its low byte)                                               |
//! | ebx   | X                                                                   |
//! | ebp   | Y                                                                   |
//! | esi   | S                                                                   |
//! | edi   | N and Z: Z = (edi & 0xFFFF) == 0, N = (edi & 0x18000) != 0          |
//! | r8d   | C flag (0/1)                                                        |
//! | r9d   | V flag (0/1)                                                        |
//!
//! Scratch: eax (data), ecx (guest address), edx, r10, r11. D, DB and the other flags live in
//! the context. A result of 8 bits sets edi to itself shifted left by 8, one of 16 bits to
//! itself, so that bit 15 is N either way; bit 16 holds an N that Z does not follow (BIT).
//!
//! Every access of the S-CPU to guest memory is a 5-byte instruction at `[r15 + rcx]` (a site)
//! with a thunk in the block's cold code: a site whose page is not mapped faults, the fault
//! handler patches it into a jump to the thunk, and the thunk does the access if the page's
//! attributes allow it, or else calls a routine that does it on the bus ([`emit_call`]) or
//! leaves the instruction to the interpreter. A site that would fault as soon as it runs is a
//! jump to its thunk from the start. The SA-1's code finds the page of each access
//! among its pages, at r15 ([`crate::ctx::Sa1Page`]), and leaves the instruction to the
//! interpreter where the page is not memory. An instruction changes guest state only after its
//! last access that may fail, so that leaving it undone needs nothing but the clock as it
//! started, which it keeps in the context; but JSR (abs,X) writes its return address first,
//! as the interpreter then does again. Its cycles are those the interpreter's would take,
//! cycle by cycle: for the SA-1, cycles of 2 master cycles, or 4 for an access of BW-RAM.
//!
//! No jump, call or return (with the compare or test fused with it) crosses or ends at a
//! 32-byte boundary, but the jumps to the exit routine ([`align_jump`]); nor does a site,
//! which the fault handler may make a jump.

use dynasmrt::x64::Rq;
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler as Asm, align_fused, align_fused_short, align_jump};
use oksfc_core::arena::{ATTR_READ, ATTR_WRITE};
use oksfc_core::bus::{FAST, REFRESH_CYCLES, speed};
use oksfc_core::io::{DIV_BUSY, MUL_BUSY};
use oksfc_core::sa1::{self, poll_slot};

use crate::ctx::{ExitReason, SA1_PAGE_SHIFT, TARGET_BITS, TARGET_HASH, TARGET_SHIFT, off};
use crate::frontend::{
    Alu, Block, BlockEnd, BlockKey, Cond, Insn, Kind, Mode, Operand, Pointer, Rmw, StackReg, Transfer, Unit,
    unit_access,
};

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

/// Master cycles of a cycle of the S-CPU without an access, and the most an access of its
/// compiled code takes.
const IDLE: u32 = 6;
const MEMORY: u32 = 8;

/// The SA-1's: master cycles of a cycle without an access, the most an access takes, and
/// log2 of its pages' size.
const SA1_IDLE: u32 = sa1::CYCLE as u32;
const SA1_MEMORY: u32 = sa1::BWRAM_CYCLE as u32;
const SA1_PAGE_BITS: u32 = sa1::PAGE_SIZE.trailing_zeros();

/// What a routine of [`emit_call`] is to do, in edx: an access with these flags, a write
/// rather than a read, of two bytes.
pub const CALL_WRITE: u32 = 1 << 24;
pub const CALL_WIDE: u32 = 1 << 25;
/// What it returns, rather than the value read or written, to leave the access to the
/// interpreter.
pub const CALL_DECLINE: u32 = 1 << 31;
/// The routine for what is not memory takes in edx also the master cycles of the instruction
/// before the access that its code has not added to the clock yet (bits 0-7); and with this
/// flag, the byte on the bus before the access (bits 8-15), the last of the instruction's own,
/// which its code has not put in the context.
pub const IO_FETCHED: u32 = 1 << 26;
/// The multiplier's and divider's routine takes in edx also the cycle of the block at which,
/// counted from its start as if D's low byte were 0 (bits 0-15), with the instructions before
/// it that take a cycle more otherwise ([`Em::direct_penalty`], bits 16-23); and rather than
/// either flag this one, to have them run to the cycle and do nothing more.
pub const ALU_SYNC: u32 = 1 << 26;
/// What their routine returns with the value read or written: the access was of the
/// registers, not of memory.
pub const ALU_REGISTERS: u32 = 1 << 30;

/// Host addresses baked into generated code.
#[derive(Debug, Clone, Copy)]
pub struct Env {
    pub processor: Processor,
    /// The exit routine, and that of the exits to an address that the code reads ([`emit_globals`]).
    pub exit: usize,
    pub not_found: usize,
}

/// The processor whose code is compiled.
#[derive(Debug, Clone, Copy)]
pub enum Processor {
    /// The S-CPU, with the arena's page attributes at `attrs`, the master cycles of an
    /// access by 32 KiB of the address space (with MEMSEL set) at `speeds`, the routine of
    /// [`emit_pass`] at `pass`, and those of [`emit_call`] for the multiplier and divider at
    /// `alu`, on the OBC1's board, for the page of its ports at `obc1`, and for all else that
    /// is not memory at `io`, but the block moves', at `moves`.
    Cpu { attrs: usize, speeds: usize, pass: usize, alu: usize, obc1: Option<usize>, io: usize, moves: usize },
    /// The SA-1, with the routines of [`emit_call`] for the registers of its arithmetic unit at
    /// `arithmetic` and of its DMA at `dma`.
    Sa1 { arithmetic: usize, dma: usize },
}

/// A compiled block: its code, its fastmem sites with their thunks (offsets in the code), its
/// exits that can jump to the block they go on in, and where the code of each instruction
/// starts (offsets in the code, in the block's order): there, the code of a block without
/// [`Block::check`] runs the block from that instruction on. The rest is the buffers that
/// [`emit_block`] assembles it in: the dispatcher keeps them all from one block to the next, as
/// with buffers of their own, blocks spent a good part of their compilation growing them.
#[derive(Debug)]
pub struct Emitted {
    pub code: Vec<u8>,
    pub sites: Vec<(usize, usize)>,
    pub links: Vec<Link>,
    pub starts: Vec<usize>,
    /// Assembler for address 0, whatever the block's: it encodes only the jumps inside the
    /// block, and the emitter itself those that leave it.
    ops: Asm,
    /// What a block's instructions leave to emit after them; empty between two blocks.
    cold: Vec<Cold>,
    /// Where the code of each of `cold` that is a site's thunk starts.
    thunks: Vec<usize>,
}

impl Default for Emitted {
    fn default() -> Self {
        let (code, sites, links, starts, cold, thunks) = Default::default();
        Self { code, sites, links, starts, ops: Asm::new(), cold, thunks }
    }
}

/// An exit to a known address: the offset of the rel32 of its jump, which goes on to the
/// exit sequence until the block it leads to is compiled and the jump made to go there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub rel32: usize,
    pub target: BlockKey,
}

/// What a site does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Read8,
    Read16,
    Write8,
    Write16,
}

impl Access {
    /// The instruction, always 5 bytes.
    fn bytes(self) -> [u8; 5] {
        match self {
            // movzx eax, byte [r15 + rcx]
            Access::Read8 => [0x41, 0x0F, 0xB6, 0x04, 0x0F],
            // movzx eax, word [r15 + rcx]
            Access::Read16 => [0x41, 0x0F, 0xB7, 0x04, 0x0F],
            // mov [r15 + rcx + 0], al
            Access::Write8 => [0x41, 0x88, 0x44, 0x0F, 0x00],
            // mov [r15 + rcx], ax
            Access::Write16 => [0x66, 0x41, 0x89, 0x04, 0x0F],
        }
    }

    fn attr(self) -> u8 {
        match self {
            Access::Read8 | Access::Read16 => ATTR_READ,
            Access::Write8 | Access::Write16 => ATTR_WRITE,
        }
    }

    /// Bytes accessed.
    fn width(self) -> u32 {
        match self {
            Access::Read8 | Access::Write8 => 1,
            Access::Read16 | Access::Write16 => 2,
        }
    }
}

/// The code out of the blocks' way. `io` is for the routine that does a site's access where it
/// reaches something but memory, if one does ([`Em::last`]): the access, and what the routine
/// is to know of its instruction ([`IO_FETCHED`]). `alu` is for the multiplier's and divider's
/// routine ([`Em::call_alu`]): for an access that may reach their registers, what it is; for
/// an exit or a budget's stop, the cycle that they are to run to first. `how` is for the
/// routine of the page of the OBC1's ports ([`obc1_site`]): the access; and for that of the
/// block moves between the banks `src` and `dst` ([`Em::block_move`]): the master cycles of the
/// instruction's fetches (bits 0-7) and its last byte (bits 8-15).
#[derive(Debug)]
enum Cold {
    Thunk { label: DynamicLabel, back: DynamicLabel, access: Access, exit: DynamicLabel, site: usize, io: Option<u32> },
    Alu { label: DynamicLabel, back: DynamicLabel, exit: DynamicLabel, width: u32, alu: u32 },
    Obc1 { label: DynamicLabel, back: DynamicLabel, exit: DynamicLabel, how: u32 },
    Exit { label: DynamicLabel, pc: u32, alu: Option<u32> },
    Move { label: DynamicLabel, moved: DynamicLabel, exit: DynamicLabel, src: i32, dst: i32, how: u32 },
    Budget { label: DynamicLabel, back: DynamicLabel, pc: u32, widths: u32, alu: Option<u32> },
    Modified { label: DynamicLabel, pc: u32 },
}

/// An access of an instruction that reaches the multiplier's and divider's registers if its
/// bank is a system bank ([`alu_site`]).
#[derive(Debug, Clone, Copy)]
struct AluSite {
    write: bool,
    wide: bool,
    addr: u32,
}

/// How an instruction accesses its operand, as the interpreter's cycles differ by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Read,
    Write,
    Modify,
}

struct Em<'a> {
    ops: Asm,
    /// Host address of the block.
    base: usize,
    env: &'a Env,
    memsel: bool,
    m8: bool,
    x8: bool,
    cold: Vec<Cold>,
    /// Sites: their offset and the index of their thunk in `cold`.
    sites: Vec<(usize, usize)>,
    links: Vec<Link>,
    /// Where the code of each instruction starts.
    starts: Vec<usize>,
    /// Static master cycles of the instruction being emitted, not yet added to the clock.
    statics: u32,
    /// The most master cycles that the code emitted so far for the instruction adds to the
    /// clock: its static cycles count once [`Self::end_insn`] adds them.
    most: u32,
    /// The instruction's exit that leaves it to the interpreter.
    exit: Option<DynamicLabel>,
    pc: u32,
    /// The last byte on the bus, if the instruction's last access so far was a fetch.
    mdr: Option<u8>,
    /// The S-CPU's cycles from the block's start to the code being emitted, as many as with
    /// D's low byte 0, and the instructions so far that take a cycle more if it is not.
    cycles: u32,
    directs: u32,
    /// The cycle before which the multiplier and divider may run, from a write of the block
    /// that may have started them, and the last to which the code has surely had them run: at
    /// each access that may reach their registers ([`AluSite`]), and at the start of the first
    /// instruction from the first cycle on, after which they run no more. While the second is
    /// before the first, every way out of the block has them run to where it leaves.
    alu_until: u32,
    alu_synced: u32,
    /// The instruction starts while they may not have run as far: its exits have them run to
    /// its start ([`Self::alu_at`]).
    insn_alu: Option<u32>,
    /// The instruction's site that may reach their registers.
    alu_site: Option<AluSite>,
    /// The instruction's site may reach the OBC1's ports ([`obc1_site`]).
    obc1_site: bool,
    /// The unit of the SA-1 whose registers its instruction accesses ([`unit_access`]).
    unit: Option<Unit>,
    /// The next site is the access that ends an instruction which only reads or writes its
    /// operand: where it reaches something but memory, a routine of [`emit_call`] does it.
    last: bool,
    /// The site that `last` is about would fault as soon as it runs ([`emit_block`]).
    faults: bool,
}

/// Compile `block` for the host address `base` into `out`, in place of what it held. `faults`
/// tells, for each instruction in turn, whether the site of an access that ends one which only
/// reads or writes its operand ([`Insn::operand_access`]) would fault as soon as it runs.
pub fn emit_block(out: &mut Emitted, block: &Block, base: usize, env: &Env, mut faults: impl FnMut(&Insn) -> bool) {
    out.sites.clear();
    out.links.clear();
    out.starts.clear();
    let mut em = Em {
        // Taken for the time being; an empty assembler allocates nothing.
        ops: std::mem::replace(&mut out.ops, Asm::new()),
        base,
        env,
        memsel: block.key.memsel,
        m8: block.key.m8,
        x8: block.key.x8,
        cold: std::mem::take(&mut out.cold),
        sites: std::mem::take(&mut out.sites),
        links: std::mem::take(&mut out.links),
        starts: std::mem::take(&mut out.starts),
        statics: 0,
        most: 0,
        exit: None,
        pc: block.key.pc,
        mdr: None,
        cycles: 0,
        directs: 0,
        alu_until: 0,
        alu_synced: 0,
        insn_alu: None,
        alu_site: None,
        obc1_site: false,
        unit: None,
        last: false,
        faults: false,
    };
    if let Some(bytes) = &block.check {
        em.check_code(block.key.pc, bytes);
    }
    for insn in &block.insns {
        em.starts.push(em.ops.offset().0);
        em.faults = faults(insn);
        em.insn(insn);
    }
    match block.end {
        BlockEnd::Control => {}
        BlockEnd::Next(pc) => em.exit_to(pc),
        BlockEnd::Interpret(pc) => em.exit_unlinked(pc),
    }
    em.finish(out);
}

impl Em<'_> {
    // ------------------------------------------------------------------ plumbing

    fn sa1(&self) -> bool {
        matches!(self.env.processor, Processor::Sa1 { .. })
    }

    /// Master cycles of a cycle without an access.
    fn idle_cycles(&self) -> u32 {
        if self.sa1() { SA1_IDLE } else { IDLE }
    }

    /// The offsets in a page of the processor's memory: an access of several bytes in one page
    /// is one access of the host.
    fn page_mask(&self) -> u32 {
        if self.sa1() { sa1::PAGE_SIZE as u32 - 1 } else { 0xFFF }
    }

    /// Master cycles of the fetch of a byte of code at `addr`.
    fn fetch_cycles(&self, addr: u32) -> u32 {
        if self.sa1() { sa1::access_cycles(addr) as u32 } else { speed(addr, self.memsel) as u32 }
    }

    fn wa(&self) -> u32 {
        if self.m8 { 1 } else { 2 }
    }

    fn wx(&self) -> u32 {
        if self.x8 { 1 } else { 2 }
    }

    /// Emit `cmp`, a compare or test, and the conditional jump `jcc` that fuses with it, inside
    /// a 32-byte chunk ([`align_fused`]).
    fn fused(&mut self, cmp: impl Fn(&mut Asm), jcc: impl FnOnce(&mut Asm)) {
        align_fused(&mut self.ops, self.base, cmp, jcc);
    }

    /// The same with a jump that takes a rel8 ([`align_fused_short`]).
    fn fused_short(&mut self, cmp: impl Fn(&mut Asm), jcc: impl FnOnce(&mut Asm)) {
        align_fused_short(&mut self.ops, self.base, cmp, jcc);
    }

    /// Pad so that the next `len` bytes, which end with a jump, stay inside a 32-byte chunk
    /// ([`align_jump`]).
    fn align_jump(&mut self, len: usize) {
        align_jump(&mut self.ops, self.base, len);
    }

    /// Jump to the exit routine with the reason in eax.
    fn jump_exit(&mut self) {
        self.jump_to(self.env.exit);
    }

    /// Jump to the routine at `routine`.
    fn jump_to(&mut self, routine: usize) {
        let at = self.ops.offset().0;
        let rel = routine as i64 - (self.base + at + 5) as i64;
        self.ops.push(0xE9);
        self.ops.extend((rel as i32).to_le_bytes());
    }

    /// Leave the block to go on at `pc`, in the block of the widths the code has there once
    /// that is compiled. While the multiplier or divider may run, that is only if they have
    /// run to here and are free, as compiled code is entered with them free; otherwise the
    /// dispatcher goes on.
    fn exit_to(&mut self, pc: u32) {
        if self.alu_running() {
            self.call_alu(self.alu_at() | ALU_SYNC);
            self.fused_short(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; jnz BYTE >unlinked));
        } else {
            self.alu_sync();
        }
        self.align_jump(5);
        self.ops.extend([0xE9, 0, 0, 0, 0]);
        let rel32 = self.ops.offset().0 - 4;
        self.links.push(Link { rel32, target: BlockKey { pc, m8: self.m8, x8: self.x8, memsel: self.memsel } });
        asm!(self.ops ; unlinked:);
        self.leave(pc);
    }

    /// Leave the block to go on at `pc` in the dispatcher.
    fn exit_unlinked(&mut self, pc: u32) {
        self.alu_sync();
        self.leave(pc);
    }

    fn leave(&mut self, pc: u32) {
        asm!(self.ops
            ; mov DWORD [BYTE r14 + off::EXIT_PC], pc as i32
            ; mov eax, ExitReason::Next as i32
        );
        self.jump_exit();
    }

    /// The exit that leaves the current instruction to the interpreter.
    fn insn_exit(&mut self) -> DynamicLabel {
        if let Some(l) = self.exit {
            return l;
        }
        let label = self.ops.new_dynamic_label();
        self.cold.push(Cold::Exit { label, pc: self.pc, alu: self.insn_alu });
        self.exit = Some(label);
        label
    }

    /// The multiplier and divider may run here: a write of the block may have started them.
    fn alu_running(&self) -> bool {
        matches!(self.env.processor, Processor::Cpu { .. }) && self.cycles < self.alu_until
    }

    /// They may not have run as far as they may run.
    fn alu_lags(&self) -> bool {
        matches!(self.env.processor, Processor::Cpu { .. }) && self.alu_synced < self.alu_until
    }

    /// The cycle here, for the multiplier's and divider's routine ([`Self::call_alu`]).
    fn alu_at(&self) -> u32 {
        self.cycles | self.directs << 16
    }

    /// Call the multiplier's and divider's routine of [`emit_call`] with `at` (clobbers rax,
    /// rdx).
    fn call_alu(&mut self, at: u32) {
        let Processor::Cpu { alu, .. } = self.env.processor else { unreachable!("only the S-CPU's code has them") };
        self.call_routine(alu, at);
    }

    /// Call the routine of [`emit_call`] at `routine` with `how` (clobbers rax, rdx).
    fn call_routine(&mut self, routine: usize, how: u32) {
        asm!(self.ops ; mov edx, how as i32);
        self.align_jump(5);
        let from = self.ops.offset().0;
        let rel = routine as i64 - (self.base + from + 5) as i64;
        self.ops.push(0xE8);
        self.ops.extend((rel as i32).to_le_bytes());
    }

    /// Have the multiplier and divider run to here, if they may not have, on the way out of
    /// the block: the code that goes on another way still has to.
    fn alu_sync(&mut self) {
        if self.alu_lags() {
            self.call_alu(self.alu_at() | ALU_SYNC);
        }
    }

    /// Leave the block, before anything of it, if the code at `pc` (in RAM) is no longer
    /// `bytes`. They are in the bank of `pc` and readable in the fastmem arena.
    fn check_code(&mut self, pc: u32, bytes: &[u8]) {
        let modified = self.ops.new_dynamic_label();
        self.cold.push(Cold::Modified { label: modified, pc });
        let mut at = 0;
        // The SA-1's: the page whose memory rdx has.
        let mut page = None;
        while at < bytes.len() {
            let addr = (pc + at as u32) as i32;
            let mut rest = &bytes[at..];
            if self.sa1() {
                // The bytes of the page, which may be elsewhere in the host than they were.
                let p = addr as u32 >> SA1_PAGE_BITS;
                if page != Some(p) {
                    let entry = (p << SA1_PAGE_SHIFT) as i32 + i32::from(off::PAGE_READ);
                    asm!(self.ops ; mov rdx, QWORD [r15 + entry]);
                    self.fused(|ops| asm!(ops ; test rdx, rdx), |ops| asm!(ops ; jz =>modified));
                    page = Some(p);
                }
                let in_page = sa1::PAGE_SIZE - addr as usize % sa1::PAGE_SIZE;
                rest = &rest[..rest.len().min(in_page)];
                at += self.compare_code(modified, addr, rest, true);
                continue;
            }
            at += self.compare_code(modified, addr, rest, false);
        }
    }

    /// Compare the first of `rest`, the bytes of code at `addr`, with those in memory, at `rdx`
    /// plus the address with `paged` or else in the fastmem arena, leaving to `modified` if
    /// they differ: as many as one access compares, which it returns.
    fn compare_code(&mut self, modified: DynamicLabel, addr: i32, rest: &[u8], paged: bool) -> usize {
        let base = if paged { Rq::RDX } else { Rq::R15 };
        let jne = |ops: &mut Asm| asm!(ops ; jne =>modified);
        if let Some(eight) = rest.first_chunk::<8>() {
            asm!(self.ops ; mov r11, QWORD u64::from_le_bytes(*eight) as i64);
            self.fused(|ops| asm!(ops ; cmp QWORD [Rq(base) + addr], r11), jne);
            8
        } else if let Some(four) = rest.first_chunk::<4>() {
            let v = u32::from_le_bytes(*four) as i32;
            self.fused(|ops| asm!(ops ; cmp DWORD [Rq(base) + addr], v), jne);
            4
        } else if let Some(two) = rest.first_chunk::<2>() {
            let v = u16::from_le_bytes(*two) as i16;
            self.fused(|ops| asm!(ops ; cmp WORD [Rq(base) + addr], v), jne);
            2
        } else {
            let v = rest[0] as i8;
            self.fused(|ops| asm!(ops ; cmp BYTE [Rq(base) + addr], v), jne);
            1
        }
    }

    /// Add a cycle without an access.
    fn idle(&mut self) {
        self.statics += self.idle_cycles();
        self.cycles += 1;
    }

    /// Add `cycles` master cycles of an instruction, which has fewer than 128, to the clock.
    fn add_clock(&mut self, cycles: u32) {
        let cycles = i8::try_from(cycles).expect("an instruction's master cycles");
        asm!(self.ops ; add r13, BYTE cycles);
    }

    /// The penalty of the direct page modes when D's low byte is not zero.
    fn direct_penalty(&mut self) {
        self.directs += 1;
        let idle = self.idle_cycles();
        self.fused_short(|ops| asm!(ops ; test DWORD [BYTE r14 + off::D], 0xFF), |ops| asm!(ops ; jz BYTE >no));
        self.add_clock(idle);
        asm!(self.ops ; no:);
        self.most += idle;
    }

    /// Add the cycles of `n` accesses of the S-CPU to the page of the address in ecx (clobbers
    /// edx, r10).
    fn data_cost(&mut self, n: u32, speeds: usize) {
        self.cycles += n;
        if self.memsel {
            asm!(self.ops
                ; mov edx, ecx
                ; shr edx, 15
                ; mov r10, QWORD speeds as i64
                ; movzx edx, BYTE [r10 + rdx]
            );
            for _ in 0..n {
                asm!(self.ops ; add r13, rdx);
            }
            self.most += MEMORY * n;
        } else {
            self.statics += MEMORY * n;
        }
    }

    /// The access `access` at ecx, with eax the value, and its cycles (clobbers edx, r10).
    fn access(&mut self, access: Access) {
        match self.env.processor {
            Processor::Cpu { speeds, .. } => {
                self.site(access);
                self.data_cost(access.width(), speeds);
            }
            Processor::Sa1 { arithmetic, dma } => match self.unit.take() {
                Some(Unit::Arithmetic) => self.unit_access(access, arithmetic, false),
                Some(Unit::Dma) => self.unit_access(access, dma, true),
                None => self.sa1_access(access),
            },
        }
    }

    /// The fastmem access `access` at ecx, with eax the value; or the access of a routine of
    /// [`emit_call`] for one that may reach the multiplier's and divider's registers or the
    /// OBC1's ports.
    fn site(&mut self, access: Access) {
        let label = self.ops.new_dynamic_label();
        let back = self.ops.new_dynamic_label();
        let exit = self.insn_exit();
        let last = std::mem::take(&mut self.last);
        if let Some(s) = self.alu_site.take() {
            self.align_jump(5);
            asm!(self.ops ; jmp =>label ; =>back);
            let alu = self.alu_access(s);
            self.cold.push(Cold::Alu { label, back, exit, width: access.width(), alu });
            return;
        }
        if std::mem::take(&mut self.obc1_site) {
            self.align_jump(5);
            asm!(self.ops ; jmp =>label ; =>back);
            let write = if access.attr() == ATTR_WRITE { CALL_WRITE } else { 0 };
            let how = write | if access.width() == 2 { CALL_WIDE } else { 0 };
            self.cold.push(Cold::Obc1 { label, back, exit, how });
            return;
        }
        // The fault handler may make it a jump to the thunk.
        self.align_jump(5);
        let site = self.ops.offset().0;
        if last && self.faults {
            asm!(self.ops ; jmp =>label);
        } else {
            self.ops.extend(access.bytes());
            self.sites.push((site, self.cold.len()));
        }
        asm!(self.ops ; =>back);
        let io = last.then(|| {
            debug_assert!(self.statics < 0x100, "{} master cycles before the access", self.statics);
            let write = if access.attr() == ATTR_WRITE { CALL_WRITE } else { 0 };
            let wide = if access.width() == 2 { CALL_WIDE } else { 0 };
            write | wide | self.statics | self.mdr.map_or(0, |b| IO_FETCHED | u32::from(b) << 8)
        });
        self.cold.push(Cold::Thunk { label, back, access, exit, site, io });
    }

    /// The access `s` here, for the multiplier's and divider's routine, which has them run to
    /// its cycles: a write of $4203 or $4206 starts an operation, which runs for the cycles
    /// after it ([`MUL_BUSY`], [`DIV_BUSY`]), if they are free.
    fn alu_access(&mut self, s: AluSite) -> u32 {
        let at = self.alu_at() | if s.write { CALL_WRITE } else { 0 } | if s.wide { CALL_WIDE } else { 0 };
        let last = self.cycles + u32::from(s.wide);
        for k in 0..if s.write { 1 + u32::from(s.wide) } else { 0 } {
            let busy = match s.addr + k {
                0x4203 => MUL_BUSY,
                0x4206 => DIV_BUSY,
                _ => continue,
            };
            self.alu_until = self.alu_until.max(self.cycles + k + 1 + busy);
        }
        // A cycle that writes has them run its step before the write.
        self.alu_synced = last + u32::from(s.write);
        at
    }

    /// The SA-1's access `access` at ecx, with eax the value, in the memory of its page, which
    /// leaves the instruction to the interpreter if it has none; the cycles of the page's
    /// accesses (clobbers rdx, r10).
    fn sa1_access(&mut self, access: Access) {
        let exit = self.insn_exit();
        let field = if access.attr() == ATTR_READ { off::PAGE_READ } else { off::PAGE_WRITE };
        asm!(self.ops
            ; mov r10d, ecx
            ; shr r10d, SA1_PAGE_BITS as i8
            ; shl r10d, SA1_PAGE_SHIFT as i8
            ; mov rdx, QWORD [BYTE r15 + r10 + field]
        );
        self.fused(|ops| asm!(ops ; test rdx, rdx), |ops| asm!(ops ; jz =>exit));
        match access {
            Access::Read8 => asm!(self.ops ; movzx eax, BYTE [rdx + rcx]),
            Access::Read16 => asm!(self.ops ; movzx eax, WORD [rdx + rcx]),
            Access::Write8 => asm!(self.ops ; mov BYTE [rdx + rcx], al),
            Access::Write16 => asm!(self.ops ; mov WORD [rdx + rcx], ax),
        }
        for _ in 0..access.width() {
            asm!(self.ops ; add r13, QWORD [BYTE r15 + r10 + off::PAGE_CYCLES]);
        }
        self.most += SA1_MEMORY * access.width();
    }

    /// The access `access` at ecx, with eax the value, of the registers of a unit of the SA-1,
    /// which the routine at `routine` does; the interpreter's if its bank has no registers, or if
    /// the routine, which `may_decline`, leaves it to it (clobbers rdx).
    fn unit_access(&mut self, access: Access, routine: usize, may_decline: bool) {
        let exit = self.insn_exit();
        self.fused(|ops| asm!(ops ; test ecx, 0x40_0000), |ops| asm!(ops ; jnz =>exit));
        let write = if access.attr() == ATTR_WRITE { CALL_WRITE } else { 0 };
        self.call_routine(routine, write | if access.width() == 2 { CALL_WIDE } else { 0 });
        if may_decline {
            self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; js =>exit));
        }
        self.statics += SA1_IDLE * access.width();
    }

    /// Leave the instruction to the interpreter if `w` bytes at ecx cross a page.
    fn page_check(&mut self, w: u32) {
        if w == 2 {
            let exit = self.insn_exit();
            let mask = self.page_mask() as i32;
            asm!(self.ops ; mov edx, ecx ; and edx, mask);
            self.fused(|ops| asm!(ops ; cmp edx, mask), |ops| asm!(ops ; je =>exit));
        }
    }

    /// Read `w` bytes at ecx into eax.
    fn read(&mut self, w: u32) {
        self.page_check(w);
        self.access(if w == 1 { Access::Read8 } else { Access::Read16 });
        // The last byte read: the high one.
        if w == 1 {
            asm!(self.ops ; mov BYTE [BYTE r14 + off::MDR], al);
        } else {
            asm!(self.ops ; mov edx, eax ; shr edx, 8 ; mov BYTE [BYTE r14 + off::MDR], dl);
        }
        self.mdr = None;
    }

    /// Read `w` bytes at ecx into eax, for an instruction that may still leave the block to the
    /// interpreter. The SA-1's leaves with the byte on the bus from before it, as the interpreter
    /// may undo it ([`oksfc_core::sa1::Sa1::run_ahead`]): what follows puts the last there.
    fn read_on(&mut self, w: u32) {
        if self.sa1() {
            self.page_check(w);
            self.access(if w == 1 { Access::Read8 } else { Access::Read16 });
        } else {
            self.read(w);
        }
    }

    /// Write `w` bytes of eax at ecx; `high_first` for the accesses that write the high byte
    /// first, whose last byte is the low one.
    fn write(&mut self, w: u32, high_first: bool) {
        self.page_check(w);
        self.access(if w == 1 { Access::Write8 } else { Access::Write16 });
        if w == 1 || high_first {
            asm!(self.ops ; mov BYTE [BYTE r14 + off::MDR], al);
        } else {
            asm!(self.ops ; mov edx, eax ; shr edx, 8 ; mov BYTE [BYTE r14 + off::MDR], dl);
        }
        self.mdr = None;
    }

    /// Set N and Z from eax of `w` bytes.
    fn nz_eax(&mut self, w: u32) {
        if w == 1 {
            asm!(self.ops ; movzx edi, al ; shl edi, 8);
        } else {
            asm!(self.ops ; movzx edi, ax);
        }
    }

    /// N and Z of A (r12d) of the accumulator's width.
    fn nz_a(&mut self) {
        if self.m8 {
            asm!(self.ops ; movzx edi, r12b ; shl edi, 8);
        } else {
            asm!(self.ops ; movzx edi, r12w);
        }
    }

    /// Set A from eax as wide as the accumulator.
    fn set_a(&mut self) {
        if self.m8 {
            asm!(self.ops ; mov r12b, al);
        } else {
            asm!(self.ops ; mov r12d, eax);
        }
    }

    // ------------------------------------------------------------------ operands

    /// The address of a memory operand in ecx, with the cycles of computing it.
    fn address(&mut self, mode: Mode, operand: u32, usage: Use) {
        let op8 = (operand & 0xFF) as i32;
        let op16 = (operand & 0xFFFF) as i32;
        match mode {
            Mode::Abs | Mode::AbsX | Mode::AbsY => {
                asm!(self.ops
                    ; mov ecx, DWORD [BYTE r14 + off::DB]
                    ; shl ecx, 16
                    ; or ecx, op16
                );
                if mode != Mode::Abs {
                    self.indexed(if mode == Mode::AbsX { Reg::X } else { Reg::Y }, usage);
                }
            }
            Mode::Long => asm!(self.ops ; mov ecx, operand as i32),
            Mode::LongX => {
                asm!(self.ops
                    ; mov ecx, operand as i32
                    ; add ecx, ebx
                    ; and ecx, 0xFF_FFFF
                );
            }
            Mode::Dp | Mode::DpX | Mode::DpY => {
                self.direct_penalty();
                asm!(self.ops
                    ; mov ecx, DWORD [BYTE r14 + off::D]
                    ; add ecx, op8
                );
                if mode != Mode::Dp {
                    self.idle();
                    if mode == Mode::DpX {
                        asm!(self.ops ; add ecx, ebx);
                    } else {
                        asm!(self.ops ; add ecx, ebp);
                    }
                }
                asm!(self.ops ; and ecx, 0xFFFF);
            }
            Mode::DpInd | Mode::DpXInd | Mode::DpIndY => {
                self.direct_penalty();
                asm!(self.ops
                    ; mov ecx, DWORD [BYTE r14 + off::D]
                    ; add ecx, op8
                );
                if mode == Mode::DpXInd {
                    self.idle();
                    asm!(self.ops ; add ecx, ebx);
                }
                asm!(self.ops ; and ecx, 0xFFFF);
                self.pointer16();
                if mode == Mode::DpIndY {
                    self.indexed(Reg::Y, usage);
                }
            }
            Mode::DpIndLong | Mode::DpIndLongY => {
                self.direct_penalty();
                asm!(self.ops
                    ; mov ecx, DWORD [BYTE r14 + off::D]
                    ; add ecx, op8
                    ; and ecx, 0xFFFF
                );
                // Three bytes from bank 0, wrapping in it.
                self.read_on(1);
                asm!(self.ops
                    ; mov r11d, eax
                    ; inc ecx
                    ; and ecx, 0xFFFF
                );
                self.read_on(1);
                asm!(self.ops
                    ; shl eax, 8
                    ; or r11d, eax
                    ; inc ecx
                    ; and ecx, 0xFFFF
                );
                self.read_on(1);
                asm!(self.ops
                    ; shl eax, 16
                    ; or eax, r11d
                    ; mov ecx, eax
                );
                if mode == Mode::DpIndLongY {
                    asm!(self.ops
                        ; add ecx, ebp
                        ; and ecx, 0xFF_FFFF
                    );
                }
            }
            Mode::Sr | Mode::SrIndY => {
                self.idle();
                asm!(self.ops
                    ; lea ecx, [rsi + op8]
                    ; and ecx, 0xFFFF
                );
                if mode == Mode::SrIndY {
                    self.pointer16();
                    self.idle();
                    asm!(self.ops
                        ; add ecx, ebp
                        ; and ecx, 0xFF_FFFF
                    );
                }
            }
        }
    }

    /// Read a 16-bit pointer from bank 0 at ecx (the second byte wrapping in the bank) and
    /// make ecx the address it points to in the data bank.
    fn pointer16(&mut self) {
        self.read_on(1);
        asm!(self.ops
            ; mov r11d, eax
            ; inc ecx
            ; and ecx, 0xFFFF
        );
        self.read_on(1);
        asm!(self.ops
            ; shl eax, 8
            ; or r11d, eax
            ; mov ecx, DWORD [BYTE r14 + off::DB]
            ; shl ecx, 16
            ; or ecx, r11d
        );
    }

    /// Index the address in ecx: a cycle more, unless a read with 8-bit index registers stays
    /// in the page.
    fn indexed(&mut self, reg: Reg, usage: Use) {
        asm!(self.ops ; mov edx, ecx);
        match reg {
            Reg::X => asm!(self.ops ; add ecx, ebx),
            Reg::Y => asm!(self.ops ; add ecx, ebp),
        }
        asm!(self.ops ; and ecx, 0xFF_FFFF);
        if usage != Use::Read || !self.x8 {
            self.idle();
        } else {
            let idle = self.idle_cycles();
            asm!(self.ops ; xor edx, ecx);
            self.fused_short(|ops| asm!(ops ; test edx, 0xFF_FF00u32 as i32), |ops| asm!(ops ; jz BYTE >same));
            self.add_clock(idle);
            asm!(self.ops ; same:);
            self.most += idle;
        }
    }

    /// The value of an operand of `w` bytes in eax.
    fn load(&mut self, insn: &Insn, operand: Operand, w: u32) {
        match operand {
            Operand::Imm => {
                let v = insn.operand() & if w == 1 { 0xFF } else { 0xFFFF };
                asm!(self.ops ; mov eax, v as i32);
            }
            Operand::Mem(mode) => {
                self.address(mode, insn.operand(), Use::Read);
                self.last = true;
                self.read(w);
            }
        }
    }

    // ------------------------------------------------------------------ instructions

    fn insn(&mut self, insn: &Insn) {
        self.pc = insn.pc;
        self.statics = 0;
        self.most = 0;
        self.exit = None;
        self.insn_alu = self.alu_lags().then(|| self.alu_at() | ALU_SYNC);
        if let Processor::Cpu { obc1, .. } = self.env.processor {
            self.alu_site = alu_site(insn);
            self.obc1_site = obc1.is_some() && obc1_site(insn);
        } else {
            self.unit = unit_access(insn);
        }
        let (budget, back) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        let widths = u32::from(self.m8) | u32::from(self.x8) << 1;
        self.cold.push(Cold::Budget { label: budget, back, pc: insn.pc, widths, alu: self.insn_alu });
        let jae = |ops: &mut Asm| asm!(ops ; jae =>budget);
        let most_at = if self.sa1() {
            // The SA-1's run ends with the first instruction to reach the deadline.
            self.fused(|ops| asm!(ops ; cmp r13, QWORD [BYTE r14 + off::DEADLINE]), jae);
            None
        } else {
            // Leave the instruction to the interpreter if it might not end before the next event:
            // if the clock after the most master cycles it may take is not below it, unless it may
            // run through the events ([`emit_pass`]). That most is known once the instruction's
            // code is emitted, which then patches it in: the lea is `lea rax, [r13 + disp8]`.
            self.ops.extend([0x49, 0x8D, 0x45, 0]);
            let most_at = self.ops.offset().0 - 1;
            self.fused(|ops| asm!(ops ; cmp rax, QWORD [BYTE r14 + off::DEADLINE]), jae);
            Some(most_at)
        };
        asm!(self.ops ; =>back);
        // While the multiplier or divider may run, an instruction of cycles not known before
        // it runs is the interpreter's, unless they are free: then they are until a write
        // starts them again.
        let unknown = self.alu_running() && unknown_cycles(insn, self.x8);
        // The SA-1's jumps may stop before themselves ([`Self::jump_back`]).
        if may_leave(insn.kind) || self.sa1() && is_jump(insn.kind) || unknown {
            asm!(self.ops ; mov QWORD [BYTE r14 + off::INSN_CLOCK], r13);
        }
        if unknown {
            let exit = self.insn_exit();
            self.call_alu(self.alu_at() | ALU_SYNC);
            self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; jnz =>exit));
            self.alu_until = 0;
        } else if self.alu_lags() && !self.alu_running() {
            // Free by now: they run to here, after which the code needs them to run no more.
            self.call_alu(self.alu_at() | ALU_SYNC);
            self.alu_synced = self.cycles;
        }
        // The instruction's bytes, fetched first, each at its address's speed.
        for i in 0..u32::from(insn.d.len) {
            let addr = insn.pc & 0xFF_0000 | (insn.pc + i) & 0xFFFF;
            self.statics += self.fetch_cycles(addr);
        }
        self.cycles += u32::from(insn.d.len);
        self.mdr = Some(insn.d.bytes[usize::from(insn.d.len) - 1]);
        match insn.kind {
            Kind::Alu(alu, operand) => self.alu(insn, alu, operand),
            Kind::Ldx(operand) | Kind::Ldy(operand) => {
                let w = self.wx();
                self.load(insn, operand, w);
                if matches!(insn.kind, Kind::Ldx(_)) {
                    asm!(self.ops ; mov ebx, eax);
                } else {
                    asm!(self.ops ; mov ebp, eax);
                }
                self.nz_eax(w);
            }
            Kind::Stx(mode) | Kind::Sty(mode) | Kind::Stz(mode) => {
                let w = if matches!(insn.kind, Kind::Stz(_)) { self.wa() } else { self.wx() };
                self.address(mode, insn.operand(), Use::Write);
                match insn.kind {
                    Kind::Stx(_) => asm!(self.ops ; mov eax, ebx),
                    Kind::Sty(_) => asm!(self.ops ; mov eax, ebp),
                    _ => asm!(self.ops ; xor eax, eax),
                }
                self.last = true;
                self.write(w, false);
            }
            Kind::Cpx(operand) | Kind::Cpy(operand) => {
                let w = self.wx();
                self.load(insn, operand, w);
                if matches!(insn.kind, Kind::Cpx(_)) {
                    asm!(self.ops ; mov edx, ebx);
                } else {
                    asm!(self.ops ; mov edx, ebp);
                }
                self.compare(w);
            }
            Kind::Bit(operand) => self.bit(insn, operand),
            Kind::Rmw(rmw, mode) => self.rmw(insn, rmw, mode),
            Kind::Inx | Kind::Iny | Kind::Dex | Kind::Dey => {
                self.idle();
                let mask = if self.x8 { 0xFF } else { 0xFFFF };
                match insn.kind {
                    Kind::Inx => asm!(self.ops ; inc ebx ; and ebx, mask ; mov eax, ebx),
                    Kind::Iny => asm!(self.ops ; inc ebp ; and ebp, mask ; mov eax, ebp),
                    Kind::Dex => asm!(self.ops ; dec ebx ; and ebx, mask ; mov eax, ebx),
                    _ => asm!(self.ops ; dec ebp ; and ebp, mask ; mov eax, ebp),
                }
                let w = self.wx();
                self.nz_eax(w);
            }
            Kind::Transfer(t) => self.transfer(t),
            Kind::Xba => {
                self.idle();
                self.idle();
                asm!(self.ops
                    ; rol r12w, 8
                    ; movzx edi, r12b
                    ; shl edi, 8
                );
            }
            Kind::Clc => {
                self.idle();
                asm!(self.ops ; xor r8d, r8d);
            }
            Kind::Sec => {
                self.idle();
                asm!(self.ops ; mov r8d, 1);
            }
            Kind::Clv => {
                self.idle();
                asm!(self.ops ; xor r9d, r9d);
            }
            Kind::Cld => {
                self.idle();
                asm!(self.ops ; and DWORD [BYTE r14 + off::P], !8);
            }
            Kind::Sed => {
                self.idle();
                asm!(self.ops ; or DWORD [BYTE r14 + off::P], 8);
            }
            Kind::Sei => {
                self.idle();
                asm!(self.ops ; or DWORD [BYTE r14 + off::P], 4);
            }
            Kind::Cli => {
                // An IRQ that waits comes after the next instruction: the dispatcher looks for one.
                self.idle();
                self.end_insn();
                asm!(self.ops ; and DWORD [BYTE r14 + off::P], !4);
                self.exit_unlinked(insn.next_pc());
            }
            Kind::Rep | Kind::Sep => self.rep_sep(insn),
            Kind::Push(reg) => self.push(insn, reg),
            Kind::Pull(StackReg::P) => self.pull_p(insn),
            Kind::Pull(reg) => self.pull(reg),
            Kind::Pea | Kind::Pei | Kind::Per => self.push_word(insn),
            Kind::Branch(cond) => self.branch(insn, cond),
            Kind::Brl => {
                self.idle();
                let target = insn.pc & 0xFF_0000 | (insn.next_pc() + insn.operand()) & 0xFFFF;
                if self.jump_back(insn, target) {
                    self.count_back(target);
                }
                self.end_insn();
                self.exit_to(target);
            }
            Kind::Jmp => {
                let target = insn.pc & 0xFF_0000 | insn.operand();
                if self.jump_back(insn, target) {
                    self.count_back(target);
                }
                self.end_insn();
                self.exit_to(target);
            }
            Kind::Jml => {
                let target = insn.operand();
                if self.jump_back(insn, target) {
                    self.count_back(target);
                }
                self.end_insn();
                self.exit_to(target);
            }
            Kind::JmpInd(pointer) => self.jump_through(insn, pointer),
            Kind::JsrInd => {
                // The return address first: a pointer on the stack is what it leaves there.
                asm!(self.ops ; mov eax, (insn.next_pc().wrapping_sub(1) & 0xFFFF) as i32);
                self.store_below_s(2);
                self.jump_through(insn, Pointer::AbsX);
            }
            Kind::Jsr | Kind::Jsl => self.call(insn),
            Kind::Rts | Kind::Rtl => self.ret(insn),
            Kind::Move => self.block_move(insn),
            Kind::Nop => self.idle(),
        }
        if !is_jump(insn.kind) {
            self.end_insn();
        }
        debug_assert_eq!(self.statics, 0, "the static cycles are all added to the clock");
        if let Some(at) = most_at {
            // At most 10 cycles, of 12 master cycles at most.
            assert!(self.most <= i8::MAX as u32, "{insn:?}: {} master cycles", self.most);
            self.ops.set_u8(at, self.most as u8);
        } else {
            debug_assert!(u64::from(self.most) <= sa1::INSN_CYCLES, "{insn:?}: {} master cycles", self.most);
        }
    }

    /// The instruction's static cycles and its last byte on the bus, once it has run.
    fn end_insn(&mut self) {
        self.most += self.statics;
        if self.statics > 0 {
            self.add_clock(self.statics);
            self.statics = 0;
        }
        let last = self.mdr.take();
        self.bus_holds(last);
    }

    /// The last byte on the bus, if it is known here and not there yet.
    fn bus_holds(&mut self, byte: Option<u8>) {
        if let Some(b) = byte {
            asm!(self.ops ; mov BYTE [BYTE r14 + off::MDR], b as i8);
        }
    }

    fn alu(&mut self, insn: &Insn, alu: Alu, operand: Operand) {
        let w = self.wa();
        if alu == Alu::Sta {
            let Operand::Mem(mode) = operand else { unreachable!("STA has no immediate mode") };
            self.address(mode, insn.operand(), Use::Write);
            asm!(self.ops ; mov eax, r12d);
            self.last = true;
            self.write(w, false);
            return;
        }
        if matches!(alu, Alu::Adc | Alu::Sbc) {
            // Decimal arithmetic is the interpreter's: it is told before the operand is read,
            // which may have had the multiplier and divider run ([`Self::alu_access`]).
            let exit = self.insn_exit();
            self.fused(|ops| asm!(ops ; test DWORD [BYTE r14 + off::P], 8), |ops| asm!(ops ; jnz =>exit));
        }
        self.load(insn, operand, w);
        match alu {
            Alu::Ora | Alu::And | Alu::Eor => {
                match (alu, w) {
                    (Alu::Ora, 1) => asm!(self.ops ; or r12b, al),
                    (Alu::And, 1) => asm!(self.ops ; and r12b, al),
                    (Alu::Eor, 1) => asm!(self.ops ; xor r12b, al),
                    (Alu::Ora, _) => asm!(self.ops ; or r12w, ax),
                    (Alu::And, _) => asm!(self.ops ; and r12w, ax),
                    _ => asm!(self.ops ; xor r12w, ax),
                }
                self.nz_a();
            }
            Alu::Lda => {
                self.set_a();
                self.nz_eax(w);
            }
            Alu::Cmp => {
                asm!(self.ops ; mov edx, r12d);
                self.compare(w);
            }
            Alu::Adc | Alu::Sbc => {
                asm!(self.ops
                    ; mov edx, r12d
                    ; bt r8d, 0
                );
                match (alu, w) {
                    (Alu::Adc, 1) => asm!(self.ops ; adc dl, al ; setc r8b),
                    (Alu::Adc, _) => asm!(self.ops ; adc dx, ax ; setc r8b),
                    (_, 1) => asm!(self.ops ; cmc ; sbb dl, al ; setnc r8b),
                    _ => asm!(self.ops ; cmc ; sbb dx, ax ; setnc r8b),
                }
                asm!(self.ops ; seto r9b ; mov eax, edx);
                self.set_a();
                self.nz_a();
            }
            Alu::Sta => unreachable!(),
        }
    }

    /// Compare edx with eax, of `w` bytes: C if no borrow, N and Z of the difference.
    fn compare(&mut self, w: u32) {
        if w == 1 {
            asm!(self.ops
                ; cmp dl, al
                ; setae r8b
                ; sub dl, al
                ; movzx edi, dl
                ; shl edi, 8
            );
        } else {
            asm!(self.ops
                ; cmp dx, ax
                ; setae r8b
                ; sub dx, ax
                ; movzx edi, dx
            );
        }
    }

    /// BIT: Z from A AND the operand; from memory, N and V from its top bits.
    fn bit(&mut self, insn: &Insn, operand: Operand) {
        let w = self.wa();
        self.load(insn, operand, w);
        let (mask, top) = if w == 1 { (0xFF, 0x80) } else { (0xFFFF, 0x8000) };
        asm!(self.ops
            ; mov edx, r12d
            ; and edx, eax
            ; and edx, mask
            ; xor ecx, ecx
            ; test edx, edx
            ; setnz cl
        );
        if operand == Operand::Imm {
            // N stays: into bit 16.
            asm!(self.ops
                ; xor edx, edx
                ; test edi, 0x18000
                ; setnz dl
            );
        } else {
            asm!(self.ops
                ; xor edx, edx
                ; test eax, top
                ; setnz dl
                ; test eax, top >> 1
                ; setnz r9b
            );
        }
        asm!(self.ops
            ; shl edx, 16
            ; or ecx, edx
            ; mov edi, ecx
        );
    }

    /// The shifts, increments and test-and-set/reset, of A or of memory.
    fn rmw(&mut self, insn: &Insn, rmw: Rmw, mode: Option<Mode>) {
        let w = self.wa();
        let (mask, top) = if w == 1 { (0xFF, 0x80) } else { (0xFFFF, 0x8000) };
        match mode {
            None => {
                self.idle();
                asm!(self.ops ; mov eax, r12d ; and eax, mask);
            }
            Some(mode) => {
                self.address(mode, insn.operand(), Use::Modify);
                self.read_on(w);
                self.idle();
            }
        }
        // The result in eax; the new C in r11d, or for TSB and TRB the new edi in r11d.
        match rmw {
            Rmw::Asl => asm!(self.ops ; xor r11d, r11d ; test eax, top ; setnz r11b ; shl eax, 1 ; and eax, mask),
            Rmw::Lsr => asm!(self.ops ; mov r11d, eax ; and r11d, 1 ; shr eax, 1),
            Rmw::Rol => asm!(self.ops
                ; xor r11d, r11d
                ; test eax, top
                ; setnz r11b
                ; shl eax, 1
                ; or eax, r8d
                ; and eax, mask
            ),
            Rmw::Ror => {
                let top_bit = if w == 1 { 7 } else { 15 };
                asm!(self.ops
                    ; mov r11d, eax
                    ; and r11d, 1
                    ; shr eax, 1
                    ; mov edx, r8d
                    ; shl edx, top_bit
                    ; or eax, edx
                );
            }
            Rmw::Inc => asm!(self.ops ; inc eax ; and eax, mask),
            Rmw::Dec => asm!(self.ops ; dec eax ; and eax, mask),
            Rmw::Tsb | Rmw::Trb => {
                // Z of A AND the operand, N kept in bit 16.
                asm!(self.ops
                    ; mov edx, r12d
                    ; and edx, eax
                    ; and edx, mask
                    ; xor r11d, r11d
                    ; test edx, edx
                    ; setnz r11b
                    ; xor edx, edx
                    ; test edi, 0x18000
                    ; setnz dl
                    ; shl edx, 16
                    ; or r11d, edx
                );
                if rmw == Rmw::Tsb {
                    asm!(self.ops ; or eax, r12d ; and eax, mask);
                } else {
                    asm!(self.ops ; mov edx, r12d ; not edx ; and eax, edx ; and eax, mask);
                }
            }
        }
        match mode {
            None => self.set_a(),
            // The high byte first: a 16-bit write ends with the low byte.
            Some(_) => self.write(w, true),
        }
        match rmw {
            Rmw::Tsb | Rmw::Trb => asm!(self.ops ; mov edi, r11d),
            Rmw::Inc | Rmw::Dec => self.nz_eax(w),
            _ => {
                asm!(self.ops ; mov r8d, r11d);
                self.nz_eax(w);
            }
        }
    }

    fn transfer(&mut self, t: Transfer) {
        self.idle();
        let xm = if self.x8 { 0xFF } else { 0xFFFF };
        let wx = self.wx();
        match t {
            Transfer::Tax | Transfer::Tay | Transfer::Tsx | Transfer::Txy | Transfer::Tyx => {
                match t {
                    Transfer::Tax | Transfer::Tay => asm!(self.ops ; mov eax, r12d),
                    Transfer::Tsx => asm!(self.ops ; mov eax, esi),
                    Transfer::Txy => asm!(self.ops ; mov eax, ebx),
                    _ => asm!(self.ops ; mov eax, ebp),
                }
                asm!(self.ops ; and eax, xm);
                match t {
                    Transfer::Tay | Transfer::Txy => asm!(self.ops ; mov ebp, eax),
                    _ => asm!(self.ops ; mov ebx, eax),
                }
                self.nz_eax(wx);
            }
            Transfer::Txa | Transfer::Tya => {
                if t == Transfer::Txa {
                    asm!(self.ops ; mov eax, ebx);
                } else {
                    asm!(self.ops ; mov eax, ebp);
                }
                self.set_a();
                self.nz_a();
            }
            Transfer::Txs => asm!(self.ops ; mov esi, ebx),
            Transfer::Tcs => asm!(self.ops ; mov esi, r12d),
            Transfer::Tsc => asm!(self.ops ; mov r12d, esi ; movzx edi, r12w),
            Transfer::Tcd => asm!(self.ops ; mov DWORD [BYTE r14 + off::D], r12d ; movzx edi, r12w),
            Transfer::Tdc => asm!(self.ops ; mov r12d, DWORD [BYTE r14 + off::D] ; movzx edi, r12w),
        }
    }

    /// The status register into ecx (clobbers edx).
    fn materialize_p(&mut self) {
        asm!(self.ops
            ; mov ecx, DWORD [BYTE r14 + off::P]
            ; and ecx, 0x3C
            ; or ecx, r8d
            ; mov edx, r9d
            ; shl edx, 6
            ; or ecx, edx
        );
        self.fused_short(|ops| asm!(ops ; test di, di), |ops| asm!(ops ; jnz BYTE >nonzero));
        asm!(self.ops ; or ecx, 0x02 ; nonzero:);
        self.fused_short(|ops| asm!(ops ; test edi, 0x18000), |ops| asm!(ops ; jz BYTE >positive));
        asm!(self.ops ; or ecx, 0x80 ; positive:);
    }

    /// Set the status register from ecx (clobbers edx), but for what 8-bit index registers
    /// lose.
    fn set_p(&mut self) {
        asm!(self.ops
            ; mov DWORD [BYTE r14 + off::P], ecx
            ; mov r8d, ecx
            ; and r8d, 1
            ; mov r9d, ecx
            ; shr r9d, 6
            ; and r9d, 1
            ; xor edi, edi
            ; test ecx, 0x02
            ; setz dil
            ; xor edx, edx
            ; test ecx, 0x80
            ; setnz dl
            ; shl edx, 16
            ; or edi, edx
        );
    }

    fn rep_sep(&mut self, insn: &Insn) {
        self.idle();
        let v = i32::from(insn.d.bytes[1]);
        self.materialize_p();
        if matches!(insn.kind, Kind::Rep) {
            asm!(self.ops ; and ecx, !v);
        } else {
            asm!(self.ops ; or ecx, v);
        }
        self.set_p();
        // Index registers of 8 bits lose their high bytes.
        if matches!(insn.kind, Kind::Sep) && v & 0x10 != 0 {
            asm!(self.ops ; and ebx, 0xFF ; and ebp, 0xFF);
        }
        // The widths from here on.
        (self.m8, self.x8) = insn.d.widths_after();
    }

    /// Write eax of `w` bytes on the stack below S (the high byte first) and move S.
    fn push_value(&mut self, w: u32) {
        self.store_below_s(w);
        asm!(self.ops ; sub esi, w as i32 ; and esi, 0xFFFF);
    }

    /// Write eax of `w` bytes on the stack below S (the high byte first), which stays.
    fn store_below_s(&mut self, w: u32) {
        asm!(self.ops ; lea ecx, [rsi + 1 - w as i32] ; and ecx, 0xFFFF);
        self.write(w, true);
    }

    fn push(&mut self, insn: &Insn, reg: StackReg) {
        self.idle();
        let w = match reg {
            StackReg::A => self.wa(),
            StackReg::X | StackReg::Y => self.wx(),
            StackReg::D => 2,
            _ => 1,
        };
        match reg {
            StackReg::A => asm!(self.ops ; mov eax, r12d),
            StackReg::X => asm!(self.ops ; mov eax, ebx),
            StackReg::Y => asm!(self.ops ; mov eax, ebp),
            StackReg::D => asm!(self.ops ; mov eax, DWORD [BYTE r14 + off::D]),
            StackReg::Db => asm!(self.ops ; mov eax, DWORD [BYTE r14 + off::DB]),
            StackReg::Pb => asm!(self.ops ; mov eax, (insn.pc >> 16) as i32),
            StackReg::P => {
                self.materialize_p();
                asm!(self.ops ; mov eax, ecx);
            }
        }
        self.push_value(w);
    }

    fn pull(&mut self, reg: StackReg) {
        self.idle();
        self.idle();
        let w = match reg {
            StackReg::A => self.wa(),
            StackReg::X | StackReg::Y => self.wx(),
            StackReg::D => 2,
            _ => 1,
        };
        asm!(self.ops ; lea ecx, [rsi + 1] ; and ecx, 0xFFFF);
        self.read(w);
        asm!(self.ops ; add esi, w as i32 ; and esi, 0xFFFF);
        match reg {
            StackReg::A => {
                self.set_a();
                self.nz_eax(w);
            }
            StackReg::X => {
                asm!(self.ops ; mov ebx, eax);
                self.nz_eax(w);
            }
            StackReg::Y => {
                asm!(self.ops ; mov ebp, eax);
                self.nz_eax(w);
            }
            StackReg::Db => {
                asm!(self.ops ; mov DWORD [BYTE r14 + off::DB], eax);
                self.nz_eax(1);
            }
            StackReg::D => {
                asm!(self.ops ; mov DWORD [BYTE r14 + off::D], eax);
                self.nz_eax(2);
            }
            StackReg::P | StackReg::Pb => unreachable!("PLP is apart; there is no PLK"),
        }
    }

    /// PLP: on to the block of the next instruction with the widths that P has now, or to the
    /// dispatcher, until that is compiled, or where I is no longer set, for it to look for an
    /// IRQ that waits. The PLP itself has polled with I as it was.
    fn pull_p(&mut self, insn: &Insn) {
        self.idle();
        self.idle();
        asm!(self.ops ; lea ecx, [rsi + 1] ; and ecx, 0xFFFF);
        self.read(1);
        asm!(self.ops ; inc esi ; and esi, 0xFFFF);
        self.end_insn();
        let dispatcher = self.ops.new_dynamic_label();
        // In r11d, the flags that it clears.
        asm!(self.ops ; mov ecx, eax ; mov r11d, ecx ; not r11d ; and r11d, DWORD [BYTE r14 + off::P]);
        self.set_p();
        self.fused_short(|ops| asm!(ops ; test ecx, 0x10), |ops| asm!(ops ; jz BYTE >wide));
        asm!(self.ops ; and ebx, 0xFF ; and ebp, 0xFF ; wide:);
        self.fused(|ops| asm!(ops ; test r11d, 0x04), |ops| asm!(ops ; jnz =>dispatcher));
        if self.alu_running() {
            // As in [`Self::exit_to`].
            self.call_alu(self.alu_at() | ALU_SYNC);
            self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; jnz =>dispatcher));
        } else {
            self.alu_sync();
        }
        let pc = insn.next_pc();
        asm!(self.ops ; and ecx, 0x30);
        for (m8, x8) in [(true, true), (true, false), (false, false), (false, true)] {
            let widths = i32::from(m8) << 5 | i32::from(x8) << 4;
            // To the next of them, until the jump is made to go to the block.
            self.fused(|ops| asm!(ops ; cmp ecx, widths), |ops| ops.extend([0x0F, 0x84, 0, 0, 0, 0]));
            let rel32 = self.ops.offset().0 - 4;
            self.links.push(Link { rel32, target: BlockKey { pc, m8, x8, memsel: self.memsel } });
        }
        asm!(self.ops ; =>dispatcher);
        self.exit_unlinked(pc);
    }

    /// PEA, PEI and PER: a word on the stack.
    fn push_word(&mut self, insn: &Insn) {
        match insn.kind {
            Kind::Pea => asm!(self.ops ; mov eax, insn.operand() as i32),
            Kind::Pei => {
                self.direct_penalty();
                asm!(self.ops
                    ; mov ecx, DWORD [BYTE r14 + off::D]
                    ; add ecx, insn.operand() as i32
                    ; and ecx, 0xFFFF
                );
                self.read_on(1);
                asm!(self.ops ; mov r11d, eax ; inc ecx ; and ecx, 0xFFFF);
                self.read_on(1);
                asm!(self.ops ; shl eax, 8 ; or eax, r11d);
            }
            _ => {
                self.idle();
                let v = (insn.next_pc() + insn.operand()) & 0xFFFF;
                asm!(self.ops ; mov eax, v as i32);
            }
        }
        self.push_value(2);
    }

    fn branch(&mut self, insn: &Insn, cond: Cond) {
        let target = insn.branch_target();
        // The SA-1's branch back may still be left to the interpreter where it is taken.
        let last = if self.sa1() && target <= insn.pc { self.mdr.take() } else { None };
        self.end_insn();
        let jz = |ops: &mut Asm| asm!(ops ; jz BYTE >taken);
        let jnz = |ops: &mut Asm| asm!(ops ; jnz BYTE >taken);
        match cond {
            Cond::Always => {}
            Cond::Eq => self.fused_short(|ops| asm!(ops ; test di, di), jz),
            Cond::Ne => self.fused_short(|ops| asm!(ops ; test di, di), jnz),
            Cond::Mi => self.fused_short(|ops| asm!(ops ; test edi, 0x18000), jnz),
            Cond::Pl => self.fused_short(|ops| asm!(ops ; test edi, 0x18000), jz),
            Cond::Cs => self.fused_short(|ops| asm!(ops ; test r8d, r8d), jnz),
            Cond::Cc => self.fused_short(|ops| asm!(ops ; test r8d, r8d), jz),
            Cond::Vs => self.fused_short(|ops| asm!(ops ; test r9d, r9d), jnz),
            Cond::Vc => self.fused_short(|ops| asm!(ops ; test r9d, r9d), jz),
        }
        if cond != Cond::Always {
            self.bus_holds(last);
            self.exit_to(insn.next_pc());
        }
        asm!(self.ops ; taken:);
        if self.jump_back(insn, target) {
            self.count_back(target);
        }
        self.bus_holds(last);
        // A cycle more to take it.
        let idle = self.idle_cycles();
        self.add_clock(idle);
        self.most += idle;
        self.cycles += 1;
        self.exit_to(target);
    }

    /// For the SA-1, before its jump `insn` to `target` (24 bits) takes effect: if it jumps
    /// back, to an address no later than its own, after which the interpreter looks for a
    /// polling loop ([`oksfc_core::sa1::Sa1Engine`]), leave it to the interpreter if it goes
    /// to the head of the polling loop found ([`off::HEAD`]), or to one whose jumps back to let
    /// go by have run out ([`off::RETRIES`]); else it is one more of them, which
    /// [`Self::count_back`] counts. Whether it jumps back (clobbers rdx).
    fn jump_back(&mut self, insn: &Insn, target: u32) -> bool {
        if !self.sa1() || target > insn.pc {
            return false;
        }
        let exit = self.insn_exit();
        let je = |ops: &mut Asm| asm!(ops ; je =>exit);
        self.fused(|ops| asm!(ops ; cmp DWORD [BYTE r14 + off::HEAD], target as i32), je);
        asm!(self.ops ; mov rdx, QWORD [BYTE r14 + off::RETRIES]);
        self.fused(|ops| asm!(ops ; cmp WORD [rdx + 2 * poll_slot(target) as i32], 0), je);
        true
    }

    /// Count a jump back to `target` let go by ([`Self::jump_back`]), once nothing can leave the
    /// instruction to the interpreter any more (clobbers rdx).
    fn count_back(&mut self, target: u32) {
        asm!(self.ops
            ; mov rdx, QWORD [BYTE r14 + off::RETRIES]
            ; dec WORD [rdx + 2 * poll_slot(target) as i32]
        );
    }

    /// JSR and JSL: the return address (and for JSL the bank) on the stack, then the jump.
    fn call(&mut self, insn: &Insn) {
        let target = if matches!(insn.kind, Kind::Jsr) { insn.pc & 0xFF_0000 | insn.operand() } else { insn.operand() };
        let back = self.jump_back(insn, target);
        self.idle();
        let ret = insn.next_pc().wrapping_sub(1) & 0xFFFF;
        if matches!(insn.kind, Kind::Jsr) {
            asm!(self.ops ; mov eax, ret as i32);
            self.push_value(2);
            if back {
                self.count_back(target);
            }
            self.end_insn();
            self.exit_to(target);
            return;
        }
        // Three bytes below S, in one page: the bank, then the return address.
        let exit = self.insn_exit();
        let mask = self.page_mask() as i32;
        asm!(self.ops ; mov edx, esi ; and edx, mask);
        self.fused(|ops| asm!(ops ; cmp edx, 2), |ops| asm!(ops ; jb =>exit));
        asm!(self.ops
            ; mov ecx, esi
            ; mov eax, (insn.pc >> 16) as i32
        );
        self.write(1, true);
        asm!(self.ops
            ; lea ecx, [rsi - 2]
            ; mov eax, ret as i32
        );
        self.write(2, true);
        asm!(self.ops ; sub esi, 3 ; and esi, 0xFFFF);
        if back {
            self.count_back(target);
        }
        self.end_insn();
        self.exit_to(target);
    }

    /// RTS and RTL: the return address from the stack, plus 1.
    fn ret(&mut self, insn: &Insn) {
        self.idle();
        self.idle();
        let rtl = matches!(insn.kind, Kind::Rtl);
        asm!(self.ops ; lea ecx, [rsi + 1] ; and ecx, 0xFFFF);
        if rtl {
            // Three bytes above S, in one page.
            let exit = self.insn_exit();
            let mask = self.page_mask() as i32;
            asm!(self.ops ; mov edx, ecx ; and edx, mask);
            self.fused(|ops| asm!(ops ; cmp edx, mask - 2), |ops| asm!(ops ; ja =>exit));
        }
        self.read_on(2);
        asm!(self.ops ; inc eax ; and eax, 0xFFFF ; mov r11d, eax);
        if rtl {
            asm!(self.ops ; lea ecx, [rsi + 3] ; and ecx, 0xFFFF);
            self.read_on(1);
            asm!(self.ops ; shl eax, 16 ; or r11d, eax);
        } else {
            self.idle();
            asm!(self.ops ; or r11d, (insn.pc & 0xFF_0000) as i32);
        }
        self.back_to_r11(insn, rtl);
        asm!(self.ops ; add esi, if rtl { 3 } else { 2 } ; and esi, 0xFFFF);
        self.exit_to_r11();
    }

    /// JMP, JML and JSR through a pointer, JSR with its return address stored below S.
    fn jump_through(&mut self, insn: &Insn, pointer: Pointer) {
        let (operand, bank) = (insn.operand(), insn.pc & 0xFF_0000);
        if pointer == Pointer::AbsX {
            self.idle();
            asm!(self.ops ; lea ecx, [rbx + operand as i32] ; and ecx, 0xFFFF);
            if bank != 0 {
                asm!(self.ops ; or ecx, bank as i32);
            }
        } else {
            asm!(self.ops ; mov ecx, operand as i32);
        }
        self.read_on(2);
        asm!(self.ops ; mov r11d, eax);
        if pointer == Pointer::AbsLong {
            asm!(self.ops ; mov ecx, ((operand + 2) & 0xFFFF) as i32);
            self.read_on(1);
            asm!(self.ops ; shl eax, 16 ; or r11d, eax);
        } else if bank != 0 {
            asm!(self.ops ; or r11d, bank as i32);
        }
        self.back_to_r11(insn, pointer == Pointer::AbsLong);
        if insn.kind == Kind::JsrInd {
            asm!(self.ops ; sub esi, 2 ; and esi, 0xFFFF);
        }
        self.exit_to_r11();
    }

    /// For the SA-1, before `insn` goes to the address in r11d: a jump back, as
    /// [`Self::jump_back`] has it, counted if the code goes on; then the last byte read on the
    /// bus, the address's bank if it is `long`, else the high byte (which a return pulls less 1).
    fn back_to_r11(&mut self, insn: &Insn, long: bool) {
        if !self.sa1() {
            return;
        }
        let exit = self.insn_exit();
        let je = |ops: &mut Asm| asm!(ops ; je =>exit);
        self.fused_short(|ops| asm!(ops ; cmp r11d, insn.pc as i32), |ops| asm!(ops ; ja BYTE >forward));
        self.fused(|ops| asm!(ops ; cmp r11d, DWORD [BYTE r14 + off::HEAD]), je);
        // The head's slot ([`poll_slot`]).
        const _: () = assert!(sa1::POLL_SLOTS == 0x100);
        asm!(self.ops
            ; mov edx, r11d
            ; shr edx, 8
            ; xor edx, r11d
            ; movzx edx, dl
            ; add edx, edx
            ; add rdx, QWORD [BYTE r14 + off::RETRIES]
        );
        self.fused(|ops| asm!(ops ; cmp WORD [rdx], 0), je);
        asm!(self.ops
            ; dec WORD [rdx]
            ; forward:
            ; lea edx, [r11 - i32::from(insn.kind == Kind::Rts)]
            ; shr edx, if long { 16 } else { 8 }
            ; mov BYTE [BYTE r14 + off::MDR], dl
        );
        self.mdr = None;
    }

    /// End the instruction and leave the block to go on at the address in r11d, in its block if
    /// the dispatcher has run it before ([`crate::ctx::Targets`]), as [`Self::exit_to`] does.
    fn exit_to_r11(&mut self) {
        self.end_insn();
        let running = self.alu_running();
        if running {
            self.call_alu(self.alu_at() | ALU_SYNC);
            self.fused_short(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; jnz BYTE >busy));
        } else {
            self.alu_sync();
        }
        // A routine for all these exits, rather than a copy in each, made games take 0.25% longer.
        let key = BlockKey { pc: 0, m8: self.m8, x8: self.x8, memsel: self.memsel };
        asm!(self.ops
            ; or r11d, key.packed() as i32
            ; imul edx, r11d, TARGET_HASH as i32
            ; shr edx, 32 - TARGET_BITS as i8
            ; shl edx, TARGET_SHIFT as i8
            ; add rdx, QWORD [BYTE r14 + off::TARGETS]
        );
        let jne = |ops: &mut Asm| asm!(ops ; jne BYTE >not_found);
        self.fused_short(|ops| asm!(ops ; cmp DWORD [BYTE rdx + off::TARGET_KEY], r11d), jne);
        self.align_jump(3);
        asm!(self.ops ; jmp QWORD [BYTE rdx + off::TARGET_ENTRY] ; not_found:);
        self.align_jump(5);
        self.jump_to(self.env.not_found);
        if running {
            asm!(self.ops
                ; busy:
                ; mov DWORD [BYTE r14 + off::EXIT_PC], r11d
                ; mov eax, ExitReason::Next as i32
            );
            self.jump_exit();
        }
    }

    /// MVN and MVP: a byte from the bank of the second operand at X to that of the first, which
    /// DB becomes, at Y; then the instruction again, until C goes past 0, which for the SA-1 is no
    /// jump back that the interpreter looks at ([`Self::jump_back`]). For the S-CPU, where
    /// either address is not memory, a routine of [`emit_call`] does the whole of it.
    fn block_move(&mut self, insn: &Insn) {
        let (dst, src) = (i32::from(insn.d.bytes[1]) << 16, i32::from(insn.d.bytes[2]) << 16);
        let moved = self.ops.new_dynamic_label();
        if !self.sa1() {
            let (label, exit) = (self.ops.new_dynamic_label(), self.insn_exit());
            let how = self.statics | u32::from(insn.d.bytes[2]) << 8;
            self.cold.push(Cold::Move { label, moved, exit, src, dst, how });
            self.exit = Some(label);
        }
        // What is read is on the bus after the write too: it is put there then, and so is as it
        // was if the write leaves the instruction to the interpreter.
        asm!(self.ops ; lea ecx, [rbx + src]);
        self.access(Access::Read8);
        asm!(self.ops ; lea ecx, [rbp + dst]);
        self.write(1, true);
        self.idle();
        self.idle();
        self.end_insn();
        asm!(self.ops ; =>moved ; mov DWORD [BYTE r14 + off::DB], dst >> 16);
        if insn.d.opcode() == 0x54 {
            asm!(self.ops ; inc ebx ; inc ebp);
        } else {
            asm!(self.ops ; dec ebx ; dec ebp);
        }
        let mask = if self.x8 { 0xFF } else { 0xFFFF };
        asm!(self.ops ; and ebx, mask ; and ebp, mask);
        self.fused_short(|ops| asm!(ops ; sub r12d, 1), |ops| asm!(ops ; jc BYTE >done));
        self.exit_to(insn.pc);
        asm!(self.ops ; done: ; mov r12d, 0xFFFF);
        self.exit_to(insn.next_pc());
    }

    // ------------------------------------------------------------------ the cold code

    fn finish(mut self, out: &mut Emitted) {
        let mut cold = std::mem::take(&mut self.cold);
        let thunks = &mut out.thunks;
        thunks.clear();
        thunks.resize(cold.len(), 0);
        for (i, c) in cold.iter().enumerate() {
            match *c {
                Cold::Thunk { label, back, access, exit, io, .. } => {
                    let Processor::Cpu { attrs, io: routine, .. } = self.env.processor else {
                        unreachable!("only the S-CPU's accesses have sites")
                    };
                    thunks[i] = self.ops.offset().0;
                    asm!(self.ops
                        ; =>label
                        ; mov edx, ecx
                        ; shr edx, 12
                        ; mov r10, QWORD attrs as i64
                    );
                    let attr = access.attr() as i8;
                    let test = |ops: &mut Asm| asm!(ops ; test BYTE [r10 + rdx], attr);
                    if io.is_some() {
                        self.fused_short(test, |ops| asm!(ops ; jz BYTE >other));
                    } else {
                        self.fused(test, |ops| asm!(ops ; jz =>exit));
                    }
                    self.ops.extend(access.bytes());
                    self.align_jump(5);
                    asm!(self.ops ; jmp =>back);
                    if let Some(how) = io {
                        asm!(self.ops ; other:);
                        self.call_routine(routine, how);
                        self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; js =>exit));
                        self.align_jump(5);
                        asm!(self.ops ; jmp =>back);
                    }
                }
                Cold::Alu { label, back, exit, width, alu } => {
                    // The registers' accesses take fewer cycles than the code counts for
                    // memory.
                    let faster = ((MEMORY - FAST as u32) * width) as i8;
                    asm!(self.ops ; =>label);
                    self.call_alu(alu);
                    self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; js =>exit));
                    self.fused_short(
                        |ops| asm!(ops ; test eax, ALU_REGISTERS as i32),
                        |ops| asm!(ops ; jz BYTE >memory),
                    );
                    asm!(self.ops
                        ; sub r13, BYTE faster
                        ; memory:
                        ; and eax, 0xFFFF
                    );
                    self.align_jump(5);
                    asm!(self.ops ; jmp =>back);
                }
                Cold::Obc1 { label, back, exit, how } => {
                    let Processor::Cpu { obc1: Some(obc1), .. } = self.env.processor else {
                        unreachable!("only the S-CPU's code on the OBC1's board has them")
                    };
                    asm!(self.ops ; =>label);
                    self.call_routine(obc1, how);
                    self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; js =>exit));
                    self.align_jump(5);
                    asm!(self.ops ; jmp =>back);
                }
                Cold::Move { label, moved, exit, src, dst, how } => {
                    let Processor::Cpu { moves, .. } = self.env.processor else {
                        unreachable!("only the S-CPU's block moves have a routine")
                    };
                    asm!(self.ops ; =>label ; lea ecx, [rbx + src] ; lea eax, [rbp + dst]);
                    self.call_routine(moves, how);
                    self.fused(|ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; js =>exit));
                    self.align_jump(5);
                    asm!(self.ops ; jmp =>moved);
                }
                Cold::Exit { label, pc, alu } => {
                    asm!(self.ops ; =>label);
                    if let Some(at) = alu {
                        self.call_alu(at);
                    }
                    asm!(self.ops
                        ; mov r13, QWORD [BYTE r14 + off::INSN_CLOCK]
                        ; mov DWORD [BYTE r14 + off::EXIT_PC], pc as i32
                        ; mov eax, ExitReason::Interpret as i32
                    );
                    self.jump_exit();
                }
                Cold::Budget { label, back, pc, widths, alu } => {
                    asm!(self.ops ; =>label);
                    if let Processor::Cpu { pass, .. } = self.env.processor {
                        if let Some(at) = alu {
                            // As far as the instruction's start, should it stop; rax, the
                            // check's clock, is the pass routine's.
                            asm!(self.ops ; push rax ; sub rsp, 8);
                            self.call_alu(at);
                            asm!(self.ops ; add rsp, 8 ; pop rax);
                        }
                        // It returns only if the instruction may run.
                        asm!(self.ops ; mov ecx, (pc | widths << 24) as i32);
                        self.align_jump(5);
                        let at = self.ops.offset().0;
                        let rel = pass as i64 - (self.base + at + 5) as i64;
                        self.ops.push(0xE8);
                        self.ops.extend((rel as i32).to_le_bytes());
                        self.align_jump(5);
                        asm!(self.ops ; jmp =>back);
                    } else {
                        asm!(self.ops
                            ; mov DWORD [BYTE r14 + off::EXIT_PC], pc as i32
                            ; mov eax, ExitReason::Budget as i32
                        );
                        self.jump_exit();
                    }
                }
                Cold::Modified { label, pc } => {
                    asm!(self.ops
                        ; =>label
                        ; mov DWORD [BYTE r14 + off::EXIT_PC], pc as i32
                        ; mov eax, ExitReason::Modified as i32
                    );
                    self.jump_exit();
                }
            }
        }
        for (site, thunk) in &mut self.sites {
            debug_assert!(matches!(cold[*thunk], Cold::Thunk { site: s, .. } if s == *site));
            *thunk = thunks[*thunk];
        }
        cold.clear();
        self.ops.finish(&mut out.code);
        (out.ops, out.cold) = (self.ops, cold);
        (out.sites, out.links, out.starts) = (self.sites, self.links, self.starts);
    }
}

#[derive(Debug, Clone, Copy)]
enum Reg {
    X,
    Y,
}

/// The instruction of `kind` jumps, calls, returns or branches, or moves a block, which it goes
/// back to itself for, or is PLP, whose exits are by the widths, or CLI, which leaves its block.
fn is_jump(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Branch(_)
            | Kind::Brl
            | Kind::Jmp
            | Kind::Jml
            | Kind::JmpInd(_)
            | Kind::Jsr
            | Kind::JsrInd
            | Kind::Jsl
            | Kind::Rts
            | Kind::Rtl
            | Kind::Move
            | Kind::Pull(StackReg::P)
            | Kind::Cli
    )
}

/// The access of `insn` that reaches the multiplier's and divider's registers if the bank of
/// its address is a system bank: a read of $4214-$4217 or a write of $4202-$4206, of an
/// instruction that only reads or writes its operand, at an absolute or long address.
fn alu_site(insn: &Insn) -> Option<AluSite> {
    let (mode, write, w) = insn.operand_access()?;
    let addr = match mode {
        Mode::Abs => insn.operand(),
        Mode::Long if insn.operand() & 0x40_0000 == 0 => insn.operand() & 0xFFFF,
        _ => return None,
    };
    let registers = if write { 0x4202..=0x4206 } else { 0x4214..=0x4217 };
    (registers.contains(&addr) && registers.contains(&(addr + w - 1))).then_some(AluSite { write, wide: w == 2, addr })
}

/// Whether the access of `insn` may reach the OBC1's ports, on its board, whose page compiled
/// code does not reach with a plain load or store, as it is not all memory
/// ([`oksfc_core::obc1`]): that of an instruction that only reads or writes its operand, at an
/// absolute address in the page, $7000-$7FFF, or at a long one there in a system bank. Its
/// routine ([`emit_call`]) makes accesses to memory too, which an absolute address reaches in
/// other banks.
fn obc1_site(insn: &Insn) -> bool {
    let in_page = |addr: u32| (0x7000..0x8000).contains(&(addr & 0xFFFF));
    match insn.operand_access() {
        Some((Mode::Abs, ..)) => in_page(insn.operand()),
        Some((Mode::Long, ..)) => insn.operand() & 0x40_0000 == 0 && in_page(insn.operand()),
        _ => false,
    }
}

/// Whether the cycles of `insn`, with index registers of 8 bits if `x8`, are not known before
/// it runs, of it or of those after it: it reads at an indexed address, which takes a cycle
/// more if it crosses a page, or it changes D, whose low byte decides whether those of the
/// direct page take one ([`Em::direct_penalty`]).
fn unknown_cycles(insn: &Insn, x8: bool) -> bool {
    let indexed = |o: Operand| x8 && matches!(o, Operand::Mem(Mode::AbsX | Mode::AbsY | Mode::DpIndY));
    match insn.kind {
        Kind::Transfer(Transfer::Tcd) | Kind::Pull(StackReg::D) => true,
        Kind::Alu(Alu::Sta, _) => false,
        Kind::Alu(_, o) | Kind::Ldx(o) | Kind::Ldy(o) | Kind::Cpx(o) | Kind::Cpy(o) | Kind::Bit(o) => indexed(o),
        _ => false,
    }
}

/// Whether an instruction may leave itself to the interpreter (it reaches memory, or does
/// arithmetic that may be decimal).
fn may_leave(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Alu(Alu::Adc | Alu::Sbc, _)
            | Kind::Alu(_, Operand::Mem(_))
            | Kind::Ldx(Operand::Mem(_))
            | Kind::Ldy(Operand::Mem(_))
            | Kind::Cpx(Operand::Mem(_))
            | Kind::Cpy(Operand::Mem(_))
            | Kind::Bit(Operand::Mem(_))
            | Kind::Stx(_)
            | Kind::Sty(_)
            | Kind::Stz(_)
            | Kind::Rmw(_, Some(_))
            | Kind::Push(_)
            | Kind::Pull(_)
            | Kind::Pea
            | Kind::Pei
            | Kind::Per
            | Kind::JmpInd(_)
            | Kind::Jsr
            | Kind::JsrInd
            | Kind::Jsl
            | Kind::Rts
            | Kind::Rtl
            | Kind::Move
    )
}

/// The routines of [`emit_globals`]: their code, and where in it each starts.
pub struct Globals {
    pub code: Vec<u8>,
    pub enter: usize,
    pub exit: usize,
    pub not_found: usize,
}

/// Emit the entry and exit routines at host address `base`: `enter(ctx, target) -> reason`
/// loads the guest state from the context and jumps to `target`; the exit routine (reached
/// with the reason in eax) stores the guest state back and returns the reason. The third is
/// reached with the key ([`BlockKey::packed`]) in r11d of a block that is not among
/// [`crate::ctx::Targets`]: it goes on there in the dispatcher, which it tells the key.
pub fn emit_globals(base: usize) -> Globals {
    let mut ops = Asm::new();
    let enter = ops.offset().0;
    asm!(ops
        ; push rbx
        ; push rbp
        ; push r12
        ; push r13
        ; push r14
        ; push r15
        ; sub rsp, 8
        ; mov r14, rdi
        ; mov rax, rsi
        ; mov r15, QWORD [BYTE r14 + off::FASTMEM]
        ; mov r13, QWORD [BYTE r14 + off::CLOCK]
        ; mov r12d, DWORD [BYTE r14 + off::A]
        ; mov ebx, DWORD [BYTE r14 + off::X]
        ; mov ebp, DWORD [BYTE r14 + off::Y]
        ; mov esi, DWORD [BYTE r14 + off::S]
        ; mov ecx, DWORD [BYTE r14 + off::P]
        ; mov r8d, ecx
        ; and r8d, 1
        ; mov r9d, ecx
        ; shr r9d, 6
        ; and r9d, 1
        ; xor edi, edi
        ; test ecx, 0x02
        ; setz dil
        ; xor edx, edx
        ; test ecx, 0x80
        ; setnz dl
        ; shl edx, 16
        ; or edi, edx
    );
    align_jump(&mut ops, base, 2);
    asm!(ops ; jmp rax);
    ops.align(16, 0xCC);
    let exit = ops.offset().0;
    asm!(ops
        ; mov DWORD [BYTE r14 + off::REASON], eax
        ; mov DWORD [BYTE r14 + off::A], r12d
        ; mov DWORD [BYTE r14 + off::X], ebx
        ; mov DWORD [BYTE r14 + off::Y], ebp
        ; mov DWORD [BYTE r14 + off::S], esi
        ; mov QWORD [BYTE r14 + off::CLOCK], r13
        ; mov ecx, DWORD [BYTE r14 + off::P]
        ; and ecx, 0x3C
        ; or ecx, r8d
        ; mov edx, r9d
        ; shl edx, 6
        ; or ecx, edx
    );
    align_fused_short(&mut ops, base, |ops| asm!(ops ; test di, di), |ops| asm!(ops ; jnz BYTE >nonzero));
    asm!(ops ; or ecx, 0x02 ; nonzero:);
    align_fused_short(&mut ops, base, |ops| asm!(ops ; test edi, 0x18000), |ops| asm!(ops ; jz BYTE >positive));
    asm!(ops
        ; or ecx, 0x80
        ; positive:
        ; mov DWORD [BYTE r14 + off::P], ecx
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
    );
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    ops.align(16, 0xCC);
    let not_found = ops.offset().0;
    asm!(ops
        ; mov DWORD [BYTE r14 + off::WANTED], r11d
        ; and r11d, 0xFF_FFFF
        ; mov DWORD [BYTE r14 + off::EXIT_PC], r11d
        ; mov eax, ExitReason::Next as i32
    );
    align_jump(&mut ops, base, 5);
    let at = ops.offset().0;
    let rel = exit as i64 - (at + 5) as i64;
    ops.push(0xE9);
    ops.extend((rel as i32).to_le_bytes());
    Globals { code: ops.finalize(), enter, exit, not_found }
}

/// Emit at host address `base` a routine that compiled code calls for an access that
/// `helper` makes, with the address in ecx, the value to write in eax and what to do in edx
/// ([`CALL_WRITE`], [`CALL_WIDE`]): `helper(ctx, addr, value, how) -> eax`, the value read or
/// written or [`CALL_DECLINE`]. The multiplier's and divider's (`alu_access` in
/// [`crate::x64`]) has them run to a cycle of the block first, and with [`ALU_SYNC`] only
/// that, returning whether they are still busy; the OBC1's (`obc1_access`) reaches the page
/// of its ports; that for all else that is not memory is `io_access`; the SA-1's code calls
/// those of its arithmetic unit and its DMA (`arithmetic_access` and `dma_access` in
/// [`crate::x64::sa1`]). With `clock`, for the helpers of the last and of all else, the clock is in
/// the context, and the helper changes it there. The routine keeps the registers but rax and
/// rdx, which hold no guest state, and the address for the access's cycles after it. Block code
/// runs with rsp 16-byte aligned, which the call here and the seven pushes keep for the helper.
pub fn emit_call(base: usize, helper: usize, clock: bool) -> Vec<u8> {
    let mut ops = Asm::new();
    if clock {
        asm!(ops ; mov QWORD [BYTE r14 + off::CLOCK], r13);
    }
    asm!(ops
        ; push rsi
        ; push rdi
        ; push r8
        ; push r9
        ; push rcx
        ; push r10
        ; push r11
        ; mov esi, ecx
        ; mov ecx, edx
        ; mov edx, eax
        ; mov rdi, r14
        ; mov rax, QWORD helper as i64
    );
    align_jump(&mut ops, base, 2);
    asm!(ops
        ; call rax
        ; pop r11
        ; pop r10
        ; pop rcx
        ; pop r9
        ; pop r8
        ; pop rdi
        ; pop rsi
    );
    if clock {
        asm!(ops ; mov r13, QWORD [BYTE r14 + off::CLOCK]);
    }
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    ops.finalize()
}

/// Emit at host address `base` the routine that the S-CPU's code calls at an instruction that
/// may reach the deadline, with the instruction's address in ecx, M and X in its bits 24 and
/// 25, and the clock after the most master cycles it may take in rax (its check's). It returns
/// if the instruction may run, or else leaves it to the interpreter through the exit routine
/// at `exit`. Before the deadline, the instruction may run if it ends, with a refresh's stop,
/// before the first event that it may not run through, as the context has it
/// ([`crate::ctx::JitCtx::clear`]): an instruction that comes near an event goes on so, until
/// one meets it. Otherwise it calls `helper(ctx, clock, most, insn) -> go`, with `insn` as in
/// ecx ([`oksfc_core::bus::SysBus::pass_events`]), which has the events due happen and puts
/// the clock, the deadline and that first event that they leave in the context. The helper may
/// change the registers that the System V ABI leaves to the callee, of which the guest state
/// has S, N, Z, C and V; at an instruction's start, the scratch registers hold nothing. Block
/// code runs with rsp 16-byte aligned, which the call here and the five pushes keep for the
/// helper.
pub fn emit_pass(base: usize, exit: usize, helper: usize) -> Vec<u8> {
    let mut ops = Asm::new();
    let jae = |ops: &mut Asm| asm!(ops ; jae BYTE >helper);
    align_fused_short(&mut ops, base, |ops| asm!(ops ; cmp r13, QWORD [BYTE r14 + off::DEADLINE]), jae);
    asm!(ops ; lea rdx, [rax + REFRESH_CYCLES as i32]);
    align_fused_short(&mut ops, base, |ops| asm!(ops ; cmp rdx, QWORD [BYTE r14 + off::CLEAR]), jae);
    align_jump(&mut ops, base, 1);
    asm!(ops
        ; ret
        ; helper:
        ; push rsi
        ; push rdi
        ; push r8
        ; push r9
        ; push rcx
        ; mov rdx, rax
        ; sub rdx, r13
        ; mov rsi, r13
        ; mov rdi, r14
        ; mov rax, QWORD helper as i64
    );
    align_jump(&mut ops, base, 2);
    asm!(ops
        ; call rax
        ; pop rcx
        ; pop r9
        ; pop r8
        ; pop rdi
        ; pop rsi
        ; mov r13, QWORD [BYTE r14 + off::CLOCK]
    );
    align_fused_short(&mut ops, base, |ops| asm!(ops ; test eax, eax), |ops| asm!(ops ; jz BYTE >stop));
    align_jump(&mut ops, base, 1);
    asm!(ops
        ; ret
        ; stop:
        // The instruction's return address.
        ; add rsp, 8
        ; and ecx, 0xFF_FFFF
        ; mov DWORD [BYTE r14 + off::EXIT_PC], ecx
        ; mov eax, ExitReason::Budget as i32
    );
    let at = ops.offset().0;
    let rel = exit as i64 - (base + at + 5) as i64;
    ops.push(0xE9);
    ops.extend((rel as i32).to_le_bytes());
    ops.finalize()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::{CodeByte, decode_block, decode_sa1_block};
    use ok_jit_x64::split_jumps;

    const EXIT: usize = 0x3F00_0000;

    /// For the S-CPU, on the OBC1's board with its routine `obc1`.
    fn cpu(obc1: Option<usize>) -> Env {
        let processor = Processor::Cpu {
            attrs: 0x1000,
            speeds: 0x2000,
            pass: 0x3F00_1000,
            alu: 0x3F00_2000,
            obc1,
            io: 0x3F00_4000,
            moves: 0x3F00_5000,
        };
        Env { processor, exit: EXIT, not_found: 0x3F00_7000 }
    }

    /// Blocks with every kind of jump, call and fastmem site that the emitter makes, for the
    /// S-CPU and the SA-1, compiled at every alignment, and the global routines at every
    /// alignment: no jump but those to the exit routine, and no site, crosses or ends at a
    /// 32-byte boundary.
    #[test]
    fn jumps_stay_inside_32_byte_chunks() {
        #[rustfmt::skip]
        let programs: &[(u32, bool, bool, bool, &[u8])] = &[
            // pc, m8, x8, RAM, code
            // LDA $10 (D's penalty), LDA $1234,X (a page crossed), ADC #$01 (decimal), PHP,
            // STA $4203 (the multiplier's), LDA $2000,Y (while it runs), BEQ.
            (0x80_8000, true, true, false, &[0xA5, 0x10, 0xBD, 0x34, 0x12, 0x69, 0x01, 0x08,
                0x8D, 0x03, 0x42, 0xB9, 0x00, 0x20, 0xF0, 0xF0]),
            // LDA $1234 of 16 bits (a page crossed), BNE back.
            (0x80_8100, false, true, false, &[0xAD, 0x34, 0x12, 0xD0, 0xFB]),
            (0x80_8200, true, true, false, &[0x30, 0xFE]), // BMI
            (0x80_8210, true, true, false, &[0x10, 0xFE]), // BPL
            (0x80_8220, true, true, false, &[0xB0, 0xFE]), // BCS
            (0x80_8230, true, true, false, &[0x90, 0xFE]), // BCC
            (0x80_8240, true, true, false, &[0x70, 0xFE]), // BVS
            (0x80_8250, true, true, false, &[0x50, 0xFE]), // BVC
            (0x80_8260, true, true, false, &[0x80, 0xFE]), // BRA
            (0x80_8270, true, true, false, &[0x82, 0xFD, 0xFF]), // BRL
            (0x80_8280, true, true, false, &[0x4C, 0x80, 0x82]), // JMP
            (0x80_8290, true, true, false, &[0x5C, 0x00, 0x80, 0x80]), // JML
            (0x80_82A0, true, true, false, &[0x20, 0xA0, 0x82]), // JSR
            (0x80_82B0, true, true, false, &[0x22, 0xB0, 0x82, 0x80]), // JSL
            (0x80_82C0, true, true, false, &[0x60]), // RTS
            (0x80_82D0, true, true, false, &[0x6B]), // RTL
            (0x80_8310, true, true, false, &[0x6C, 0x34, 0x12]), // JMP (abs)
            (0x80_8320, true, true, false, &[0xDC, 0x34, 0x12]), // JML [abs]
            (0x80_8330, true, true, false, &[0x7C, 0x34, 0x12]), // JMP (abs,X)
            // NOP, JSR (abs,X)
            (0x80_8340, true, true, false, &[0xEA, 0xFC, 0x34, 0x12]),
            (0x80_82E0, true, true, false, &[0xC2, 0x30, 0xEA]), // REP #$30, NOP
            // STA $4203, SEI, CLI (while the multiplier runs).
            (0x80_8370, true, true, false, &[0x8D, 0x03, 0x42, 0x78, 0x58]),
            // STA $4203, INX, PLP (likewise).
            (0x80_8350, true, true, false, &[0x8D, 0x03, 0x42, 0xE8, 0x28]),
            (0x80_8300, true, false, false, &[0x54, 0x7F, 0x7E]), // MVN
            // STA $2251, LDA $002306 of 16 bits (the SA-1's arithmetic unit), BNE back.
            (0x80_8360, false, true, false, &[0x8D, 0x51, 0x22, 0xAF, 0x06, 0x23, 0x00, 0xD0, 0xF7]),
            // STA $2235 of 16 bits, STX $2237 (the SA-1's DMA), BNE back.
            (0x80_8380, false, true, false, &[0x8D, 0x35, 0x22, 0x8E, 0x37, 0x22, 0xD0, 0xF8]),
            // STA $7FF0, LDA $807FF3 of 16 bits (the OBC1's ports, on its board), BNE back.
            (0x80_82F0, false, true, false, &[0x8D, 0xF0, 0x7F, 0xAF, 0xF3, 0x7F, 0x80, 0xD0, 0xF7]),
            // In WRAM: INC A, LDA $10, BRA back (the bytes compared first).
            (0x7E_2000, true, true, true, &[0x1A, 0xA5, 0x10, 0x80, 0xFB]),
            (0x7E_2010, false, true, true, &[0x1A, 0x44, 0x7F, 0x00]), // INC A, MVP
        ];
        // On the OBC1's board too.
        let (cpu, obc1) = (cpu(None), cpu(Some(0x3F00_3000)));
        let sa1 = Processor::Sa1 { arithmetic: 0x3F00_6000, dma: 0x3F00_8000 };
        let sa1 = Env { processor: sa1, exit: EXIT, not_found: 0x3F00_7000 };
        let mut emitted = Emitted::default();
        for &(pc, m8, x8, ram, code) in programs {
            for memsel in [false, true] {
                let key = BlockKey { pc, m8, x8, memsel };
                let byte = |a: u32| code.get(a.wrapping_sub(pc) as usize).map(|&value| CodeByte { value, ram });
                let blocks = [
                    (&cpu, decode_block(key, byte), false),
                    (&cpu, decode_block(key, byte), true),
                    (&obc1, decode_block(key, byte), false),
                    (&sa1, decode_sa1_block(key, byte), false),
                ];
                for (env, block, faults) in blocks {
                    assert!(!block.insns.is_empty(), "${pc:06X} compiles");
                    for misalign in 0..32 {
                        let base = 0x4000_0000 + misalign;
                        emit_block(&mut emitted, &block, base, env, |_| faults);
                        let split = split_jumps(base as u64, &emitted.code, |target| target == EXIT as u64);
                        assert!(split.is_empty(), "${pc:06X} at +{misalign} ({:?}): {split:?}", env.processor);
                        // A site, which may become a jump.
                        for &(site, _) in &emitted.sites {
                            let (start, end) = (base + site, base + site + 5);
                            assert!(
                                start / 32 == (end - 1) / 32 && !end.is_multiple_of(32),
                                "${pc:06X} at +{misalign}: the site at {start:X}"
                            );
                        }
                    }
                }
            }
        }
        for misalign in 0..32 {
            let base = 0x4000_0000 + misalign;
            let routines =
                [emit_globals(base).code, emit_call(base, 0x5000_0000, true), emit_pass(base, EXIT, 0x5000_0000)];
            for (i, code) in routines.iter().enumerate() {
                let split = split_jumps(base as u64, code, |target| target == EXIT as u64);
                assert!(split.is_empty(), "routine {i} at +{misalign}: {split:?}");
            }
        }
    }

    /// The most master cycles that any instruction may take, from the slowest memory too, are a
    /// displacement of a byte in its budget check.
    #[test]
    fn every_instruction_s_cycles_fit_its_budget_check() {
        let env = cpu(None);
        let mut emitted = Emitted::default();
        let mut compiled = 0;
        for i in 0..1024 {
            let (op, m8, x8) = (i as u8, i & 0x100 != 0, i & 0x200 != 0);
            let key = BlockKey { pc: 0x00_4000, m8, x8, memsel: true };
            let code = [op, 0x50, 0x50, 0x50];
            let byte = |a: u32| code.get(a.wrapping_sub(key.pc) as usize).map(|&value| CodeByte { value, ram: false });
            let block = decode_block(key, byte);
            // Compiling an instruction checks that its cycles fit.
            emit_block(&mut emitted, &block, 0x4000_0000, &env, |_| false);
            compiled += usize::from(!block.insns.is_empty());
        }
        assert!(compiled > 800, "{compiled} instructions");
    }

    /// Whatever a block leaves in the buffers, the next is compiled in them as in new ones.
    #[test]
    fn kept_buffers_change_no_block() {
        let env = cpu(None);
        let block = |code: &[u8]| {
            let key = BlockKey { pc: 0x80_8000, m8: true, x8: true, memsel: false };
            let byte = |a: u32| code.get(a.wrapping_sub(key.pc) as usize).map(|&value| CodeByte { value, ram: false });
            decode_block(key, byte)
        };
        let blocks = [
            // LDA $1234, STA $4203, LDA $2000,Y (sites, the multiplier's routine), BNE back.
            block(&[0xAD, 0x34, 0x12, 0x8D, 0x03, 0x42, 0xB9, 0x00, 0x20, 0xD0, 0xF5]),
            block(&[0xA5, 0x10, 0x60]), // LDA $10, RTS
            block(&[0xE8, 0x80, 0xFD]), // INX, BRA back
        ];
        let base = 0x4000_0000;
        for first in &blocks {
            for block in &blocks {
                let (mut new, mut kept) = (Emitted::default(), Emitted::default());
                emit_block(&mut new, block, base, &env, |_| false);
                emit_block(&mut kept, first, base, &env, |_| false);
                emit_block(&mut kept, block, base, &env, |_| false);
                assert_eq!(kept.code, new.code);
                assert_eq!((kept.sites, kept.links, kept.starts), (new.sites, new.links, new.starts));
            }
        }
    }
}
