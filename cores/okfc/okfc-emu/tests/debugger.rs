//! Debugger, memory tools and cheats through the `Emulator` facade.

use okfc_core::cart::Cartridge;
use okfc_core::mapper::Mapper;
use okfc_emu::{BreakKind, Emulator, EngineKind, Filter, MemSpace, RunOutcome, ValueType};

/// nestest.nes and its log from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../tests/roms/external/visual/other");

/// NROM-256 with `code` at $8000 (reset vector → $8000) and `data` at $9000.
fn cart(code: &[u8], data: &[u8]) -> Cartridge {
    let mut img = b"NES\x1A\x02\x01\x00\x00".to_vec();
    img.resize(16, 0);
    let mut prg = vec![0xEAu8; 0x8000];
    prg[..code.len()].copy_from_slice(code);
    prg[0x1000..0x1000 + data.len()].copy_from_slice(data);
    prg[0x7FFC] = 0x00;
    prg[0x7FFD] = 0x80;
    img.extend_from_slice(&prg);
    img.extend(std::iter::repeat_n(0u8, 0x2000));
    Cartridge::from_bytes(&img).unwrap()
}

/// loop: INC $10 ; LDA $9000 ; STA $20 ; JMP loop
const COUNTER: [u8; 10] = [0xE6, 0x10, 0xAD, 0x00, 0x90, 0x85, 0x20, 0x4C, 0x00, 0x80];

#[test]
fn exec_breakpoint_matches_nestest_log() {
    if !["nestest.nes", "nestest.log"].iter().all(|f| std::path::Path::new(NESTEST).join(f).exists()) {
        eprintln!("skipping: nestest.nes/nestest.log not found in {NESTEST} (run scripts/fetch-test-roms.sh)");
        return;
    }
    let cart = Cartridge::load(format!("{NESTEST}/nestest.nes")).unwrap();
    let log = std::fs::read_to_string(format!("{NESTEST}/nestest.log")).unwrap();
    let mut emu = Emulator::new(&cart, EngineKind::Jit).unwrap();
    emu.nes.cpu.pc = 0xC000;
    let id = emu.add_breakpoint(BreakKind::Exec, 0xC72D, 0xC72D, None).unwrap();
    let RunOutcome::Break(info) = emu.run_frame() else { panic!("no break") };
    assert_eq!((info.breakpoint, info.pc), (id, 0xC72D));
    let expected = log.lines().find(|l| l.starts_with("C72D")).unwrap().trim_end();
    assert_eq!(emu.nes.trace_line(), expected);
    // Resuming does not stop at the same instruction again immediately.
    assert!(matches!(emu.step(1), RunOutcome::Stepped));
    assert_ne!(emu.nes.cpu.pc, 0xC72D);
}

#[test]
fn conditional_write_breakpoint_and_trace() {
    let mut emu = Emulator::new(&cart(&COUNTER, &[0x42]), EngineKind::Jit).unwrap();
    emu.debugger.set_trace(8);
    emu.add_breakpoint(BreakKind::Write, 0x0010, 0x0010, Some("[$10] == 5")).unwrap();
    let RunOutcome::Break(info) = emu.run_frame() else { panic!("no break") };
    assert_eq!((info.addr, info.value), (Some(0x0010), Some(5)));
    assert_eq!(emu.nes.bus.peek(0x10), 5);
    let trace = emu.debugger.trace(8);
    assert_eq!(trace.len(), 8);
    assert!(trace.last().unwrap().starts_with("8000  E6 10     INC $10 = 04"), "{trace:?}");
}

#[test]
fn access_breakpoints_give_where_the_ppu_was_at_the_access() {
    // LDX #0 ; loop: DEX ; BNE loop ; STA addr: the write comes some 1280 cycles in.
    let stop = |addr: u16| {
        let [lo, hi] = addr.to_le_bytes();
        let code = [0xA2, 0x00, 0xCA, 0xD0, 0xFD, 0x8D, lo, hi];
        let mut emu = Emulator::new(&cart(&code, &[]), EngineKind::Interp).unwrap();
        emu.add_breakpoint(BreakKind::Write, addr, addr, None).unwrap();
        let RunOutcome::Break(info) = emu.run_frame() else { panic!("no break at ${addr:04X}") };
        info.ppu.unwrap()
    };
    // A write to a PPU register catches the PPU up to it anyway; one to RAM does not.
    let ppu = stop(0x2005);
    assert!((ppu.frame, ppu.scanline) == (0, 11), "{ppu:?}");
    assert_eq!(stop(0x0300), ppu);
}

#[test]
fn search_finds_the_counter() {
    let mut emu = Emulator::new(&cart(&COUNTER, &[0x42]), EngineKind::Jit).unwrap();
    emu.run_frame();
    emu.search_start(MemSpace::Cpu, ValueType::U8, None);
    for _ in 0..3 {
        emu.step(4); // one loop iteration: $10 goes up by one
        emu.search_filter(Filter::IncreasedBy(1)).unwrap();
    }
    emu.step(40);
    let n = emu.search_filter(Filter::Changed).unwrap();
    let hits = emu.search_results(10);
    assert!(hits.iter().any(|c| c.addr == 0x10), "{n} candidates: {hits:?}");
    assert!(n <= 3, "{hits:?}");
}

#[test]
fn game_genie_patches_rom_reads_on_both_engines() {
    for engine in [EngineKind::Interp, EngineKind::Jit] {
        let mut emu = Emulator::new(&cart(&COUNTER, &[0x42]), engine).unwrap();
        let code = okfc_emu::cheat::encode_game_genie(&okfc_core::system::RomPatch {
            addr: 0x9000,
            value: 0x99,
            compare: None,
        });
        let id = emu.add_cheat(&code, "test").unwrap();
        emu.run_frame();
        assert_eq!(emu.nes.bus.peek(0x20), 0x99, "{engine:?}");
        assert_eq!(emu.nes.bus.peek(0x9000), 0x99, "the debugger sees patched reads");
        // A compare value that does not match leaves the ROM alone.
        emu.remove_cheat(id).unwrap();
        let code = okfc_emu::cheat::encode_game_genie(&okfc_core::system::RomPatch {
            addr: 0x9000,
            value: 0x99,
            compare: Some(0x41),
        });
        emu.add_cheat(&code, "").unwrap();
        emu.run_frame();
        assert_eq!(emu.nes.bus.peek(0x20), 0x42, "{engine:?}");
    }
}

#[test]
fn freezes_and_watches() {
    let mut emu = Emulator::new(&cart(&COUNTER, &[0x42]), EngineKind::Jit).unwrap();
    emu.add_cheat("0011:33", "freeze").unwrap();
    let w = emu.add_watch("counter", MemSpace::Cpu, 0x10, ValueType::U8, None);
    emu.add_watch("frozen", MemSpace::Cpu, 0x30, ValueType::U16, Some(0x1234));
    emu.run_frame();
    assert_eq!(emu.nes.bus.peek(0x11), 0x33);
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x30, 2).unwrap(), [0x34, 0x12]);
    let watches = emu.watches();
    assert!(watches.iter().any(|(x, v)| x.id == w && *v == i64::from(emu.nes.bus.peek(0x10))));
}

#[test]
fn rom_writes_invalidate_compiled_code() {
    let mut emu = Emulator::new(&cart(&COUNTER, &[0x42]), EngineKind::Jit).unwrap();
    emu.run_frame();
    // Turn `INC $10` into `DEC $10`.
    emu.write_memory(MemSpace::Cpu, 0x8000, &[0xC6]).unwrap();
    emu.run_frame();
    let before = emu.nes.bus.peek(0x10);
    emu.step(4); // one loop iteration
    assert_eq!(emu.nes.bus.peek(0x10), before.wrapping_sub(1), "the counter must now go down");
    assert_eq!(emu.read_memory(MemSpace::PrgRom, 0, 1).unwrap(), [0xC6]);
    let lines = emu.disassemble(0x8000, 2);
    assert_eq!(lines[0].text, "DEC $10");
    assert_eq!(lines[1].text, "LDA $9000");
}

/// A cartridge on board `mapper` (iNES number) with 32 KiB of PRG-ROM holding `code` at
/// `offset`, which reset runs at $8000 + `offset`, and 8 KiB of CHR-ROM filled with `chr`.
fn board(mapper: u8, offset: usize, code: &[u8], chr: u8) -> Cartridge {
    let mut img = vec![b'N', b'E', b'S', 0x1A, 2, 1, mapper << 4, mapper & 0xF0];
    img.resize(16, 0);
    let mut prg = vec![0xEAu8; 0x8000];
    prg[offset..offset + code.len()].copy_from_slice(code);
    let [lo, hi] = (0x8000 + offset as u16).to_le_bytes();
    prg[0x7FFC] = lo;
    prg[0x7FFD] = hi;
    img.extend_from_slice(&prg);
    img.extend(std::iter::repeat_n(chr, 0x2000));
    Cartridge::from_bytes(&img).unwrap()
}

/// Run on from the end of a frame (the start of vblank, line 241) to about line 120 of the
/// next picture: 16000 CPU cycles are 48000 dots, 141 lines of 341. The PPU, left alone by
/// the programs below, is then still at the end of vblank (line 261).
fn to_mid_picture(emu: &mut Emulator) {
    let start = emu.nes.cycles();
    while emu.nes.cycles() - start < 16_000 {
        emu.step(1);
    }
}

#[test]
fn writes_land_where_the_cpu_is_in_the_picture() {
    // With rendering off, as COUNTER leaves it, every line shows the backdrop colour.
    const RED: u8 = 0x16;
    type Write = fn(&mut Emulator);
    let ways: [(&str, Write); 2] = [
        ("write_memory", |emu| emu.write_memory(MemSpace::Palette, 0, &[RED]).unwrap()),
        ("a frozen watch", |emu| {
            // Written at the start of the next frame, here.
            emu.add_watch("backdrop", MemSpace::Palette, 0, ValueType::U8, Some(RED.into()));
        }),
    ];
    for (way, write) in ways {
        let mut emu = Emulator::new(&cart(&COUNTER, &[]), EngineKind::Jit).unwrap();
        emu.run_frame();
        to_mid_picture(&mut emu);
        write(&mut emu);
        emu.run_frame();
        let fb = emu.nes.frame_buffer();
        let red = (0..240).find(|y| fb[y * 256..][..256].iter().all(|&p| p & 0x3F == u16::from(RED)));
        assert!(red.is_some_and(|y| (115..=125).contains(&y)), "{way}: red from line {red:?}, not about 120");
    }
}

#[test]
fn reads_see_the_ppu_where_the_cpu_is() {
    // Rendering on, with every tile solid and sprite 0 at (64, 32): its hit comes at line 33
    // and stays in $2002 until the end of vblank.
    #[rustfmt::skip]
    let code = [
        0x2C, 0x02, 0x20, 0x10, 0xFB, // wait for vblank: BIT $2002 ; BPL
        0x2C, 0x02, 0x20, 0x10, 0xFB, // and again, for the PPU to take writes
        0xA9, 0x00, 0x8D, 0x03, 0x20, // LDA #0 ; STA $2003
        0xA9, 0x20, 0x8D, 0x04, 0x20, // sprite 0: Y 32,
        0xA9, 0x00, 0x8D, 0x04, 0x20, // tile 0,
        0x8D, 0x04, 0x20,             // attributes 0,
        0xA9, 0x40, 0x8D, 0x04, 0x20, // X 64
        0xA9, 0x1E, 0x8D, 0x01, 0x20, // LDA #$1E ; STA $2001
        0xE6, 0x10, 0x4C, 0x26, 0x80, // loop: INC $10 ; JMP loop
    ];
    type Read = fn(&mut Emulator) -> u8;
    let ways: [(&str, Read); 3] = [
        ("read_memory", |emu| emu.read_memory(MemSpace::Cpu, 0x2002, 1).unwrap()[0]),
        ("a watch", |emu| {
            emu.add_watch("status", MemSpace::Cpu, 0x2002, ValueType::U8, None);
            emu.watches()[0].1 as u8
        }),
        ("a search", |emu| {
            emu.search_start(MemSpace::Cpu, ValueType::U8, Some((0x2002, 0x2002)));
            emu.search_results(1)[0].value as u8
        }),
    ];
    for (way, read) in ways {
        let mut emu = Emulator::new(&board(0, 0, &code, 0xFF), EngineKind::Jit).unwrap();
        for _ in 0..4 {
            emu.run_frame();
        }
        to_mid_picture(&mut emu);
        assert_ne!(read(&mut emu) & 0x40, 0, "{way}: no sprite 0 hit in $2002 at line 120");
    }
}

#[test]
fn reads_see_the_boards_counter_and_the_apu_where_the_cpu_is() {
    // The Namco 163's IRQ counter, from 0 and enabled, goes up by one every CPU cycle.
    #[rustfmt::skip]
    let code = [
        0xA9, 0x00, 0x8D, 0x00, 0x50, // LDA #0 ; STA $5000
        0xA9, 0x80, 0x8D, 0x00, 0x58, // LDA #$80 ; STA $5800
        0xE6, 0x10, 0x4C, 0x0A, 0xE0, // loop: INC $10 ; JMP loop
    ];
    let mut emu = Emulator::new(&board(19, 0x6000, &code, 0), EngineKind::Jit).unwrap();
    emu.step(10);
    let counter = |emu: &mut Emulator| {
        let lo = emu.read_memory(MemSpace::Cpu, 0x5000, 1).unwrap()[0];
        let hi = emu.read_memory(MemSpace::Cpu, 0x5800, 1).unwrap()[0];
        (u64::from(hi & 0x7F) << 8 | u64::from(lo), emu.nes.cycles())
    };
    let (before, then) = counter(&mut emu);
    emu.step(200);
    let (after, now) = counter(&mut emu);
    assert_eq!(after - before, now - then, "the counter read {before} and then {after}");

    // A pulse whose length counter (2) runs out at the second half-frame clock, about
    // 29830 cycles after the frame counter's reset: after the end of the first frame (27400
    // cycles in), before the second, at which the APU would run anyway.
    #[rustfmt::skip]
    let code = [
        0xA9, 0x40, 0x8D, 0x17, 0x40, // LDA #$40 ; STA $4017: 4 steps, no IRQ
        0xA9, 0x01, 0x8D, 0x15, 0x40, // LDA #1 ; STA $4015
        0xA9, 0x18, 0x8D, 0x03, 0x40, // LDA #$18 ; STA $4003: length 2
        0xE6, 0x10, 0x4C, 0x0F, 0x80, // loop: INC $10 ; JMP loop
    ];
    let mut emu = Emulator::new(&board(0, 0, &code, 0), EngineKind::Jit).unwrap();
    emu.run_frame();
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x4015, 1).unwrap()[0] & 1, 1, "the pulse sounds");
    to_mid_picture(&mut emu);
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x4015, 1).unwrap()[0] & 1, 0, "the pulse has stopped");
}

/// A Namco 163 with channel 8 alone enabled, which it updates every 15 CPU cycles, in the
/// middle of the second frame's picture. With a frequency of $10000 and a wave of 256 samples,
/// the top byte of its phase, RAM $7D, at which the RAM address is left, goes up by one at
/// every update.
fn namco163_counting() -> Emulator {
    #[rustfmt::skip]
    let code = [
        0x78,                         // SEI
        0xA9, 0xF8, 0x8D, 0x00, 0xF8, // LDA #$F8 ; STA $F800: RAM $78, auto-increment
        0xA9, 0x00, 0xA2, 0x08,       // LDA #0 ; LDX #8
        0x8D, 0x00, 0x48,             // clear: STA $4800 (channel 8's registers, $78-$7F)
        0xCA, 0xD0, 0xFA,             // DEX ; BNE clear
        0xA9, 0x7C, 0x8D, 0x00, 0xF8, // LDA #$7C ; STA $F800
        0xA9, 0x01, 0x8D, 0x00, 0x48, // LDA #1 ; STA $4800: frequency $10000, 256 samples
        0xA9, 0x7D, 0x8D, 0x00, 0xF8, // LDA #$7D ; STA $F800: the phase's top byte
        0xA9, 0x00, 0x8D, 0x00, 0xE0, // LDA #0 ; STA $E000: sound on
        0x4C, 0x24, 0xE0,             // loop: JMP loop
    ];
    let mut emu = Emulator::new(&board(19, 0x6000, &code, 0), EngineKind::Jit).unwrap();
    emu.run_frame();
    to_mid_picture(&mut emu);
    emu
}

/// The top byte of channel 8's phase as `read` gives it, before and after 200 more jumps of
/// 3 cycles, in which the channel is updated 40 times wherever they start.
fn phase_over_200_jumps(emu: &mut Emulator, read: fn(&mut Emulator) -> u8) -> (u8, u8) {
    let (before, then) = (read(emu), emu.nes.cycles());
    emu.step(200);
    let (after, now) = (read(emu), emu.nes.cycles());
    assert_eq!(now - then, 600);
    (before, after)
}

#[test]
fn reads_see_the_cartridges_sound_where_the_cpu_is() {
    let mut emu = namco163_counting();
    let (before, after) = phase_over_200_jumps(&mut emu, |emu| emu.read_memory(MemSpace::Cpu, 0x4800, 1).unwrap()[0]);
    assert_eq!(after.wrapping_sub(before), 40, "the phase read {before} and then {after}");

    // The MMC5's pulse 1 with a length of 4, which the chip's own clock, every 7424 cycles,
    // runs out at 29696 cycles: after the end of the first frame (27400 cycles in), before
    // the second, at which the console would run the channels anyway.
    #[rustfmt::skip]
    let code = [
        0xA9, 0x01, 0x8D, 0x15, 0x50, // LDA #1 ; STA $5015
        0xA9, 0x10, 0x8D, 0x00, 0x50, // LDA #$10 ; STA $5000: volume 0, length counted
        0xA9, 0x28, 0x8D, 0x03, 0x50, // LDA #$28 ; STA $5003: length 4
        0x4C, 0x0F, 0xE0,             // loop: JMP loop
    ];
    let mut emu = Emulator::new(&board(5, 0x6000, &code, 0), EngineKind::Jit).unwrap();
    emu.run_frame();
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x5015, 1).unwrap()[0] & 1, 1, "the pulse sounds");
    to_mid_picture(&mut emu);
    assert_eq!(emu.read_memory(MemSpace::Cpu, 0x5015, 1).unwrap()[0] & 1, 0, "the pulse has stopped");
}

#[test]
fn the_board_shows_its_sound_where_the_cpu_is() {
    // What get_status shows of the board.
    let mut emu = namco163_counting();
    let (before, after) = phase_over_200_jumps(&mut emu, |emu| match emu.nes.bus.mapper_now() {
        Mapper::Namco163(x) => x.state().audio.ram[0x7D],
        _ => unreachable!(),
    });
    assert_eq!(after.wrapping_sub(before), 40, "the phase showed {before} and then {after}");
}
