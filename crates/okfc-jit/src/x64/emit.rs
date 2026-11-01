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
//! Generated code never calls back into Rust. Anything with side effects is left to the
//! interpreter, so the only ways out of a block are its exits and the global exit routine.

use dynasmrt::x64::X64Relocation;
use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, VecAssembler, dynasm};
use okfc_core::arena::{ATTR_READ, ATTR_WRITE, GUEST_PAGE_SHIFT};
use okfc_core::cpu::opcodes::{Access, AddrMode, Mnemonic};

use crate::ctx::{ExitReason, off};
use crate::frontend::{BlockEnd, BlockIr, Insn, MemClass};

type Asm = VecAssembler<X64Relocation>;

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

/// Output of [`emit_block`].
#[derive(Debug)]
pub struct Emitted {
    pub code: Vec<u8>,
    /// (site offset, thunk offset) pairs, relative to the block start.
    pub sites: Vec<(usize, usize)>,
    pub links: Vec<LinkSite>,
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
    let mut ops = Asm::new(base);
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
        ; mov r15, QWORD [r14 + off::FASTMEM]
        ; mov r13, QWORD [r14 + off::CYCLES]
        ; mov r12d, DWORD [r14 + off::A]
        ; mov ebx, DWORD [r14 + off::X]
        ; mov ebp, DWORD [r14 + off::Y]
        ; mov esi, DWORD [r14 + off::S]
        ; mov ecx, DWORD [r14 + off::P]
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
        ; mov DWORD [r14 + off::REASON], eax
        ; mov DWORD [r14 + off::A], r12d
        ; mov DWORD [r14 + off::X], ebx
        ; mov DWORD [r14 + off::Y], ebp
        ; mov DWORD [r14 + off::S], esi
    );
    emit_materialize_p(&mut ops, false);
    asm!(ops
        ; mov DWORD [r14 + off::P], ecx
        ; mov QWORD [r14 + off::CYCLES], r13
        ; add rsp, 8
        ; pop r15
        ; pop r14
        ; pop r13
        ; pop r12
        ; pop rbp
        ; pop rbx
        ; ret
    );
    Globals { code: ops.finalize().expect("global routines assemble"), enter, exit }
}

/// Rebuild the 6502 status byte into ecx (clobbers edx). I and D come from `ctx.p`.
fn emit_materialize_p(ops: &mut Asm, brk: bool) {
    let fixed = if brk { 0x30 } else { 0x20 };
    asm!(ops
        ; mov ecx, DWORD [r14 + off::P]
        ; and ecx, 0x0C
        ; or ecx, fixed
        ; or ecx, r8d
        ; mov edx, r9d
        ; shl edx, 6
        ; or ecx, edx
        ; test dil, dil
        ; jnz >nonzero
        ; or ecx, 0x02
        ; nonzero:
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
}

#[derive(Debug)]
enum Cold {
    Thunk { label: DynamicLabel, end: DynamicLabel, site: usize, store: bool, pc: u16, insns: u32, cycles: u32 },
    Exit { label: DynamicLabel, reason: ExitReason, pc: u16, insns: u32, cycles: u32 },
}

struct Emitter<'a> {
    ops: Asm,
    env: &'a Env,
    cold: Vec<Cold>,
    sites: Vec<(usize, usize)>,
    links: Vec<LinkSite>,
    first_link_id: u32,
    /// Static cycles of the instructions emitted so far.
    cycles: u32,
    /// Last bus value after the most recent instruction.
    bus: BusVal,
}

/// Compile a block for execution at host address `base`.
///
/// `first_link_id` is the dispatcher's id for the block's first static exit; later exits get
/// consecutive ids.
pub fn emit_block(ir: &BlockIr, base: usize, env: &Env, first_link_id: u32) -> Emitted {
    let mut e = Emitter {
        ops: Asm::new(base),
        env,
        cold: Vec::new(),
        sites: Vec::new(),
        links: Vec::new(),
        first_link_id,
        cycles: 0,
        bus: BusVal::Static(0),
    };
    e.prologue(ir);
    for (i, insn) in ir.insns.iter().enumerate() {
        e.insn(insn, i as u32);
        e.cycles += u32::from(insn.d.info.cycles);
    }
    e.epilogue(ir);
    e.emit_cold();
    let Emitter { ops, sites, links, .. } = e;
    Emitted { code: ops.finalize().expect("block assembles"), sites, links }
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
                    asm!(self.ops
                        ; mov r11, QWORD expected as i64
                        ; cmp QWORD [r15 + addr * 2], r11
                        ; jne =>smc
                    );
                } else {
                    for (i, &b) in chunk.iter().enumerate() {
                        let a = addr + i as i32;
                        asm!(self.ops
                            ; cmp BYTE [r15 + a * 2], b as i8
                            ; jne =>smc
                        );
                    }
                }
            }
        }
        let budget = self.new_cold_exit(ExitReason::Budget, pc, 0, 0);
        asm!(self.ops
            ; lea rax, [r13 + ir.max_cycles as i32]
            ; cmp rax, QWORD [r14 + off::DEADLINE]
            ; jae =>budget
        );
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

    fn insn(&mut self, insn: &Insn, index: u32) {
        let d = &insn.d;
        let m = d.info.mnemonic;
        let cycles = self.cycles;
        match d.info.access {
            Access::Read => {
                if d.info.mode == AddrMode::Imm {
                    asm!(self.ops ; mov eax, i32::from(d.op8()));
                } else {
                    let (loc, pen) = self.address(insn, d.info.page_penalty);
                    self.load(loc, insn, index, cycles);
                    if pen {
                        asm!(self.ops ; add r13, r10);
                    }
                }
                self.read_op(m);
                self.bus = if d.info.mode == AddrMode::Imm { BusVal::Static(d.op8()) } else { BusVal::Eax };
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
                self.store(loc, insn, index, cycles);
                self.bus = BusVal::Eax;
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
            CLD => asm!(self.ops ; and DWORD [r14 + off::P], !0x08),
            SED => asm!(self.ops ; or DWORD [r14 + off::P], 0x08),
            NOP => {}
            PHA => {
                asm!(self.ops ; mov BYTE [r15 + rsi * 2 + 0x200], r12b ; dec sil ; mov eax, r12d);
                self.bus = BusVal::Eax;
            }
            PHP => {
                emit_materialize_p(&mut self.ops, true);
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
                    ; test BYTE [r11 + rdx], ATTR_READ as i8
                    ; jz =>interp
                    ; movzx eax, BYTE [r15 + rcx * 2]
                    ; add sil, 2
                    ; inc ecx
                    ; movzx ecx, cx
                );
                self.bus = BusVal::Eax;
            }
            JMP if d.info.mode == AddrMode::Ind => {
                let p = d.op16();
                let p2 = (p & 0xFF00) | (p.wrapping_add(1) & 0x00FF);
                if insn.mem == MemClass::Ram {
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
        if cycles > 0 {
            asm!(self.ops ; add r13, cycles as i32);
        }
    }

    fn jump_to_exit(&mut self, reason: ExitReason) {
        let exit = self.env.exit;
        asm!(self.ops ; mov eax, reason as i32 ; jmp extern exit);
    }

    /// Store the last bus value into the context.
    fn store_bus(&mut self, bus: BusVal) {
        match bus {
            BusVal::Static(v) => asm!(self.ops ; mov DWORD [r14 + off::OPEN_BUS], i32::from(v)),
            BusVal::Eax => asm!(self.ops ; mov DWORD [r14 + off::OPEN_BUS], eax),
            BusVal::Mem(a) => asm!(self.ops
                ; movzx eax, BYTE [r15 + i32::from(a) * 2]
                ; mov DWORD [r14 + off::OPEN_BUS], eax
            ),
        }
    }

    fn exit(&mut self, reason: ExitReason, pc: u16, insns: u32, cycles: u32) {
        self.add_cycles(cycles);
        asm!(self.ops
            ; mov DWORD [r14 + off::EXIT_PC], i32::from(pc)
            ; mov DWORD [r14 + off::EXIT_INSNS], insns as i32
        );
        self.jump_to_exit(reason);
    }

    /// Static exit with a patchable link, guarded by the target page's mapping tag.
    fn exit_static(&mut self, target: u16, insns: u32, cycles: u32) {
        self.add_cycles(cycles);
        let id = self.first_link_id + self.links.len() as u32;
        if self.env.chaining {
            let page = u32::from(target >> GUEST_PAGE_SHIFT);
            // mov r11, imm64 (tag table)
            self.ops.extend([0x49, 0xBB]);
            self.ops.extend((self.env.tags as u64).to_le_bytes());
            // cmp dword [r11 + page*4], imm32 (expected tag, patched when linking)
            let cmp = self.ops.offset().0;
            self.ops.extend([0x41, 0x81, 0xBB]);
            self.ops.extend((page * 4).to_le_bytes());
            self.ops.extend(u32::MAX.to_le_bytes());
            // jne +5 (skip the link jump)
            self.ops.extend([0x0F, 0x85, 0x05, 0x00, 0x00, 0x00]);
            // jmp rel32 → target block (initially +0: fall into the unlinked exit)
            let jmp = self.ops.offset().0;
            self.ops.extend([0xE9, 0x00, 0x00, 0x00, 0x00]);
            self.links.push(LinkSite { tag_imm: cmp + 7, jmp, target });
        }
        asm!(self.ops
            ; mov DWORD [r14 + off::EXIT_PC], i32::from(target)
            ; mov DWORD [r14 + off::EXIT_INSNS], insns as i32
            ; mov DWORD [r14 + off::EXIT_ID], id as i32
        );
        self.jump_to_exit(ExitReason::Link);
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
                ; test rdx, rdx
                ; jz >miss
                ; mov eax, ecx
                ; shr eax, GUEST_PAGE_SHIFT as i8
                ; mov r11, QWORD tags
                ; cmp r10d, DWORD [r11 + rax * 4]
                ; jne >miss
                ; jmp rdx
                ; miss:
            );
        }
        asm!(self.ops
            ; mov DWORD [r14 + off::EXIT_PC], ecx
            ; mov DWORD [r14 + off::EXIT_INSNS], insns as i32
        );
        self.jump_to_exit(ExitReason::Lookup);
    }

    fn epilogue(&mut self, ir: &BlockIr) {
        let n = ir.insns.len() as u32;
        let cycles = self.cycles;
        match ir.end {
            BlockEnd::Static(target) => {
                self.store_bus(self.bus);
                self.exit_static(target, n, cycles);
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
                self.exit_static(taken, n, cycles + u32::from(taken_cycles));
            }
        }
    }

    fn emit_cold(&mut self) {
        let attrs = self.env.attrs as i64;
        for c in std::mem::take(&mut self.cold) {
            match c {
                Cold::Exit { label, reason, pc, insns, cycles } => {
                    asm!(self.ops ; =>label);
                    self.exit(reason, pc, insns, cycles);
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
    }
}
