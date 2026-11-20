//! Cheats: codes for ROM change what the program reads, codes for WRAM freeze values; the
//! list goes to JSON and back.

use ok_api::Machine;
use oksfc_core::cart::Cartridge;
use oksfc_emu::cheat::encode_game_genie;
use oksfc_emu::{CheatEffect, Config, Emulator, MemSpace};

/// A console whose program clears $7E:0020 and enables the NMI ($8000: STZ $20, LDA #$80,
/// STA $4200), whose handler counts frames there.
fn emulator() -> Emulator {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..9].copy_from_slice(&[0x64, 0x20, 0xA9, 0x80, 0x8D, 0x00, 0x42, 0x80, 0xFE]);
    rom[0x1000..0x1007].copy_from_slice(&[0xEE, 0x20, 0x00, 0xAD, 0x10, 0x42, 0x40]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC CHEAT TEST     ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3A..h + 0x3C].copy_from_slice(&[0x00, 0x90]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Emulator::new(Cartridge::from_bytes(&rom).unwrap(), Config::default()).unwrap()
}

fn frames(emu: &mut Emulator, n: usize) -> u8 {
    for _ in 0..n {
        emu.run_frame();
    }
    emu.read_memory(MemSpace::Wram, 0x20, 1).unwrap()[0]
}

#[test]
fn a_rom_code_changes_what_the_program_reads() {
    let mut emu = emulator();
    // LDA #$00: the NMI stays off.
    let code = encode_game_genie(0x00_8003, 0x00);
    let id = emu.add_cheat(&code, "no NMI").unwrap();
    assert!(matches!(emu.cheats()[0].effect, CheatEffect::RomPatch { addr: 0x00_8003, value: 0, .. }));
    assert_eq!(frames(&mut emu, 5), 0);
    assert_eq!(emu.read_memory(MemSpace::Rom, 3, 1).unwrap(), [0x80], "the ROM keeps its byte");
    emu.set_cheat_enabled(id, false).unwrap();
    Machine::reset(&mut emu, true);
    assert_eq!(frames(&mut emu, 5), 4);
    emu.set_cheat_enabled(id, true).unwrap();
    Machine::reset(&mut emu, true);
    assert_eq!(frames(&mut emu, 5), 0, "the power cycle keeps the cheat");
}

#[test]
fn wram_codes_freeze_values() {
    let mut emu = emulator();
    emu.add_cheat("7E002030", "").unwrap();
    assert_eq!(frames(&mut emu, 4), 0x31, "$30 before every frame, and the frame's NMI");
    let mut emu = emulator();
    // Only while it holds 2.
    emu.add_cheat("7E0020:02:40", "").unwrap();
    assert_eq!(frames(&mut emu, 4), 0x41);
    assert_eq!(frames(&mut emu, 2), 0x43);
    assert!(emu.add_cheat("7E0020", "").is_err());
}

#[test]
fn the_cheat_list_goes_to_json_and_back() {
    let mut emu = emulator();
    emu.add_cheat("7e002030", "frames").unwrap();
    let id = emu.add_cheat("008001:00", "").unwrap();
    emu.set_cheat_enabled(id, false).unwrap();
    let json = emu.cheats_json();
    let mut other = emulator();
    assert_eq!(other.load_cheats(&json), Ok(2));
    assert_eq!(other.enabled_cheats(), ["7E002030"]);
    assert_eq!(other.cheats()[0].description, "frames");
}
