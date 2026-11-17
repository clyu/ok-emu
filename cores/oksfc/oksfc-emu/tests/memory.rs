//! The memory spaces: reading and writing them, searching values, watching and freezing
//! them.

use oksfc_core::cart::Cartridge;
use oksfc_emu::{Config, Emulator, Filter, MemSpace, ValueType};

/// A console whose NMI handler counts frames at $7E:0020.
fn emulator() -> Emulator {
    let mut rom = vec![0u8; 0x2_0000];
    rom[..7].copy_from_slice(&[
        0xA9, 0x80, // LDA #$80
        0x8D, 0x00, 0x42, // STA $4200
        0x80, 0xFE, // BRA *
    ]);
    rom[0x1000..0x1007].copy_from_slice(&[
        0xEE, 0x20, 0x00, // INC $0020
        0xAD, 0x10, 0x42, // LDA $4210
        0x40, // RTI
    ]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC MEMORY TEST    ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3A..h + 0x3C].copy_from_slice(&[0x00, 0x90]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Emulator::new(Cartridge::from_bytes(&rom).unwrap(), Config::default()).unwrap()
}

#[test]
fn a_search_finds_the_frame_counter() {
    let mut emu = emulator();
    // The NMI of a frame's end runs in the next frame.
    emu.run_frame();
    assert_eq!(emu.search_start(MemSpace::Cpu, ValueType::U8, None), 0x2_0000, "WRAM");
    for _ in 0..3 {
        emu.run_frame();
        emu.search_filter(Filter::IncreasedBy(1)).unwrap();
    }
    let found = emu.search_results(10);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!((found[0].addr, found[0].value), (0x7E_0020, 3));
    assert!(Emulator::search_filter(&mut emulator(), Filter::Changed).is_err(), "no search");
}

#[test]
fn spaces_read_and_write_their_memories() {
    let mut emu = emulator();
    emu.write_memory(MemSpace::Vram, 0x1001, &[0xAB]).unwrap();
    assert_eq!(emu.snes.bus.ppu.vram[0x800], 0xAB00, "the high byte of word $800");
    emu.write_memory(MemSpace::Cgram, 2, &[0xFF, 0xFF]).unwrap();
    assert_eq!(emu.read_memory(MemSpace::Cgram, 2, 2).unwrap(), [0xFF, 0x7F], "colours have 15 bits");
    // A register through the cpu space, as the processor writes it.
    emu.write_memory(MemSpace::Cpu, 0x00_2100, &[0x0F]).unwrap();
    assert_eq!(emu.snes.bus.ppu.r.inidisp, 0x0F);
    // ROM through the cpu space, and the same byte in the rom space.
    emu.write_memory(MemSpace::Cpu, 0x80_8001, &[0x42]).unwrap();
    assert_eq!(emu.read_memory(MemSpace::Rom, 1, 1).unwrap(), [0x42]);
    emu.write_memory(MemSpace::Cpu, 0x00_0005, &[7]).unwrap();
    assert_eq!(emu.read_memory(MemSpace::Wram, 5, 1).unwrap(), [7], "WRAM through a system bank");
    assert!(emu.read_memory(MemSpace::Oam, 540, 5).is_err());
    assert!(emu.read_memory(MemSpace::Sram, 0, 1).is_err(), "no SRAM");
}

#[test]
fn frozen_watches_are_written_before_every_frame() {
    let mut emu = emulator();
    emu.run_frame();
    let id = emu.add_watch("frames", MemSpace::Wram, 0x20, ValueType::U8, Some(50));
    for _ in 0..3 {
        emu.run_frame();
        assert_eq!(emu.watches()[0].1, 51, "50, and the frame's NMI");
    }
    assert!(emu.remove_watch(id));
    emu.run_frame();
    emu.run_frame();
    assert_eq!(emu.read_memory(MemSpace::Wram, 0x20, 1).unwrap(), [53]);
}
