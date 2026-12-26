//! x86-64 code generation (System V ABI).
//!
//! Register assignment while generated code runs:
//!
//! | host  | guest / role                                   |
//! |-------|------------------------------------------------|
//! | r15   | fastmem base (guest address 0)                 |
//! | r14   | `&JitCtx`                                      |
//! | r13   | CPU cycle counter                              |
//! | r12d  | A                                              |
//! | ebx   | X                                              |
//! | ebp   | Y                                              |
//! | esi   | S                                              |
//! | edi   | lazy N/Z: Z = (edi & 0xFF) == 0, N = (edi & 0x180) != 0 |
//! | r8d   | C (0/1)                                        |
//! | r9d   | V (0/1)                                        |
//!
//! Scratch: eax (data), ecx (guest address), edx, r10d, r11. Guest registers are kept
//! zero-extended so 8-bit operations on their low bytes never disturb the upper bits.
//! Guest byte `a` lives at `[r15 + a*2]` (stride 2, see the arena documentation).
//!
//! Generated code calls back into Rust for the accesses that may reach something but memory
//! ([`emit_call`]). Anything else with side effects is left to the interpreter, so the only
//! other ways out of a block are its exits and the global exit routine.
//!
//! No jump (with the compare or test fused with it) crosses or ends at a 32-byte boundary,
//! except jumps to the exit routine (see [`align_jump`]).

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use ok_jit_x64::{Assembler as Asm, align_jump};
use okfc_core::arena::{ATTR_READ, ATTR_WRITE, GUEST_PAGE_SHIFT, GUEST_PAGES};
use okfc_core::cpu::opcodes::{Access, AddrMode, Mnemonic};

use crate::ctx::{ExitReason, off};
use crate::frontend::{BlockEnd, BlockIr, Fill, Insn, MemClass, STATUS_READ_CYCLE, Sum, sum};

macro_rules! asm {
    ($ops:expr ; $($t:tt)*) => {
        dynasm!($ops ; .arch x64 ; $($t)*)
    };
}

/// Host addresses baked into generated code.
#[derive(Debug, Clone, Copy)]
pub struct Env {
    /// Arena page attribute table (32 bytes).
    pub attrs: usize,
    /// Arena page mapping tags (32 × u32).
    pub tags: usize,
    /// PC → entry table for indirect jumps (65536 × 16 bytes).
    pub fast_table: usize,
    /// Global exit routine.
    pub exit: usize,
    /// The routines of [`emit_call`] for `io_access`, `status_access` and `fill_access` in
    /// [`crate::x64`].
    pub io: usize,
    pub status: usize,
    pub fill: usize,
    pub chaining: bool,
}

/// A patchable static exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkSite {
    /// Offset (within the block) of the expected-tag imm32.
    pub tag_imm: usize,
    /// Offset (within the block) of the `jmp rel32` to patch.
    pub jmp: usize,
    pub target: u16,
}

/// Output of [`emit_block`], and the buffers it assembles in. The dispatcher keeps one and
/// passes it to every compilation, which then allocates nothing once the buffers have grown:
/// with buffers of their own, each block took some 20 calls to the allocator, a quarter of
/// the time of a frame that compiled 535 blocks (Super Mario Bros. 3 starting World 1-1).
#[derive(Debug)]
pub struct Emitted {
    pub code: Vec<u8>,
    /// (site offset, thunk offset) pairs, relative to the block start.
    pub sites: Vec<(usize, usize)>,
    pub links: Vec<LinkSite>,
    /// Assembler for address 0: blocks only use relocations relative to the block, and
    /// [`Emitter::jump_to_exit`] encodes the one jump that leaves it, as the assembler cannot
    /// be moved to the block's address.
    ops: Asm,
    cold: Vec<Cold>,
}

impl Default for Emitted {
    fn default() -> Self {
        Self { code: Vec::new(), sites: Vec::new(), links: Vec::new(), ops: Asm::new(), cold: Vec::new() }
    }
}

/// Offsets of the global routines inside their code buffer.
#[derive(Debug)]
pub struct Globals {
    pub code: Vec<u8>,
    pub enter: usize,
    pub exit: usize,
}

/// Emit the entry and exit trampolines.
///
/// `enter(ctx: *mut JitCtx, target: *const u8) -> u32` loads the guest state from the
/// context and jumps to `target`; the exit routine (reached with the reason in eax) stores the
/// guest state back and returns the reason.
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
        ; mov r13, QWORD [BYTE r14 + off::CYCLES]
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
        ; mov edi, ecx
        ; shr edi, 1
        ; and edi, 1
        ; xor edi, 1
        ; mov edx, ecx
        ; and edx, 0x80
        ; shl edx, 1
        ; or edi, edx
        ; jmp rax
    );
    ops.align(16, 0xCC);
    let exit = ops.offset().0;
    asm!(ops
        ; mov DWORD [BYTE r14 + off::REASON], eax
        ; mov DWORD [BYTE r14 + off::A], r12d
        ; mov DWORD [BYTE r14 + off::X], ebx
        ; mov DWORD [BYTE r14 + off::Y], ebp
        ; mov DWORD [BYTE r14 + off::S], esi
    );
    emit_materialize_p(&mut ops, base, false);
    asm!(ops
        ; mov DWORD [BYTE r14 + off::P], ecx
        ; mov QWORD [BYTE r14 + off::CYCLES], r13
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
        ; ret
    );
    Globals { code: ops.finalize(), enter, exit }
}

/// What `io_access` and `fill_access` in [`crate::x64`] are to do: write the value.
pub const IO_WRITE: u32 = 1;
/// The mode is an indexed one, which makes a dummy read first if it writes or crosses a page.
pub const IO_INDEXED: u32 = 2;
/// The bits that hold the high byte of the instruction's operand: the last value on the bus, and
/// the page of the dummy read.
pub const IO_PAGE: u32 = 0xFF00;
/// For `fill_access`: the loop counts up, its branch crosses a page ([`Fill::crosses`]), and the
/// place of the register that it counts in, as it is at the write.
pub const FILL_UP: u32 = 4;
pub const FILL_CROSSES: u32 = 8;
pub const FILL_COUNT: u32 = 16;

/// Emit at host address `base` a routine that compiled code calls for an access that `helper`
/// makes, with the address in ecx, the value to write in eax and what to do in edx:
/// `helper(ctx, addr, value, how) -> eax`, the value read or written. With `ends`, the access
/// ends its block: the cycle counter goes there and back through the context, from which the
/// fastmem base comes back too, as the access may switch banks. Without, the block has put the
/// access's cycle there, and keeps its own. The routine keeps the guest's registers, but not the
/// scratch ones. Block code runs with rsp 16-byte aligned, which the call here, the four pushes
/// and the 8 bytes after them keep for the helper.
pub fn emit_call(base: usize, helper: usize, ends: bool) -> Vec<u8> {
    let mut ops = Asm::new();
    if ends {
        asm!(ops ; mov QWORD [BYTE r14 + off::CYCLES], r13);
    }
    asm!(ops
        ; push rsi
        ; push rdi
        ; push r8
        ; push r9
        ; sub rsp, 8
        ; mov esi, ecx
        ; mov ecx, edx
        ; mov edx, eax
        ; mov rdi, r14
        ; mov rax, QWORD helper as i64
    );
    align_jump(&mut ops, base, 2);
    asm!(ops
        ; call rax
        ; add rsp, 8
        ; pop r9
        ; pop r8
        ; pop rdi
        ; pop rsi
    );
    if ends {
        asm!(ops
            ; mov r13, QWORD [BYTE r14 + off::CYCLES]
            ; mov r15, QWORD [BYTE r14 + off::FASTMEM]
        );
    }
    align_jump(&mut ops, base, 1);
    asm!(ops ; ret);
    ops.finalize()
}

/// Rebuild the 6502 status byte into ecx (clobbers edx). I and D come from `ctx.p`. `base` is
/// the host address of `ops`.
fn emit_materialize_p(ops: &mut Asm, base: usize, brk: bool) {
    let fixed = if brk { 0x30 } else { 0x20 };
    asm!(ops
        ; mov ecx, DWORD [BYTE r14 + off::P]
        ; and ecx, 0x0C
        ; or ecx, fixed
        ; or ecx, r8d
        ; mov edx, r9d
        ; shl edx, 6
        ; or ecx, edx
    );
    align_jump(ops, base, 9);
    asm!(ops
        ; test dil, dil
        ; jnz >nonzero
        ; or ecx, 0x02
        ; nonzero:
    );
    align_jump(ops, base, 12);
    asm!(ops
        ; test edi, 0x180
        ; jz >positive
        ; or ecx, 0x80
        ; positive:
    );
}

/// Where an operand lives after address computation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loc {
    /// Static internal-RAM address.
    Static(u16),
    /// Address in ecx.
    Reg,
}

/// Where the value of the last bus cycle can be found after an instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusVal {
    /// A constant (an instruction byte).
    Static(u8),
    /// In eax.
    Eax,
    /// The byte at this guest address (a dummy read of code; always readable).
    Mem(u16),
    /// In the context already.
    Context,
}

#[derive(Debug)]
enum Cold {
    Thunk {
        label: DynamicLabel,
        end: DynamicLabel,
        site: usize,
        store: bool,
        pc: u16,
        insns: u32,
        cycles: u32,
    },
    Exit {
        label: DynamicLabel,
        reason: ExitReason,
        pc: u16,
        insns: u32,
        cycles: u32,
    },
    /// A read of $2002 that the bus does, whose cycle is in rax.
    Status {
        label: DynamicLabel,
        end: DynamicLabel,
        addr: u16,
        pc: u16,
    },
}

struct Emitter<'a> {
    ops: &'a mut Asm,
    /// Host address of the block.
    base: usize,
    env: &'a Env,
    cold: &'a mut Vec<Cold>,
    sites: &'a mut Vec<(usize, usize)>,
    links: &'a mut Vec<LinkSite>,
    first_link_id: u32,
    /// Static cycles of the instructions emitted so far, which the cycle counter does not have
    /// yet.
    cycles: u32,
    /// Last bus value after the most recent instruction.
    bus: BusVal,
}

/// Compile a block for execution at host address `base` into `out`, replacing what it held.
///
/// `first_link_id` is the dispatcher's id for the block's first static exit; later exits get
/// consecutive ids.
pub fn emit_block(out: &mut Emitted, ir: &BlockIr, base: usize, env: &Env, first_link_id: u32) {
    let Emitted { code, sites, links, ops, cold } = out;
    sites.clear();
    links.clear();
    let mut e = Emitter { ops, base, env, cold, sites, links, first_link_id, cycles: 0, bus: BusVal::Static(0) };
    e.prologue(ir);
    for (i, insn) in ir.insns.iter().enumerate() {
        e.insn(insn, i as u32, ir.fill);
        // The call for an access has put its instruction's cycles into the counter.
        e.cycles = if insn.mem == MemClass::Io { 0 } else { e.cycles + u32::from(insn.d.info.cycles) };
    }
    e.epilogue(ir);
    e.emit_cold();
    e.ops.finish(code);
}

impl Emitter<'_> {
    fn new_cold_exit(&mut self, reason: ExitReason, pc: u16, insns: u32, cycles: u32) -> DynamicLabel {
        let label = self.ops.new_dynamic_label();
        self.cold.push(Cold::Exit { label, reason, pc, insns, cycles });
        label
    }

    /// Self-modification guard and cycle budget check.
    fn prologue(&mut self, ir: &BlockIr) {
        let pc = ir.key.pc;
        if ir.self_check {
            let smc = self.new_cold_exit(ExitReason::SelfModified, pc, 0, 0);
            for (chunk_index, chunk) in ir.bytes.chunks(4).enumerate() {
                let addr = i32::from(pc) + (chunk_index * 4) as i32;
                if chunk.len() == 4 {
                    // Guest bytes sit at even host offsets; the odd bytes are always zero.
                    let expected = chunk.iter().enumerate().fold(0u64, |acc, (i, &b)| acc | (u64::from(b) << (16 * i)));
                    asm!(self.ops ; mov r11, QWORD expected as i64);
                    self.align_jump(13);
                    asm!(self.ops
                        ; cmp QWORD [r15 + addr * 2], r11
                        ; jne =>smc
                    );
                } else {
                    for (i, &b) in chunk.iter().enumerate() {
                        let a = addr + i as i32;
                        self.align_jump(14);
                        asm!(self.ops
                            ; cmp BYTE [r15 + a * 2], b as i8
                            ; jne =>smc
                        );
                    }
                }
            }
        }
        let budget = self.new_cold_exit(ExitReason::Budget, pc, 0, 0);
        self.cycles_after(ir.max_cycles);
        self.align_jump(10);
        asm!(self.ops
            ; cmp rax, QWORD [BYTE r14 + off::DEADLINE]
            ; jae =>budget
        );
    }

    /// The cycle counter `cycles` after its value into rax.
    fn cycles_after(&mut self, cycles: u32) {
        match i8::try_from(cycles) {
            Ok(cycles) => asm!(self.ops ; lea rax, [BYTE r13 + cycles]),
            Err(_) => asm!(self.ops ; lea rax, [r13 + cycles as i32]),
        }
    }

    /// See [`align_jump`].
    fn align_jump(&mut self, len: usize) {
        align_jump(self.ops, self.base, len);
    }

    // ------------------------------------------------------------------ memory access

    /// Compute the operand address. With `penalty`, r10 receives the page-cross flag (0/1),
    /// to be added to the cycle counter *after* the access (so a faulting access can be
    /// re-executed from the start of the instruction).
    fn address(&mut self, insn: &Insn, penalty: bool) -> (Loc, bool) {
        let d = &insn.d;
        match d.info.mode {
            AddrMode::Zp => (Loc::Static(u16::from(d.op8())), false),
            AddrMode::Zpx => {
                asm!(self.ops ; lea ecx, [rbx + i32::from(d.op8())] ; movzx ecx, cl);
                (Loc::Reg, false)
            }
            AddrMode::Zpy => {
                asm!(self.ops ; lea ecx, [rbp + i32::from(d.op8())] ; movzx ecx, cl);
                (Loc::Reg, false)
            }
            AddrMode::Abs => {
                let a = d.op16();
                if insn.mem == MemClass::Ram {
                    (Loc::Static(a), false)
                } else {
                    asm!(self.ops ; mov ecx, i32::from(a));
                    (Loc::Reg, false)
                }
            }
            AddrMode::Abx | AddrMode::Aby => {
                let base = i32::from(d.op16());
                let low = base & 0xFF;
                let pen = penalty && low != 0;
                if d.info.mode == AddrMode::Abx {
                    asm!(self.ops ; lea ecx, [rbx + base] ; movzx ecx, cx);
                    if pen {
                        asm!(self.ops ; lea r10d, [rbx + low] ; shr r10d, 8);
                    }
                } else {
                    asm!(self.ops ; lea ecx, [rbp + base] ; movzx ecx, cx);
                    if pen {
                        asm!(self.ops ; lea r10d, [rbp + low] ; shr r10d, 8);
                    }
                }
                (Loc::Reg, pen)
            }
            AddrMode::Izx => {
                asm!(self.ops
                    ; lea edx, [rbx + i32::from(d.op8())]
                    ; movzx edx, dl
                    ; movzx ecx, BYTE [r15 + rdx * 2]
                    ; inc dl
                    ; movzx edx, BYTE [r15 + rdx * 2]
                    ; shl edx, 8
                    ; or ecx, edx
                );
                (Loc::Reg, false)
            }
            AddrMode::Izy => {
                let zp = i32::from(d.op8());
                let zp1 = i32::from(d.op8().wrapping_add(1));
                asm!(self.ops
                    ; movzx ecx, BYTE [r15 + zp * 2]
                    ; movzx edx, BYTE [r15 + zp1 * 2]
                    ; shl edx, 8
                    ; or ecx, edx
                );
                if penalty {
                    asm!(self.ops ; movzx r10d, cl ; add r10d, ebp ; shr r10d, 8);
                }
                asm!(self.ops ; add ecx, ebp ; movzx ecx, cx);
                (Loc::Reg, penalty)
            }
            mode => unreachable!("no data address for {mode:?}"),
        }
    }

    /// A backpatchable 5-byte fastmem access (`movzx eax, [r15+rcx*2]` or `mov [..], al`).
    fn site(&mut self, store: bool, insn: &Insn, insns: u32, cycles: u32) {
        let label = self.ops.new_dynamic_label();
        let end = self.ops.new_dynamic_label();
        let start = self.ops.offset().0;
        if store {
            asm!(self.ops ; mov BYTE [r15 + rcx * 2], al ; nop);
        } else {
            asm!(self.ops ; movzx eax, BYTE [r15 + rcx * 2]);
        }
        debug_assert_eq!(self.ops.offset().0 - start, 5, "fastmem sites must be exactly 5 bytes");
        asm!(self.ops ; =>end);
        self.cold.push(Cold::Thunk { label, end, site: start, store, pc: insn.pc(), insns, cycles });
    }

    /// Load the value of a read of $2002 into eax: the one that `status_access` in
    /// [`crate::x64`] put in the context, if the read comes before the flags may change.
    /// Otherwise call it to have the bus read it.
    fn status_read(&mut self, insn: &Insn, cycles: u32) {
        let (late, end) = (self.ops.new_dynamic_label(), self.ops.new_dynamic_label());
        self.cold.push(Cold::Status { label: late, end, addr: insn.d.op16(), pc: insn.pc() });
        self.cycles_after(cycles + STATUS_READ_CYCLE as u32);
        self.align_jump(10);
        asm!(self.ops
            ; cmp rax, QWORD [BYTE r14 + off::STATUS_UNTIL]
            ; jae =>late
            ; mov eax, DWORD [BYTE r14 + off::STATUS_VALUE]
            ; =>end
        );
    }

    /// Have the bus do the access of `insn` ([`MemClass::Io`]), with its address in ecx and the
    /// value to write in eax, where the value read comes back. The cycle counter is then where
    /// the instruction ends. If that is the write of a loop that fills VRAM, it is that of the last
    /// iteration that the bus did, up to which the loop's counts are made here.
    fn io_access(&mut self, insn: &Insn, cycles: u32, fill: Option<Fill>) {
        let d = &insn.d;
        // The access, or the dummy read before it, follows the three fetches of the instruction.
        self.add_cycles(cycles + u32::from(d.size()));
        let mut how = u32::from(d.op16()) & IO_PAGE;
        if d.info.access == Access::Write {
            how |= IO_WRITE;
        }
        if d.info.mode != AddrMode::Abs {
            how |= IO_INDEXED;
        }
        let Some(fill) = fill else {
            asm!(self.ops ; mov edx, how as i32);
            return self.call(self.env.io);
        };
        let up = matches!(fill.count, Mnemonic::INX | Mnemonic::INY);
        let x = matches!(fill.count, Mnemonic::INX | Mnemonic::DEX);
        how |= if up { FILL_UP } else { 0 } | if fill.crosses { FILL_CROSSES } else { 0 };
        if x {
            asm!(self.ops ; mov edx, ebx);
        } else {
            asm!(self.ops ; mov edx, ebp);
        }
        asm!(self.ops ; shl edx, FILL_COUNT as i8 ; or edx, how as i32);
        self.call(self.env.fill);
        match (x, up) {
            (true, true) => asm!(self.ops ; add bl, al),
            (true, false) => asm!(self.ops ; sub bl, al),
            (false, true) => asm!(self.ops ; add bpl, al),
            (false, false) => asm!(self.ops ; sub bpl, al),
        }
        // An interrupt may come before the loop counts again, and push N and Z as its last count left
        // them, if it has counted.
        asm!(self.ops ; test eax, eax);
        if x {
            asm!(self.ops ; cmovnz edi, ebx);
        } else {
            asm!(self.ops ; cmovnz edi, ebp);
        }
    }

    /// `call rel32` of a routine of [`emit_call`], encoded here as the jump in
    /// [`Emitter::jump_to_exit`] is.
    fn call(&mut self, routine: usize) {
        self.align_jump(5);
        let next = self.base + self.ops.offset().0 + 5;
        let rel = i32::try_from(routine as i64 - next as i64).expect("routine within 2 GiB of the block");
        self.ops.push(0xE8);
        self.ops.extend(rel.to_le_bytes());
    }

    /// Load the operand into eax.
    fn load(&mut self, loc: Loc, insn: &Insn, insns: u32, cycles: u32) {
        match (loc, insn.mem) {
            (Loc::Static(a), _) => asm!(self.ops ; movzx eax, BYTE [r15 + i32::from(a) * 2]),
            (Loc::Reg, MemClass::Ram) => asm!(self.ops ; movzx eax, BYTE [r15 + rcx * 2]),
            (Loc::Reg, _) => self.site(false, insn, insns, cycles),
        }
    }

    /// Store al to the operand.
    fn store(&mut self, loc: Loc, insn: &Insn, insns: u32, cycles: u32) {
        match (loc, insn.mem) {
            (Loc::Static(a), _) => asm!(self.ops ; mov BYTE [r15 + i32::from(a) * 2], al),
            (Loc::Reg, MemClass::Ram) => asm!(self.ops ; mov BYTE [r15 + rcx * 2], al),
            (Loc::Reg, _) => self.site(true, insn, insns, cycles),
        }
    }

    fn push_reg8_cl(&mut self) {
        asm!(self.ops ; mov BYTE [r15 + rsi * 2 + 0x200], cl ; dec sil);
    }

    // ------------------------------------------------------------------ instructions

    fn insn(&mut self, insn: &Insn, index: u32, fill: Option<Fill>) {
        let d = &insn.d;
        let m = d.info.mnemonic;
        let cycles = self.cycles;
        match d.info.access {
            Access::Read => {
                if d.info.mode == AddrMode::Imm {
                    asm!(self.ops ; mov eax, i32::from(d.op8()));
                } else if insn.mem == MemClass::Status {
                    self.status_read(insn, cycles);
                } else if insn.mem == MemClass::Io {
                    self.address(insn, false);
                    self.io_access(insn, cycles, None);
                } else {
                    let (loc, pen) = self.address(insn, d.info.page_penalty);
                    self.load(loc, insn, index, cycles);
                    if pen {
                        asm!(self.ops ; add r13, r10);
                    }
                }
                self.read_op(m);
                self.bus = match insn.mem {
                    MemClass::Io => BusVal::Context,
                    _ if d.info.mode == AddrMode::Imm => BusVal::Static(d.op8()),
                    _ => BusVal::Eax,
                };
            }
            Access::Write => {
                let (loc, _) = self.address(insn, false);
                match m {
                    Mnemonic::STA => asm!(self.ops ; mov eax, r12d),
                    Mnemonic::STX => asm!(self.ops ; mov eax, ebx),
                    Mnemonic::STY => asm!(self.ops ; mov eax, ebp),
                    Mnemonic::SAX => asm!(self.ops ; mov eax, r12d ; and eax, ebx),
                    _ => unreachable!("{m:?} is not compiled"),
                }
                if insn.mem == MemClass::Io {
                    self.io_access(insn, cycles, fill);
                    self.bus = BusVal::Context;
                } else {
                    self.store(loc, insn, index, cycles);
                    self.bus = BusVal::Eax;
                }
            }
            Access::Rmw if d.info.mode == AddrMode::Acc => {
                self.rmw_acc(m);
                self.bus = BusVal::Mem(insn.next_pc());
            }
            Access::Rmw => {
                let (loc, _) = self.address(insn, false);
                self.load(loc, insn, index, cycles);
                asm!(self.ops ; mov edx, eax);
                match m {
                    Mnemonic::ASL | Mnemonic::SLO => asm!(self.ops ; shl dl, 1 ; setc r10b),
                    Mnemonic::LSR | Mnemonic::SRE => asm!(self.ops ; shr dl, 1 ; setc r10b),
                    Mnemonic::ROL | Mnemonic::RLA => asm!(self.ops ; bt r8d, 0 ; rcl dl, 1 ; setc r10b),
                    Mnemonic::ROR | Mnemonic::RRA => asm!(self.ops ; bt r8d, 0 ; rcr dl, 1 ; setc r10b),
                    Mnemonic::INC | Mnemonic::ISB => asm!(self.ops ; inc dl),
                    Mnemonic::DEC | Mnemonic::DCP => asm!(self.ops ; dec dl),
                    _ => unreachable!(),
                }
                asm!(self.ops ; mov eax, edx);
                self.store(loc, insn, index, cycles);
                // Guest state is only updated after the store, so a faulting store can be
                // re-executed by the interpreter.
                match m {
                    Mnemonic::ASL | Mnemonic::LSR | Mnemonic::ROL | Mnemonic::ROR => {
                        asm!(self.ops ; movzx r8d, r10b ; movzx edi, al)
                    }
                    Mnemonic::INC | Mnemonic::DEC => asm!(self.ops ; movzx edi, al),
                    Mnemonic::SLO => asm!(self.ops ; movzx r8d, r10b ; or r12b, al ; movzx edi, r12b),
                    Mnemonic::RLA => asm!(self.ops ; movzx r8d, r10b ; and r12b, al ; movzx edi, r12b),
                    Mnemonic::SRE => asm!(self.ops ; movzx r8d, r10b ; xor r12b, al ; movzx edi, r12b),
                    Mnemonic::RRA => {
                        asm!(self.ops ; movzx r8d, r10b);
                        self.adc_al();
                    }
                    Mnemonic::DCP => asm!(self.ops ; mov edx, r12d ; sub dl, al ; setnc r8b ; movzx edi, dl),
                    Mnemonic::ISB => self.sbc_al(),
                    _ => unreachable!(),
                }
                self.bus = BusVal::Eax;
            }
            Access::None => self.other(insn, index, cycles),
        }
    }

    fn adc_al(&mut self) {
        asm!(self.ops ; bt r8d, 0 ; adc r12b, al ; setc r8b ; seto r9b ; movzx edi, r12b);
    }

    fn sbc_al(&mut self) {
        asm!(self.ops ; bt r8d, 0 ; cmc ; sbb r12b, al ; setnc r8b ; seto r9b ; movzx edi, r12b);
    }

    /// Read-class operation on the operand in eax.
    fn read_op(&mut self, m: Mnemonic) {
        use Mnemonic::*;
        match m {
            LDA => asm!(self.ops ; mov r12d, eax ; mov edi, eax),
            LDX => asm!(self.ops ; mov ebx, eax ; mov edi, eax),
            LDY => asm!(self.ops ; mov ebp, eax ; mov edi, eax),
            LAX => asm!(self.ops ; mov r12d, eax ; mov ebx, eax ; mov edi, eax),
            AND => asm!(self.ops ; and r12d, eax ; mov edi, r12d),
            ORA => asm!(self.ops ; or r12d, eax ; mov edi, r12d),
            EOR => asm!(self.ops ; xor r12d, eax ; mov edi, r12d),
            ADC => self.adc_al(),
            SBC => self.sbc_al(),
            CMP => asm!(self.ops ; mov edx, r12d ; sub dl, al ; setnc r8b ; movzx edi, dl),
            CPX => asm!(self.ops ; mov edx, ebx ; sub dl, al ; setnc r8b ; movzx edi, dl),
            CPY => asm!(self.ops ; mov edx, ebp ; sub dl, al ; setnc r8b ; movzx edi, dl),
            BIT => asm!(self.ops
                ; mov edx, eax
                ; and edx, r12d
                ; mov ecx, eax
                ; and ecx, 0x80
                ; shl ecx, 1
                ; or edx, ecx
                ; mov edi, edx
                ; mov r9d, eax
                ; shr r9d, 6
                ; and r9d, 1
            ),
            NOP => {}
            LAS => {
                asm!(self.ops ; mov edx, eax ; and edx, esi ; mov r12d, edx ; mov ebx, edx ; mov esi, edx ; mov edi, edx)
            }
            ANC => asm!(self.ops ; and r12d, eax ; mov edi, r12d ; mov r8d, r12d ; shr r8d, 7),
            ALR => asm!(self.ops ; and r12b, al ; shr r12b, 1 ; setc r8b ; movzx edi, r12b),
            ARR => asm!(self.ops
                ; and r12b, al
                ; bt r8d, 0
                ; rcr r12b, 1
                ; movzx edi, r12b
                ; mov r8d, r12d
                ; shr r8d, 6
                ; and r8d, 1
                ; mov r9d, r12d
                ; shr r9d, 5
                ; xor r9d, r8d
                ; and r9d, 1
            ),
            AXS => asm!(self.ops
                ; mov edx, r12d
                ; and edx, ebx
                ; sub dl, al
                ; setnc r8b
                ; movzx ebx, dl
                ; mov edi, ebx
            ),
            _ => unreachable!("{m:?} is not a compiled read instruction"),
        }
    }

    fn rmw_acc(&mut self, m: Mnemonic) {
        use Mnemonic::*;
        match m {
            ASL => asm!(self.ops ; shl r12b, 1 ; setc r8b ; movzx edi, r12b),
            LSR => asm!(self.ops ; shr r12b, 1 ; setc r8b ; movzx edi, r12b),
            ROL => asm!(self.ops ; bt r8d, 0 ; rcl r12b, 1 ; setc r8b ; movzx edi, r12b),
            ROR => asm!(self.ops ; bt r8d, 0 ; rcr r12b, 1 ; setc r8b ; movzx edi, r12b),
            _ => unreachable!("{m:?} has no accumulator form"),
        }
    }

    fn other(&mut self, insn: &Insn, index: u32, cycles: u32) {
        use Mnemonic::*;
        let d = &insn.d;
        // Default for implied instructions: the dummy read of the next byte.
        self.bus = BusVal::Mem(insn.next_pc());
        match d.info.mnemonic {
            TAX => asm!(self.ops ; mov ebx, r12d ; mov edi, ebx),
            TAY => asm!(self.ops ; mov ebp, r12d ; mov edi, ebp),
            TXA => asm!(self.ops ; mov r12d, ebx ; mov edi, r12d),
            TYA => asm!(self.ops ; mov r12d, ebp ; mov edi, r12d),
            TSX => asm!(self.ops ; mov ebx, esi ; mov edi, ebx),
            TXS => asm!(self.ops ; mov esi, ebx),
            INX => asm!(self.ops ; inc bl ; movzx edi, bl),
            INY => asm!(self.ops ; inc bpl ; movzx edi, bpl),
            DEX => asm!(self.ops ; dec bl ; movzx edi, bl),
            DEY => asm!(self.ops ; dec bpl ; movzx edi, bpl),
            CLC => asm!(self.ops ; xor r8d, r8d),
            SEC => asm!(self.ops ; mov r8d, 1),
            CLV => asm!(self.ops ; xor r9d, r9d),
            CLD => asm!(self.ops ; and DWORD [BYTE r14 + off::P], !0x08),
            SED => asm!(self.ops ; or DWORD [BYTE r14 + off::P], 0x08),
            NOP => {}
            PHA => {
                asm!(self.ops ; mov BYTE [r15 + rsi * 2 + 0x200], r12b ; dec sil ; mov eax, r12d);
                self.bus = BusVal::Eax;
            }
            PHP => {
                emit_materialize_p(self.ops, self.base, true);
                self.push_reg8_cl();
                asm!(self.ops ; mov eax, ecx);
                self.bus = BusVal::Eax;
            }
            PLA => {
                asm!(self.ops
                    ; inc sil
                    ; movzx eax, BYTE [r15 + rsi * 2 + 0x200]
                    ; mov r12d, eax
                    ; mov edi, eax
                );
                self.bus = BusVal::Eax;
            }
            JSR => {
                let ret = d.pc.wrapping_add(2);
                asm!(self.ops
                    ; mov BYTE [r15 + rsi * 2 + 0x200], (ret >> 8) as i8
                    ; dec sil
                    ; mov BYTE [r15 + rsi * 2 + 0x200], ret as i8
                    ; dec sil
                );
                self.bus = BusVal::Static((d.op16() >> 8) as u8);
            }
            RTS => {
                // Peek the return address first: RTS ends with a dummy read of it, which must
                // be left to the interpreter if it is not plain memory.
                let interp = self.new_cold_exit(ExitReason::Interpret, d.pc, index, cycles);
                let attrs = self.env.attrs as i64;
                asm!(self.ops
                    ; lea edx, [rsi + 1]
                    ; movzx edx, dl
                    ; movzx ecx, BYTE [r15 + rdx * 2 + 0x200]
                    ; lea edx, [rsi + 2]
                    ; movzx edx, dl
                    ; movzx edx, BYTE [r15 + rdx * 2 + 0x200]
                    ; shl edx, 8
                    ; or ecx, edx
                    ; mov edx, ecx
                    ; shr edx, GUEST_PAGE_SHIFT as i8
                    ; mov r11, QWORD attrs
                );
                self.align_jump(11);
                asm!(self.ops
                    ; test BYTE [r11 + rdx], ATTR_READ as i8
                    ; jz =>interp
                    ; movzx eax, BYTE [r15 + rcx * 2]
                    ; add sil, 2
                    ; inc ecx
                    ; movzx ecx, cx
                );
                self.bus = BusVal::Eax;
            }
            JMP if d.info.mode == AddrMode::Ind || insn.mem == MemClass::Operand => {
                // Where the target's low and high bytes are.
                let (p, p2) = if insn.mem == MemClass::Operand {
                    (d.pc.wrapping_add(1), d.pc.wrapping_add(2))
                } else {
                    let p = d.op16();
                    (p, (p & 0xFF00) | (p.wrapping_add(1) & 0x00FF))
                };
                if insn.mem != MemClass::Fastmem {
                    asm!(self.ops
                        ; movzx ecx, BYTE [r15 + i32::from(p) * 2]
                        ; movzx eax, BYTE [r15 + i32::from(p2) * 2]
                        ; mov edx, eax
                        ; shl edx, 8
                        ; or ecx, edx
                    );
                } else {
                    asm!(self.ops ; mov ecx, i32::from(p));
                    self.site(false, insn, index, cycles);
                    asm!(self.ops ; mov r10d, eax ; mov ecx, i32::from(p2));
                    self.site(false, insn, index, cycles);
                    asm!(self.ops ; mov ecx, eax ; shl ecx, 8 ; or ecx, r10d);
                }
                // The last cycle reads the target's high byte, left in eax.
                self.bus = BusVal::Eax;
            }
            JMP => self.bus = BusVal::Static((d.op16() >> 8) as u8),
            // Branches are emitted by the block epilogue.
            BPL | BMI | BVC | BVS | BCC | BCS | BNE | BEQ => {}
            m => unreachable!("{m:?} is not compiled"),
        }
    }

    // ------------------------------------------------------------------ exits

    fn add_cycles(&mut self, cycles: u32) {
        match i8::try_from(cycles) {
            Ok(0) => {}
            Ok(cycles) => asm!(self.ops ; add r13, BYTE cycles),
            Err(_) => asm!(self.ops ; add r13, cycles as i32),
        }
    }

    /// Leave for the dispatcher: `mov dword [r14 + offset], value` for each of `fields`, `mov eax,
    /// reason` and `jmp rel32` to the exit routine. They are encoded here because the assembler
    /// does not know the block's address (see [`Emitted::ops`]), and in one piece because every
    /// block has some four of them, few of which ever run: one instruction at a time, they took 6%
    /// of the instructions of a frame that compiles 524 blocks.
    fn leave<const N: usize>(&mut self, reason: ExitReason, fields: [(i8, u32); N]) {
        const { assert!(N <= 3) };
        const MOV: usize = 8;
        let (mut code, len) = ([0; 3 * MOV + 10], N * MOV + 10);
        for (mov, (offset, value)) in code.chunks_exact_mut(MOV).zip(fields) {
            mov[..4].copy_from_slice(&[0x41, 0xC7, 0x46, offset as u8]);
            mov[4..].copy_from_slice(&value.to_le_bytes());
        }
        let next = self.base + self.ops.offset().0 + len;
        let rel = i32::try_from(self.env.exit as i64 - next as i64).expect("exit routine within 2 GiB of the block");
        let end = &mut code[N * MOV..len];
        end[0] = 0xB8;
        end[1..5].copy_from_slice(&(reason as u32).to_le_bytes());
        end[5] = 0xE9;
        end[6..].copy_from_slice(&rel.to_le_bytes());
        self.ops.extend(&code[..len]);
    }

    /// Store the last bus value into the context.
    fn store_bus(&mut self, bus: BusVal) {
        match bus {
            BusVal::Static(v) => asm!(self.ops ; mov DWORD [BYTE r14 + off::OPEN_BUS], i32::from(v)),
            BusVal::Eax => asm!(self.ops ; mov DWORD [BYTE r14 + off::OPEN_BUS], eax),
            BusVal::Mem(a) => asm!(self.ops
                ; movzx eax, BYTE [r15 + i32::from(a) * 2]
                ; mov DWORD [BYTE r14 + off::OPEN_BUS], eax
            ),
            BusVal::Context => {}
        }
    }

    fn exit(&mut self, reason: ExitReason, pc: u16, insns: u32, cycles: u32) {
        self.add_cycles(cycles);
        self.leave(reason, [(off::EXIT_PC, pc.into()), (off::EXIT_INSNS, insns)]);
    }

    /// Static exit with a patchable link, guarded by the target page's mapping tag.
    fn exit_static(&mut self, target: u16, insns: u32, cycles: u32) {
        self.add_cycles(cycles);
        let id = self.first_link_id + self.links.len() as u32;
        if self.env.chaining {
            const _: () = assert!(4 * GUEST_PAGES <= 0x80, "a page's tag, out of a byte's reach");
            let page = (target >> GUEST_PAGE_SHIFT) as u8;
            // mov r11, imm64 (tag table)
            self.ops.extend([0x49, 0xBB]);
            self.ops.extend((self.env.tags as u64).to_le_bytes());
            // The compare and both jumps in one chunk.
            self.align_jump(19);
            let cmp = self.ops.offset().0;
            self.links.push(LinkSite { tag_imm: cmp + 4, jmp: cmp + 14, target });
            #[rustfmt::skip]
            self.ops.extend(&[
                // cmp dword [r11 + page*4], imm32 (expected tag, patched when linking)
                0x41, 0x81, 0x7B, page * 4, 0xFF, 0xFF, 0xFF, 0xFF,
                // jne +5 (skip the link jump)
                0x0F, 0x85, 0x05, 0x00, 0x00, 0x00,
                // jmp rel32 → target block (initially +0: fall into the unlinked exit)
                0xE9, 0x00, 0x00, 0x00, 0x00,
            ]);
        }
        let fields = [(off::EXIT_PC, target.into()), (off::EXIT_INSNS, insns), (off::EXIT_ID, id)];
        self.leave(ExitReason::Link, fields);
    }

    /// Exit of a loop that waits for an interrupt ([`BlockIr::waits`]) at the end of an iteration,
    /// back at its start: pass the time of all the further ones that end before the next event,
    /// count what they count, add up what they add up, and leave the one that the event comes in to
    /// the interpreter.
    fn exit_waiting(&mut self, ir: &BlockIr, cycles: u32) {
        self.add_cycles(cycles);
        // The event comes at the end of cycle `deadline - 1`, and this iteration ended no later, as
        // the block was entered with that much time. If the time left takes more than 32 bits, the
        // low ones are less.
        asm!(self.ops
            ; mov eax, DWORD [BYTE r14 + off::DEADLINE]
            ; sub eax, r13d
            ; dec eax
            ; mov ecx, cycles as i32
            ; xor edx, edx
            ; div ecx
            ; mov DWORD [BYTE r14 + off::EXIT_ID], eax
            ; imul ecx, eax
            ; mov DWORD [BYTE r14 + off::SKIPPED], ecx
            ; add r13, rcx
        );
        // N and Z may be those of a counter, and stay: the interpreter goes on with the loop's first
        // instruction, and each but the jump sets them, or a CLC in loops with a sum, which has them.
        for (counter, step) in ir.insns.iter().filter_map(Insn::counter) {
            let at = i32::from(counter) * 2;
            if step > 0 {
                asm!(self.ops ; add BYTE [r15 + at], al);
            } else {
                asm!(self.ops ; sub BYTE [r15 + at], al);
            }
        }
        if let Some(sum) = sum(&ir.insns) {
            self.skip_sum(sum);
        }
        let fields = [(off::EXIT_PC, ir.key.pc.into()), (off::EXIT_INSNS, ir.insns.len() as u32)];
        self.leave(ExitReason::Waited, fields);
    }

    /// Add up what a loop does ([`Sum`]) in eax further iterations, after one that ran, and leave A
    /// and the flags as the last of them does. The counters have passed them already.
    fn skip_sum(&mut self, Sum { at, term, chained }: Sum) {
        let (at, term) = (i32::from(at) * 2, i32::from(term) * 2);
        if chained {
            // Taking each addition's carry into the next one is arithmetic modulo 255: from the second
            // further iteration on, A, C and V are what they were 255 iterations before. So do no
            // more than two and the remainder of the others; edx counts one less. The remainder
            // has the sign of eax: -2 for no iteration, and -1 for one.
            let again = self.ops.new_dynamic_label();
            asm!(self.ops ; sub eax, 2 ; cdq ; mov ecx, 255 ; idiv ecx);
            self.align_jump(8);
            asm!(self.ops
                ; inc edx
                ; jl >none
                ; movzx eax, BYTE [r15 + term]
                ; bt r8d, 0
                ; =>again
                ; adc r12b, al
                ; seto r9b
            );
            self.align_jump(8);
            asm!(self.ops
                ; dec edx
                ; jge =>again
                ; setc r8b
                ; none:
            );
        } else {
            // The last addition is of the term to what the sum is without it.
            asm!(self.ops
                ; movzx ecx, BYTE [r15 + term]
                ; imul eax, ecx
                ; add al, BYTE [r15 + at]
                ; movzx r12d, al
                ; sub al, cl
                ; add al, cl
                ; setc r8b
                ; seto r9b
            );
        }
        asm!(self.ops ; mov BYTE [r15 + at], r12b ; mov edi, r12d);
    }

    /// Indirect exit; the target PC is in ecx.
    fn exit_indirect(&mut self, insns: u32, cycles: u32) {
        self.add_cycles(cycles);
        if self.env.chaining {
            let table = self.env.fast_table as i64;
            let tags = self.env.tags as i64;
            asm!(self.ops
                ; mov r11, QWORD table
                ; mov eax, ecx
                ; shl eax, 4
                ; mov rdx, QWORD [r11 + rax]
                ; mov r10d, DWORD [r11 + rax + 8]
            );
            self.align_jump(9);
            asm!(self.ops
                ; test rdx, rdx
                ; jz >miss
                ; mov eax, ecx
                ; shr eax, GUEST_PAGE_SHIFT as i8
                ; mov r11, QWORD tags
            );
            // The compare and both jumps in one chunk.
            self.align_jump(12);
            asm!(self.ops
                ; cmp r10d, DWORD [r11 + rax * 4]
                ; jne >miss
                ; jmp rdx
                ; miss:
            );
        }
        asm!(self.ops ; mov DWORD [BYTE r14 + off::EXIT_PC], ecx);
        self.leave(ExitReason::Lookup, [(off::EXIT_INSNS, insns)]);
    }

    fn epilogue(&mut self, ir: &BlockIr) {
        let n = ir.insns.len() as u32;
        let cycles = self.cycles;
        match ir.end {
            BlockEnd::Static(target) => {
                self.store_bus(self.bus);
                if ir.waits {
                    self.exit_waiting(ir, cycles);
                } else {
                    self.exit_static(target, n, cycles);
                }
            }
            BlockEnd::Interpret(pc) => {
                self.store_bus(self.bus);
                self.exit(ExitReason::Interpret, pc, n, cycles);
            }
            BlockEnd::Indirect => {
                self.store_bus(self.bus);
                self.exit_indirect(n, cycles);
            }
            BlockEnd::Branch { taken, not_taken, taken_cycles } => {
                let taken_label = self.ops.new_dynamic_label();
                let last = ir.insns.last().expect("branch block has instructions");
                let branch = last.mnemonic();
                let offset_byte = last.d.op8();
                // Taken: dummy read of the next opcode, or of the un-fixed address on a page cross.
                let taken_bus = if taken_cycles == 1 {
                    BusVal::Mem(not_taken)
                } else {
                    BusVal::Mem((not_taken & 0xFF00) | (taken & 0x00FF))
                };
                self.align_jump(if matches!(branch, Mnemonic::BMI | Mnemonic::BPL) { 12 } else { 9 });
                match branch {
                    Mnemonic::BEQ => asm!(self.ops ; test dil, dil ; jz =>taken_label),
                    Mnemonic::BNE => asm!(self.ops ; test dil, dil ; jnz =>taken_label),
                    Mnemonic::BMI => asm!(self.ops ; test edi, 0x180 ; jnz =>taken_label),
                    Mnemonic::BPL => asm!(self.ops ; test edi, 0x180 ; jz =>taken_label),
                    Mnemonic::BCS => asm!(self.ops ; test r8d, r8d ; jnz =>taken_label),
                    Mnemonic::BCC => asm!(self.ops ; test r8d, r8d ; jz =>taken_label),
                    Mnemonic::BVS => asm!(self.ops ; test r9d, r9d ; jnz =>taken_label),
                    Mnemonic::BVC => asm!(self.ops ; test r9d, r9d ; jz =>taken_label),
                    m => unreachable!("{m:?} is not a branch"),
                }
                self.store_bus(BusVal::Static(offset_byte));
                self.exit_static(not_taken, n, cycles);
                asm!(self.ops ; =>taken_label);
                self.store_bus(taken_bus);
                let cycles = cycles + u32::from(taken_cycles);
                if ir.waits {
                    self.exit_waiting(ir, cycles);
                } else {
                    self.exit_static(taken, n, cycles);
                }
            }
        }
    }

    fn emit_cold(&mut self) {
        let attrs = self.env.attrs as i64;
        // Taken out while the loop emits, and put back to keep its buffer.
        let mut cold = std::mem::take(self.cold);
        for c in cold.drain(..) {
            match c {
                Cold::Exit { label, reason, pc, insns, cycles } => {
                    asm!(self.ops ; =>label);
                    self.exit(reason, pc, insns, cycles);
                }
                Cold::Status { label, end, addr, pc } => {
                    asm!(self.ops
                        ; =>label
                        ; mov QWORD [BYTE r14 + off::CYCLES], rax
                        ; mov ecx, i32::from(addr)
                        ; mov edx, i32::from(pc)
                    );
                    self.call(self.env.status);
                    self.align_jump(5);
                    asm!(self.ops ; jmp =>end);
                }
                Cold::Thunk { label, end, site, store, pc, insns, cycles } => {
                    self.sites.push((site, self.ops.offset().0));
                    let attr = if store { ATTR_WRITE } else { ATTR_READ } as i8;
                    asm!(self.ops
                        ; =>label
                        ; push rdx
                        ; push r11
                        ; mov edx, ecx
                        ; shr edx, GUEST_PAGE_SHIFT as i8
                        ; mov r11, QWORD attrs
                    );
                    self.align_jump(11);
                    asm!(self.ops
                        ; test BYTE [r11 + rdx], attr
                        ; jz >slow
                        ; pop r11
                        ; pop rdx
                    );
                    if store {
                        asm!(self.ops ; mov BYTE [r15 + rcx * 2], al);
                    } else {
                        asm!(self.ops ; movzx eax, BYTE [r15 + rcx * 2]);
                    }
                    self.align_jump(5);
                    asm!(self.ops
                        ; jmp =>end
                        ; slow:
                        ; pop r11
                        ; pop rdx
                    );
                    // Re-execute the whole instruction in the interpreter.
                    self.exit(ExitReason::Interpret, pc, insns, cycles);
                }
            }
        }
        *self.cold = cold;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::build_block;
    use iced_x86::{Decoder, DecoderOptions};
    use ok_jit_x64::split_jumps;
    use okfc_core::arena::{Access as PageAccess, Arena, ArenaLayout, Region};

    /// [`Emitter::leave`] encodes what the assembler would, and jumps to the exit routine from
    /// either side of it.
    #[test]
    fn leaving_is_encoded_as_the_assembler_does() {
        fn check<const N: usize>(base: usize, reason: ExitReason, fields: [(i8, u32); N]) {
            let exit = 0x4000_0000;
            let env = Env {
                attrs: 0x1000,
                tags: 0x2000,
                fast_table: 0x3000,
                exit,
                io: exit,
                status: exit,
                fill: exit,
                chaining: true,
            };
            let mut out = Emitted::default();
            let Emitted { sites, links, ops, cold, .. } = &mut out;
            asm!(ops ; nop);
            let mut e =
                Emitter { ops, base, env: &env, cold, sites, links, first_link_id: 0, cycles: 0, bus: BusVal::Eax };
            e.leave(reason, fields);
            let mut expected = Asm::new();
            asm!(expected ; nop);
            for (offset, value) in fields {
                asm!(expected ; mov DWORD [BYTE r14 + offset], value as i32);
            }
            asm!(expected ; mov eax, reason as i32);
            let mut expected = expected.finalize();
            expected.push(0xE9);
            let rel = exit as i64 - (base + expected.len() + 4) as i64;
            expected.extend((rel as i32).to_le_bytes());
            assert_eq!(out.ops.finalize(), expected, "{reason:?} at {base:#x}: {fields:X?}");
        }
        for base in [0x3FF0_0000, 0x4010_0000] {
            check(base, ExitReason::Lookup, [(off::EXIT_INSNS, 48)]);
            check(base, ExitReason::Interpret, [(off::EXIT_PC, 0xFFFF), (off::EXIT_INSNS, 0)]);
            let fields = [(off::EXIT_PC, 0x8001), (off::EXIT_INSNS, 1), (off::EXIT_ID, 0x8765_4321)];
            check(base, ExitReason::Link, fields);
        }
    }

    /// Blocks with every kind of jump the emitter makes, compiled at every alignment: no jump
    /// or call but the jumps to the exit routine may cross or end at a 32-byte boundary.
    #[test]
    fn jumps_stay_inside_32_byte_chunks() {
        let mut a = Arena::new(ArenaLayout { ram: 0x800, prg_ram: 0x2000, prg_rom: 0x8000, board_view: 0 }).unwrap();
        for p in 0..4 {
            a.map(p, 1, Region::Ram, 0, PageAccess::ReadWrite).unwrap();
        }
        a.map(16, 16, Region::PrgRom, 0, PageAccess::Read).unwrap();
        #[rustfmt::skip]
        let programs: &[(u16, &[u8])] = &[
            (0x0200, &[0xA9, 0x01, 0x85, 0x10, 0xA6, 0x11, 0xF0, 0xF6]), // RAM: LDA STA LDX BEQ
            (0x0280, &[0xA9, 0x01, 0x85, 0x10, 0xE8, 0xD0, 0xF9]),       // RAM: LDA STA INX BNE
            (0x02C0, &[0xE8, 0x4C, 0x00, 0x02]),                         // RAM: INX JMP
            (0x8000, &[0xB1, 0x10, 0x30, 0xFC]),                         // LDA ($10),Y BMI
            (0x8010, &[0x08, 0x18, 0x90, 0xFC]),                         // PHP CLC BCC
            (0x8020, &[0x24, 0x10, 0x70, 0xFC]),                         // BIT $10 BVS
            (0x8030, &[0x60]),                                           // RTS
            (0x8040, &[0x6C, 0x00, 0x03]),                               // JMP ($0300)
            (0x8050, &[0x91, 0x10, 0x4C, 0x50, 0x80]),                   // STA ($10),Y JMP
            (0x8060, &[0xE8, 0xAD, 0x02, 0x20, 0x10, 0xFA]),             // INX LDA $2002 BPL
            (0x8070, &[0xE8, 0x8D, 0x07, 0x20]),                         // INX STA $2007
            (0x8080, &[0xBD, 0x16, 0x40]),                               // LDA $4016,X
            (0x8090, &[0x8D, 0x07, 0x20, 0xE8, 0xD0, 0xFA]),             // STA $2007 INX BNE
            (0x80A0, &[0x8E, 0x07, 0x20, 0x88, 0xD0, 0xFA]),             // STX $2007 DEY BNE
        ];
        for &(pc, code) in programs {
            for (i, &b) in code.iter().enumerate() {
                assert!(a.poke(pc + i as u16, b));
            }
        }
        let (exit, io, status, fill) = (0x3F00_0000, 0x3F00_1000, 0x3F00_2000, 0x3F00_3000);
        let env = Env { attrs: 0x1000, tags: 0x2000, fast_table: 0x3000, exit, io, status, fill, chaining: true };
        // One for all blocks, as the dispatcher does.
        let mut out = Emitted::default();
        for &(pc, _) in programs {
            let ir = build_block(&a, pc).unwrap();
            for misalign in 0..32 {
                let base = 0x4000_0000 + misalign;
                emit_block(&mut out, &ir, base, &env, 0);
                let code = &out.code;
                let end = base as u64 + code.len() as u64;
                for insn in Decoder::with_ip(64, code, base as u64, DecoderOptions::NONE) {
                    if insn.op0_kind() == iced_x86::OpKind::NearBranch64 {
                        let target = insn.near_branch_target();
                        let called = [io, status, fill].contains(&(target as usize));
                        let call = insn.mnemonic() == iced_x86::Mnemonic::Call;
                        assert!(
                            if call { called } else { (base as u64..end).contains(&target) || target == exit as u64 },
                            "${pc:04X} at +{misalign}: {insn} leaves the block but not for its routine"
                        );
                    }
                }
                let split = split_jumps(base as u64, code, |target| target == exit as u64);
                assert!(split.is_empty(), "${pc:04X} at +{misalign}: {split:?}");
            }
        }
    }
}
