//! The counts of the work emulation took (`ok-emu bench`, the `get_counters` tool), which
//! only grow: bench subtracts each frame's from the next one's.

use ok_api::Work as _;
use okfc_core::cart::Cartridge;
use okfc_core::counters;
use okfc_emu::work::Work;
use okfc_emu::{Emulator, EngineKind};

/// NROM-256 whose program writes the PPU's registers in a loop, so that the PPU catches up.
fn emulator(engine: EngineKind) -> Emulator {
    let mut img = b"NES\x1A\x02\x01\x00\x00".to_vec();
    img.resize(16, 0);
    let mut prg = vec![0xEAu8; 0x8000];
    // loop: LDA #$1E ; STA $2001 ; LDA $2002 ; JMP loop
    prg[..11].copy_from_slice(&[0xA9, 0x1E, 0x8D, 0x01, 0x20, 0xAD, 0x02, 0x20, 0x4C, 0x00, 0x80]);
    prg[0x7FFC] = 0x00;
    prg[0x7FFD] = 0x80;
    img.extend_from_slice(&prg);
    img.extend(std::iter::repeat_n(0u8, 0x2000));
    Emulator::new(&Cartridge::from_bytes(&img).unwrap(), engine).unwrap()
}

/// The work of one frame run after `change`, which neither runs the CPU nor counts.
fn frame_after(emu: &mut Emulator, change: impl FnOnce(&mut Emulator)) -> Work {
    let (before, frames) = (Work::of(emu), emu.frames_run());
    change(emu);
    emu.run_frame();
    assert_eq!(emu.frames_run(), frames + 1, "the frames run, by which movies find their place, only grow");
    Work::of(emu).since(before)
}

#[test]
fn power_cycles_and_state_loads_set_no_count_back() {
    for engine in [EngineKind::Interp, EngineKind::Jit] {
        let mut emu = emulator(engine);
        for _ in 0..3 {
            emu.run_frame();
        }
        let state = emu.save_state();
        let usual = frame_after(&mut emu, |_| {});
        for (what, change) in [
            ("power cycle", Box::new(|emu: &mut Emulator| emu.power_cycle()) as Box<dyn Fn(&mut Emulator)>),
            ("state load", Box::new(move |emu: &mut Emulator| emu.load_state(&state).unwrap())),
        ] {
            let work = frame_after(&mut emu, change);
            // A frame from power-on ends at the first vblank, before a whole frame's cycles.
            assert!(work.cycles() > 20_000 && work.cycles() <= usual.cycles(), "{engine:?}, {what}: {work:?}");
            let catch_ups = |w: &Work| w.fields().into_iter().find(|f| f.0 == "catch_ups").map(|f| f.1);
            if counters::ENABLED {
                assert!(catch_ups(&work) > Some(0), "{engine:?}, {what}: {work:?}");
            }
        }
    }
}

/// UxROM of 128 KiB whose program maps its seven switchable banks in turn. The windows of the
/// address space are prepared when the ROM is loaded, so the first time that a bank is mapped
/// takes one call, for the bank, and not those for the RAM and the fixed bank too.
#[test]
fn the_first_bank_switches_map_only_the_bank() {
    let mut img = b"NES\x1A\x08\x00\x20\x00".to_vec();
    img.resize(16, 0);
    let mut prg = vec![0xEAu8; 0x20000];
    // $C000: LDX #0 ; loop: TXA ; STA $C100,X ; INX ; CPX #7 ; BNE loop ; end: JMP end
    let code = [0xA2, 0x00, 0x8A, 0x9D, 0x00, 0xC1, 0xE8, 0xE0, 0x07, 0xD0, 0xF7, 0x4C, 0x0B, 0xC0];
    prg[0x1C000..0x1C000 + code.len()].copy_from_slice(&code);
    // The bytes that the writes meet, equal to the banks: the board's ROM drives the bus too.
    prg[0x1C100..0x1C107].copy_from_slice(&[0, 1, 2, 3, 4, 5, 6]);
    prg[0x1FFFC..0x1FFFE].copy_from_slice(&[0x00, 0xC0]);
    img.extend_from_slice(&prg);
    let cart = Cartridge::from_bytes(&img).unwrap();
    for engine in [EngineKind::Interp, EngineKind::Jit] {
        let mut emu = Emulator::new(&cart, engine).unwrap();
        let work = frame_after(&mut emu, |_| {});
        assert_eq!(emu.nes.cpu.x, 7, "{engine:?}: the program is done");
        let remaps = work.fields().into_iter().find(|f| f.0 == "remaps").map(|f| f.1);
        assert_eq!(remaps, Some(6), "{engine:?}: a call for each bank but the one mapped at power-on");
    }
}
