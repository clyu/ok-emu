//! Cheats of a running console: when they apply, their conditions, the list.

mod common;

use common::{COUNTER, count, word};
use ok_api::Machine;
use okps_core::pad::{PadInput, button};
use okps_emu::{Emulator, Pads};

fn emulator() -> Emulator {
    let mut emu = common::emulator(count);
    for _ in 0..3 {
        emu.run_frame();
    }
    emu
}

#[test]
fn a_code_applies_before_every_frame() {
    let mut emu = emulator();
    let id = emu.add_cheat("80020000 0100", "").unwrap();
    for _ in 0..2 {
        emu.run_frame();
        assert_eq!(word(&emu, COUNTER), 0x101);
    }
    assert!(emu.set_cheat_enabled(id, false));
    emu.run_frame();
    assert_eq!(word(&emu, COUNTER), 0x102);
    assert!(emu.remove_cheat(id) && !emu.remove_cheat(id));
}

/// What a code writes to the words from $80030000 on, which hold 1, 2, 3 and 4.
fn after(code: &str) -> [u32; 4] {
    let mut emu = emulator();
    for i in 0..4 {
        emu.ps.bus.set_ram_word(0x3_0000 + 4 * i, i + 1);
    }
    emu.add_cheat(code, "").unwrap();
    emu.run_frame();
    std::array::from_fn(|i| word(&emu, 0x8003_0000 + 4 * i as u32))
}

#[test]
fn lines_do_what_they_say() {
    assert_eq!(after("80030000:05 + 80030004:0000BEEF"), [5, 0xBEEF, 3, 4]);
    assert_eq!(after("80030000:01:0A + 80030004:01:0A"), [10, 2, 3, 4]);
    assert_eq!(after("10030000 FFFF\n21030004 0003\n12030008 00010000"), [0, 0xFF, 0x1_0003, 4]);
    assert_eq!(after("D0030000 0001 + 80030004 0009 + D0030000 0002 + 80030008 0009"), [1, 9, 3, 4]);
    assert_eq!(after("E2030000 0002 + 30030004 0009 + D3030000 0001 + 80030008 0009"), [1, 9, 3, 4]);
    // A condition that fails takes the ones after it with it.
    assert_eq!(after("D1030000 0001 + D0030000 0001 + 80030004 0009 + 80030008 0009"), [1, 2, 9, 4]);
    assert_eq!(after("80030000 0007 + C0030004 0001 + 80030008 0009"), [7, 2, 3, 4]);
    assert_eq!(after("50000304 0010 + 80030004 0100"), [1, 0x100, 0x110, 0x120]);
    assert_eq!(after("C2030000 0008 + 80030008 0000"), [1, 2, 1, 2]);
    assert_eq!(after("80030002 8003 + 80030000 0004 + C3030000 0001 + 91000004 0000ABCD"), [0x8003_0004, 2, 0xABCD, 4]);
}

#[test]
fn buttons_are_a_condition() {
    let mut emu = emulator();
    emu.add_cheat("D4000000 0140 + 80030000 0001", "").unwrap();
    let mut run = |buttons| {
        Machine::set_input(&mut emu, Pads([PadInput { buttons, ..PadInput::default() }, PadInput::default()]));
        emu.run_frame();
        word(&emu, 0x8003_0000)
    };
    assert_eq!(run(button::CROSS), 0);
    assert_eq!(run(button::CROSS | button::SELECT), 1);
}

#[test]
fn a_saved_list_comes_back() {
    let mut emu = emulator();
    emu.add_cheat("80030000 0001\n 80030004 0002", "two words").unwrap();
    let id = emu.add_cheat("80030008:03", "").unwrap();
    emu.set_cheat_enabled(id, false);
    let json = emu.cheats_json();
    let mut other = emulator();
    assert_eq!(other.load_cheats(&json), Ok(2));
    assert_eq!(other.enabled_cheats(), ["80030000 0001+80030004 0002"]);
    assert_eq!(other.cheats()[0].description, "two words");
    other.run_frame();
    assert_eq!([0, 4, 8].map(|i| word(&other, 0x8003_0000 + i)), [1, 2, 0]);
    assert!(other.load_cheats("[{\"id\":1,\"code\":\"x\",\"enabled\":true}]").is_err());
    assert_eq!(other.cheats().len(), 2, "a list that does not load changes nothing");
}
