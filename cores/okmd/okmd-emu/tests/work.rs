//! The counts of the work emulation took (`ok-emu bench`), which only grow: bench subtracts each
//! frame's from the next one's.

mod common;

use common::{COUNT, COUNT_UP};
use ok_api::Work as _;
use okmd_core::counters;
use okmd_emu::work::Work;
use okmd_emu::{Emulator, EngineKind};

/// The work of one frame run after `change`, which does not run the console.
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
        let mut emu = common::emulator(&COUNT, &COUNT_UP);
        emu.set_engine(engine);
        for _ in 0..3 {
            emu.run_frame();
        }
        let state = emu.save_state();
        let usual = frame_after(&mut emu, |_| {});
        assert!((127_000..129_000).contains(&usual.cycles()), "{usual:?}");
        for (what, change) in [
            ("power cycle", Box::new(|emu: &mut Emulator| emu.power_cycle().unwrap()) as Box<dyn Fn(&mut Emulator)>),
            ("state load", Box::new(move |emu: &mut Emulator| emu.load_state(&state).unwrap())),
        ] {
            let work = frame_after(&mut emu, change);
            // A frame from power-on ends with the picture, before a whole frame's cycles.
            assert!(work.cycles() > 100_000 && work.cycles() <= usual.cycles() + 200, "{engine:?}, {what}: {work:?}");
            let field = |name| work.fields().into_iter().find(|f| f.0 == name).map(|f| f.1);
            if counters::ENABLED {
                assert_eq!(field("lines"), Some(224), "{engine:?}, {what}: {work:?}");
            }
        }
    }
}
