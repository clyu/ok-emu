//! The replacement kernel's code and tables in RAM.
//!
//! The parts whose addresses programs count on, because they patch them or read them in the
//! original, are at the same distances here: the exception handler's first instructions, its two
//! places for handlers of games, and what games patch behind B(5Bh).

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::asm::{Asm, reg::*};

/// The instruction that the kernel's functions are made of, with their number.
pub const TRAP: u32 = 0xFC00_0000;

/// Numbers of the functions of the three tables: the table times 256 and the place in it.
pub const A: u32 = 0;
pub const B: u32 = 0x100;
pub const C: u32 = 0x200;
/// How many each table has.
pub const COUNTS: [u32; 3] = [0xC0, 0x5E, 0x1E];

/// What the kernel's own code leaves to [`super`].
pub mod inner {
    pub const RESET: u32 = 0x300;
    pub const SAVE: u32 = 0x301;
    pub const HOOK: u32 = 0x302;
    pub const SYSCALL: u32 = 0x304;
    pub const COUNTER_CHECK: u32 = 0x305;
    pub const COUNTER_DONE: u32 = 0x306;
    pub const DEFAULT_CHECK: u32 = 0x307;
    pub const DEFAULT_DONE: u32 = 0x308;
    pub const PADS_CHECK: u32 = 0x309;
    pub const NEXT_EVENT: u32 = 0x30A;
    pub const PADS_DONE: u32 = 0x30B;
    pub const EXEC: u32 = 0x30C;
    pub const SET_PAD_OUTPUT: u32 = 0x30E;
    pub const SET_PAD_ENABLE: u32 = 0x30F;
    pub const CLEAR_PAD_ENABLE: u32 = 0x310;
    pub const ROM_EXCEPTION: u32 = 0x311;
    pub const REST: u32 = 0x312;
    pub const COPIED: u32 = 0x313;
    pub const FILLED: u32 = 0x314;
}

/// Addresses in the first 64 KiB of RAM.
pub mod at {
    pub const RAM_MEGABYTES: u32 = 0x60;
    pub const EXCEPTION_VECTOR: u32 = 0x80;
    pub const VECTORS: [u32; 3] = [0xA0, 0xB0, 0xC0];
    /// The table of tables: for each kind of control block, their address and size.
    pub const EXCB: u32 = 0x100;
    pub const PCB: u32 = 0x108;
    pub const TCB: u32 = 0x110;
    pub const EVCB: u32 = 0x120;
    pub const FCB: u32 = 0x140;
    pub const DCB: u32 = 0x150;
    pub const COMMAND_LINE: u32 = 0x180;
    /// The tables of functions.
    pub const TABLES: [u32; 3] = [0x200, 0x874, 0x674];
    pub const CODE: u32 = 0x500;
    pub const HANDLER: u32 = 0xC80;
    pub const STUBS: u32 = 0x1000;
    /// B(5Bh), and the length of what games patch behind it.
    pub const CHANGE_CLEAR_PAD: u32 = 0x2000;
    pub const PATCHED: u32 = 0x19A0;
    pub const FUNCTIONS: u32 = 0x3A00;
    pub const EXCEPTION_STACK: u32 = 0x6FF0;
    /// The kernel's variables, which [`super::super::var`] names.
    pub const VARIABLES: u32 = 0x7460;
    pub const VARIABLES_END: u32 = 0x8920;
    pub const CONTROL_BLOCKS: u32 = 0xE000;
}

/// Saves the return address and the first `n` registers that functions keep.
fn enter(a: &mut Asm, n: u32) {
    a.addiu(SP, SP, -(4 * n as i32 + 0x18)).sw(RA, 0x10, SP);
    for i in 0..n {
        a.sw(S0 + i, 0x14 + 4 * i as i32, SP);
    }
}

fn leave(a: &mut Asm, n: u32) {
    a.lw(RA, 0x10, SP);
    for i in 0..n {
        a.lw(S0 + i, 0x14 + 4 * i as i32, SP);
    }
    a.jr(RA).addiu(SP, SP, 4 * n as i32 + 0x18);
}

/// The kernel as it is in RAM.
#[derive(Debug)]
pub struct Image {
    /// Its code, from [`at::CODE`] on.
    pub code: Vec<u32>,
    /// The addresses of its functions, for the three tables.
    pub tables: [Vec<u32>; 3],
    labels: HashMap<String, u32>,
}

impl Image {
    pub fn label(&self, name: &str) -> u32 {
        self.labels[name]
    }
}

pub fn image() -> &'static Image {
    static IMAGE: OnceLock<Image> = OnceLock::new();
    IMAGE.get_or_init(build)
}

fn build() -> Image {
    let mut a = Asm::new(at::CODE);
    for (name, table) in ["call_a", "call_b", "call_c"].into_iter().zip(at::TABLES) {
        a.label(name).andi(T0, T1, 0xFF).sll(T0, T0, 2).lw(T0, table as i32, T0).nop().jr(T0).nop();
    }
    a.pad_to(at::HANDLER);
    handler(&mut a);

    a.pad_to(at::STUBS);
    let mut tables: [Vec<u32>; 3] = Default::default();
    for (number, (table, count)) in [A, B, C].into_iter().zip(tables.iter_mut().zip(COUNTS)) {
        for n in 0..count {
            table.push(a.here());
            a.trap(number | n).jr(RA).nop();
        }
    }
    a.pad_to(at::CHANGE_CLEAR_PAD);
    tables[1][0x5B] = a.here();
    a.trap(B | 0x5B).jr(RA).nop();
    let base = at::CHANGE_CLEAR_PAD;
    for (offset, trap) in
        [(0x7A0, inner::SET_PAD_OUTPUT), (0x884, inner::SET_PAD_ENABLE), (0x894, inner::CLEAR_PAD_ENABLE)]
    {
        a.pad_to(base + offset).trap(trap).jr(RA).nop();
    }
    a.pad_to(base + at::PATCHED);

    a.pad_to(at::FUNCTIONS);
    functions(&mut a);
    let (code, labels) = a.finish();
    assert!(at::CODE + 4 * (code.len() as u32) < at::EXCEPTION_STACK - 0x1000, "the kernel is too long");
    for (table, n, label) in [
        (0, 0x27, "bcopy"),
        (0, 0x28, "bzero"),
        (0, 0x2A, "memcpy"),
        (0, 0x2B, "memset"),
        (0, 0x31, "qsort"),
        (0, 0x35, "lsearch"),
        (0, 0x36, "bsearch"),
        (0, 0x43, "exec"),
        (1, 0x07, "deliver"),
        (2, 0x06, "handler"),
    ] {
        tables[table][n] = labels[label];
    }
    Image { code, tables, labels }
}

/// The exception handler: it saves all registers, has each element of the four chains look
/// whether the exception is its own, and at last calls what the program set to follow.
fn handler(a: &mut Asm) {
    a.label("handler").nop().nop().li(K0, 0x100).lw(K0, 8, K0).nop().lw(K0, 0, K0).nop().addi(K0, K0, 8);
    a.sw(AT, 4, K0).sw(V0, 8, K0).sw(V1, 0xC, K0).sw(RA, 0x7C, K0);
    a.mfc0(V0, 13).nop().mfc0(V1, 14).andi(V0, V0, 0x3C).bne(V0, ZERO, "saved_epc").nop();
    // The GTE runs a command that an interrupt comes at: it must not run again.
    a.lw(V0, 0, V1).nop().srl(V0, V0, 24).andi(V0, V0, 0xFE).li(AT, 0x4A).bne(V0, AT, "saved_epc").nop();
    a.addi(V1, V1, 4);
    a.label("saved_epc").sw(V1, 0x80, K0);
    // Handlers that games put here come before all others.
    a.pad_to(at::HANDLER + 0x70).pad_to(at::HANDLER + 0x90);
    a.trap(inner::SAVE).lw(S0, at::EXCB as i32, ZERO).li(S3, 4);
    a.label("chain").lw(S1, 0, S0);
    a.label("element").nop().beq(S1, ZERO, "next_chain").nop();
    a.lw(V0, 8, S1).lw(S2, 4, S1).beq(V0, ZERO, "next_element").nop();
    a.jalr(RA, V0).nop().beq(V0, ZERO, "next_element").nop().beq(S2, ZERO, "next_element").nop();
    a.jalr(RA, S2).mov(A0, V0);
    a.label("next_element").lw(S1, 0, S1).b("element").nop();
    a.label("next_chain").addiu(S3, S3, -1).bgtz(S3, "chain").addiu(S0, S0, 8);
    a.trap(inner::HOOK);
}

fn functions(a: &mut Asm) {
    // DeliverEvent(class, spec).
    a.label("deliver");
    enter(a, 4);
    a.lw(S0, at::EVCB as i32, ZERO).lw(S1, at::EVCB as i32 + 4, ZERO).mov(S2, A0).mov(S3, A1).addu(S1, S0, S1);
    a.label("deliver_next").sltu(V0, S0, S1).beq(V0, ZERO, "deliver_end").nop();
    a.lw(V0, 4, S0).li(V1, 0x2000).bne(V0, V1, "deliver_skip").nop();
    a.lw(V0, 0, S0).lw(V1, 8, S0).bne(V0, S2, "deliver_skip").nop().bne(V1, S3, "deliver_skip").nop();
    a.lw(V0, 0xC, S0).li(V1, 0x1000).beq(V0, V1, "deliver_call").nop();
    a.li(V1, 0x2000).bne(V0, V1, "deliver_skip").li(V0, 0x4000).b("deliver_skip").sw(V0, 4, S0);
    a.label("deliver_call").lw(V0, 0x10, S0).nop().beq(V0, ZERO, "deliver_skip").nop().jalr(RA, V0).nop();
    a.label("deliver_skip").b("deliver_next").addiu(S0, S0, 0x1C);
    a.label("deliver_end");
    leave(a, 4);

    // The elements of the exception chains.
    a.label("syscall_irq").addiu(SP, SP, -0x18).sw(RA, 0x10, SP).trap(inner::SYSCALL);
    // It is none, or one that is done and returned from there; otherwise an event tells.
    a.beq(V0, ZERO, "syscall_out").nop().sw(V0, 0x14, SP).jal("deliver").nop();
    // The function for exceptions that nothing handles, which programs put their own in place of.
    a.lw(V0, 0x14, SP).li(V1, 1).bne(V0, V1, "syscall_done").nop();
    a.lw(V0, at::TABLES[0] as i32 + 4 * 0x40, ZERO).nop().jalr(RA, V0).nop();
    a.label("syscall_done").trap(B | 0x17);
    a.label("syscall_out").lw(RA, 0x10, SP).nop().jr(RA).addiu(SP, SP, 0x18);

    for (n, name) in ["counter_0", "counter_1", "counter_2", "counter_3"].into_iter().enumerate() {
        a.label(name).b("counter").li(A0, n as u32);
    }
    a.label("counter");
    enter(a, 1);
    a.mov(S0, A0).trap(inner::COUNTER_CHECK).beq(V0, ZERO, "counter_out").nop();
    a.jal("deliver").nop().mov(A0, S0).trap(inner::COUNTER_DONE);
    a.label("counter_out").mov(V0, ZERO);
    leave(a, 1);

    a.label("default_irq");
    enter(a, 1);
    a.li(S0, 0);
    a.label("default_next").mov(A0, S0).trap(inner::DEFAULT_CHECK).beq(V0, ZERO, "default_skip").nop();
    a.jal("deliver").nop().mov(A0, S0).trap(inner::DEFAULT_DONE);
    a.label("default_skip").addiu(S0, S0, 1).slti(V0, S0, 11).bne(V0, ZERO, "default_next").nop();
    a.mov(V0, ZERO);
    leave(a, 1);

    a.label("pads_irq").addiu(SP, SP, -0x18).sw(RA, 0x10, SP).trap(inner::PADS_CHECK);
    a.beq(V0, ZERO, "pads_out").nop();
    a.label("pads_next").trap(inner::NEXT_EVENT).beq(V0, ZERO, "pads_done").nop();
    a.jal("deliver").nop().b("pads_next").nop();
    a.label("pads_done").trap(inner::PADS_DONE);
    a.label("pads_out").mov(V0, ZERO).lw(RA, 0x10, SP).nop().jr(RA).addiu(SP, SP, 0x18);

    // What games extend with a wait for the end of a card's acknowledgement, from its 28h on.
    a.label("early_card").lui(V1, 0x1F80);
    let here = a.here();
    a.pad_to(here + 0x40).jr(RA).nop();

    // Exec(header, argument, argument).
    a.label("exec").sw(SP, 0x28, A0).sw(FP, 0x2C, A0).sw(GP, 0x30, A0).sw(RA, 0x34, A0).sw(S0, 0x38, A0);
    a.mov(S0, A0).trap(inner::EXEC).jalr(RA, V0).nop();
    a.lw(SP, 0x28, S0).lw(FP, 0x2C, S0).lw(GP, 0x30, S0).lw(RA, 0x34, S0).lw(S0, 0x38, S0);
    a.li(V0, 1).jr(RA).nop();
    // Where the program that was started at last returns to.
    a.label("over").trap(A | 0x3A);

    a.label("bcopy").mov(V0, A0).mov(T0, A0).mov(A0, A1).b("copy").mov(A1, T0);
    a.label("memcpy").mov(V0, A0);
    a.label("copy").beq(V0, ZERO, "copied").mov(T1, ZERO).blez(A2, "copied").nop().mov(T1, A2);
    a.label("copy_next").lbu(T0, 0, A1).addiu(A1, A1, 1).sb(T0, 0, A0);
    a.addiu(A2, A2, -1).bgtz(A2, "copy_next").addiu(A0, A0, 1);
    a.label("copied").trap(inner::COPIED).jr(RA).nop();

    a.label("bzero").mov(A2, A1).mov(A1, ZERO);
    a.label("memset").mov(V0, ZERO).beq(A0, ZERO, "set").mov(T1, ZERO).blez(A2, "set").nop();
    a.mov(V0, A0).mov(T1, A2);
    a.label("set_next").sb(A1, 0, A0).addiu(A2, A2, -1).bgtz(A2, "set_next").addiu(A0, A0, 1);
    a.label("set").trap(inner::FILLED).jr(RA).nop();

    // qsort(base, count, width, compare): each element goes down to its place.
    a.label("qsort");
    enter(a, 6);
    a.mov(S0, A0).mov(S2, A2).mov(S3, A3).mult(A1, A2).mflo(S1).addu(S1, S0, S1).addu(S4, S0, S2);
    a.label("sort_next").sltu(V0, S4, S1).beq(V0, ZERO, "sorted").mov(S5, S4);
    a.label("sort_down").sltu(V0, S0, S5).beq(V0, ZERO, "sort_placed").nop();
    a.subu(A0, S5, S2).jalr(RA, S3).mov(A1, S5).blez(V0, "sort_placed").nop();
    a.mov(T0, S2).subu(T1, S5, S2).mov(T2, S5);
    a.label("sort_swap").lbu(T3, 0, T1).lbu(T4, 0, T2).addiu(T0, T0, -1).sb(T3, 0, T2).sb(T4, 0, T1);
    a.addiu(T1, T1, 1).bgtz(T0, "sort_swap").addiu(T2, T2, 1);
    a.b("sort_down").subu(S5, S5, S2);
    a.label("sort_placed").b("sort_next").addu(S4, S4, S2);
    a.label("sorted");
    leave(a, 6);

    // lsearch(key, base, count, width, compare).
    a.label("lsearch").lw(T0, 0x10, SP);
    enter(a, 5);
    a.mov(S0, A0).mov(S1, A1).mov(S2, A2).mov(S3, A3).mov(S4, T0);
    a.label("look_next").blez(S2, "look_failed").mov(A0, S0).jalr(RA, S4).mov(A1, S1);
    a.beq(V0, ZERO, "look_found").addiu(S2, S2, -1).b("look_next").addu(S1, S1, S3);
    a.label("look_failed").mov(S1, ZERO);
    a.label("look_found").mov(V0, S1);
    leave(a, 5);

    // bsearch(key, base, count, width, compare).
    a.label("bsearch").lw(T0, 0x10, SP);
    enter(a, 6);
    a.mov(S0, A0).mov(S1, A1).mov(S2, A2).mov(S3, A3).mov(S4, T0);
    a.label("halve").blez(S2, "half_failed").srl(T0, S2, 1).mult(T0, S3).mflo(S5).addu(S5, S1, S5);
    a.mov(A0, S0).jalr(RA, S4).mov(A1, S5).beq(V0, ZERO, "half_found").srl(T0, S2, 1);
    a.bgtz(V0, "upper_half").nop().b("halve").mov(S2, T0);
    a.label("upper_half").subu(S2, S2, T0).addu(S1, S5, S3).b("halve").addiu(S2, S2, -1);
    a.label("half_failed").b("half_out").mov(V0, ZERO);
    a.label("half_found").mov(V0, S5);
    a.label("half_out");
    leave(a, 6);
}
