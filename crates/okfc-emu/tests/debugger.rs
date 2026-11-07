//! Debugger, memory tools and cheats through the `Emulator` facade.

use okfc_core::cart::Cartridge;
use okfc_emu::{BreakKind, Emulator, EngineKind, Filter, MemSpace, RunOutcome, ValueType};

/// nestest.nes and its log from the third-party test ROM set (see scripts/fetch-test-roms.sh).
const NESTEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/roms/external/visual/other");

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
    let hits = emu.search.as_ref().unwrap().results(&emu.nes, 10);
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
