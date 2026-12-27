//! What the tests share: consoles with small programs.

use std::sync::Arc;

use okps_core::asm::{Asm, reg::*};
use okps_core::exe::{Exe, Header};
use okps_core::memcard::MemoryCard;
use okps_core::pad::PadKind;
use okps_core::system::Setup;
use okps_emu::{Emulator, EngineKind};

pub const START: u32 = 0x8001_0000;
/// The word that [`count`]'s program counts frames in.
pub const COUNTER: u32 = 0x8002_0000;

/// Counts the vertical blanks in its interrupt's handler, and waits.
pub fn count(a: &mut Asm) {
    const SR: u32 = 12;
    const EPC: u32 = 14;
    a.lui(S0, 0x1F80).li(S1, COUNTER).sw(ZERO, 0, S1).la(T0, "vector").lui(T3, 0x8000);
    a.lw(T1, 0, T0).lw(T2, 4, T0).nop().sw(T1, 0x80, T3).sw(T2, 0x84, T3);
    a.li(T1, 1).sw(T1, 0x1074, S0).sw(ZERO, 0x1070, S0).li(T1, 0x401).mtc0(T1, SR);
    a.label("wait").b("wait").nop();
    a.label("vector").j("handler").nop();
    a.label("handler").lw(T4, 0, S1).sw(ZERO, 0x1070, S0).addiu(T4, T4, 1).sw(T4, 0, S1);
    a.mfc0(K0, EPC).nop().jr(K0).rfe();
}

/// The program that `build` makes, and its labels' addresses.
pub fn program(build: impl FnOnce(&mut Asm)) -> (Exe, std::collections::HashMap<String, u32>) {
    let mut a = Asm::new(START);
    build(&mut a);
    let (words, labels) = a.finish();
    let code: Vec<u8> = words.into_iter().flat_map(u32::to_le_bytes).collect();
    let header = Header { pc: START, address: START, size: code.len() as u32, ..Header::default() };
    (Exe { header, code }, labels)
}

/// A console with okps's BIOS, a digital pad and a memory card, which starts `program`.
pub fn emulator_with(program: Exe, engine: EngineKind) -> Emulator {
    let setup = Setup {
        program: Some(Arc::new(program)),
        pads: [PadKind::Digital, PadKind::None],
        cards: [Some(MemoryCard::formatted()), None],
        ..Setup::default()
    };
    Emulator::new(setup, engine).unwrap()
}

pub fn emulator(build: impl FnOnce(&mut Asm)) -> Emulator {
    emulator_with(program(build).0, EngineKind::Jit)
}

/// The word at `addr`.
pub fn word(emu: &Emulator, addr: u32) -> u32 {
    emu.ps.bus.peek_word(addr)
}
