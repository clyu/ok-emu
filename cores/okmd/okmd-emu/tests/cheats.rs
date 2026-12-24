//! Cheats: codes for ROM change what the program reads, codes for RAM freeze values; the list goes
//! to JSON and back.

mod common;

use common::{COUNT, COUNT_UP};
use ok_api::Machine;
use okmd_emu::cheat::encode_game_genie;
use okmd_emu::{CheatEffect, Emulator, MemSpace};

fn emulator() -> Emulator {
    common::emulator(&COUNT, &COUNT_UP)
}

/// Runs `n` frames, and gives the program's count.
fn frames(emu: &mut Emulator, n: usize) -> u16 {
    for _ in 0..n {
        emu.run_frame();
    }
    let bytes = emu.read_memory(MemSpace::Ram, 0x20, 2).unwrap();
    u16::from_be_bytes([bytes[0], bytes[1]])
}

#[test]
fn a_rom_code_changes_what_the_program_reads() {
    let mut emu = emulator();
    // The handler adds 2.
    let id = emu.add_cheat(&encode_game_genie(0x300, 0x5479), "twice").unwrap();
    assert!(matches!(emu.cheats()[0].effect, CheatEffect::RomPatch(c) if c.addr == 0x300 && c.word));
    let twice = frames(&mut emu, 5);
    assert_eq!(emu.read_memory(MemSpace::Rom, 0x300, 1).unwrap(), [0x52], "the ROM keeps its word");
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x300, 1).unwrap(), [0x54]);
    emu.set_cheat_enabled(id, false).unwrap();
    Machine::reset(&mut emu, true);
    let once = frames(&mut emu, 5);
    assert!(once > 2 && twice == 2 * once, "{once}, {twice}");
    emu.set_cheat_enabled(id, true).unwrap();
    Machine::reset(&mut emu, true);
    assert_eq!(frames(&mut emu, 5), twice, "the power cycle keeps the cheat");
    // A byte, with the word's other half as the ROM has it, and one that the ROM does not hold.
    let mut emu = self::emulator();
    emu.add_cheat("000300:99:58", "").unwrap();
    emu.add_cheat("000300:52:54", "").unwrap();
    assert_eq!(frames(&mut emu, 5), twice);
}

#[test]
fn ram_codes_freeze_values() {
    let mut emu = emulator();
    emu.add_cheat("FF00201234", "").unwrap();
    frames(&mut emu, 3);
    assert_eq!(frames(&mut emu, 4), 0x1235, "$1234 before every frame, and the frame's interrupt");
    let mut emu = emulator();
    // Only while it holds 2.
    emu.add_cheat("FF0021:02:40", "").unwrap();
    frames(&mut emu, 1);
    let mut before = frames(&mut emu, 0);
    for _ in 0..6 {
        let now = frames(&mut emu, 1);
        assert_eq!(now, if before == 2 { 0x41 } else { before + 1 });
        before = now;
    }
    assert!(before > 0x41);
    assert!(emu.add_cheat("FF0020", "").is_err());
    assert!(emu.add_cheat("C00004:0000", "").is_err(), "no memory");
}

#[test]
fn the_cheat_list_goes_to_json_and_back() {
    let mut emu = emulator();
    emu.add_cheat("ff00201234", "frames").unwrap();
    let id = emu.add_cheat("000201:00", "").unwrap();
    emu.set_cheat_enabled(id, false).unwrap();
    let json = emu.cheats_json();
    let mut other = emulator();
    assert_eq!(other.load_cheats(&json), Ok(2));
    assert_eq!(other.enabled_cheats(), ["FF00201234"]);
    assert_eq!(other.cheats(), {
        let mut same = emu.cheats().to_vec();
        same.iter_mut().zip(other.cheats()).for_each(|(a, b)| a.id = b.id);
        same
    });
}
