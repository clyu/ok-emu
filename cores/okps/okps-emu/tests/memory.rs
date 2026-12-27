//! The memory spaces: reading and writing them, searching values, watching and freezing them.

mod common;

use common::{COUNTER, count, word};
use okps_emu::{Emulator, Filter, MemSpace, ValueType};

fn emulator() -> Emulator {
    let mut emu = common::emulator(count);
    for _ in 0..3 {
        emu.run_frame();
    }
    emu
}

#[test]
fn a_search_finds_the_frame_counter() {
    let mut emu = emulator();
    let all = 0x20_0000 - 3 + 0x400 - 3;
    assert_eq!(emu.search_start(MemSpace::Cpu, ValueType::U32, None), all, "RAM and the scratchpad");
    for _ in 0..3 {
        emu.run_frame();
        emu.search_filter(Filter::IncreasedBy(1)).unwrap();
    }
    let found = emu.search_results(10);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].addr, COUNTER);
    assert!(emulator().search_filter(Filter::Changed).is_err(), "no search");
}

#[test]
fn spaces_read_and_write_their_memories() {
    let mut emu = emulator();
    let mut check = |space, addr, data: &[u8]| {
        emu.write_memory(space, addr, data).unwrap();
        assert_eq!(emu.read_memory(space, addr, data.len()).unwrap(), data, "{space:?}");
    };
    check(MemSpace::Vram, 0x1001, &[0xAB, 0xCD]);
    check(MemSpace::SpuRam, 0x7FFFE, &[1, 2]);
    check(MemSpace::Scratchpad, 0x3FF, &[7]);
    check(MemSpace::Card1, 0x1FFFF, &[9]);
    check(MemSpace::Bios, 0x7FFFF, &[0x42]);
    check(MemSpace::Ram, 0x3_0001, &[1, 2, 3, 4, 5]);
    // The spaces within the cpu space.
    let mut read = |addr| emu.read_memory(MemSpace::Cpu, addr, 1).unwrap()[0];
    assert_eq!([read(0x8003_0002), read(0xA023_0002), read(0x1F80_03FF), read(0xBFC7_FFFF)], [2, 2, 7, 0x42]);
    assert_eq!(read(0x2000_0000), 0, "nothing answers there");
    // Registers, as the processor writes them.
    let clock = emu.ps.bus.clock;
    emu.write_memory(MemSpace::Cpu, 0x1F80_1074, &[0x0D, 0, 0, 0]).unwrap();
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x1F80_1074, 2).unwrap(), [0x0D, 0]);
    emu.write_memory(MemSpace::Cpu, 0x1F80_1DAC, &[4, 0]).unwrap();
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x1F80_1DAC, 1).unwrap(), [4]);
    assert_eq!(emu.ps.bus.clock, clock, "it takes no time");
    assert!(emu.read_memory(MemSpace::Scratchpad, 0x3FF, 2).is_err());
    assert!(emu.read_memory(MemSpace::Card2, 0, 1).is_err(), "no card is in slot 2");
    assert!(emu.read_memory(MemSpace::Cpu, 0xFFFF_FFFF, 1).is_ok());
}

/// Code that changes in RAM runs changed, compiled or not.
#[test]
fn changed_code_runs() {
    let (program, labels) = common::program(count);
    let mut emu = common::emulator_with(program, Default::default());
    for _ in 0..4 {
        emu.run_frame();
    }
    let before = word(&emu, COUNTER);
    // The cache still has the old instruction, as on a console: the line of the handler goes.
    emu.write_memory(MemSpace::Cpu, labels["handler"] + 8, &[3]).unwrap();
    let line = (labels["handler"] as usize + 8) / 16 % 256;
    emu.ps.bus.cache.tags[line] = 0;
    emu.run_frame();
    assert_eq!(word(&emu, COUNTER), before + 3);
}

#[test]
fn frozen_watches_are_written_before_every_frame() {
    let mut emu = emulator();
    let id = emu.add_watch("frames", MemSpace::Ram, COUNTER & 0x1F_FFFF, ValueType::U16, Some(0x1000));
    for _ in 0..3 {
        emu.run_frame();
        assert_eq!(emu.watches()[0].1, 0x1001, "$1000, and the frame's interrupt");
    }
    assert!(emu.remove_watch(id));
    emu.run_frame();
    emu.run_frame();
    assert_eq!(emu.read_memory(MemSpace::Cpu, COUNTER, 2).unwrap(), [0x03, 0x10]);
}

/// Looking at the memories at any moment leaves the console as it runs.
#[test]
fn reads_change_nothing() {
    let (mut read, mut plain) = (emulator(), emulator());
    for i in 0..300 {
        for emu in [&mut read, &mut plain] {
            emu.step(97);
        }
        let spaces = [MemSpace::Cpu, MemSpace::Vram, MemSpace::SpuRam, MemSpace::Card1, MemSpace::Bios];
        read.read_memory(spaces[i % 5], 0, 64).unwrap();
        read.read_memory(MemSpace::Cpu, 0x1F80_1000 + (i as u32 % 0x100) * 0x10, 64).unwrap();
    }
    for emu in [&mut read, &mut plain] {
        while emu.frames_run() < 8 {
            emu.run_frame();
        }
    }
    assert!(read.save_state() == plain.save_state());
}
