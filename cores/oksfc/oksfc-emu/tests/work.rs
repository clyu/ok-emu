//! The counts of the work emulation took (`ok-emu bench`), which only grow: bench subtracts
//! each frame's from the next one's.

use ok_api::Work as _;
use oksfc_core::cart::Cartridge;
use oksfc_core::counters;
use oksfc_emu::work::Work;
use oksfc_emu::{Config, Emulator, EngineKind};

/// A LoROM console whose program counts up in A in a loop.
fn emulator(engine: EngineKind) -> Emulator {
    let mut rom = vec![0u8; 0x2_0000];
    // CLC; XCE; LDA #0; loop: INC A; BRA loop
    rom[..8].copy_from_slice(&[0x18, 0xFB, 0xA9, 0x00, 0x1A, 0x80, 0xFD, 0x00]);
    let h = 0x7FC0;
    rom[h..h + 21].copy_from_slice(b"OKSFC WORK TEST      ");
    rom[h + 0x15] = 0x20;
    rom[h + 0x17] = 0x07;
    rom[h + 0x1C..h + 0x20].copy_from_slice(&[0xFF, 0xFF, 0x00, 0x00]);
    rom[h + 0x3C..h + 0x3E].copy_from_slice(&[0x00, 0x80]);
    Emulator::new(Cartridge::from_bytes(&rom).unwrap(), Config { engine, ..Config::default() }).unwrap()
}

/// The work of one frame run after `change`, which runs neither processor.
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
            ("power cycle", Box::new(|emu: &mut Emulator| emu.power_cycle().unwrap()) as Box<dyn Fn(&mut Emulator)>),
            ("state load", Box::new(move |emu: &mut Emulator| emu.load_state(&state).unwrap())),
        ] {
            let work = frame_after(&mut emu, change);
            // A frame from power-on ends at the first vblank, before a whole frame's cycles.
            assert!(work.cycles() > 200_000 && work.cycles() <= usual.cycles(), "{engine:?}, {what}: {work:?}");
            let field = |work: &Work, name| work.fields().into_iter().find(|f| f.0 == name).map(|f| f.1);
            assert!(field(&work, "smp_cycles").unwrap() > 10_000, "{engine:?}, {what}: {work:?}");
            // The PPU's counts, in builds that keep them: lines 1-224, in forced blank.
            if counters::ENABLED {
                assert_eq!(field(&work, "lines"), Some(224), "{engine:?}, {what}: {work:?}");
                assert_eq!(field(&work, "blank_draws"), field(&usual, "blank_draws"), "{engine:?}, {what}");
            }
        }
    }
}
