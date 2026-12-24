//! The memory spaces: reading and writing them, searching values, watching and freezing them.

mod common;

use common::{COUNT, COUNT_UP};
use okmd_emu::{Emulator, Filter, MemSpace, ValueType};

fn emulator() -> Emulator {
    common::emulator(&COUNT, &COUNT_UP)
}

#[test]
fn a_search_finds_the_frame_counter() {
    let mut emu = emulator();
    emu.run_frame();
    emu.run_frame();
    assert_eq!(emu.search_start(MemSpace::Cpu, ValueType::U16, None), 0xFFFF, "a word at every address of RAM");
    for _ in 0..3 {
        emu.run_frame();
        emu.search_filter(Filter::IncreasedBy(1)).unwrap();
    }
    let found = emu.search_results(10);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].addr, 0xFF_0020);
    assert!(Emulator::search_filter(&mut emulator(), Filter::Changed).is_err(), "no search");
}

#[test]
fn spaces_read_and_write_their_memories() {
    let mut emu = emulator();
    emu.run_frame();
    let mut check = |space, addr, data: &[u8], read: &[u8]| {
        emu.write_memory(space, addr, data).unwrap();
        assert_eq!(emu.read_memory(space, addr, read.len()).unwrap(), read, "{space:?}");
    };
    check(MemSpace::Vram, 0x1001, &[0xAB, 0xCD], &[0xAB, 0xCD]);
    check(MemSpace::Cram, 2, &[0xFF, 0xFF], &[0x0E, 0xEE]);
    check(MemSpace::Vsram, 78, &[0xFF, 0x12], &[0x07, 0x12]);
    check(MemSpace::Z80Ram, 0x1FFF, &[7], &[7]);
    check(MemSpace::Sram, 1, &[9], &[9]);
    check(MemSpace::Cpu, 0xE0_1235, &[1, 2, 3], &[1, 2, 3]);
    check(MemSpace::Cpu, 0x4001, &[0x42], &[0x42]);
    assert_eq!(emu.read_memory(MemSpace::Rom, 0x4001, 1).unwrap(), [0x42], "ROM through the cpu space");
    assert_eq!(emu.read_memory(MemSpace::Ram, 0x1235, 3).unwrap(), [1, 2, 3]);
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x20_0001, 1).unwrap(), [9]);
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0xA0_1FFF, 1).unwrap(), [7]);
    assert_eq!(emu.md.bus.vdp.cram[1], 0x1FF);
    // A register through the cpu space, as the processor writes it.
    emu.write_memory(MemSpace::Cpu, 0xC0_0004, &[0x87, 0x21]).unwrap();
    assert_eq!(emu.md.bus.vdp.regs[7], 0x21);
    assert!(emu.read_memory(MemSpace::Vsram, 79, 2).is_err());
    assert!(emu.read_memory(MemSpace::Rom, 0x1_FFFF, 2).is_err());
}

#[test]
fn a_changed_rom_runs_and_keeps_its_patches() {
    let mut emu = emulator();
    emu.run_frame();
    emu.run_frame();
    let count = |emu: &mut Emulator| emu.read_memory(MemSpace::Ram, 0x20, 2).unwrap()[1];
    let before = count(&mut emu);
    // addq.w #3 in the handler, with a cheat in the same page: rte becomes rtr's neighbour, nop.
    emu.add_cheat("000400:4E71", "").unwrap();
    emu.write_memory(MemSpace::Cpu, 0x300, &[0x56]).unwrap();
    emu.run_frame();
    assert_eq!(count(&mut emu), before + 3);
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x400, 2).unwrap(), [0x4E, 0x71]);
}

#[test]
fn frozen_watches_are_written_before_every_frame() {
    let mut emu = emulator();
    emu.run_frame();
    let id = emu.add_watch("frames", MemSpace::Ram, 0x20, ValueType::U16, Some(0x1000));
    for _ in 0..3 {
        emu.run_frame();
        assert_eq!(emu.watches()[0].1, 0x1001, "$1000, and the frame's interrupt");
    }
    assert!(emu.remove_watch(id));
    emu.run_frame();
    emu.run_frame();
    assert_eq!(emu.read_memory(MemSpace::Ram, 0x20, 2).unwrap(), [0x10, 0x03]);
}

/// Looking at the memories at any moment leaves the console as it runs.
#[test]
fn reads_change_nothing() {
    let (mut read, mut plain) = (emulator(), emulator());
    for i in 0..300 {
        for emu in [&mut read, &mut plain] {
            emu.step(97);
        }
        let spaces = [MemSpace::Cpu, MemSpace::Vram, MemSpace::Cram, MemSpace::Vsram, MemSpace::Z80Ram];
        read.read_memory(spaces[i % 5], 0, 64).unwrap();
        read.read_memory(MemSpace::Cpu, 0xA0_0000 + (i as u32 % 0x20) * 0x1_0000, 64).unwrap();
    }
    for emu in [&mut read, &mut plain] {
        while emu.frames_run() < 8 {
            emu.run_frame();
        }
    }
    assert!(read.save_state() == plain.save_state());
}
