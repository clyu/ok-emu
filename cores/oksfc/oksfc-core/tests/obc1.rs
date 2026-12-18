//! A console with the OBC1's board: its SRAM and ports on the bus, the page of the ports kept
//! off the fastmem mappings, and what save states and the power switch keep.

use oksfc_core::Snes;
use oksfc_core::arena::{PAGE_SHIFT, Region};
use oksfc_core::cart::{Cartridge, MapMode};
use oksfc_core::cpu::Bus as _;

/// A 2 MiB LoROM image with the OBC1 and 8 KiB of SRAM with a battery, as Metal Combat's,
/// whose program waits.
fn cart() -> Cartridge {
    let mut rom = vec![0u8; 0x20_0000];
    rom[..3].copy_from_slice(&[0x78, 0x80, 0xFE]); // SEI / BRA *
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC OBC1 TEST      ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x16] = 0x25;
    rom[h + 0x17] = 0x0B;
    rom[h + 0x18] = 0x03;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

/// Write sprite `index`'s entry and its high bits through the ports of bank `bank`, with the
/// table at $7C00.
fn put_sprite(snes: &mut Snes, bank: u32, index: u8, entry: [u8; 4], high: u8) {
    let port = |a: u32| bank << 16 | a;
    snes.bus.write(port(0x7FF5), 0);
    snes.bus.write(port(0x7FF6), index);
    for (i, v) in entry.into_iter().enumerate() {
        snes.bus.write(port(0x7FF0 + i as u32), v);
    }
    snes.bus.write(port(0x7FF4), high);
}

#[test]
fn the_ports_write_the_table_in_sram() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    assert_eq!(snes.bus.board.map, MapMode::Obc1);
    put_sprite(&mut snes, 0x00, 5, [0x10, 0x20, 0x30, 0x40], 3);
    put_sprite(&mut snes, 0xBF, 6, [0x11, 0x21, 0x31, 0x41], 2);
    assert_eq!(snes.bus.read(0x00_7C14), 0x10, "sprite 5 at $7C00 + 5 × 4");
    assert_eq!(snes.bus.read(0x80_7C1B), 0x41);
    assert_eq!(snes.bus.read(0x3F_7E01), 0b10_11 << 2, "sprites 5 and 6 in the high table's second byte");
    let sram = snes.bus.arena.region(Region::Sram);
    assert_eq!(sram[0x1C14..0x1C1C], [0x10, 0x20, 0x30, 0x40, 0x11, 0x21, 0x31, 0x41]);
    assert_eq!(sram[0x1FF6], 6, "Index, as written");
    // The ports read the entry back.
    assert_eq!(snes.bus.read(0x00_7FF2), 0x31);
    assert_eq!(snes.bus.read(0x00_7FF4), 0b10_11 << 2);
    assert_eq!(snes.bus.peek(0x00_7FF1), 0x21, "a debugger reads what the port does");
}

#[test]
fn the_page_of_the_ports_goes_the_slow_way() {
    let snes = Snes::new(&cart(), None).unwrap();
    let mapped = |addr: u32| snes.bus.arena.page(addr as usize >> PAGE_SHIFT).target;
    assert_eq!(mapped(0x00_6000), Some((Region::Sram, 0)));
    assert_eq!(mapped(0x80_6FFF), Some((Region::Sram, 0)));
    assert_eq!(mapped(0x00_7000), None);
    assert_eq!(mapped(0xBF_7FF0), None);
    assert_eq!(mapped(0x70_6000), Some((Region::Sram, 0)), "SRAM where LoROM boards have it");
    assert_eq!(mapped(0xFD_7FF0), None);
}

#[test]
fn sram_holds_what_the_bus_writes_around_the_ports() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    for (addr, v) in [(0x00_6000, 0x01), (0x20_7000, 0x02), (0x9F_7FEF, 0x03), (0x00_7FF8, 0x04), (0x00_7FFF, 0x05)] {
        snes.bus.write(addr, v);
        assert_eq!(snes.bus.read(addr | 0x80_0000), v, "{addr:06X} in the upper banks");
    }
    let sram = snes.bus.arena.region(Region::Sram);
    assert_eq!([sram[0], sram[0x1000], sram[0x1FEF], sram[0x1FF8], sram[0x1FFF]], [1, 2, 3, 4, 5]);
}

#[test]
fn the_game_s_saved_data_at_70_6000_is_the_same_sram() {
    let mut snes = Snes::new(&cart(), None).unwrap();
    // As the game's clearing of its saved data writes it and reads it back for the sum.
    for (i, v) in [0x8B, 0x80, 0xFF, 0x42].into_iter().enumerate() {
        snes.bus.write(0x70_6000 + i as u32, v);
    }
    assert_eq!(snes.bus.read(0x70_6002), 0xFF);
    assert_eq!(snes.bus.read(0x00_6003), 0x42, "the bytes of the system banks' $6000");
    assert_eq!(snes.bus.read(0xF0_0001), 0x80, "repeated");
    assert_eq!(snes.bus.arena.region(Region::Sram)[..4], [0x8B, 0x80, 0xFF, 0x42]);
}

#[test]
fn states_and_the_power_switch_keep_the_table_and_the_registers() {
    let cart = cart();
    let mut snes = Snes::new(&cart, None).unwrap();
    put_sprite(&mut snes, 0, 127, [1, 2, 3, 4], 1);
    let state = snes.save_state();
    put_sprite(&mut snes, 0, 0, [9, 9, 9, 9], 0);
    snes.load_state(&state).unwrap();
    assert_eq!(snes.bus.read(0x7FF6), 127, "Index");
    assert_eq!(snes.bus.read(0x7FF3), 4);
    snes.power_cycle(&cart).unwrap();
    assert_eq!(snes.bus.read(0x7FF0), 1, "the battery keeps the SRAM, the registers in it");
    assert_eq!(snes.bus.read(0x7E1F) >> 6, 1);
}
