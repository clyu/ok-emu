//! The memory spaces: reading and writing them, searching values, watching and freezing
//! them.

use oksfc_core::cart::Cartridge;
use oksfc_emu::{BreakKind, Config, Emulator, EngineKind, Filter, MemSpace, RunOutcome, ValueType};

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

/// The console of [`emulator`] with the S-SMP counting at $10 of ARAM and writing the count
/// to the S-DSP's register $5D.
fn smp_emulator() -> Emulator {
    let mut emu = emulator();
    let smp = [
        0x8F, 0x5D, 0xF2, // MOV $F2,#$5D
        0xAB, 0x10, // loop: INC $10
        0xE4, 0x10, // MOV A,$10
        0xC4, 0xF3, // MOV $F3,A
        0x2F, 0xF8, // BRA loop
    ];
    emu.write_memory(MemSpace::Aram, 0x200, &smp).unwrap();
    emu.snes.bus.apu.smp.r.pc = 0x200;
    emu
}

/// The count in ARAM and in the S-DSP's register once the S-SMP has caught up with the S-CPU,
/// in a copy of `emu`.
fn smp_caught_up(emu: &Emulator) -> (u8, u8) {
    let mut copy = emulator();
    copy.load_state(&emu.save_state()).unwrap();
    copy.snes.bus.sync_apu();
    let mem = &copy.snes.bus.apu.mem;
    (mem.ram[0x10], mem.dsp.regs[0x5D])
}

/// The S-SMP runs behind the S-CPU; reads show what it has written by the S-CPU's moment, in
/// the aram and dsp spaces.
#[test]
fn reads_see_the_s_smp_caught_up_with_the_s_cpu() {
    // A console for each space, so that no other read has caught the S-SMP up.
    let [mut aram, mut dsp] = std::array::from_fn(|_| smp_emulator());
    for (frames, steps) in [(1, 0), (0, 40), (0, 7), (1, 0), (0, 100)] {
        for emu in [&mut aram, &mut dsp] {
            for _ in 0..frames {
                emu.run_frame();
            }
            emu.step(steps);
        }
        let (count, dir) = smp_caught_up(&aram);
        let at = format!("after {frames} frames, {steps} steps");
        assert_eq!(aram.read_memory(MemSpace::Aram, 0x10, 1).unwrap(), [count], "{at}");
        assert_eq!(dsp.read_memory(MemSpace::Dsp, 0x5D, 1).unwrap(), [dir], "{at}");
    }
}

/// Catching the S-SMP up for a read leaves it as running frames does, inside an instruction
/// too.
#[test]
fn reads_leave_the_s_smp_as_it_runs() {
    let mut plain = smp_emulator();
    plain.run_frame();
    let mut read = smp_emulator();
    let mut cut = 0;
    while read.snes.bus.clock < plain.snes.bus.clock {
        read.step(1);
        read.read_memory(MemSpace::Aram, 0x10, 1).unwrap();
        cut += usize::from(read.snes.bus.apu.smp.partial.is_some());
    }
    assert_eq!(read.snes.bus.clock, plain.snes.bus.clock);
    assert!(cut > 100, "reads stopped the S-SMP inside an instruction {cut} times");
    read.snes.bus.sync_apu();
    let apu = &plain.snes.bus.apu;
    assert!(apu.mem.cycles > 10_000, "the S-SMP ran: {} cycles", apu.mem.cycles);
    assert!(read.snes.bus.apu == *apu, "the S-SMP and the S-DSP");
}

/// What [`Emulator::run_frame`] does before the frame's first instruction: write the frozen
/// values.
fn apply_freezes(emu: &mut Emulator) {
    let pc = emu.snes.cpu.pc24();
    let next = emu.add_breakpoint(BreakKind::Exec, pc, pc, None).unwrap();
    assert!(matches!(emu.run_frame(), RunOutcome::Break(_)), "a frame that stops at once");
    emu.remove_breakpoint(next).unwrap();
}

/// Writes land at the S-CPU's moment, once the S-SMP has caught up with it: a byte of the
/// aram or dsp space, written by write_memory or frozen by a watch, reads back as written.
#[test]
fn writes_land_after_the_s_smp_caught_up() {
    for steps in [0, 40, 100] {
        for (space, addr) in [(MemSpace::Aram, 0x10), (MemSpace::Dsp, 0x5D)] {
            let [mut write, mut freeze] = std::array::from_fn(|_| smp_emulator());
            for emu in [&mut write, &mut freeze] {
                emu.run_frame();
                emu.step(steps);
            }
            write.write_memory(space, addr, &[0xA5]).unwrap();
            freeze.add_watch("frozen", space, addr, ValueType::U8, Some(0xA5));
            apply_freezes(&mut freeze);
            for (how, emu) in [("write_memory", &mut write), ("a frozen watch", &mut freeze)] {
                let at = format!("{how} at ${addr:02X} of {space:?}, {steps} steps after a frame");
                assert_eq!(emu.read_memory(space, addr, 1).unwrap(), [0xA5], "{at}");
            }
        }
    }
}

/// A 128 KiB SA-1 cartridge. The S-CPU releases the SA-1 and counts at $7E:0000 while the
/// SA-1 counts at $10 of I-RAM and requests an IRQ of the S-CPU every 64 counts; the S-CPU's
/// IRQ handler counts the IRQs at $7E:0001 and keeps its own count at $7E:0002.
fn sa1_cart() -> Cartridge {
    let mut rom = vec![0u8; 0x2_0000];
    let cpu: &[u8] = &[
        0x78, 0x18, 0xFB, // SEI / CLC / XCE
        0xC2, 0x30, 0xA2, 0xFF, 0x1F, 0x9A, // REP #$30 / LDX #$1FFF / TXS
        0xE2, 0x20, // SEP #$20
        0xA9, 0x00, 0x8D, 0x03, 0x22, 0xA9, 0xC0, 0x8D, 0x04, 0x22, // CRV = $C000
        0x9C, 0x00, 0x22, // STZ $2200: release the SA-1
        0xA9, 0x80, 0x8D, 0x01, 0x22, // LDA #$80 / STA $2201: its IRQs reach the S-CPU
        0x58, // CLI
        0xE6, 0x00, // loop: INC $00
        0x80, 0xFC, // BRA loop
    ];
    let irq: &[u8] = &[
        0xA5, 0x00, // LDA $00
        0x85, 0x02, // STA $02
        0xE6, 0x01, // INC $01
        0xA9, 0x80, 0x8D, 0x02, 0x22, // LDA #$80 / STA $2202: clear the request
        0x40, // RTI
    ];
    let sa1: &[u8] = &[
        0xE6, 0x10, // loop: INC $10
        0xA5, 0x10, // LDA $10
        0x29, 0x3F, // AND #$3F
        0xD0, 0xF8, // BNE loop
        0xA9, 0x80, 0x8D, 0x09, 0x22, // LDA #$80 / STA $2209: IRQ to the S-CPU
        0x80, 0xF1, // BRA loop
    ];
    for (at, bytes) in [(0, cpu), (0x1800, irq), (0x4000, sa1)] {
        rom[at..at + bytes.len()].copy_from_slice(bytes);
    }
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC SA-1 MEMORY    ");
    rom[h + 0x15] = 0x23;
    rom[h + 0x16] = 0x34;
    rom[h + 0x17] = 0x07;
    rom[h + 0x18] = 0x05;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x2E..h + 0x30].copy_from_slice(&[0x00, 0x98]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Cartridge::from_bytes(&rom).unwrap()
}

fn sa1_emulator() -> Emulator {
    Emulator::new(sa1_cart(), Config { engine: EngineKind::Interp, ..Config::default() }).unwrap()
}

/// I-RAM as the SA-1 has it once it has caught up with the S-CPU, in a copy of `emu`.
fn iram_caught_up(emu: &Emulator, addr: usize) -> u8 {
    let mut copy = sa1_emulator();
    copy.load_state(&emu.save_state()).unwrap();
    copy.snes.bus.sync_sa1();
    copy.snes.bus.sa1.as_ref().unwrap().iram[addr]
}

/// The SA-1 runs behind the S-CPU; reads, searches and watches show what it has written by
/// the S-CPU's moment, in the iram space and at $3000-$37FF of the cpu space.
#[test]
fn reads_see_the_sa1_caught_up_with_the_s_cpu() {
    // A console for each way of reading, so that no other read has caught the SA-1 up.
    let [mut iram, mut cpu, mut watch, mut start, mut results, mut filter] = std::array::from_fn(|_| sa1_emulator());
    watch.add_watch("count", MemSpace::Iram, 0x10, ValueType::U8, None);
    let count = Some((0x00_3010, 0x00_3010));
    results.search_start(MemSpace::Cpu, ValueType::U8, count);
    filter.search_start(MemSpace::Cpu, ValueType::U8, count);
    for (frames, steps) in [(1, 0), (0, 1), (0, 5), (1, 0), (0, 40)] {
        for emu in [&mut iram, &mut cpu, &mut watch, &mut start, &mut results, &mut filter] {
            for _ in 0..frames {
                emu.run_frame();
            }
            emu.step(steps);
        }
        let want = iram_caught_up(&iram, 0x10);
        let at = format!("after {frames} frames, {steps} steps");
        assert_eq!(iram.read_memory(MemSpace::Iram, 0x10, 1).unwrap(), [want], "{at}");
        assert_eq!(cpu.read_memory(MemSpace::Cpu, 0x00_3010, 1).unwrap(), [want], "{at}");
        let want = i64::from(want);
        assert_eq!(watch.watches()[0].1, want, "watch {at}");
        start.search_start(MemSpace::Cpu, ValueType::U8, count);
        assert_eq!(start.search_results(1)[0].previous, want, "the values a search starts from, {at}");
        assert_eq!(results.search_results(1)[0].value, want, "search results {at}");
        assert_eq!(filter.search_filter(Filter::Eq(want)).unwrap(), 1, "search filter {at}");
    }
}

/// Writes land at the S-CPU's moment, once the SA-1 has caught up with it: the count at $10
/// of I-RAM reads back as written by write_memory (in the iram space, the SA-1's and the cpu
/// space), or frozen by a watch or by a cheat that compares it first.
#[test]
fn writes_land_after_the_sa1_caught_up() {
    type Write = fn(&mut Emulator);
    let ways: [(&str, Write); 5] = [
        ("write_memory in iram", |emu| emu.write_memory(MemSpace::Iram, 0x10, &[0xA5]).unwrap()),
        ("write_memory in sa1", |emu| emu.write_memory(MemSpace::Sa1, 0x10, &[0xA5]).unwrap()),
        ("write_memory in cpu", |emu| emu.write_memory(MemSpace::Cpu, 0x00_3010, &[0xA5]).unwrap()),
        ("a frozen watch", |emu| {
            emu.add_watch("count", MemSpace::Iram, 0x10, ValueType::U8, Some(0xA5));
            apply_freezes(emu);
        }),
        ("a cheat with the count as compare value", |emu| {
            let count = iram_caught_up(emu, 0x10);
            emu.add_cheat(&format!("003010:{count:02X}:A5"), "").unwrap();
            apply_freezes(emu);
        }),
    ];
    for steps in [0, 5, 40] {
        for (how, write) in ways {
            let mut emu = sa1_emulator();
            emu.run_frame();
            emu.step(steps);
            write(&mut emu);
            let at = format!("{how}, {steps} steps after a frame");
            assert_eq!(emu.read_memory(MemSpace::Iram, 0x10, 1).unwrap(), [0xA5], "{at}");
        }
    }
}

/// Catching the SA-1 up for a read does not bring its IRQ to the S-CPU sooner: reading
/// after every instruction leaves the game as running frames does.
#[test]
fn reads_leave_the_game_as_it_runs() {
    let mut plain = sa1_emulator();
    plain.run_frame();
    plain.run_frame();
    let mut read = sa1_emulator();
    while read.snes.bus.clock < plain.snes.bus.clock {
        read.step(1);
        read.read_memory(MemSpace::Iram, 0x10, 1).unwrap();
    }
    assert_eq!(read.snes.bus.clock, plain.snes.bus.clock);
    let wram = |emu: &mut Emulator| emu.read_memory(MemSpace::Wram, 0, 3).unwrap();
    let (got, want) = (wram(&mut read), wram(&mut plain));
    assert!(want[1] > 10, "the S-CPU took the SA-1's IRQs: {want:?}");
    assert_eq!(got, want, "the counts, and the S-CPU's when the last IRQ came");
    assert_eq!(read.snes.cpu.pc24(), plain.snes.cpu.pc24());
}
